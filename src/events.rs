//! Event system for MeshCore communication
//!
//! The reader emits events when packets are received from the device.
//! Users can subscribe to specific event types with optional attribute filtering.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, RwLock};

use crate::packets::{PayloadType, RouteType};
use crate::parsing::PathByte;
use crate::{DeviceError, Error, PublicKey, CHANNEL_SECRET_LEN, PUBLIC_KEY_LEN};

/// Event types emitted by MeshCore
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventType {
    // Connection events
    Connected,
    Disconnected,

    // Command responses
    Ok,
    Error,

    // Contact events
    Contacts,
    NewContact,
    NextContact,
    AdvertPath,
    ContactDeleted,
    ContactsFull,

    // Device info events
    SelfInfo,
    DeviceInfo,
    Battery,
    CurrentTime,
    PrivateKey,
    CustomVars,
    TuningParams,
    ChannelInfo,
    StatsCore,
    StatsRadio,
    StatsPackets,
    AutoAddConfig,

    // Messaging events
    ContactMsgRecv,
    ChannelMsgRecv,
    ChannelDataRecv,
    MsgSent,
    NoMoreMessages,
    ContactUri,

    // Push notifications
    Advertisement,
    PathUpdate,
    Ack,
    MessagesWaiting,
    RawData,
    LoginSuccess,
    LoginFailed,

    // Binary protocol events
    StatusResponse,
    TelemetryResponse,
    MmaResponse,
    AclResponse,
    NeighboursResponse,
    BinaryResponse,
    PathDiscoveryResponse,

    // Trace and logging
    TraceData,
    LogData,

    // Signing
    SignStart,
    Signature,
    Disabled,

    // Control
    ControlData,
    DiscoverResponse,

    // Unknown
    Unknown,
}

/// Payload data for events
#[derive(Debug, Clone)]
pub enum EventPayload {
    /// No payload
    None,
    /// String payload (URIs, disabled-feature messages, etc.)
    String(String),
    /// Error code from a device error frame
    DeviceError(DeviceError),
    /// Binary payload
    Bytes(Vec<u8>),
    /// Contact list
    Contacts(Vec<Contact>),
    /// Single contact
    Contact(Contact),
    /// The path a contact's last advert arrived by
    AdvertPath(AdvertPathData),
    /// A contact the radio removed to make room for a new one
    ContactDeleted { public_key: PublicKey },
    /// Self-info
    SelfInfo(SelfInfo),
    /// Device info
    DeviceInfo(DeviceInfoData),
    /// Battery info
    Battery(BatteryInfo),
    /// Current time (Unix timestamp)
    Time(u32),
    /// Contact message received (direct message from a contact)
    ContactMessage(ContactMessage),
    /// Channel message received (message on a group channel)
    ChannelMessage(ChannelMessage),
    /// Binary datagram received on a group channel
    ChannelData(ChannelData),
    /// Message sent acknowledgement
    MsgSent(MsgSentInfo),
    /// Status response
    Status(StatusData),
    /// Channel info
    ChannelInfo(ChannelInfoData),
    /// Custom variables
    CustomVars(HashMap<String, String>),
    /// Radio tuning parameters
    TuningParams(TuningParams),
    /// Private key (64 bytes)
    PrivateKey([u8; 64]),
    /// Signature data
    Signature(Vec<u8>),
    /// Sign start info
    SignStart { max_length: u32 },
    /// Advertisement
    Advertisement(AdvertisementData),
    /// Path update
    PathUpdate(PathUpdateData),
    /// ACK
    Ack { tag: [u8; 4] },
    /// Login accepted by a room server or repeater
    LoginSuccess(LoginSuccessData),
    /// Login rejected by a room server or repeater
    LoginFailed { pubkey_prefix: [u8; 6] },
    /// Trace data
    TraceData(TraceInfo),
    /// Telemetry response (raw LPP data)
    Telemetry(Vec<u8>),
    /// MMA response
    Mma(Vec<MmaEntry>),
    /// ACL response
    Acl(Vec<AclEntry>),
    /// Neighbours response
    Neighbours(NeighboursData),
    /// Binary response
    BinaryResponse { tag: [u8; 4], data: Vec<u8> },
    /// Discover response
    DiscoverResponse(Vec<DiscoverEntry>),
    /// Path discovery response
    PathDiscoveryResponse(PathDiscoveryResponseData),
    /// Stats data
    Stats(StatsData),
    /// AutoAdd config
    AutoAddConfig { flags: u8 },
    /// RF log data: every packet the radio receives (see [`LogData`])
    LogData(LogData),
    /// Custom raw-data packet addressed to this node (see [`RawPacketData`])
    RawData(RawPacketData),
}

/// Contact information
#[derive(Debug, Clone)]
pub struct Contact {
    /// 32-byte public key
    pub public_key: PublicKey,
    /// Contact type
    pub contact_type: u8,
    /// Contact flags
    pub flags: u8,
    /// The path byte of `out_path` (`PathByte`); -1 (`OUT_PATH_UNKNOWN`) is no route, send by flood
    pub path_len: i8,
    /// The route to the contact: the bytes `path_len` describes, none when unknown
    pub out_path: Vec<u8>,
    /// Advertised name
    pub adv_name: String,
    /// Last advertisement timestamp
    pub last_advert: u32,
    /// Latitude in microdegrees
    pub adv_lat: i32,
    /// Longitude in microdegrees
    pub adv_lon: i32,
    /// Last modification timestamp
    pub last_modification_timestamp: u32,
}

impl Default for Contact {
    fn default() -> Self {
        Self {
            public_key: [0; PUBLIC_KEY_LEN],
            contact_type: 0,
            flags: 0,
            path_len: -1,
            out_path: Vec::new(),
            adv_name: String::new(),
            last_advert: 0,
            adv_lat: 0,
            adv_lon: 0,
            last_modification_timestamp: 0,
        }
    }
}

impl Contact {
    /// Get the 6-byte public key prefix
    pub fn prefix(&self) -> [u8; 6] {
        let mut prefix = [0u8; 6];
        prefix.copy_from_slice(&self.public_key[..6]);
        prefix
    }

    /// Get the public key as a hex string
    pub fn public_key_hex(&self) -> String {
        crate::parsing::hex_encode(&self.public_key)
    }

    /// Get the prefix as a hex string
    pub fn prefix_hex(&self) -> String {
        crate::parsing::hex_encode(&self.prefix())
    }

    /// Get latitude as decimal degrees
    pub fn latitude(&self) -> f64 {
        self.adv_lat as f64 / 1_000_000.0
    }

    /// Get longitude as decimal degrees
    pub fn longitude(&self) -> f64 {
        self.adv_lon as f64 / 1_000_000.0
    }
}

