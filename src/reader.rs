//! Message reader for parsing incoming MeshCore packets

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::Instant;

use crate::events::*;
use crate::packets::{BinaryReqType, ControlType, PacketType, PayloadType};
use crate::parsing::*;
use crate::{DeviceError, Error, Result};

/// Tracks a pending binary request
#[derive(Debug, Clone)]
#[allow(dead_code)]
struct BinaryRequest {
    /// Request type
    request_type: BinaryReqType,
    /// Public key prefix for matching
    pubkey_prefix: Vec<u8>,
    /// Expiration time
    expires_at: Instant,
    /// Context data
    context: HashMap<String, String>,
    /// Whether this is an anonymous request
    is_anon: bool,
}

/// Message reader that parses packets and emits events
pub struct MessageReader {
    /// Event dispatcher
    dispatcher: Arc<EventDispatcher>,
    /// Pending binary requests
    pending_requests: Arc<RwLock<HashMap<String, BinaryRequest>>>,
    /// Contacts being built during the multi-packet contact list. If a
    /// contact listing is not in progress, this field is set to `None`,
    /// which causes contacts to be immediately returned as `NextContact`
    /// events.
    pending_contacts: Arc<RwLock<Option<Vec<Contact>>>>,
    /// Current contact list last_modification_timestamp value
    contacts_last_modification_timestamp: Arc<RwLock<u32>>,
}

/// Length of the SNR + RSSI prefix shared by RAW_DATA and LOG_DATA push
/// payloads.
const SNR_RSSI_LEN: usize = 2;
/// RAW_DATA only: length of the reserved byte immediately after SNR/RSSI,
/// before the opaque application payload.
const RAW_DATA_RESERVED_LEN: usize = 1;

/// Decodes a RAW_DATA push payload into a [`RawPacketData`]. Returns `None`
/// if `payload` is too short to contain at least SNR + RSSI.
///
/// RAW_DATA is emitted only for directly-routed, not-yet-seen RAW_CUSTOM
/// packets addressed to this node. The firmware has already parsed and
/// stripped the mesh header, transport code and path before delivering
/// this — bytes 3+ are opaque application payload, not a mesh packet, so
/// unlike LOG_DATA there is no header to decode.
///
/// Byte 0: SNR (signed byte, divide by 4.0)
/// Byte 1: RSSI (signed byte)
/// Byte 2: reserved
/// Bytes 3+: opaque RAW_CUSTOM application payload
///
/// See meshcore_py reader.py PacketType.RAW_DATA for the reference
/// implementation this is ported from.
fn parse_raw_data(payload: &[u8]) -> Result<RawPacketData> {
    if payload.len() < SNR_RSSI_LEN {
        return Err(Error::protocol("RawData payload too short"));
    }

    let snr_byte = payload[0] as i8; // jonesy:allow(bounds) -- checked >= SNR_RSSI_LEN above
    let snr = snr_byte as f32 / 4.0;
    let rssi = payload[1] as i8 as i16; // jonesy:allow(bounds) -- checked >= SNR_RSSI_LEN above

    let inner_payload = payload
        .get(SNR_RSSI_LEN + RAW_DATA_RESERVED_LEN..)
        .map(<[u8]>::to_vec)
        .unwrap_or_default();

    Ok(RawPacketData {
        snr,
        rssi,
        payload: inner_payload,
    })
}

/// Decodes a LOG_DATA push payload into a [`LogData`], best-effort decoding
/// the mesh packet header and, for ADVERT payloads, the advertiser
/// identity. Returns `None` if `payload` is too short to contain at least
/// SNR + RSSI.
///
/// LOG_DATA is pushed unconditionally for every packet the radio receives
/// (`Dispatcher::checkRecv()` -> `logRxRaw()`), regardless of payload type
/// or routing.
///
/// Byte 0: SNR (signed byte, divide by 4.0)
/// Byte 1: RSSI (signed byte)
/// Bytes 2+: the raw mesh packet, starting with its header byte
fn parse_log_data(payload: &[u8]) -> Result<LogData> {
    if payload.len() < SNR_RSSI_LEN {
        return Err(Error::protocol("LogData payload too short"));
    }

    let snr_byte = payload[0] as i8; // jonesy:allow(bounds) -- checked >= SNR_RSSI_LEN above
    let snr = snr_byte as f32 / 4.0;
    let rssi = payload[1] as i8 as i16; // jonesy:allow(bounds) -- checked >= SNR_RSSI_LEN above

    let packet = payload.get(SNR_RSSI_LEN..).unwrap_or(&[]);

    let (header, inner_payload) = if packet.is_empty() {
        (None, packet)
    } else {
        let (header, remaining) = parse_mesh_packet_header(packet)?;
        (Some(header), remaining)
    };

    let advertisement = match header.as_ref() {
        Some(h) if h.payload_type == PayloadType::Advert => {
            Some(parse_raw_advertisement(inner_payload)?)
        }
        _ => None,
    };

    Ok(LogData {
        snr,
        rssi,
        header,
        advertisement,
        payload: inner_payload.to_vec(),
    })
}

impl MessageReader {
    /// Create a new message reader
    pub fn new(dispatcher: Arc<EventDispatcher>) -> Self {
        Self {
            dispatcher,
            pending_requests: Arc::new(RwLock::new(HashMap::new())),
            pending_contacts: Arc::new(RwLock::new(None)),
            contacts_last_modification_timestamp: Arc::new(RwLock::new(0)),
        }
    }

    /// Register a binary request for response matching
    pub async fn register_binary_request(
        &self,
        tag: &[u8],
        request_type: BinaryReqType,
        pubkey_prefix: Vec<u8>,
        timeout: Duration,
        context: HashMap<String, String>,
        is_anon: bool,
    ) {
        let tag_hex = hex_encode(tag);
        let request = BinaryRequest {
            request_type,
            pubkey_prefix,
            expires_at: Instant::now() + timeout,
            context,
            is_anon,
        };

        self.pending_requests.write().await.insert(tag_hex, request);
    }

    /// Clean up expired requests
    async fn cleanup_expired(&self) {
        let now = Instant::now();
        self.pending_requests
            .write()
            .await
            .retain(|_, req| req.expires_at > now);
    }

    /// Dispatch a `PacketType::BinaryResponse` frame based on a pending
    /// request (if any). Returns the appropriate [`MeshCoreEvent`].
    fn dispatch_binary_response(
        tag: [u8; 4],
        data: Vec<u8>,
        request: Option<BinaryRequest>,
    ) -> MeshCoreEvent {
        if let Some(req) = request {
            match req.request_type {
                BinaryReqType::Status => {
                    if let Ok(status) = parse_status(&data, [0; 6]) {
                        MeshCoreEvent::new(EventType::StatusResponse, EventPayload::Status(status))
                    } else {
                        MeshCoreEvent::new(
                            EventType::BinaryResponse,
                            EventPayload::BinaryResponse { tag, data },
                        )
                    }
                }
                BinaryReqType::Telemetry => {
                    MeshCoreEvent::new(EventType::TelemetryResponse, EventPayload::Telemetry(data))
                }
                BinaryReqType::Mma => {
                    let entries = parse_mma(&data);
                    MeshCoreEvent::new(EventType::MmaResponse, EventPayload::Mma(entries))
                }
                BinaryReqType::Acl => {
                    let entries = parse_acl(&data);
                    MeshCoreEvent::new(EventType::AclResponse, EventPayload::Acl(entries))
                }
                BinaryReqType::Neighbours => {
                    let pk_plen = req
                        .context
                        .get("pubkey_prefix_length")
                        .and_then(|s| s.parse::<usize>().ok()) // jonesy:allow(bounds) - inlined parse_neighbours indexing
                        .unwrap_or(4);
                    if let Ok(neighbours) = parse_neighbours(&data, pk_plen) {
                        MeshCoreEvent::new(
                            EventType::NeighboursResponse,
                            EventPayload::Neighbours(neighbours),
                        )
                    } else {
                        MeshCoreEvent::new(
                            EventType::BinaryResponse,
                            EventPayload::BinaryResponse { tag, data },
                        )
                    }
                }
                BinaryReqType::KeepAlive => MeshCoreEvent::new(
                    EventType::BinaryResponse,
                    EventPayload::BinaryResponse { tag, data },
                ),
            }
        } else {
            MeshCoreEvent::new(
                EventType::BinaryResponse,
                EventPayload::BinaryResponse { tag, data },
            )
        }
    }