/// Device self-info
#[derive(Debug, Clone, Default)]
pub struct SelfInfo {
    /// Advertisement type
    pub adv_type: u8,
    /// TX power
    pub tx_power: u8,
    /// Maximum TX power
    pub max_tx_power: u8,
    /// 32-byte public key
    pub public_key: PublicKey,
    /// Latitude in microdegrees
    pub adv_lat: i32,
    /// Longitude in microdegrees
    pub adv_lon: i32,
    /// Multi ack setting
    pub multi_acks: u8,
    /// Advertisement location policy
    pub adv_loc_policy: u8,
    /// Base telemetry mode (bits 0-1)
    pub telemetry_mode_base: u8,
    /// Location telemetry mode (bits 2-3)
    pub telemetry_mode_loc: u8,
    /// Environment telemetry mode (bits 4-5)
    pub telemetry_mode_env: u8,
    /// Manually add contact setting
    pub manual_add_contacts: bool,
    /// Radio frequency in kHz
    pub radio_freq: u32,
    /// Radio bandwidth in Hz
    pub radio_bw: u32,
    /// Spreading factor
    pub sf: u8,
    /// Coding rate
    pub cr: u8,
    /// Device name
    pub name: String,
}

/// Device info/capabilities
#[derive(Debug, Clone, Default)]
pub struct DeviceInfoData {
    /// Firmware version code
    pub fw_version_code: u8,
    /// Maximum contacts (multiplied by 2 from raw value, v3+)
    pub max_contacts: Option<u8>,
    /// Maximum group channels (v3+)
    pub max_channels: Option<u8>,
    /// BLE PIN code (v3+)
    pub ble_pin: Option<u32>,
    /// Firmware build date string (e.g., "Feb 15 2025", v3+)
    pub fw_build: Option<String>,
    /// Device model/manufacturer name (v3+)
    pub model: Option<String>,
    /// Firmware version string (e.g., "1.2.3", v3+)
    pub version: Option<String>,
    /// Repeat/relay mode enabled (v9+)
    pub repeat: Option<bool>,
    /// Path hash mode (v10+)
    pub path_hash_mode: Option<u8>,
}

/// Battery and storage information
#[derive(Debug, Clone)]
pub struct BatteryInfo {
    /// Battery voltage in millivolts
    pub battery_mv: u16,
    /// Used storage in KB (if available)
    pub used_kb: Option<u32>,
    /// Total storage in KB (if available)
    pub total_kb: Option<u32>,
}

impl BatteryInfo {
    /// Minimum battery voltage in millivolts (0% charge)
    const MIN_MV: u16 = 3000;
    /// Maximum battery voltage in millivolts (100% charge)
    const MAX_MV: u16 = 3930;
    const RANGE_MV: u16 = Self::MAX_MV - Self::MIN_MV;

    /// Get battery voltage in volts
    pub fn voltage(&self) -> f32 {
        self.battery_mv as f32 / 1000.0
    }

    /// Get estimated battery percentage (0-100) based on voltage.
    /// Uses linear interpolation: 3000mV = 0%, 3930mV = 100%
    pub fn percentage(&self) -> u8 {
        if self.battery_mv <= Self::MIN_MV {
            0
        } else if self.battery_mv >= Self::MAX_MV {
            100
        } else {
            let level = self.battery_mv.saturating_sub(Self::MIN_MV);
            ((level as u32).saturating_mul(100) / Self::RANGE_MV as u32) as u8
        }
    }
}

/// Contact message - a direct message from a contact (identified by sender public key prefix)
#[derive(Debug, Clone)]
pub struct ContactMessage {
    /// Sender public key prefix (6 bytes)
    pub sender_prefix: [u8; 6],
    /// The packet's path byte; `PathByte::UNKNOWN` when it arrived direct
    pub path_byte: PathByte,
    /// Text type (0 = plain, 2 = signed)
    pub txt_type: u8,
    /// Sender timestamp
    pub sender_timestamp: u32,
    /// Message text
    pub text: String,
    /// SNR (only in v3, divided by 4)
    pub snr: Option<f32>,
    /// Signature (if txt_type == 2)
    pub signature: Option<[u8; 4]>,
}

impl ContactMessage {
    /// Generate a "unique-ish" message ID for this message
    pub fn message_id(&self) -> u64 {
        let mut bytes = [0u8; 8];
        // Use the first 4 bytes of sender_prefix
        bytes[0..4].copy_from_slice(&self.sender_prefix[0..4]);
        // XOR the timestamp into the remaining 4 bytes for uniqueness
        bytes[4..8].copy_from_slice(&self.sender_timestamp.to_be_bytes());
        u64::from_be_bytes(bytes)
    }

    /// Get the sender prefix as a hex string
    pub fn sender_prefix_hex(&self) -> String {
        crate::parsing::hex_encode(&self.sender_prefix)
    }
}

/// Channel message - a message received on a group channel (identified by channel index)
#[derive(Debug, Clone)]
pub struct ChannelMessage {
    /// Channel index
    pub channel_idx: u8,
    /// The packet's path byte; `PathByte::UNKNOWN` when it arrived direct
    pub path_byte: PathByte,
    /// Text type (0 = plain)
    pub txt_type: u8,
    /// Sender timestamp
    pub sender_timestamp: u32,
    /// Message text
    pub text: String,
    /// SNR (only in v3, divided by 4)
    pub snr: Option<f32>,
}

impl ChannelMessage {
    /// Generate a "unique-ish" message ID for this message
    pub fn message_id(&self) -> u64 {
        let mut bytes = [0u8; 8];
        // Use the channel index in the first byte
        bytes[0] = self.channel_idx;
        // Use the timestamp for uniqueness
        bytes[4..8].copy_from_slice(&self.sender_timestamp.to_be_bytes());
        u64::from_be_bytes(bytes)
    }
}

/// Binary datagram received on a group channel (`RESP_CODE_CHANNEL_DATA_RECV`)
#[derive(Debug, Clone)]
pub struct ChannelData {
    /// Channel index
    pub channel_idx: u8,
    /// The packet's path byte; `PathByte::UNKNOWN` for a direct packet
    pub path_byte: PathByte,
    /// Application identifier (`docs/number_allocations.md` in the firmware repo)
    pub data_type: u16,
    /// The datagram
    pub data: Vec<u8>,
    /// SNR (divided by 4)
    pub snr: f32,
}

/// Message sent acknowledgement
#[derive(Debug, Clone)]
pub struct MsgSentInfo {
    /// Message type
    pub message_type: u8,
    /// Expected ACK tag
    pub expected_ack: [u8; 4],
    /// Suggested timeout in milliseconds
    pub suggested_timeout: u32,
}

/// Login success data
#[derive(Debug, Clone)]
pub struct LoginSuccessData {
    /// 6-byte public key prefix of the server that accepted the login
    pub pubkey_prefix: [u8; 6],
    /// Summary of the client's role, derived by the server from its ACL entry.
    /// Always present, but less precise than `acl_permissions`; prefer that
    /// field when it is available.
    ///
    /// Repeaters and sensors:
    /// - 0: any role other than admin
    /// - 1: admin
    ///
    /// Room servers:
    /// - 0: member (room password, or a read-only/read-write ACL entry)
    /// - 1: admin
    /// - 2: admitted read-only without a password
    pub permissions: u8,
    /// Server clock timestamp
    pub server_timestamp: Option<u32>,
    /// The client's permissions byte from the server's access control list.
    /// Absent when the companion firmware predates v1.7.3.
    ///
    /// The low 2 bits are the role:
    /// - 0: guest
    /// - 1: read-only
    /// - 2: read-write
    /// - 3: admin
    ///
    /// The upper bits are flags specific to the server type, e.g. sensors use
    /// bits 6 and 7 to subscribe the client to low and high priority alerts.
    pub acl_permissions: Option<u8>,
    /// Server firmware version level
    pub firmware_ver_level: Option<u8>,
}

/// Status data from a device
#[derive(Debug, Clone)]
pub struct StatusData {
    /// Battery voltage in millivolts
    pub battery_mv: u16,
    /// TX queue length
    pub tx_queue_len: u16,
    /// Noise floor (dBm)
    pub noise_floor: i16,
    /// Last RSSI (dBm)
    pub last_rssi: i16,
    /// Number of packets received
    pub nb_recv: u32,
    /// Number of packets sent
    pub nb_sent: u32,
    /// Total airtime (ms)
    pub airtime: u32,
    /// Uptime (seconds)
    pub uptime: u32,
    /// Flood packets sent
    pub flood_sent: u32,
    /// Direct packets sent
    pub direct_sent: u32,
    /// SNR (divided by 4)
    pub snr: f32,
    /// Duplicate packet count
    pub dup_count: u32,
    /// RX airtime (ms)
    pub rx_airtime: u32,
    /// Sender public key prefix
    pub sender_prefix: [u8; 6],
}

/// Channel info
#[derive(Debug, Clone)]
pub struct ChannelInfoData {
    /// Channel index
    pub channel_idx: u8,
    /// Channel name
    pub name: String,
    /// Channel secret (CHANNEL_SECRET_LEN bytes)
    pub secret: [u8; CHANNEL_SECRET_LEN],
}

/// A known contact advertised again; the companion message carries only its public key
///
/// A newly discovered contact is reported as a full [`Contact`] instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvertisementData {
    /// Advertiser public key
    pub public_key: PublicKey,
}

impl From<PublicKey> for AdvertisementData {
    fn from(public_key: PublicKey) -> Self {
        Self { public_key }
    }
}

/// Path update data
#[derive(Debug, Clone)]
pub struct PathUpdateData {
    /// Node public key
    pub public_key: PublicKey,
}

impl From<PublicKey> for PathUpdateData {
    fn from(public_key: PublicKey) -> Self {
        Self { public_key }
    }
}

/// Trace info
#[derive(Debug, Clone)]
pub struct TraceInfo {
    /// Hops with SNR values
    pub hops: Vec<TraceHop>,
}

/// Single hop in a trace
#[derive(Debug, Clone)]
pub struct TraceHop {
    /// Node prefix
    pub prefix: [u8; 6],
    /// SNR at this hop
    pub snr: f32,
}

/// Min/Max/Avg entry
#[derive(Debug, Clone)]
pub struct MmaEntry {
    /// Channel
    pub channel: u8,
    /// Type
    pub entry_type: u8,
    /// Minimum value
    pub min: f32,
    /// Maximum value
    pub max: f32,
    /// Average value
    pub avg: f32,
}

/// ACL entry
#[derive(Debug, Clone)]
pub struct AclEntry {
    /// Public key prefix (6 bytes)
    pub prefix: [u8; 6],
    /// Permissions
    pub permissions: u8,
}

/// Neighbours response data
#[derive(Debug, Clone)]
pub struct NeighboursData {
    /// Total neighbours available
    pub total: u16,
    /// Neighbors in this response
    pub neighbours: Vec<Neighbour>,
}

/// Single neighbor entry
#[derive(Debug, Clone)]
pub struct Neighbour {
    /// Public key (variable length)
    pub pubkey: Vec<u8>,
    /// Seconds since last seen
    pub secs_ago: i32,
    /// SNR (divided by 4)
    pub snr: f32,
}

/// Discover entry
#[derive(Debug, Clone)]
pub struct DiscoverEntry {
    /// Node public key
    pub pubkey: Vec<u8>,
    /// Node name
    pub name: String,
}

/// Path discovery response data
#[derive(Debug, Clone)]
pub struct PathDiscoveryResponseData {
    /// 6-byte public key prefix of the responding node
    pub pubkey_prefix: [u8; 6],
    /// Outbound path length (number of hops)
    pub out_path_len: u8,
    /// Outbound path hash size (bytes per hop hash, 1-4)
    pub out_path_hash_len: u8,
    /// Outbound path hashes
    pub out_path: Vec<u8>,
    /// Inbound path length (number of hops)
    pub in_path_len: u8,
    /// Inbound path hash size (bytes per hop hash, 1-4)
    pub in_path_hash_len: u8,
    /// Inbound path hashes
    pub in_path: Vec<u8>,
}

/// The radio's tuning parameters, as the firmware holds them: two floats
/// with no unit
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TuningParams {
    /// Base of the power the firmware uses to delay a received flood packet:
    /// it waits `(rx_delay_base ^ (0.85 - score) - 1)` times the packet's
    /// airtime, so a weaker signal waits longer. 0 turns the delay off. The
    /// firmware limits a stored value to 0 to 20 when it starts.
    pub rx_delay_base: f32,
    /// Airtime budget factor: the radio transmits for at most
    /// `1 / (1 + airtime_factor)` of the time. The firmware limits a stored
    /// value to 0 to 9 when it starts.
    pub airtime_factor: f32,
}

/// The path a contact's last advert arrived by, from the radio's recent-advert table
#[derive(Debug, Clone)]
pub struct AdvertPathData {
    /// When the radio heard the advert, by its clock
    pub recv_timestamp: u32,
    /// Path length (number of hops)
    pub path_len: u8,
    /// Path hash size (bytes per hop hash, 1-4)
    pub path_hash_len: u8,
    /// Path hashes, in wire order
    pub path: Vec<u8>,
}

/// Stats data
#[derive(Debug, Clone)]
pub struct StatsData {
    /// Stats category
    pub category: StatsCategory,
    /// Raw stats bytes
    pub raw: Vec<u8>,
}

impl StatsData {
    /// Decodes [`Self::raw`] as [`CoreStatsData`]. Errors if
    /// [`Self::category`] isn't [`StatsCategory::Core`] or the payload is
    /// malformed.
    pub fn as_core(&self) -> crate::Result<CoreStatsData> {
        self.try_into()
    }