    /// Dispatch a `PacketType::ControlData` payload, returning the
    /// appropriate [`MeshCoreEvent`].
    fn dispatch_control_data(payload: &[u8]) -> Result<MeshCoreEvent> {
        let Some(&control_type) = payload.first() else {
            return Err(Error::protocol("ControlData payload too short"));
        };

        let control_type = ControlType::from(control_type);
        let event = match control_type {
            ControlType::NodeDiscoverResp => {
                let entries = parse_discover_response(&payload[1..]);
                MeshCoreEvent::new(
                    EventType::DiscoverResponse,
                    EventPayload::DiscoverResponse(entries),
                )
            }
            _ => MeshCoreEvent::new(
                EventType::ControlData,
                EventPayload::Bytes(payload.to_vec()),
            ),
        };
        Ok(event)
    }

    /// Handle received data
    pub async fn handle_rx(&self, data: Vec<u8>) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }

        // Clean up expired requests periodically
        self.cleanup_expired().await;

        let packet_type = PacketType::from(data[0]);
        let payload = if data.len() > 1 { &data[1..] } else { &[] };

        match packet_type {
            PacketType::Ok => {
                self.dispatcher.emit(MeshCoreEvent::ok()).await;
            }

            PacketType::Error => {
                let code = match payload.first() {
                    Some(&code) => DeviceError::from(code),
                    None => DeviceError::Unspecified,
                };
                self.dispatcher.emit(MeshCoreEvent::error(code)).await;
            }

            PacketType::ContactStart => {
                *self.pending_contacts.write().await = Some(Vec::new());
            }

            PacketType::Contact | PacketType::PushCodeNewAdvert => {
                let contact = parse_contact(payload)?;
                let mut pending = self.pending_contacts.write().await;
                let event_type = match (packet_type, pending.as_mut()) {
                    (PacketType::PushCodeNewAdvert, _) => EventType::NewContact,
                    (_, Some(list)) => {
                        list.push(contact);
                        return Ok(());
                    }
                    (_, None) => EventType::NextContact,
                };
                drop(pending);
                let event = MeshCoreEvent::new(event_type, EventPayload::Contact(contact));
                self.dispatcher.emit(event).await;
            }

            PacketType::ContactEnd => {
                let last_modification_timestamp =
                    parse_contact_end_timestamp(payload)?.unwrap_or(0);
                *self.contacts_last_modification_timestamp.write().await =
                    last_modification_timestamp;

                let contacts = self
                    .pending_contacts
                    .write()
                    .await
                    .take()
                    .unwrap_or_default();
                let event =
                    MeshCoreEvent::new(EventType::Contacts, EventPayload::Contacts(contacts))
                        .with_attribute("lastmod", last_modification_timestamp.to_string());
                self.dispatcher.emit(event).await;
            }

            PacketType::SelfInfo => {
                let info = parse_self_info(payload)?;
                let event = MeshCoreEvent::new(EventType::SelfInfo, EventPayload::SelfInfo(info));
                self.dispatcher.emit(event).await;
            }

            PacketType::DeviceInfo => {
                let device_info = parse_device_info(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::DeviceInfo,
                    EventPayload::DeviceInfo(device_info),
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::Battery => {
                let info = parse_battery(payload)?;
                let event = MeshCoreEvent::new(EventType::Battery, EventPayload::Battery(info));
                self.dispatcher.emit(event).await;
            }

            PacketType::CurrentTime => {
                let time = parse_current_time(payload)?;
                let event = MeshCoreEvent::new(EventType::CurrentTime, EventPayload::Time(time));
                self.dispatcher.emit(event).await;
            }

            PacketType::MsgSent => {
                let info = parse_msg_sent(payload)?;
                let tag_hex = hex_encode(&info.expected_ack);
                let event = MeshCoreEvent::new(EventType::MsgSent, EventPayload::MsgSent(info))
                    .with_attribute("tag", tag_hex);
                self.dispatcher.emit(event).await;
            }

            PacketType::ContactMsgRecv => {
                let msg = parse_contact_msg(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::ContactMsgRecv,
                    EventPayload::ContactMessage(msg),
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::ContactMsgRecvV3 => {
                let msg = parse_contact_msg_v3(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::ContactMsgRecv,
                    EventPayload::ContactMessage(msg),
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::ChannelMsgRecv => {
                let msg = parse_channel_msg(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::ChannelMsgRecv,
                    EventPayload::ChannelMessage(msg),
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::ChannelMsgRecvV3 => {
                let msg = parse_channel_msg_v3(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::ChannelMsgRecv,
                    EventPayload::ChannelMessage(msg),
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::ChannelDataRecv => {
                let datagram = parse_channel_data(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::ChannelDataRecv,
                    EventPayload::ChannelData(datagram),
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::NoMoreMsgs => {
                let event = MeshCoreEvent::new(EventType::NoMoreMessages, EventPayload::None);
                self.dispatcher.emit(event).await;
            }

            PacketType::ContactUri => {
                let uri = String::from_utf8_lossy(payload).to_string();
                let event = MeshCoreEvent::new(EventType::ContactUri, EventPayload::String(uri));
                self.dispatcher.emit(event).await;
            }

            PacketType::PrivateKey => {
                let key = parse_private_key(payload)?;
                let event =
                    MeshCoreEvent::new(EventType::PrivateKey, EventPayload::PrivateKey(key));
                self.dispatcher.emit(event).await;
            }

            PacketType::Disabled => {
                let msg = String::from_utf8_lossy(payload).to_string();
                let event = MeshCoreEvent::new(EventType::Disabled, EventPayload::String(msg));
                self.dispatcher.emit(event).await;
            }

            PacketType::ChannelInfo => {
                let info = parse_channel_info(payload)?;
                let event =
                    MeshCoreEvent::new(EventType::ChannelInfo, EventPayload::ChannelInfo(info));
                self.dispatcher.emit(event).await;
            }

            PacketType::SignStart => {
                let max_length = parse_sign_start(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::SignStart,
                    EventPayload::SignStart { max_length },
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::Signature => {
                let event = MeshCoreEvent::new(
                    EventType::Signature,
                    EventPayload::Signature(payload.to_vec()),
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::CustomVars => {
                let vars = parse_custom_vars(payload);
                let event =
                    MeshCoreEvent::new(EventType::CustomVars, EventPayload::CustomVars(vars));
                self.dispatcher.emit(event).await;
            }

            PacketType::TuningParams => {
                let params = parse_tuning_params(payload)?;
                let event =
                    MeshCoreEvent::new(EventType::TuningParams, EventPayload::TuningParams(params));
                self.dispatcher.emit(event).await;
            }

            PacketType::Stats => {
                let stats = parse_stats(payload)?;
                let event_type = match stats.category {
                    StatsCategory::Core => EventType::StatsCore,
                    StatsCategory::Radio => EventType::StatsRadio,
                    StatsCategory::Packets => EventType::StatsPackets,
                };
                let event = MeshCoreEvent::new(event_type, EventPayload::Stats(stats));
                self.dispatcher.emit(event).await;
            }

            PacketType::AutoaddConfig => {
                let flags = if !payload.is_empty() { payload[0] } else { 0 };
                let event = MeshCoreEvent::new(
                    EventType::AutoAddConfig,
                    EventPayload::AutoAddConfig { flags },
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::Advertisement => {
                let advert = parse_advertisement(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::Advertisement,
                    EventPayload::Advertisement(advert),
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::PathUpdate => {
                let update = parse_path_update(payload)?;
                let event =
                    MeshCoreEvent::new(EventType::PathUpdate, EventPayload::PathUpdate(update));
                self.dispatcher.emit(event).await;
            }

            PacketType::Ack => {
                let tag = parse_ack(payload)?;
                let event = MeshCoreEvent::new(EventType::Ack, EventPayload::Ack { tag })
                    .with_attribute("tag", hex_encode(&tag));
                self.dispatcher.emit(event).await;
            }

            PacketType::MessagesWaiting => {
                let event = MeshCoreEvent::new(EventType::MessagesWaiting, EventPayload::None);
                self.dispatcher.emit(event).await;
            }

            PacketType::LoginSuccess => {
                let login = parse_login_success(payload)?;
                let prefix_hex = hex_encode(&login.pubkey_prefix);
                let event =
                    MeshCoreEvent::new(EventType::LoginSuccess, EventPayload::LoginSuccess(login))
                        .with_attribute("prefix", prefix_hex);
                self.dispatcher.emit(event).await;
            }

            PacketType::LoginFailed => {
                let pubkey_prefix = parse_login_failed(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::LoginFailed,
                    EventPayload::LoginFailed { pubkey_prefix },
                )
                .with_attribute("prefix", hex_encode(&pubkey_prefix));
                self.dispatcher.emit(event).await;
            }

            PacketType::StatusResponse => {
                let frame = parse_status_response(payload)?;
                let prefix_hex = hex_encode(&frame.sender_prefix);
                let event = MeshCoreEvent::new(
                    EventType::StatusResponse,
                    EventPayload::Status(frame.status),
                )
                .with_attribute("prefix", prefix_hex);
                self.dispatcher.emit(event).await;
            }

            PacketType::TelemetryResponse => {
                let frame = parse_telemetry_response(payload)?;
                let event = MeshCoreEvent::new(
                    EventType::TelemetryResponse,
                    EventPayload::Telemetry(frame.data),
                )
                .with_attribute("tag", hex_encode(&frame.tag));
                self.dispatcher.emit(event).await;
            }

            PacketType::BinaryResponse => {
                let frame = parse_binary_response_frame(payload)?;
                let tag_hex = hex_encode(&frame.tag);
                let request = self.pending_requests.write().await.remove(&tag_hex);
                let event = Self::dispatch_binary_response(frame.tag, frame.data, request)
                    .with_attribute("tag", tag_hex);
                self.dispatcher.emit(event).await;
            }

            PacketType::ControlData => {
                let event = Self::dispatch_control_data(payload)?;
                self.dispatcher.emit(event).await;
            }

            PacketType::TraceData => {
                let trace = parse_trace_data(payload);
                let event =
                    MeshCoreEvent::new(EventType::TraceData, EventPayload::TraceData(trace));
                self.dispatcher.emit(event).await;
            }

            PacketType::ContactDeleted => {
                let public_key = read_bytes(payload, 0)?;
                let event = MeshCoreEvent::new(
                    EventType::ContactDeleted,
                    EventPayload::ContactDeleted { public_key },
                );
                self.dispatcher.emit(event).await;
            }

            PacketType::ContactsFull => {
                let event = MeshCoreEvent::new(EventType::ContactsFull, EventPayload::None);
                self.dispatcher.emit(event).await;
            }

            // Command codes (app -> radio direction only). The radio responds
            // with different packet types (Ok, BinaryResponse, etc.), never
            // by echoing these codes back. They exist in PacketType because
            // the same byte values serve as command identifiers on the wire.
            PacketType::BinaryReq
            | PacketType::FactoryReset
            | PacketType::PathDiscovery
            | PacketType::SetFloodScope
            | PacketType::SendControlData => {}

            PacketType::RawData => {
                let raw_data = parse_raw_data(payload)?;
                let event = MeshCoreEvent::new(EventType::RawData, EventPayload::RawData(raw_data));
                self.dispatcher.emit(event).await;
            }

            PacketType::LogData => {
                let log_data = parse_log_data(payload)?;
                let event = MeshCoreEvent::new(EventType::LogData, EventPayload::LogData(log_data));
                self.dispatcher.emit(event).await;
            }

            PacketType::AdvertPath => {
                let path = parse_advert_path(payload)?;
                let event =
                    MeshCoreEvent::new(EventType::AdvertPath, EventPayload::AdvertPath(path));
                self.dispatcher.emit(event).await;
            }

            PacketType::PathDiscoveryResponse => {
                let resp = parse_path_discovery_response(payload)?;
                let prefix_hex = hex_encode(&resp.pubkey_prefix);
                let event = MeshCoreEvent::new(
                    EventType::PathDiscoveryResponse,
                    EventPayload::PathDiscoveryResponse(resp),
                )
                .with_attribute("prefix", prefix_hex);
                self.dispatcher.emit(event).await;
            }
            _ => {
                tracing::debug!("Unknown packet type: {:?}", packet_type);
                let event = MeshCoreEvent::new(EventType::Unknown, EventPayload::Bytes(data));
                self.dispatcher.emit(event).await;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packets::RouteType;
    use crate::parsing::PathByte;
    use crate::testing::PAUSE;
    use crate::{CHANNEL_NAME_LEN, CHANNEL_SECRET_LEN, PUBLIC_KEY_LEN};
    use std::time::Duration;

    fn create_reader() -> (MessageReader, Arc<EventDispatcher>) {
        let dispatcher = Arc::new(EventDispatcher::new());
        let reader = MessageReader::new(dispatcher.clone());
        (reader, dispatcher)
    }

    #[test]
    fn test_parse_raw_data_too_short() {
        assert!(parse_raw_data(&[]).is_err());
        assert!(parse_raw_data(&[40]).is_err());
    }

    #[test]
    fn test_parse_raw_data_decodes_opaque_payload() {
        let payload = [40, (-70i8) as u8, 0xFF, 0x11, 0x22, 0x33];
        let raw = parse_raw_data(&payload).expect("should decode");
        assert_eq!(raw.snr, 10.0);
        assert_eq!(raw.rssi, -70);
        assert_eq!(raw.payload, vec![0x11, 0x22, 0x33]);
    }

    #[test]
    fn test_parse_log_data_too_short() {
        assert!(parse_log_data(&[]).is_err());
        assert!(parse_log_data(&[40]).is_err());
    }

    #[test]
    fn test_parse_log_data_snr_rssi_only() {
        // Just SNR + RSSI, no packet bytes -- valid with no header
        let payload = [40, (-70i8) as u8];
        let log = parse_log_data(&payload).expect("should decode");
        assert_eq!(log.snr, 10.0);
        assert_eq!(log.rssi, -70);
        assert!(log.header.is_none());
        assert!(log.advertisement.is_none());
        assert!(log.payload.is_empty());
    }

    #[test]
    fn test_parse_log_data_decodes_header() {
        // route=Flood, payload_type=Ack, payload_ver=0, no path hops
        let header_byte = (3u8 << 2) | 1;
        let payload = [40, (-70i8) as u8, header_byte, 0b00_000000, 0xEE, 0xFF];
        let log = parse_log_data(&payload).expect("should decode");
        assert_eq!(log.snr, 10.0);
        assert_eq!(log.rssi, -70);
        let header = log.header.expect("expected a decoded header");
        assert_eq!(header.route_type, RouteType::Flood);
        assert_eq!(header.payload_type, PayloadType::Ack);
        assert_eq!(log.payload, vec![0xEE, 0xFF]);
    }

    #[tokio::test]
    async fn test_handle_rx_empty() {
        let (reader, _dispatcher) = create_reader();
        let result = reader.handle_rx(vec![]).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_rx_ok() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        reader.handle_rx(vec![PacketType::Ok as u8]).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Ok);
    }

    #[tokio::test]
    async fn test_handle_rx_error_with_code() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        reader
            .handle_rx(vec![PacketType::Error as u8, 3])
            .await
            .unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Error);
        match event.payload {
            EventPayload::DeviceError(code) => assert_eq!(code, DeviceError::TableFull),
            _ => panic!("Expected DeviceError payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_error_empty() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        reader
            .handle_rx(vec![PacketType::Error as u8])
            .await
            .unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Error);
        match event.payload {
            EventPayload::DeviceError(code) => assert_eq!(code, DeviceError::Unspecified),
            _ => panic!("Expected DeviceError payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_contact_start() {
        let (reader, _dispatcher) = create_reader();

        // Add some fake contacts
        *reader.pending_contacts.write().await = Some(vec![Contact {
            contact_type: 1,
            path_len: 0,
            adv_name: "Old".to_string(),
            ..Default::default()
        }]);

        reader
            .handle_rx(vec![PacketType::ContactStart as u8])
            .await
            .unwrap();

        // Verify pending contacts were cleared
        assert_eq!(
            reader
                .pending_contacts
                .read()
                .await
                .as_deref()
                .map(<[_]>::len),
            Some(0)
        );
    }

    #[tokio::test]
    async fn test_handle_rx_battery() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Test with just battery voltage (no storage info)
        let mut data = vec![PacketType::Battery as u8];
        data.extend_from_slice(&4200u16.to_le_bytes()); // battery_mv (4.2V)

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Battery);
        match event.payload {
            EventPayload::Battery(info) => {
                assert_eq!(info.battery_mv, 4200);
                assert!(info.used_kb.is_none());
                assert!(info.total_kb.is_none());
                assert!((info.voltage() - 4.2).abs() < 0.001);
            }
            _ => panic!("Expected Battery payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_battery_with_storage() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Test with battery voltage and storage info
        let mut data = vec![PacketType::Battery as u8];
        data.extend_from_slice(&3700u16.to_le_bytes()); // battery_mv (3.7V)
        data.extend_from_slice(&512u32.to_le_bytes()); // used_kb
        data.extend_from_slice(&4096u32.to_le_bytes()); // total_kb

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Battery);
        match event.payload {
            EventPayload::Battery(info) => {
                assert_eq!(info.battery_mv, 3700);
                assert_eq!(info.used_kb, Some(512));
                assert_eq!(info.total_kb, Some(4096));
                assert!((info.voltage() - 3.7).abs() < 0.001);
            }
            _ => panic!("Expected Battery payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_current_time() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::CurrentTime as u8];
        data.extend_from_slice(&1234567890u32.to_le_bytes());

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::CurrentTime);
        match event.payload {
            EventPayload::Time(t) => assert_eq!(t, 1234567890),
            _ => panic!("Expected Time payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_no_more_msgs() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        reader
            .handle_rx(vec![PacketType::NoMoreMsgs as u8])
            .await
            .unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::NoMoreMessages);
    }

    #[tokio::test]
    async fn test_handle_rx_contact_uri() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ContactUri as u8];
        data.extend_from_slice(b"mod.rs://contact/abc123");

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ContactUri);
        match event.payload {
            EventPayload::String(s) => assert_eq!(s, "mod.rs://contact/abc123"),
            _ => panic!("Expected String payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_private_key() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::PrivateKey as u8];
        let key = [0xAA; 64];
        data.extend_from_slice(&key);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::PrivateKey);
        match event.payload {
            EventPayload::PrivateKey(k) => assert_eq!(k, [0xAA; 64]),
            _ => panic!("Expected PrivateKey payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_disabled() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::Disabled as u8];
        data.extend_from_slice(b"Feature disabled");

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Disabled);
        match event.payload {
            EventPayload::String(s) => assert_eq!(s, "Feature disabled"),
            _ => panic!("Expected String payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_sign_start() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::SignStart as u8];
        data.extend_from_slice(&1024u32.to_le_bytes());

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::SignStart);
        match event.payload {
            EventPayload::SignStart { max_length } => assert_eq!(max_length, 1024),
            _ => panic!("Expected SignStart payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_signature() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::Signature as u8];
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Signature);
        match event.payload {
            EventPayload::Signature(sig) => assert_eq!(sig, vec![0x01, 0x02, 0x03, 0x04]),
            _ => panic!("Expected Signature payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_custom_vars() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::CustomVars as u8];
        data.extend_from_slice(b"key1:value1,key2:value2");

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::CustomVars);
        match event.payload {
            EventPayload::CustomVars(vars) => {
                assert_eq!(vars.get("key1"), Some(&"value1".to_string()));
                assert_eq!(vars.get("key2"), Some(&"value2".to_string()));
            }
            _ => panic!("Expected CustomVars payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_msg_sent() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::MsgSent as u8];
        data.push(1); // message_type
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]); // expected_ack
        data.extend_from_slice(&5000u32.to_le_bytes()); // suggested_timeout

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::MsgSent);
        match event.payload {
            EventPayload::MsgSent(info) => {
                assert_eq!(info.message_type, 1);
                assert_eq!(info.expected_ack, [0xAA, 0xBB, 0xCC, 0xDD]);
                assert_eq!(info.suggested_timeout, 5000);
            }
            _ => panic!("Expected MsgSent payload"),
        }
        assert_eq!(event.attributes.get("tag"), Some(&"aabbccdd".to_string()));
    }

    #[tokio::test]
    async fn test_handle_rx_ack() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::Ack as u8];
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Ack);
        match event.payload {
            EventPayload::Ack { tag } => assert_eq!(tag, [0x01, 0x02, 0x03, 0x04]),
            _ => panic!("Expected Ack payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_messages_waiting() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        reader
            .handle_rx(vec![PacketType::MessagesWaiting as u8])
            .await
            .unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::MessagesWaiting);
    }

    #[tokio::test]
    async fn test_handle_rx_login_success_legacy() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let data = vec![
            PacketType::LoginSuccess as u8,
            0x00, // permissions
            0x11,
            0x22,
            0x33,
            0x44,
            0x55,
            0x66, // pubkey prefix
        ];
        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::LoginSuccess);
        assert_eq!(
            event.attributes.get("prefix"),
            Some(&"112233445566".to_string())
        );
        match event.payload {
            EventPayload::LoginSuccess(login) => {
                assert_eq!(login.permissions, 0);
                assert_eq!(login.pubkey_prefix, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
                assert_eq!(login.server_timestamp, None);
                assert_eq!(login.acl_permissions, None);
                assert_eq!(login.firmware_ver_level, None);
            }
            _ => panic!("Expected LoginSuccess payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_login_success_current() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![
            PacketType::LoginSuccess as u8,
            0x01, // permissions: admin
            0x11,
            0x22,
            0x33,
            0x44,
            0x55,
            0x66, // pubkey prefix
        ];
        data.extend_from_slice(&1_700_000_000u32.to_le_bytes()); // server timestamp
        data.extend_from_slice(&[0x03, 0x01]); // ACL permissions, firmware version level
        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::LoginSuccess);
        assert_eq!(
            event.attributes.get("prefix"),
            Some(&"112233445566".to_string())
        );
        match event.payload {
            EventPayload::LoginSuccess(login) => {
                assert_eq!(login.permissions, 1);
                assert_eq!(login.pubkey_prefix, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
                assert_eq!(login.server_timestamp, Some(1_700_000_000));
                assert_eq!(login.acl_permissions, Some(0x03));
                assert_eq!(login.firmware_ver_level, Some(0x01));
            }
            _ => panic!("Expected LoginSuccess payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_login_failed() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let data = vec![
            PacketType::LoginFailed as u8,
            0x00, // reserved
            0x11,
            0x22,
            0x33,
            0x44,
            0x55,
            0x66, // pubkey prefix
        ];
        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::LoginFailed);
        assert_eq!(
            event.attributes.get("prefix"),
            Some(&"112233445566".to_string())
        );
        match event.payload {
            EventPayload::LoginFailed { pubkey_prefix } => {
                assert_eq!(pubkey_prefix, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
            }
            _ => panic!("Expected LoginFailed payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_stats_core() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::Stats as u8];
        data.push(0); // StatsCategory::Core
        data.extend_from_slice(&[0x01, 0x02, 0x03]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::StatsCore);
        match event.payload {
            EventPayload::Stats(stats) => {
                assert_eq!(stats.category, StatsCategory::Core);
                assert_eq!(stats.raw, vec![0x01, 0x02, 0x03]);
            }
            _ => panic!("Expected Stats payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_stats_radio() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::Stats as u8];
        data.push(1); // StatsCategory::Radio
        data.extend_from_slice(&[0x04, 0x05]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::StatsRadio);
    }

    #[tokio::test]
    async fn test_handle_rx_stats_packets() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::Stats as u8];
        data.push(2); // StatsCategory::Packets
        data.extend_from_slice(&[0x06, 0x07]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::StatsPackets);
    }

    #[tokio::test]
    async fn test_handle_rx_autoadd_config() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let data = vec![PacketType::AutoaddConfig as u8, 0x03];

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::AutoAddConfig);
        match event.payload {
            EventPayload::AutoAddConfig { flags } => assert_eq!(flags, 0x03),
            _ => panic!("Expected AutoAddConfig payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_device_info_minimal() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Minimal device info: just fw_version_code
        let mut data = vec![PacketType::DeviceInfo as u8];
        data.push(0x02); // fw_version_code = 2 (pre-v3)

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::DeviceInfo);
        match event.payload {
            EventPayload::DeviceInfo(info) => {
                assert_eq!(info.fw_version_code, 0x02);
                assert!(info.max_contacts.is_none());
                assert!(info.model.is_none());
            }
            _ => panic!("Expected DeviceInfo payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_device_info_full() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::DeviceInfo as u8];
        // Build a full v3+ device info payload
        data.push(9); // fw_version_code (v9+)
        data.push(50); // max_contacts / 2 = 50, so max_contacts = 100
        data.push(8); // max_channels
        data.extend_from_slice(&1234u32.to_le_bytes()); // ble_pin

        // fw_build (12 bytes)
        let mut fw_build = [0u8; 12];
        fw_build[..11].copy_from_slice(b"Feb 15 2025");
        data.extend_from_slice(&fw_build);

        // model (40 bytes)
        let mut model = [0u8; 40];
        model[..10].copy_from_slice(b"T-Deck Pro");
        data.extend_from_slice(&model);

        // version (20 bytes)
        let mut version = [0u8; 20];
        version[..5].copy_from_slice(b"1.2.3");
        data.extend_from_slice(&version);

        // repeat (1 byte)
        data.push(1); // repeat enabled

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::DeviceInfo);
        match event.payload {
            EventPayload::DeviceInfo(info) => {
                assert_eq!(info.fw_version_code, 9);
                assert_eq!(info.max_contacts, Some(100));
                assert_eq!(info.max_channels, Some(8));
                assert_eq!(info.ble_pin, Some(1234));
                assert_eq!(info.fw_build.as_deref(), Some("Feb 15 2025"));
                assert_eq!(info.model.as_deref(), Some("T-Deck Pro"));
                assert_eq!(info.version.as_deref(), Some("1.2.3"));
                assert_eq!(info.repeat, Some(true));
            }
            _ => panic!("Expected DeviceInfo payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_path_update() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::PathUpdate as u8];
        data.extend_from_slice(&[0x5A; PUBLIC_KEY_LEN]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::PathUpdate);
        match event.payload {
            EventPayload::PathUpdate(update) => {
                assert_eq!(update.public_key, [0x5A; PUBLIC_KEY_LEN]);
            }
            _ => panic!("Expected PathUpdate payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_telemetry_response() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::TelemetryResponse as u8];
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // tag
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC]); // telemetry data

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::TelemetryResponse);
        match event.payload {
            EventPayload::Telemetry(data) => assert_eq!(data, vec![0xAA, 0xBB, 0xCC]),
            _ => panic!("Expected Telemetry payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_trace_data() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::TraceData as u8];
        // Hop 1: 6 bytes prefix + 1 byte snr
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
        data.push(40); // snr = 10.0
                       // Hop 2
        data.extend_from_slice(&[0x11, 0x12, 0x13, 0x14, 0x15, 0x16]);
        data.push(20); // snr = 5.0

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::TraceData);
        match event.payload {
            EventPayload::TraceData(info) => {
                assert_eq!(info.hops.len(), 2);
                assert_eq!(info.hops[0].snr, 10.0);
                assert_eq!(info.hops[1].snr, 5.0);
            }
            _ => panic!("Expected TraceData payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_unknown() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let data = vec![0xFE, 0x01, 0x02, 0x03];

        reader.handle_rx(data.clone()).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Unknown);
        match event.payload {
            EventPayload::Bytes(d) => assert_eq!(d, data),
            _ => panic!("Expected Bytes payload"),
        }
    }

    #[tokio::test]
    async fn test_register_binary_request() {
        let (reader, _dispatcher) = create_reader();

        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::Status,
                vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
                Duration::from_secs(30),
                HashMap::new(),
                false,
            )
            .await;

        let requests = reader.pending_requests.read().await;
        assert!(requests.contains_key("01020304"));
    }

    #[tokio::test(start_paused = true)]
    async fn test_cleanup_expired() {
        let (reader, _dispatcher) = create_reader();

        // Register a request with immediate expiration
        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::Status,
                vec![],
                Duration::from_millis(1),
                HashMap::new(),
                false,
            )
            .await;

        // Wait for expiration
        tokio::time::sleep(PAUSE).await;

        // Trigger cleanup
        reader.cleanup_expired().await;

        let requests = reader.pending_requests.read().await;
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_with_pending_request() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Register a pending request
        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::Telemetry,
                vec![],
                Duration::from_secs(30),
                HashMap::new(),
                false,
            )
            .await;

        let mut data = vec![PacketType::BinaryResponse as u8];
        data.push(0x00); // subtype byte
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // matching tag
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC]); // telemetry data

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        // Should emit TelemetryResponse due to the pending request type
        assert_eq!(event.event_type, EventType::TelemetryResponse);
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_no_pending() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::BinaryResponse as u8];
        data.push(0x00); // subtype byte
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // tag
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC]); // data

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        // Should emit generic BinaryResponse
        assert_eq!(event.event_type, EventType::BinaryResponse);
    }

    #[tokio::test]
    async fn test_handle_rx_channel_info() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ChannelInfo as u8];
        data.push(1); // channel_idx
        let mut name = [0u8; CHANNEL_NAME_LEN];
        name[..7].copy_from_slice(b"General");
        data.extend_from_slice(&name);
        data.extend_from_slice(&[0xAA; CHANNEL_SECRET_LEN]); // secret

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ChannelInfo);
        match event.payload {
            EventPayload::ChannelInfo(info) => {
                assert_eq!(info.channel_idx, 1);
                assert_eq!(info.name, "General");
                assert_eq!(info.secret, [0xAA; CHANNEL_SECRET_LEN]);
            }
            _ => panic!("Expected ChannelInfo payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_channel_info_zero_secret() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ChannelInfo as u8];
        data.push(2); // channel_idx
        let mut name = [0u8; CHANNEL_NAME_LEN];
        name[..4].copy_from_slice(b"Test");
        data.extend_from_slice(&name);
        data.extend_from_slice(&[0u8; CHANNEL_SECRET_LEN]); // zero secret

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ChannelInfo);
        match event.payload {
            EventPayload::ChannelInfo(info) => {
                assert_eq!(info.channel_idx, 2);
                assert_eq!(info.name, "Test");
                assert_eq!(info.secret, [0; CHANNEL_SECRET_LEN]);
            }
            _ => panic!("Expected ChannelInfo payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_channel_info_too_short() {
        let (reader, _dispatcher) = create_reader();

        // Payload shorter than CHANNEL_INFO_LEN (49 bytes) should return error
        let mut data = vec![PacketType::ChannelInfo as u8];
        data.push(1); // channel_idx
        let name = [0u8; CHANNEL_NAME_LEN];
        data.extend_from_slice(&name);
        // Missing secret - only 33 bytes total, need 49

        assert!(reader.handle_rx(data).await.is_err());
    }

    #[tokio::test]
    async fn test_handle_rx_channel_info_max_name_length() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ChannelInfo as u8];
        data.push(3); // channel_idx
                      // Fill name with 31 chars + null terminator
        let mut name = [0u8; CHANNEL_NAME_LEN];
        let long_name = b"This is a very long channel nam"; // 31 chars
        name[..31].copy_from_slice(long_name);
        data.extend_from_slice(&name);
        data.extend_from_slice(&[0xBB; CHANNEL_SECRET_LEN]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ChannelInfo);
        match event.payload {
            EventPayload::ChannelInfo(info) => {
                assert_eq!(info.channel_idx, 3);
                assert_eq!(info.name, "This is a very long channel nam");
                assert_eq!(info.name.len(), 31);
                assert_eq!(info.secret, [0xBB; CHANNEL_SECRET_LEN]);
            }
            _ => panic!("Expected ChannelInfo payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_advertisement() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::Advertisement as u8];
        data.extend_from_slice(&[0x5A; PUBLIC_KEY_LEN]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Advertisement);
        match event.payload {
            EventPayload::Advertisement(adv) => {
                assert_eq!(adv.public_key, [0x5A; PUBLIC_KEY_LEN]);
            }
            _ => panic!("Expected Advertisement payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_self_info() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::SelfInfo as u8];
        // Create a minimal valid self_info buffer (52+ bytes)
        let mut payload = vec![0u8; 60];
        payload[0] = 1; // adv_type
        payload[1] = 20; // tx_power
        payload[2] = 30; // max_tx_power
        payload[35..39].copy_from_slice(&37774900i32.to_le_bytes()); // adv_lat
        payload[39..43].copy_from_slice(&(-122419400i32).to_le_bytes()); // adv_lon
        payload[47..51].copy_from_slice(&915000000u32.to_le_bytes()); // radio_freq
        payload[51..55].copy_from_slice(&125000u32.to_le_bytes()); // radio_bw
        payload[55] = 7; // sf
        payload[56] = 5; // cr
        payload[57..60].copy_from_slice(b"Dev");
        data.extend_from_slice(&payload);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::SelfInfo);
        match event.payload {
            EventPayload::SelfInfo(info) => {
                assert_eq!(info.tx_power, 20);
                assert_eq!(info.radio_freq, 915000000);
            }
            _ => panic!("Expected SelfInfo payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_contact_msg_recv() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ContactMsgRecv as u8];
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06]); // sender_prefix
        data.push(2); // path_len
        data.push(1); // txt_type
        data.extend_from_slice(&1234567890u32.to_le_bytes()); // sender_timestamp
        data.extend_from_slice(b"Hello!"); // text

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ContactMsgRecv);
        match event.payload {
            EventPayload::ContactMessage(msg) => {
                assert_eq!(msg.text, "Hello!");
                assert_eq!(msg.path_byte, PathByte(2));
            }
            _ => panic!("Expected ContactMessage payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_contact_msg_recv_v3() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ContactMsgRecvV3 as u8];
        data.push(40); // snr_raw = 40 means SNR = 10.0
        data.extend_from_slice(&[0x00, 0x00]); // reserved
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06]); // sender_prefix
        data.push(3); // path_len
        data.push(1); // txt_type
        data.extend_from_slice(&1234567890u32.to_le_bytes()); // sender_timestamp
        data.extend_from_slice(b"V3 msg!"); // text

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ContactMsgRecv);
        match event.payload {
            EventPayload::ContactMessage(msg) => {
                assert_eq!(msg.text, "V3 msg!");
                assert_eq!(msg.snr, Some(10.0));
            }
            _ => panic!("Expected ContactMessage payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_channel_msg_recv() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ChannelMsgRecv as u8];
        data.push(5); // channel_idx
        data.push(1); // path_len
        data.push(0); // txt_type
        data.extend_from_slice(&1234567890u32.to_le_bytes()); // sender_timestamp
        data.extend_from_slice(b"Channel msg"); // text

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ChannelMsgRecv);
        match event.payload {
            EventPayload::ChannelMessage(msg) => {
                assert_eq!(msg.channel_idx, 5);
                assert_eq!(msg.text, "Channel msg");
            }
            _ => panic!("Expected ChannelMessage payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_channel_data_recv() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ChannelDataRecv as u8, 40, 0x00, 0x00];
        data.push(6); // channel_idx
        data.push(2); // path_len
        data.extend_from_slice(&0xFF42u16.to_le_bytes());
        data.push(2); // data_len
        data.extend_from_slice(&[0xDE, 0xAD]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ChannelDataRecv);
        match event.payload {
            EventPayload::ChannelData(datagram) => {
                assert_eq!(datagram.channel_idx, 6);
                assert_eq!(datagram.data_type, 0xFF42);
                assert_eq!(datagram.data, vec![0xDE, 0xAD]);
            }
            _ => panic!("Expected ChannelData payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_status_response() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::StatusResponse as u8];
        // sender_prefix (6 bytes)
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
        // status data (52 bytes)
        let mut status_data = vec![0u8; 52];
        status_data[0..2].copy_from_slice(&4200u16.to_le_bytes()); // battery_mv (4.2V)
        status_data[2..4].copy_from_slice(&5u16.to_le_bytes()); // tx_queue_len
        status_data[20..24].copy_from_slice(&86400u32.to_le_bytes()); // uptime
        data.extend_from_slice(&status_data);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::StatusResponse);
        match event.payload {
            EventPayload::Status(status) => {
                assert_eq!(status.battery_mv, 4200);
                assert_eq!(status.uptime, 86400);
            }
            _ => panic!("Expected Status payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_new_contact() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::PushCodeNewAdvert as u8];
        // Create a minimal valid contact buffer (145+ bytes)
        let mut contact_data = vec![0u8; 149];
        contact_data[0..6].copy_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
        contact_data[32] = 1; // contact_type
        contact_data[99..104].copy_from_slice(b"New\0\0");
        data.extend_from_slice(&contact_data);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::NewContact);
        match event.payload {
            EventPayload::Contact(contact) => {
                assert_eq!(contact.adv_name, "New");
            }
            _ => panic!("Expected Contact payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_contact_list_flow() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Start the contact list
        reader
            .handle_rx(vec![PacketType::ContactStart as u8])
            .await
            .unwrap();

        // Add a contact
        let mut contact_data = vec![PacketType::Contact as u8];
        let mut contact = vec![0u8; 149];
        contact[0..6].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        contact[32] = 1;
        contact[99..105].copy_from_slice(b"Test1\0");
        contact_data.extend_from_slice(&contact);
        reader.handle_rx(contact_data).await.unwrap();

        // End contact list
        let mut end_data = vec![PacketType::ContactEnd as u8];
        end_data.extend_from_slice(&999u32.to_le_bytes());
        reader.handle_rx(end_data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Contacts);
        match event.payload {
            EventPayload::Contacts(contacts) => {
                assert_eq!(contacts.len(), 1);
                assert_eq!(contacts[0].adv_name, "Test1");
            }
            _ => panic!("Expected Contacts payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_lone_contact() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::Contact as u8];
        let mut contact = vec![0u8; 149];
        contact[99..104].copy_from_slice(b"Lone\0");
        data.extend_from_slice(&contact);
        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::NextContact);
        match event.payload {
            EventPayload::Contact(c) => assert_eq!(c.adv_name, "Lone"),
            _ => panic!("Expected Contact payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_acl() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Register a pending ACL request
        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::Acl,
                vec![],
                Duration::from_secs(30),
                HashMap::new(),
                false,
            )
            .await;

        let mut data = vec![PacketType::BinaryResponse as u8];
        data.push(0x00); // subtype byte
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // matching tag
                                                           // ACL entry data (7 bytes per entry)
        data.extend_from_slice(&[0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x01]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::AclResponse);
        match event.payload {
            EventPayload::Acl(entries) => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].permissions, 0x01);
            }
            _ => panic!("Expected Acl payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_mma() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Register a pending MMA request
        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::Mma,
                vec![],
                Duration::from_secs(30),
                HashMap::new(),
                false,
            )
            .await;

        let mut data = vec![PacketType::BinaryResponse as u8];
        data.push(0x00); // subtype byte
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // matching tag
                                                           // MMA entry (14 bytes)
        data.push(1); // channel
        data.push(2); // entry_type
        data.extend_from_slice(&100i32.to_le_bytes()); // min
        data.extend_from_slice(&200i32.to_le_bytes()); // max
        data.extend_from_slice(&150i32.to_le_bytes()); // avg

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::MmaResponse);
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_neighbours() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Register a pending Neighbors request with 6-byte pubkey prefix
        // to match the test data below
        let mut ctx = HashMap::new();
        ctx.insert("pubkey_prefix_length".to_string(), "6".to_string());
        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::Neighbours,
                vec![],
                Duration::from_secs(30),
                ctx,
                false,
            )
            .await;

        let mut data = vec![PacketType::BinaryResponse as u8];
        data.push(0x00); // subtype byte
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // matching tag
                                                           // Neighbours data
        data.extend_from_slice(&1u16.to_le_bytes()); // total
        data.extend_from_slice(&1u16.to_le_bytes()); // count
                                                     // Entry: pubkey (6) + secs_ago (4) + snr (1)
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        data.extend_from_slice(&300i32.to_le_bytes());
        data.push(40); // snr

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::NeighboursResponse);
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_neighbours_default_pk_plen() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Register without context — should default to pk_plen=4
        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::Neighbours,
                vec![],
                Duration::from_secs(30),
                HashMap::new(),
                false,
            )
            .await;

        let mut data = vec![PacketType::BinaryResponse as u8];
        data.push(0x00); // subtype byte
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // matching tag
                                                           // Neighbours data with 4-byte pubkey prefix
        data.extend_from_slice(&1u16.to_le_bytes()); // total
        data.extend_from_slice(&1u16.to_le_bytes()); // count
                                                     // Entry: pubkey (4) + secs_ago (4) + snr (1) = 9 bytes
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        data.extend_from_slice(&300i32.to_le_bytes());
        data.push(40); // snr

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::NeighboursResponse);
        match event.payload {
            EventPayload::Neighbours(n) => {
                assert_eq!(n.total, 1);
                assert_eq!(n.neighbours.len(), 1);
                assert_eq!(n.neighbours[0].pubkey, vec![0xAA, 0xBB, 0xCC, 0xDD]);
            }
            _ => panic!("Expected Neighbours payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_status() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Register a pending Status request
        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::Status,
                vec![],
                Duration::from_secs(30),
                HashMap::new(),
                false,
            )
            .await;

        let mut data = vec![PacketType::BinaryResponse as u8];
        data.push(0x00); // subtype byte
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // matching tag
                                                           // Status data (52 bytes)
        let mut status_data = vec![0u8; 52];
        status_data[0..2].copy_from_slice(&100u16.to_le_bytes());
        data.extend_from_slice(&status_data);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::StatusResponse);
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_keepalive() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Register a pending KeepAlive request
        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::KeepAlive,
                vec![],
                Duration::from_secs(30),
                HashMap::new(),
                false,
            )
            .await;

        let mut data = vec![PacketType::BinaryResponse as u8];
        data.push(0x00); // subtype byte
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // matching tag
        data.extend_from_slice(&[0xAA, 0xBB]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::BinaryResponse);
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_subtype_byte_skipped() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        reader
            .register_binary_request(
                &[0x01, 0x02, 0x03, 0x04],
                BinaryReqType::Telemetry,
                vec![],
                Duration::from_secs(30),
                HashMap::new(),
                false,
            )
            .await;

        // Verify that different subtype values don't affect tag correlation
        let mut data = vec![PacketType::BinaryResponse as u8];
        data.push(0xFF); // non-zero subtype byte — should be ignored
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // matching tag
        data.extend_from_slice(&[0xDE, 0xAD]); // telemetry data

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::TelemetryResponse);
        match event.payload {
            EventPayload::Telemetry(d) => assert_eq!(d, vec![0xDE, 0xAD]),
            _ => panic!("Expected Telemetry payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_binary_response_too_short() {
        let (reader, _dispatcher) = create_reader();

        // Payload with only 4 bytes (less than the 5-byte minimum for subtype+tag)
        let mut data = vec![PacketType::BinaryResponse as u8];
        data.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);

        assert!(reader.handle_rx(data).await.is_err());
    }

    #[tokio::test]
    async fn test_handle_rx_control_data_discover_resp() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ControlData as u8];
        data.push(ControlType::NodeDiscoverResp as u8);
        // Entry: 32 bytes pubkey + 32 byte name
        let mut entry = vec![0u8; 64];
        entry[0..6].copy_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
        entry[32..37].copy_from_slice(b"Node1");
        data.extend_from_slice(&entry);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::DiscoverResponse);
        match event.payload {
            EventPayload::DiscoverResponse(entries) => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].name, "Node1");
            }
            _ => panic!("Expected DiscoverResponse payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_control_data_other() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ControlData as u8];
        data.push(ControlType::NodeDiscoverReq as u8); // Not a response
        data.extend_from_slice(&[0x01, 0x02, 0x03]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ControlData);
        match event.payload {
            EventPayload::Bytes(d) => {
                assert_eq!(d[0], ControlType::NodeDiscoverReq as u8);
            }
            _ => panic!("Expected Bytes payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_contact_deleted() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::ContactDeleted as u8];
        data.extend_from_slice(&[0xAA; PUBLIC_KEY_LEN]);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ContactDeleted);
        match event.payload {
            EventPayload::ContactDeleted { public_key } => {
                assert_eq!(public_key, [0xAA; PUBLIC_KEY_LEN]);
            }
            _ => panic!("Expected ContactDeleted payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_contact_deleted_too_short() {
        let (reader, _dispatcher) = create_reader();

        let mut data = vec![PacketType::ContactDeleted as u8];
        data.extend_from_slice(&[0xAA; 6]);

        assert!(reader.handle_rx(data).await.is_err());
    }

    #[tokio::test]
    async fn test_handle_rx_contacts_full() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        reader
            .handle_rx(vec![PacketType::ContactsFull as u8])
            .await
            .unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::ContactsFull);
        assert!(matches!(event.payload, EventPayload::None));
    }

    #[tokio::test]
    async fn test_handle_rx_contact_end_with_timestamp() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Add a pending contact first
        *reader.pending_contacts.write().await = Some(vec![Contact {
            contact_type: 1,
            path_len: 0,
            adv_name: "Test".to_string(),
            ..Default::default()
        }]);

        let mut data = vec![PacketType::ContactEnd as u8];
        data.extend_from_slice(&1234567890u32.to_le_bytes());

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::Contacts);
        assert_eq!(
            event.attributes.get("lastmod"),
            Some(&"1234567890".to_string())
        );
        match event.payload {
            EventPayload::Contacts(contacts) => assert_eq!(contacts.len(), 1),
            _ => panic!("Expected Contacts payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_raw_data_carries_opaque_payload() {
        // RAW_DATA's payload (bytes 3+) is already-stripped RAW_CUSTOM
        // application data, not a mesh packet — even bytes that would
        // decode as a plausible-looking header/path must be passed through
        // verbatim, with no attempt to parse them.
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::RawData as u8];
        data.push(40); // snr_raw = 40, SNR = 10.0
        data.push((-70i8) as u8); // rssi = -70
        data.push(0xFF); // reserved
        data.extend_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55]); // opaque application payload

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::RawData);
        match event.payload {
            EventPayload::RawData(raw) => {
                assert_eq!(raw.snr, 10.0);
                assert_eq!(raw.rssi, -70);
                assert_eq!(raw.payload, vec![0x11, 0x22, 0x33, 0x44, 0x55]);
            }
            _ => panic!("Expected RawData payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_raw_data_snr_rssi_only() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Only SNR + RSSI, no reserved byte or packet bytes at all
        let data = vec![PacketType::RawData as u8, 40, (-70i8) as u8];

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::RawData);
        match event.payload {
            EventPayload::RawData(raw) => {
                assert_eq!(raw.snr, 10.0);
                assert_eq!(raw.rssi, -70);
                assert!(raw.payload.is_empty());
            }
            _ => panic!("Expected RawData payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_raw_data_too_short() {
        let (reader, _dispatcher) = create_reader();

        // Less than the 2 bytes required for SNR + RSSI: returns error
        let result = reader.handle_rx(vec![PacketType::RawData as u8, 40]).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_handle_rx_log_data_decodes_header() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::LogData as u8];
        data.push(40); // snr_raw = 40, SNR = 10.0
        data.push((-70i8) as u8); // rssi = -70
                                  // no reserved byte here, unlike RAW_DATA

        // Mesh packet: route=Direct(2), payload_type=Ack(3), payload_ver=0
        data.push((3 << 2) | 2);
        data.push(0b00_000000); // no path hops
        data.extend_from_slice(&[0xEE, 0xFF]); // opaque inner payload

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::LogData);
        match event.payload {
            EventPayload::LogData(log) => {
                assert_eq!(log.snr, 10.0);
                assert_eq!(log.rssi, -70);
                let header = log.header.expect("expected a decoded header");
                assert_eq!(header.route_type, RouteType::Direct);
                assert_eq!(header.payload_type, PayloadType::Ack);
                assert!(log.advertisement.is_none());
                assert_eq!(log.payload, vec![0xEE, 0xFF]);
            }
            _ => panic!("Expected LogData payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_log_data_advert_decodes_advertiser() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::LogData as u8];
        data.push(20); // snr_raw = 20, SNR = 5.0
        data.push((-90i8) as u8); // rssi = -90

        // Mesh packet: route=Flood(1), payload_type=Advert(4), payload_ver=0
        data.push((4 << 2) | 1);
        data.push(0b00_000000); // no path hops

        data.extend_from_slice(&[0x11; PUBLIC_KEY_LEN]);
        data.extend_from_slice(&42u32.to_le_bytes()); // timestamp
        data.extend_from_slice(&[0x22; 64]); // signature
        data.push(0x80); // flags: has name only
        data.extend_from_slice(b"Node2");

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::LogData);
        match event.payload {
            EventPayload::LogData(log) => {
                let header = log.header.expect("expected a decoded header");
                assert_eq!(header.payload_type, PayloadType::Advert);
                let adv = log.advertisement.expect("expected a decoded advertiser");
                assert_eq!(adv.public_key, [0x11; PUBLIC_KEY_LEN]);
                assert_eq!(adv.name.as_deref(), Some("Node2"));
            }
            _ => panic!("Expected LogData payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_log_data_snr_rssi_only() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // Only SNR + RSSI, no packet bytes at all
        let data = vec![PacketType::LogData as u8, 40, (-70i8) as u8];

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::LogData);
        match event.payload {
            EventPayload::LogData(log) => {
                assert_eq!(log.snr, 10.0);
                assert_eq!(log.rssi, -70);
                assert!(log.header.is_none());
                assert!(log.payload.is_empty());
            }
            _ => panic!("Expected LogData payload"),
        }
    }

    // ========== dispatch_binary_response tests ==========

    #[test]
    fn test_dispatch_binary_response_no_pending() {
        let tag = [0x01, 0x02, 0x03, 0x04];
        let data = vec![0xAA, 0xBB];
        let event = MessageReader::dispatch_binary_response(tag, data.clone(), None);
        assert_eq!(event.event_type, EventType::BinaryResponse);
        match event.payload {
            EventPayload::BinaryResponse { tag: t, data: d } => {
                assert_eq!(t, tag);
                assert_eq!(d, data);
            }
            _ => panic!("Expected BinaryResponse payload"),
        }
    }

    #[test]
    fn test_dispatch_binary_response_telemetry() {
        let tag = [0x01, 0x02, 0x03, 0x04];
        let data = vec![0x10, 0x20, 0x30];
        let req = BinaryRequest {
            request_type: BinaryReqType::Telemetry,
            pubkey_prefix: vec![],
            expires_at: Instant::now() + Duration::from_secs(60),
            context: HashMap::new(),
            is_anon: false,
        };
        let event = MessageReader::dispatch_binary_response(tag, data, Some(req));
        assert_eq!(event.event_type, EventType::TelemetryResponse);
    }

    #[test]
    fn test_dispatch_binary_response_keepalive() {
        let tag = [0x01, 0x02, 0x03, 0x04];
        let data = vec![];
        let req = BinaryRequest {
            request_type: BinaryReqType::KeepAlive,
            pubkey_prefix: vec![],
            expires_at: Instant::now() + Duration::from_secs(60),
            context: HashMap::new(),
            is_anon: false,
        };
        let event = MessageReader::dispatch_binary_response(tag, data, Some(req));
        assert_eq!(event.event_type, EventType::BinaryResponse);
    }

    // ========== dispatch_control_data tests ==========

    #[test]
    fn test_dispatch_control_data_empty() {
        assert!(MessageReader::dispatch_control_data(&[]).is_err());
    }

    #[test]
    fn test_dispatch_control_data_discover_resp() {
        let mut data = vec![ControlType::NodeDiscoverResp as u8];
        // Add one entry: 32-byte pubkey + 32-byte name
        data.extend_from_slice(&[0xAA; PUBLIC_KEY_LEN]);
        let mut name = [0u8; 32];
        name[..4].copy_from_slice(b"Test");
        data.extend_from_slice(&name);

        let event = MessageReader::dispatch_control_data(&data).unwrap();
        assert_eq!(event.event_type, EventType::DiscoverResponse);
    }

    #[test]
    fn test_dispatch_control_data_other() {
        // Unknown control type should emit ControlData
        let data = vec![0xFF, 0x01, 0x02];
        let event = MessageReader::dispatch_control_data(&data).unwrap();
        assert_eq!(event.event_type, EventType::ControlData);
    }

    #[test]
    fn test_dispatch_binary_response_status_ok() {
        let tag = [0x01, 0x02, 0x03, 0x04];
        // Build valid status data (52 bytes minimum)
        let data = vec![0u8; 52];
        let req = BinaryRequest {
            request_type: BinaryReqType::Status,
            pubkey_prefix: vec![],
            expires_at: Instant::now() + Duration::from_secs(60),
            context: HashMap::new(),
            is_anon: false,
        };
        let event = MessageReader::dispatch_binary_response(tag, data, Some(req));
        assert_eq!(event.event_type, EventType::StatusResponse);
    }

    #[test]
    fn test_dispatch_binary_response_status_parse_fail() {
        let tag = [0x01, 0x02, 0x03, 0x04];
        // Too-short data for parse_status
        let data = vec![0x01];
        let req = BinaryRequest {
            request_type: BinaryReqType::Status,
            pubkey_prefix: vec![],
            expires_at: Instant::now() + Duration::from_secs(60),
            context: HashMap::new(),
            is_anon: false,
        };
        let event = MessageReader::dispatch_binary_response(tag, data, Some(req));
        // Falls back to generic BinaryResponse
        assert_eq!(event.event_type, EventType::BinaryResponse);
    }

    #[test]
    fn test_dispatch_binary_response_mma() {
        let tag = [0x01, 0x02, 0x03, 0x04];
        let data = vec![];
        let req = BinaryRequest {
            request_type: BinaryReqType::Mma,
            pubkey_prefix: vec![],
            expires_at: Instant::now() + Duration::from_secs(60),
            context: HashMap::new(),
            is_anon: false,
        };
        let event = MessageReader::dispatch_binary_response(tag, data, Some(req));
        assert_eq!(event.event_type, EventType::MmaResponse);
    }

    #[test]
    fn test_dispatch_binary_response_acl() {
        let tag = [0x01, 0x02, 0x03, 0x04];
        let data = vec![];
        let req = BinaryRequest {
            request_type: BinaryReqType::Acl,
            pubkey_prefix: vec![],
            expires_at: Instant::now() + Duration::from_secs(60),
            context: HashMap::new(),
            is_anon: false,
        };
        let event = MessageReader::dispatch_binary_response(tag, data, Some(req));
        assert_eq!(event.event_type, EventType::AclResponse);
    }

    #[test]
    fn test_dispatch_binary_response_neighbours_ok() {
        let tag = [0x01, 0x02, 0x03, 0x04];
        // Build valid neighbours data: count(1) + at least one entry
        let mut data = vec![1u8]; // count = 1
        data.extend_from_slice(&[0xAA; 4]); // pubkey prefix (4 bytes)
        data.push(40); // snr
        data.push((-70i8) as u8); // rssi
        data.extend_from_slice(&1000u32.to_le_bytes()); // last_seen
        let mut context = HashMap::new();
        context.insert("pubkey_prefix_length".to_string(), "4".to_string());
        let req = BinaryRequest {
            request_type: BinaryReqType::Neighbours,
            pubkey_prefix: vec![],
            expires_at: Instant::now() + Duration::from_secs(60),
            context,
            is_anon: false,
        };
        let event = MessageReader::dispatch_binary_response(tag, data, Some(req));
        assert_eq!(event.event_type, EventType::NeighboursResponse);
    }

    #[test]
    fn test_dispatch_binary_response_neighbours_parse_fail() {
        let tag = [0x01, 0x02, 0x03, 0x04];
        let data = vec![]; // too short for neighbours
        let req = BinaryRequest {
            request_type: BinaryReqType::Neighbours,
            pubkey_prefix: vec![],
            expires_at: Instant::now() + Duration::from_secs(60),
            context: HashMap::new(),
            is_anon: false,
        };
        let event = MessageReader::dispatch_binary_response(tag, data, Some(req));
        // Falls back to generic BinaryResponse
        assert_eq!(event.event_type, EventType::BinaryResponse);
    }

    #[tokio::test(start_paused = true)]
    async fn test_handle_rx_command_only_packet_types_ignored() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        // These are outbound command codes that should be silently ignored
        // when received as inbound packets.
        for packet_type_byte in [
            PacketType::BinaryReq as u8,
            PacketType::FactoryReset as u8,
            PacketType::PathDiscovery as u8,
            PacketType::SetFloodScope as u8,
            PacketType::SendControlData as u8,
        ] {
            reader.handle_rx(vec![packet_type_byte]).await.unwrap();
        }

        // None of them should emit any event
        let result = tokio::time::timeout(Duration::from_millis(50), receiver.recv()).await;
        assert!(
            result.is_err(),
            "Command-only packet types should not emit events"
        );
    }

    #[tokio::test]
    async fn test_handle_rx_path_discovery_response() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::PathDiscoveryResponse as u8];
        data.push(0x00); // reserved
        data.extend_from_slice(&[0xAA; 6]); // pubkey prefix
                                            // out_path: hash_len=1, path_len=1
        data.push(0b00_000001);
        data.push(0x11); // one hop
                         // in_path: hash_len=1, path_len=0
        data.push(0x00);

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::PathDiscoveryResponse);
        match event.payload {
            EventPayload::PathDiscoveryResponse(resp) => {
                assert_eq!(resp.pubkey_prefix, [0xAA; 6]);
                assert_eq!(resp.out_path_len, 1);
                assert_eq!(resp.out_path, vec![0x11]);
                assert_eq!(resp.in_path_len, 0);
                assert!(resp.in_path.is_empty());
            }
            _ => panic!("Expected PathDiscoveryResponse payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_path_discovery_response_too_short() {
        let (reader, _dispatcher) = create_reader();

        // Too short for PathDiscoveryResponse
        let data = vec![PacketType::PathDiscoveryResponse as u8, 0x00, 0x01];
        assert!(reader.handle_rx(data).await.is_err());
    }

    #[tokio::test]
    async fn test_handle_rx_tuning_params() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::TuningParams as u8];
        data.extend_from_slice(&1_500u32.to_le_bytes()); // rx_delay_base
        data.extend_from_slice(&2_000u32.to_le_bytes()); // airtime_factor

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::TuningParams);
        match event.payload {
            EventPayload::TuningParams(params) => {
                assert_eq!(params.rx_delay_base, 1.5);
                assert_eq!(params.airtime_factor, 2.0);
            }
            _ => panic!("Expected TuningParams payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_tuning_params_too_short() {
        let (reader, _dispatcher) = create_reader();

        // One byte short of the two u32 fields
        let data = vec![PacketType::TuningParams as u8, 0, 0, 0, 0, 0, 0, 0];
        assert!(reader.handle_rx(data).await.is_err());
    }

    #[tokio::test]
    async fn test_handle_rx_advert_path() {
        let (reader, dispatcher) = create_reader();
        let mut receiver = dispatcher.receiver();

        let mut data = vec![PacketType::AdvertPath as u8];
        data.extend_from_slice(&1_700_000_000u32.to_le_bytes()); // recv_timestamp
        data.push(0b01_000001); // hash_len=2, path_len=1
        data.extend_from_slice(&[0x32, 0x63]); // one two-byte hop

        reader.handle_rx(data).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(event.event_type, EventType::AdvertPath);
        match event.payload {
            EventPayload::AdvertPath(path) => {
                assert_eq!(path.recv_timestamp, 1_700_000_000);
                assert_eq!((path.path_len, path.path_hash_len), (1, 2));
                assert_eq!(path.path, vec![0x32, 0x63]);
            }
            _ => panic!("Expected AdvertPath payload"),
        }
    }

    #[tokio::test]
    async fn test_handle_rx_advert_path_too_short() {
        let (reader, _dispatcher) = create_reader();

        // Too short for AdvertPath
        let data = vec![PacketType::AdvertPath as u8, 0x00, 0x01];
        assert!(reader.handle_rx(data).await.is_err());
    }
}