    /// Decodes [`Self::raw`] as [`RadioStatsData`]. Errors if
    /// [`Self::category`] isn't [`StatsCategory::Radio`] or the payload is
    /// malformed.
    pub fn as_radio(&self) -> crate::Result<RadioStatsData> {
        self.try_into()
    }

    /// Decodes [`Self::raw`] as [`PacketStatsData`]. Errors if
    /// [`Self::category`] isn't [`StatsCategory::Packets`] or the payload is
    /// malformed.
    pub fn as_packets(&self) -> crate::Result<PacketStatsData> {
        self.try_into()
    }
}

impl TryFrom<&StatsData> for CoreStatsData {
    type Error = Error;

    fn try_from(stats: &StatsData) -> crate::Result<Self> {
        if stats.category != StatsCategory::Core {
            return Err(Error::protocol("Not a core stats payload"));
        }
        crate::parsing::parse_core_stats(&stats.raw)
    }
}

impl TryFrom<&StatsData> for RadioStatsData {
    type Error = Error;

    fn try_from(stats: &StatsData) -> crate::Result<Self> {
        if stats.category != StatsCategory::Radio {
            return Err(Error::protocol("Not a radio stats payload"));
        }
        crate::parsing::parse_radio_stats(&stats.raw)
    }
}

impl TryFrom<&StatsData> for PacketStatsData {
    type Error = Error;

    fn try_from(stats: &StatsData) -> crate::Result<Self> {
        if stats.category != StatsCategory::Packets {
            return Err(Error::protocol("Not a packets stats payload"));
        }
        crate::parsing::parse_packet_stats(&stats.raw)
    }
}

/// Stats category
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsCategory {
    Core,
    Radio,
    Packets,
}

/// Core device stats (`StatsCategory::Core`) — battery, uptime, error count
/// and outbound queue length. Field names match `meshcore_py`'s
/// `reader.py` dict keys exactly, for MQTT/JSON compatibility with
/// downstream tools that already consume that shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreStatsData {
    /// Battery voltage, millivolts.
    pub battery_mv: u16,
    /// Device uptime, seconds.
    pub uptime_secs: u32,
    /// Error count/flags -- bit meanings are undocumented in the firmware
    /// source, exposed here as an opaque value.
    pub errors: u16,
    /// Outbound message queue length.
    pub queue_len: u8,
}

/// Radio stats (`StatsCategory::Radio`) — noise floor, last packet's
/// signal quality, and cumulative airtime. Field names match
/// `meshcore_py`'s `reader.py` dict keys exactly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RadioStatsData {
    /// Radio noise floor, dBm.
    pub noise_floor: i16,
    /// RSSI of the last received packet, dBm.
    pub last_rssi: i8,
    /// SNR of the last received packet, dB -- already unscaled from the
    /// firmware's ×4 wire encoding.
    pub last_snr: f32,
    /// Cumulative transmit airtime, seconds.
    pub tx_air_secs: u32,
    /// Cumulative receive airtime, seconds.
    pub rx_air_secs: u32,
}

/// Packet counters (`StatsCategory::Packets`) — field names match
/// `meshcore_py`'s `reader.py` dict keys exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketStatsData {
    /// Total packets received.
    pub recv: u32,
    /// Total packets sent.
    pub sent: u32,
    /// Packets sent via flood routing.
    pub flood_tx: u32,
    /// Packets sent via direct routing.
    pub direct_tx: u32,
    /// Packets received via flood routing.
    pub flood_rx: u32,
    /// Packets received via direct routing.
    pub direct_rx: u32,
    /// Receive/CRC errors -- `None` on older firmware whose stats frame
    /// doesn't report this field (26 bytes instead of 30).
    pub recv_errors: Option<u32>,
}

/// RF log data from the device: pushed automatically for *every* packet the
/// node's radio receives (see [`crate::EventType::LogData`]), regardless of
/// whether the packet was addressed to it. Unlike [`RawPacketData`], no
/// specific payload type or routing is required to trigger this.
#[derive(Debug, Clone, Default)]
pub struct LogData {
    /// Signal-to-noise ratio (signed byte / 4.0)
    pub snr: f32,
    /// Received signal strength indicator (dBm)
    pub rssi: i16,
    /// Decoded mesh packet header, or `None` if the payload was too short
    /// to contain one
    pub header: Option<MeshPacketHeader>,
    /// Advertiser identity, populated when `header.payload_type` is
    /// [`PayloadType::Advert`] and the inner payload could be decoded
    pub advertisement: Option<RawAdvertisement>,
    /// Inner packet payload, after stripping the header and path. Opaque
    /// (and typically encrypted) for message and channel payload types.
    pub payload: Vec<u8>,
}

/// Decoded over-the-air MeshCore packet header, as embedded at the start of
/// a [`LogData`] capture.
#[derive(Debug, Clone)]
pub struct MeshPacketHeader {
    /// Routing strategy used for this packet
    pub route_type: RouteType,
    /// Type of the inner payload
    pub payload_type: PayloadType,
    /// Payload format version (2-bit field)
    pub payload_version: u8,
    /// Transport code, present only for [`RouteType::TransportFlood`] and
    /// [`RouteType::TransportDirect`] routes
    pub transport_code: Option<[u8; 4]>,
    /// Number of hops recorded in `path`
    pub path_len: u8,
    /// Size in bytes of each hop hash in `path` (1-4)
    pub path_hash_size: u8,
    /// Raw hop hashes, `path_len * path_hash_size` bytes
    pub path: Vec<u8>,
}

/// Node identity broadcast in a raw ADVERT payload overheard on the mesh.
///
/// Unlike [`AdvertisementData`] (the companion's own push, which carries only
/// the advertiser's public key), this carries the full advertisement as it
/// appears on air, including the advertiser's full public key and signature.
#[derive(Debug, Clone)]
pub struct RawAdvertisement {
    /// Advertiser's full 32-byte public key
    pub public_key: PublicKey,
    /// Advertisement timestamp (seconds)
    pub timestamp: u32,
    /// Signature over the advertisement (64 bytes)
    pub signature: [u8; 64],
    /// Advertiser type (bits 0-3 of the flags byte; see [`Contact::contact_type`])
    pub adv_type: u8,
    /// Latitude in microdegrees, if the advertiser included its location
    pub lat: Option<i32>,
    /// Longitude in microdegrees, if the advertiser included its location
    pub lon: Option<i32>,
    /// Advertised name, if included
    pub name: Option<String>,
}

/// Raw custom-data packet received by the node, pushed as
/// [`crate::EventType::RawData`].
///
/// Unlike [`LogData`], this is *not* a general packet monitor: the firmware
/// only emits it for directly-routed, not-yet-seen packets whose payload
/// type is `RAW_CUSTOM` — i.e. packets sent by another application via the
/// companion `SEND_RAW_DATA` command, addressed to this node. Regular mesh
/// traffic (text messages, adverts, telemetry, ...) never triggers this
/// event; subscribe to [`crate::EventType::LogData`] instead to observe all
/// received packets.
///
/// `payload` is opaque application data, not a mesh packet: the firmware
/// has already parsed and stripped the mesh header, transport code and path
/// before delivering it here, so — unlike `LogData` — there is no header to
/// decode.
#[derive(Debug, Clone)]
pub struct RawPacketData {
    /// Signal-to-noise ratio of the received packet
    pub snr: f32,
    /// Received signal strength indicator (dBm)
    pub rssi: i16,
    /// Opaque `RAW_CUSTOM` application payload.
    pub payload: Vec<u8>,
}

/// An event emitted by the reader
#[derive(Debug, Clone)]
pub struct MeshCoreEvent {
    /// Event type
    pub event_type: EventType,
    /// Event payload
    pub payload: EventPayload,
    /// Filterable attributes
    pub attributes: HashMap<String, String>,
}

impl MeshCoreEvent {
    /// Create a new event
    pub fn new(event_type: EventType, payload: EventPayload) -> Self {
        Self {
            event_type,
            payload,
            attributes: HashMap::new(),
        }
    }

    /// Add an attribute to the event
    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    /// Create an OK event
    pub fn ok() -> Self {
        Self::new(EventType::Ok, EventPayload::None)
    }

    /// Create an error event
    pub fn error(code: DeviceError) -> Self {
        Self::new(EventType::Error, EventPayload::DeviceError(code))
    }

    /// Check if this event matches the given filters
    pub fn matches_filters(&self, filters: &HashMap<String, String>) -> bool {
        filters
            .iter()
            .all(|(k, v)| self.attributes.get(k) == Some(v))
    }
}

/// Subscription handle returned when subscribing to events
#[derive(Debug)]
pub struct Subscription {
    id: u64,
    #[allow(dead_code)]
    event_type: EventType,
    unsubscribe_tx: mpsc::Sender<u64>,
}

impl Subscription {
    /// Unsubscribe from events
    pub async fn unsubscribe(self) {
        let _ = self.unsubscribe_tx.send(self.id).await;
    }
}

/// Callback type for event subscriptions
pub type EventCallback = Box<dyn Fn(MeshCoreEvent) + Send + Sync>;

struct SubscriptionEntry {
    id: u64,
    event_type: EventType,
    filters: HashMap<String, String>,
    callback: EventCallback,
}

/// Event dispatcher for managing subscriptions and event distribution
pub struct EventDispatcher {
    subscriptions: Arc<RwLock<Vec<SubscriptionEntry>>>,
    next_id: AtomicU64,
    broadcast_tx: broadcast::Sender<MeshCoreEvent>,
    unsubscribe_tx: mpsc::Sender<u64>,
    unsubscribe_rx: Arc<RwLock<mpsc::Receiver<u64>>>,
}

impl EventDispatcher {
    /// Create a new event dispatcher
    pub fn new() -> Self {
        let (broadcast_tx, _) = broadcast::channel(256);
        let (unsubscribe_tx, unsubscribe_rx) = mpsc::channel(64);

        Self {
            subscriptions: Arc::new(RwLock::new(Vec::new())),
            next_id: AtomicU64::new(1),
            broadcast_tx,
            unsubscribe_tx,
            unsubscribe_rx: Arc::new(RwLock::new(unsubscribe_rx)),
        }
    }

    /// Subscribe to events of a specific type
    pub async fn subscribe<F>(
        &self,
        event_type: EventType,
        filters: HashMap<String, String>,
        callback: F,
    ) -> Subscription
    where
        F: Fn(MeshCoreEvent) + Send + Sync + 'static,
    {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);

        let entry = SubscriptionEntry {
            id,
            event_type,
            filters,
            callback: Box::new(callback),
        };

        self.subscriptions.write().await.push(entry);

        Subscription {
            id,
            event_type,
            unsubscribe_tx: self.unsubscribe_tx.clone(),
        }
    }

    /// Emit an event to all matching subscribers
    pub async fn emit(&self, event: MeshCoreEvent) {
        // Process any pending unsubscription events
        {
            let mut rx = self.unsubscribe_rx.write().await;
            while let Ok(id) = rx.try_recv() {
                self.subscriptions.write().await.retain(|s| s.id != id);
            }
        }

        // Notify subscribers
        let subs = self.subscriptions.read().await;
        for sub in subs.iter() {
            if sub.event_type == event.event_type && event.matches_filters(&sub.filters) {
                (sub.callback)(event.clone());
            }
        }

        // Also broadcast for wait_for_event
        let _ = self.broadcast_tx.send(event);
    }

    /// Wait for a specific event type with optional filters
    pub async fn wait_for_event(
        &self,
        event_type: Option<EventType>,
        filters: HashMap<String, String>,
        timeout: std::time::Duration,
    ) -> Option<MeshCoreEvent> {
        let mut rx = self.broadcast_tx.subscribe();
        self.wait_for_event_on(&mut rx, event_type, filters, timeout)
            .await
    }

    /// Wait for a specific event type on an already-subscribed receiver.
    ///
    /// Callers that both trigger a response (e.g. by sending a command) and then wait
    /// for it should subscribe with [`Self::receiver`] *before* triggering it, then wait
    /// here -- otherwise a response emitted between subscribing and waiting is missed,
    /// since `broadcast` receivers only see events sent after they subscribe.
    pub async fn wait_for_event_on(
        &self,
        rx: &mut broadcast::Receiver<MeshCoreEvent>,
        event_type: Option<EventType>,
        filters: HashMap<String, String>,
        timeout: std::time::Duration,
    ) -> Option<MeshCoreEvent> {
        tokio::select! {
            _ = tokio::time::sleep(timeout) => None,
            result = async {
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            match event_type {
                                None => {
                                    if event.matches_filters(&filters) {
                                        return Some(event);
                                    }
                                }
                                Some(event_type_filter) => {
                                    if event.event_type == event_type_filter && event.matches_filters(&filters) {
                                        return Some(event);
                                    }
                                }
                            }
                        }
                        Err(_) => return None,
                    }
                }
            } => result,
        }
    }

    /// Get a broadcast receiver for events
    pub fn receiver(&self) -> broadcast::Receiver<MeshCoreEvent> {
        self.broadcast_tx.subscribe()
    }
}

impl Default for EventDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{PAUSE, TIMEOUT};
    use std::assert_matches;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn test_event_new() {
        let event = MeshCoreEvent::new(EventType::Ok, EventPayload::None);
        assert_eq!(event.event_type, EventType::Ok);
        assert_matches!(event.payload, EventPayload::None);
        assert!(event.attributes.is_empty());
    }

    #[test]
    fn test_event_with_attribute() {
        let event = MeshCoreEvent::new(EventType::Ok, EventPayload::None)
            .with_attribute("key1", "value1")
            .with_attribute("key2", "value2");

        assert_eq!(event.attributes.get("key1"), Some(&"value1".to_string()));
        assert_eq!(event.attributes.get("key2"), Some(&"value2".to_string()));
    }

    #[test]
    fn test_event_ok() {
        let event = MeshCoreEvent::ok();
        assert_eq!(event.event_type, EventType::Ok);
        assert_matches!(event.payload, EventPayload::None);
    }

    #[test]
    fn test_event_error() {
        let event = MeshCoreEvent::error(DeviceError::NotFound);
        assert_eq!(event.event_type, EventType::Error);
        match event.payload {
            EventPayload::DeviceError(code) => assert_eq!(code, DeviceError::NotFound),
            _ => panic!("Expected DeviceError payload"),
        }
    }

    #[test]
    fn test_event_matches_filters_empty() {
        let event = MeshCoreEvent::new(EventType::Ok, EventPayload::None);
        let filters = HashMap::new();
        assert!(event.matches_filters(&filters));
    }

    #[test]
    fn test_event_matches_filters_match() {
        let event =
            MeshCoreEvent::new(EventType::Ok, EventPayload::None).with_attribute("tag", "abc123");

        let mut filters = HashMap::new();
        filters.insert("tag".to_string(), "abc123".to_string());
        assert!(event.matches_filters(&filters));
    }

    #[test]
    fn test_event_matches_filters_no_match() {
        let event =
            MeshCoreEvent::new(EventType::Ok, EventPayload::None).with_attribute("tag", "abc123");

        let mut filters = HashMap::new();
        filters.insert("tag".to_string(), "xyz789".to_string());
        assert!(!event.matches_filters(&filters));
    }

    #[test]
    fn test_event_matches_filters_missing_attr() {
        let event = MeshCoreEvent::new(EventType::Ok, EventPayload::None);

        let mut filters = HashMap::new();
        filters.insert("tag".to_string(), "abc123".to_string());
        assert!(!event.matches_filters(&filters));
    }

    #[test]
    fn test_contact_prefix() {
        let contact = Contact {
            public_key: [
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E,
                0x0F, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C,
                0x1D, 0x1E, 0x1F, 0x20,
            ],
            contact_type: 1,
            adv_name: "Test".to_string(),
            ..Default::default()
        };

        assert_eq!(contact.prefix(), [0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
    }

    #[test]
    fn test_contact_public_key_hex() {
        let mut public_key = [0u8; PUBLIC_KEY_LEN];
        public_key[0..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

        let contact = Contact {
            public_key,
            contact_type: 1,
            adv_name: "Test".to_string(),
            ..Default::default()
        };

        assert!(contact.public_key_hex().starts_with("deadbeef"));
    }

    #[test]
    fn test_contact_prefix_hex() {
        let mut public_key = [0u8; PUBLIC_KEY_LEN];
        public_key[0..6].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02]);

        let contact = Contact {
            public_key,
            contact_type: 1,
            adv_name: "Test".to_string(),
            ..Default::default()
        };

        assert_eq!(contact.prefix_hex(), "deadbeef0102");
    }

    #[test]
    fn test_contact_latitude() {
        let contact = Contact {
            contact_type: 1,
            adv_name: "Test".to_string(),
            adv_lat: 37774900, // 37.7749 degrees
            ..Default::default()
        };

        assert!((contact.latitude() - 37.7749).abs() < 0.0001);
    }

    #[test]
    fn test_contact_longitude() {
        let contact = Contact {
            contact_type: 1,
            adv_name: "Test".to_string(),
            adv_lon: -122419400, // -122.4194 degrees
            ..Default::default()
        };

        assert!((contact.longitude() - (-122.4194)).abs() < 0.0001);
    }

    #[tokio::test]
    async fn test_event_dispatcher_new() {
        let dispatcher = EventDispatcher::new();
        // Just verify it can be created
        let _receiver = dispatcher.receiver();
    }

    #[tokio::test]
    async fn test_event_dispatcher_default() {
        let dispatcher = EventDispatcher::default();
        let _receiver = dispatcher.receiver();
    }

    #[tokio::test]
    async fn test_event_dispatcher_emit() {
        let dispatcher = EventDispatcher::new();
        let mut receiver = dispatcher.receiver();

        dispatcher.emit(MeshCoreEvent::ok()).await;

        let received = tokio::time::timeout(Duration::from_millis(100), receiver.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(received.event_type, EventType::Ok);
    }

    #[tokio::test]
    async fn test_wait_for_event_on_receives_event_emitted_before_wait_starts() {
        // A broadcast receiver buffers events sent after it subscribes, even before
        // anyone starts polling it with recv()/wait_for_event_on. This is the invariant
        // CommandHandler::send_with_timeout/send_multi rely on by subscribing before
        // sending the command that triggers the response: as long as subscribing happens
        // before the command is sent, an immediate response can never be missed, no
        // matter how much later wait_for_event_on is actually called.
        let dispatcher = EventDispatcher::new();
        let mut rx = dispatcher.receiver();

        dispatcher.emit(MeshCoreEvent::ok()).await;

        let result = dispatcher
            .wait_for_event_on(
                &mut rx,
                Some(EventType::Ok),
                HashMap::new(),
                Duration::from_millis(100),
            )
            .await;

        assert_eq!(result.unwrap().event_type, EventType::Ok);
    }

    #[tokio::test(start_paused = true)]
    async fn test_event_dispatcher_subscribe() {
        let dispatcher = Arc::new(EventDispatcher::new());
        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        let _subscription = dispatcher
            .subscribe(EventType::Ok, HashMap::new(), move |_event| {
                call_count_clone.fetch_add(1, Ordering::SeqCst);
            })
            .await;

        dispatcher.emit(MeshCoreEvent::ok()).await;

        // Give time for callback to execute
        tokio::time::sleep(PAUSE).await;

        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_event_dispatcher_subscribe_with_filter() {
        let dispatcher = Arc::new(EventDispatcher::new());
        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        let mut filters = HashMap::new();
        filters.insert("tag".to_string(), "match".to_string());

        let _subscription = dispatcher
            .subscribe(EventType::Ack, filters, move |_event| {
                call_count_clone.fetch_add(1, Ordering::SeqCst);
            })
            .await;

        // This should NOT trigger callback (wrong filter)
        dispatcher
            .emit(
                MeshCoreEvent::new(EventType::Ack, EventPayload::None)
                    .with_attribute("tag", "nomatch"),
            )
            .await;

        // This SHOULD trigger the callback
        dispatcher
            .emit(
                MeshCoreEvent::new(EventType::Ack, EventPayload::None)
                    .with_attribute("tag", "match"),
            )
            .await;

        tokio::time::sleep(PAUSE).await;

        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_event_dispatcher_unsubscribe() {
        let dispatcher = Arc::new(EventDispatcher::new());
        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        let subscription = dispatcher
            .subscribe(EventType::Ok, HashMap::new(), move |_event| {
                call_count_clone.fetch_add(1, Ordering::SeqCst);
            })
            .await;

        // First emit should trigger
        dispatcher.emit(MeshCoreEvent::ok()).await;
        tokio::time::sleep(PAUSE).await;
        assert_eq!(call_count.load(Ordering::SeqCst), 1);

        // Unsubscribe
        subscription.unsubscribe().await;

        // This call to emit() should process unsubscription
        dispatcher.emit(MeshCoreEvent::ok()).await;
        tokio::time::sleep(PAUSE).await;

        // Third emit should NOT trigger (unsubscribed)
        dispatcher.emit(MeshCoreEvent::ok()).await;
        tokio::time::sleep(PAUSE).await;

        // Should still be 2 (second emit counted, third did not)
        assert!(call_count.load(Ordering::SeqCst) <= 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_event_dispatcher_wait_for_event() {
        let dispatcher = Arc::new(EventDispatcher::new());
        let dispatcher_clone = dispatcher.clone();

        // Spawn a task that emits after a short delay
        tokio::spawn(async move {
            tokio::time::sleep(PAUSE).await;
            dispatcher_clone.emit(MeshCoreEvent::ok()).await;
        });

        let result = dispatcher
            .wait_for_event(Some(EventType::Ok), HashMap::new(), TIMEOUT)
            .await;

        assert!(result.is_some());
        assert_eq!(result.unwrap().event_type, EventType::Ok);
    }

    #[tokio::test(start_paused = true)]
    async fn test_event_dispatcher_wait_for_event_timeout() {
        let dispatcher = EventDispatcher::new();

        let result = dispatcher
            .wait_for_event(
                Some(EventType::Ok),
                HashMap::new(),
                Duration::from_millis(10),
            )
            .await;

        assert!(result.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_event_dispatcher_wait_for_event_with_filter() {
        let dispatcher = Arc::new(EventDispatcher::new());
        let dispatcher_clone = dispatcher.clone();

        // Spawn a task that emits events
        tokio::spawn(async move {
            tokio::time::sleep(PAUSE).await;
            // First, emit with the wrong filter
            dispatcher_clone
                .emit(
                    MeshCoreEvent::new(EventType::Ack, EventPayload::None)
                        .with_attribute("tag", "wrong"),
                )
                .await;
            tokio::time::sleep(PAUSE).await;
            // Then emit with the correct filter
            dispatcher_clone
                .emit(
                    MeshCoreEvent::new(EventType::Ack, EventPayload::None)
                        .with_attribute("tag", "correct"),
                )
                .await;
        });

        let mut filters = HashMap::new();
        filters.insert("tag".to_string(), "correct".to_string());

        let result = dispatcher
            .wait_for_event(Some(EventType::Ack), filters, TIMEOUT)
            .await;

        assert!(result.is_some());
        assert_eq!(
            result.unwrap().attributes.get("tag"),
            Some(&"correct".to_string())
        );
    }

    #[test]
    fn test_event_type_debug() {
        assert_eq!(format!("{:?}", EventType::Connected), "Connected");
        assert_eq!(format!("{:?}", EventType::Disconnected), "Disconnected");
    }

    #[test]
    fn test_event_type_clone_eq() {
        let e1 = EventType::SelfInfo;
        let e2 = e1;
        assert_eq!(e1, e2);
    }

    #[test]
    fn test_event_payload_clone() {
        let payload = EventPayload::String("test".to_string());
        let cloned = payload.clone();
        match cloned {
            EventPayload::String(s) => assert_eq!(s, "test"),
            _ => panic!("Wrong payload type"),
        }
    }

    #[test]
    fn test_stats_category_eq() {
        assert_eq!(StatsCategory::Core, StatsCategory::Core);
        assert_ne!(StatsCategory::Core, StatsCategory::Radio);
    }

    #[test]
    fn test_stats_data_as_core_errors_on_wrong_category() {
        let stats = StatsData {
            category: StatsCategory::Radio,
            raw: Vec::new(),
        };
        assert!(stats.as_core().is_err());
    }

    #[test]
    fn test_stats_data_as_radio_errors_on_wrong_category() {
        let stats = StatsData {
            category: StatsCategory::Packets,
            raw: Vec::new(),
        };
        assert!(stats.as_radio().is_err());
    }

    #[test]
    fn test_stats_data_as_packets_errors_on_wrong_category() {
        let stats = StatsData {
            category: StatsCategory::Core,
            raw: Vec::new(),
        };
        assert!(stats.as_packets().is_err());
    }

    #[test]
    fn test_self_info_clone() {
        let info = SelfInfo {
            adv_type: 1,
            tx_power: 20,
            max_tx_power: 30,
            public_key: [0u8; PUBLIC_KEY_LEN],
            adv_lat: 0,
            adv_lon: 0,
            multi_acks: 0,
            adv_loc_policy: 0,
            telemetry_mode_base: 0,
            telemetry_mode_loc: 0,
            telemetry_mode_env: 0,
            manual_add_contacts: false,
            radio_freq: 915000000,
            radio_bw: 125000,
            sf: 7,
            cr: 5,
            name: "Test".to_string(),
        };

        let cloned = info.clone();
        assert_eq!(cloned.tx_power, 20);
        assert_eq!(cloned.name, "Test");
    }

    #[test]
    fn test_contact_message_clone() {
        let msg = ContactMessage {
            sender_prefix: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
            path_byte: PathByte(2),
            txt_type: 1,
            sender_timestamp: 1234567890,
            text: "Hello".to_string(),
            snr: Some(10.0),
            signature: None,
        };

        let cloned = msg.clone();
        assert_eq!(cloned.text, "Hello");
        assert_eq!(cloned.snr, Some(10.0));
    }

    #[test]
    fn test_contact_message_message_id() {
        let msg = ContactMessage {
            sender_prefix: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
            path_byte: PathByte(2),
            txt_type: 1,
            sender_timestamp: 0x12345678,
            text: "Hello".to_string(),
            snr: None,
            signature: None,
        };

        let id = msg.message_id();
        // First 4 bytes of sender_prefix + timestamp bytes
        // 0x01020304 | 0x12345678 as big-endian
        assert_eq!(id, 0x0102030412345678);
    }

    #[test]
    fn test_contact_message_sender_prefix_hex() {
        let msg = ContactMessage {
            sender_prefix: [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
            path_byte: PathByte(0),
            txt_type: 0,
            sender_timestamp: 0,
            text: "".to_string(),
            snr: None,
            signature: None,
        };

        assert_eq!(msg.sender_prefix_hex(), "aabbccddeeff");
    }

    #[test]
    fn test_channel_message_clone() {
        let msg = ChannelMessage {
            channel_idx: 5,
            path_byte: PathByte(1),
            txt_type: 0,
            sender_timestamp: 1234567890,
            text: "Channel msg".to_string(),
            snr: Some(8.5),
        };

        let cloned = msg.clone();
        assert_eq!(cloned.channel_idx, 5);
        assert_eq!(cloned.text, "Channel msg");
    }

    #[test]
    fn test_channel_message_message_id() {
        let msg = ChannelMessage {
            channel_idx: 5,
            path_byte: PathByte(1),
            txt_type: 0,
            sender_timestamp: 0x12345678,
            text: "".to_string(),
            snr: None,
        };

        let id = msg.message_id();
        // channel_idx in the first byte, timestamp in the last 4 bytes
        // 0x05_00_00_00_12345678
        assert_eq!(id, 0x0500000012345678);
    }

    #[test]
    fn test_battery_info_debug() {
        let info = BatteryInfo {
            battery_mv: 4200,
            used_kb: Some(512),
            total_kb: Some(4096),
        };
        let debug_str = format!("{:?}", info);
        assert!(debug_str.contains("4200"));
    }

    #[test]
    fn test_battery_info_voltage() {
        let info = BatteryInfo {
            battery_mv: 3700,
            used_kb: None,
            total_kb: None,
        };
        assert!((info.voltage() - 3.7).abs() < 0.001);
    }

    #[test]
    fn test_battery_info_no_storage() {
        let info = BatteryInfo {
            battery_mv: 4100,
            used_kb: None,
            total_kb: None,
        };
        assert_eq!(info.battery_mv, 4100);
        assert!(info.used_kb.is_none());
        assert!(info.total_kb.is_none());
    }

    #[test]
    fn test_battery_info_percentage_full() {
        let info = BatteryInfo {
            battery_mv: 3930,
            used_kb: None,
            total_kb: None,
        };
        assert_eq!(info.percentage(), 100);
    }

    #[test]
    fn test_battery_info_percentage_empty() {
        let info = BatteryInfo {
            battery_mv: 3000,
            used_kb: None,
            total_kb: None,
        };
        assert_eq!(info.percentage(), 0);
    }

    #[test]
    fn test_battery_info_percentage_half() {
        let info = BatteryInfo {
            battery_mv: 3465, // midpoint between 3000 and 3930
            used_kb: None,
            total_kb: None,
        };
        assert_eq!(info.percentage(), 50);
    }

    #[test]
    fn test_battery_info_percentage_below_min() {
        let info = BatteryInfo {
            battery_mv: 2800,
            used_kb: None,
            total_kb: None,
        };
        assert_eq!(info.percentage(), 0);
    }

    #[test]
    fn test_battery_info_percentage_above_max() {
        let info = BatteryInfo {
            battery_mv: 4200,
            used_kb: None,
            total_kb: None,
        };
        assert_eq!(info.percentage(), 100);
    }

    #[test]
    fn test_channel_info_data_clone() {
        let info = ChannelInfoData {
            channel_idx: 1,
            name: "General".to_string(),
            secret: [0xAA; CHANNEL_SECRET_LEN],
        };
        let cloned = info.clone();
        assert_eq!(cloned.channel_idx, 1);
        assert_eq!(cloned.name, "General");
    }

    #[test]
    fn test_advertisement_data_debug() {
        let advert = AdvertisementData::from([0x42; PUBLIC_KEY_LEN]);
        let debug_str = format!("{:?}", advert);
        assert!(debug_str.contains("public_key"));
    }

    #[test]
    fn test_advertisement_data_equality() {
        let advert = AdvertisementData::from([0x42; PUBLIC_KEY_LEN]);
        assert_eq!(advert, advert.clone());
        assert_ne!(advert, AdvertisementData::from([0x43; PUBLIC_KEY_LEN]));
    }

    #[test]
    fn test_trace_hop_clone() {
        let hop = TraceHop {
            prefix: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
            snr: 10.5,
        };
        let cloned = hop.clone();
        assert_eq!(cloned.snr, 10.5);
    }

    #[test]
    fn test_neighbour_clone() {
        let neighbour = Neighbour {
            pubkey: vec![0x01, 0x02, 0x03],
            secs_ago: 300,
            snr: 8.0,
        };
        let cloned = neighbour.clone();
        assert_eq!(cloned.secs_ago, 300);
    }

    #[test]
    fn test_discover_entry_clone() {
        let entry = DiscoverEntry {
            pubkey: vec![0x01, 0x02, 0x03],
            name: "Node".to_string(),
        };
        let cloned = entry.clone();
        assert_eq!(cloned.name, "Node");
    }

    #[test]
    fn test_event_payload_variants() {
        // Test various payload types
        let _none = EventPayload::None;
        let _string = EventPayload::String("test".to_string());
        let _bytes = EventPayload::Bytes(vec![1, 2, 3]);
        let _time = EventPayload::Time(1234567890);
        let _private_key = EventPayload::PrivateKey([0u8; 64]);
        let _signature = EventPayload::Signature(vec![1, 2, 3, 4]);
        let _sign_start = EventPayload::SignStart { max_length: 1000 };
        let _ack = EventPayload::Ack {
            tag: [0x01, 0x02, 0x03, 0x04],
        };
        let _binary = EventPayload::BinaryResponse {
            tag: [0x01, 0x02, 0x03, 0x04],
            data: vec![5, 6, 7, 8],
        };
        let _auto_add = EventPayload::AutoAddConfig { flags: 0x01 };
        let _log_data = EventPayload::LogData(LogData {
            snr: 10.5,
            rssi: -80,
            payload: vec![0x01, 0x02, 0x03],
            ..Default::default()
        });
    }

    #[test]
    fn test_log_data_clone() {
        let log_data = LogData {
            snr: 12.25,
            rssi: -75,
            payload: vec![0xAA, 0xBB, 0xCC],
            ..Default::default()
        };
        let cloned = log_data.clone();
        assert_eq!(cloned.snr, 12.25);
        assert_eq!(cloned.rssi, -75);
        assert_eq!(cloned.payload, vec![0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn test_log_data_debug() {
        let log_data = LogData {
            snr: 5.5,
            rssi: -90,
            payload: vec![0x01, 0x02],
            ..Default::default()
        };
        let debug_str = format!("{:?}", log_data);
        assert!(debug_str.contains("snr"));
        assert!(debug_str.contains("rssi"));
        assert!(debug_str.contains("payload"));
    }

    #[test]
    fn test_log_data_snr_conversion() {
        // SNR is stored as signed byte / 4.0
        // So SNR byte 40 = 10.0, SNR byte -40 = -10.0
        let log_data = LogData {
            snr: 10.0, // Would be byte value 40
            rssi: -85,
            ..Default::default()
        };
        assert_eq!(log_data.snr, 10.0);
    }

    #[test]
    fn test_log_data_negative_snr() {
        let log_data = LogData {
            snr: -5.25, // Would be byte value -21
            rssi: -100,
            payload: vec![0x01],
            ..Default::default()
        };
        assert_eq!(log_data.snr, -5.25);
    }

    #[test]
    fn test_log_data_empty_payload() {
        let log_data = LogData::default();
        assert!(log_data.payload.is_empty());
    }
}
