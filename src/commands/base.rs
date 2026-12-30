//! Base command handler implementation

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

use crate::events::*;
use crate::packets::BinaryReqType;
use crate::parsing::{hex_decode, hex_encode, to_microdegrees};
use crate::reader::MessageReader;
use crate::{
    DeviceError, Error, PublicKey, Result, CHANNEL_NAME_LEN, CHANNEL_SECRET_LEN,
    CMD_APP_START_HEADER_LEN, MAX_APP_NAME_LEN, MAX_CHANNEL_DATA_LEN, MAX_PATH_LEN, PUBLIC_KEY_LEN,
};

/// Default command timeout
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

// Command byte constants (from MeshCore firmware)
const CMD_APP_START: u8 = 1;
const CMD_SEND_TXT_MSG: u8 = 2;
const CMD_SEND_CHANNEL_TXT_MSG: u8 = 3;
const CMD_GET_CONTACTS: u8 = 4;
const CMD_GET_DEVICE_TIME: u8 = 5;
const CMD_SET_DEVICE_TIME: u8 = 6;
const CMD_SEND_SELF_ADVERT: u8 = 7;
const CMD_SET_ADVERT_NAME: u8 = 8;
const CMD_ADD_UPDATE_CONTACT: u8 = 9;
const CMD_SYNC_NEXT_MESSAGE: u8 = 10;
const CMD_SET_RADIO_PARAMS: u8 = 11;
const CMD_SET_RADIO_TX_POWER: u8 = 12;
#[allow(dead_code)]
const CMD_RESET_PATH: u8 = 13;
const CMD_SET_ADVERT_LATLON: u8 = 14;
const CMD_REMOVE_CONTACT: u8 = 15;
#[allow(dead_code)]
const CMD_SHARE_CONTACT: u8 = 16;
const CMD_EXPORT_CONTACT: u8 = 17;
const CMD_IMPORT_CONTACT: u8 = 18;
const CMD_REBOOT: u8 = 19;
const CMD_GET_BATT_AND_STORAGE: u8 = 20;
#[allow(dead_code)]
const CMD_SET_TUNING_PARAMS: u8 = 21;
const CMD_DEVICE_QUERY: u8 = 22;
const CMD_EXPORT_PRIVATE_KEY: u8 = 23;
const CMD_IMPORT_PRIVATE_KEY: u8 = 24;
#[allow(dead_code)]
const CMD_SEND_RAW_DATA: u8 = 25;
const CMD_SEND_LOGIN: u8 = 26;
#[allow(dead_code)]
const CMD_SEND_STATUS_REQ: u8 = 27;
#[allow(dead_code)]
const CMD_HAS_CONNECTION: u8 = 28;
const CMD_LOGOUT: u8 = 29;
const CMD_GET_CONTACT_BY_KEY: u8 = 30;
const CMD_GET_CHANNEL: u8 = 31;
const CMD_SET_CHANNEL: u8 = 32;
const CMD_SIGN_START: u8 = 33;
const CMD_SIGN_DATA: u8 = 34;
const CMD_SIGN_FINISH: u8 = 35;
const CMD_SET_OTHER_PARAMS: u8 = 38;
const CMD_GET_CUSTOM_VARS: u8 = 40;
const CMD_SET_CUSTOM_VAR: u8 = 41;
const CMD_GET_ADVERT_PATH: u8 = 42;
const CMD_GET_TUNING_PARAMS: u8 = 43;
const CMD_SEND_BINARY_REQ: u8 = 50;
const CMD_FACTORY_RESET: u8 = 51;
const CMD_PATH_DISCOVERY: u8 = 52;
const CMD_SET_FLOOD_SCOPE: u8 = 54;
const CMD_SEND_CONTROL_DATA: u8 = 55;
const CMD_GET_STATS: u8 = 56;
const CMD_SET_AUTOADD_CONFIG: u8 = 58;
const CMD_GET_AUTOADD_CONFIG: u8 = 59;
const CMD_SET_PATH_HASH_MODE: u8 = 61;
const CMD_SEND_CHANNEL_DATA: u8 = 62;

/// `path_len` value asking the firmware to flood rather than follow a path (`OUT_PATH_UNKNOWN`).
const PATH_LEN_FLOOD: u8 = 0xFF;
/// The byte after `CMD_GET_ADVERT_PATH`, reserved by the firmware
const ADVERT_PATH_RESERVED: u8 = 0;
/// A telemetry mode is a two-bit field of the byte `set_other_params` packs
const TELEMETRY_MODE_MAX: u8 = 0b11;

/// Destination type for commands
#[derive(Debug, Clone)]
pub enum Destination {
    /// Raw bytes (6 or 32 bytes)
    Bytes(Vec<u8>),
    /// Hex string
    Hex(String),
    /// Contact reference
    Contact(Contact),
}

impl Destination {
    /// Get the 6-byte prefix
    pub fn prefix(&self) -> Result<[u8; 6]> {
        match self {
            Destination::Bytes(b) => {
                if b.len() >= 6 {
                    let mut prefix = [0u8; 6];
                    prefix.copy_from_slice(&b[..6]);
                    Ok(prefix)
                } else {
                    Err(Error::invalid_param("Destination too short"))
                }
            }
            Destination::Hex(s) => {
                let bytes = hex_decode(s)?;
                if bytes.len() >= 6 {
                    let mut prefix = [0u8; 6];
                    prefix.copy_from_slice(&bytes[..6]);
                    Ok(prefix)
                } else {
                    Err(Error::invalid_param("Destination too short"))
                }
            }
            Destination::Contact(c) => Ok(c.prefix()),
        }
    }

    /// Get the full public key if available (32 bytes)
    pub fn public_key(&self) -> Option<PublicKey> {
        match self {
            Destination::Bytes(b) if b.len() >= PUBLIC_KEY_LEN => {
                let mut key: PublicKey = [0; PUBLIC_KEY_LEN];
                key.copy_from_slice(&b[..PUBLIC_KEY_LEN]);
                Some(key)
            }
            Destination::Hex(s) => {
                let bytes = hex_decode(s).ok()?;
                if bytes.len() >= PUBLIC_KEY_LEN {
                    let mut key: PublicKey = [0; PUBLIC_KEY_LEN];
                    key.copy_from_slice(&bytes[..PUBLIC_KEY_LEN]);
                    Some(key)
                } else {
                    None
                }
            }
            Destination::Contact(c) => Some(c.public_key),
            _ => None,
        }
    }
}

impl From<&[u8]> for Destination {
    fn from(bytes: &[u8]) -> Self {
        Destination::Bytes(bytes.to_vec())
    }
}

impl From<Vec<u8>> for Destination {
    fn from(bytes: Vec<u8>) -> Self {
        Destination::Bytes(bytes)
    }
}

impl From<&str> for Destination {
    fn from(s: &str) -> Self {
        Destination::Hex(s.to_string())
    }
}

impl From<String> for Destination {
    fn from(s: String) -> Self {
        Destination::Hex(s)
    }
}

impl From<Contact> for Destination {
    fn from(c: Contact) -> Self {
        Destination::Contact(c)
    }
}

impl From<&Contact> for Destination {
    fn from(c: &Contact) -> Self {
        Destination::Contact(c.clone())
    }
}

/// The node parameters [`CommandHandler::set_other_params`] writes together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OtherParams {
    pub manual_add_contacts: bool,
    pub telemetry_mode_base: u8,
    pub telemetry_mode_loc: u8,
    pub telemetry_mode_env: u8,
    pub advert_loc_policy: u8,
    pub multi_acks: u8,
}

/// Command handler for MeshCore operations
pub struct CommandHandler {
    /// Sender channel for outgoing data
    sender: mpsc::Sender<Vec<u8>>,
    /// Event dispatcher for receiving responses
    dispatcher: Arc<EventDispatcher>,
    /// Message reader for binary request tracking
    reader: Arc<MessageReader>,
    /// Default timeout for commands
    default_timeout: Duration,
}

/// Convert the payload of an `Error` event into `Error::Device`
fn device_error<T>(payload: EventPayload) -> Result<T> {
    match payload {
        EventPayload::DeviceError(code) => Err(code.into()),
        _ => Err(DeviceError::Unspecified.into()),
    }
}

/// Name what a command waited for, for a timeout error
///
/// `Option`'s own `Debug` output would put `Some(SelfInfo)` in a message the
/// application shows to its user.
fn awaited_name(event_type: Option<EventType>) -> String {
    match event_type {
        Some(event_type) => format!("{event_type:?}"),
        None => "any event".to_string(),
    }
}

/// Build the APPSTART frame: the command byte, seven reserved bytes the
/// firmware ignores, and then the name of whatever is connecting
///
/// A name too long for the frame is cut on a character boundary, so that what
/// the radio reads is still a string.
fn appstart_frame(name: &str) -> Vec<u8> {
    let name = name.trim();
    let fits = name.floor_char_boundary(MAX_APP_NAME_LEN);

    let mut frame = vec![0u8; CMD_APP_START_HEADER_LEN];
    frame[0] = CMD_APP_START;
    frame.extend_from_slice(&name.as_bytes()[..fits]);
    frame
}

impl CommandHandler {
    /// Create a new command handler
    pub fn new(
        sender: mpsc::Sender<Vec<u8>>,
        dispatcher: Arc<EventDispatcher>,
        reader: Arc<MessageReader>,
    ) -> Self {
        Self {
            sender,
            dispatcher,
            reader,
            default_timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Set the default timeout for commands
    pub fn set_default_timeout(&mut self, timeout: Duration) {
        self.default_timeout = timeout;
    }

    /// Send raw data and wait for a response
    pub async fn send(
        &self,
        data: &[u8],
        expected_event: Option<EventType>,
    ) -> Result<MeshCoreEvent> {
        self.send_with_timeout(data, expected_event, self.default_timeout)
            .await
    }

    /// Send raw data and wait for a response with the custom timeout
    pub async fn send_with_timeout(
        &self,
        data: &[u8],
        expected_event: Option<EventType>,
        timeout: Duration,
    ) -> Result<MeshCoreEvent> {
        // Subscribe before sending -- otherwise a response that arrives between the send
        // and subscribing would be missed (broadcast receivers only see events sent after
        // they subscribe).
        let mut rx = self.dispatcher.receiver();

        self.sender
            .send(data.to_vec())
            .await
            .map_err(|e| Error::Channel(e.to_string()))?;

        self.dispatcher
            .wait_for_event_on(&mut rx, expected_event, HashMap::new(), timeout)
            .await
            .ok_or_else(|| Error::timeout(awaited_name(expected_event)))
    }

    /// Send raw data and wait for one of multiple response types
    pub async fn send_multi(
        &self,
        data: &[u8],
        expected_events: &[EventType],
        timeout: Duration,
    ) -> Result<MeshCoreEvent> {
        // Subscribe before sending -- see send_with_timeout.
        let mut rx = self.dispatcher.receiver();

        self.sender
            .send(data.to_vec())
            .await
            .map_err(|e| Error::Channel(e.to_string()))?;

        Self::wait_for_any_event_on(&mut rx, expected_events, timeout).await
    }

    /// Send raw data and wait for `Ok` or `Error`, turning `Error` into
    /// `Error::Device`
    async fn send_checked(&self, data: &[u8]) -> Result<MeshCoreEvent> {
        self.send_expecting(data, EventType::Ok).await
    }

    /// Send raw data and wait for `expected` or `Error`, turning `Error` into
    /// `Error::Device`
    async fn send_expecting(&self, data: &[u8], expected: EventType) -> Result<MeshCoreEvent> {
        let event = self
            .send_multi(data, &[expected, EventType::Error], self.default_timeout)
            .await?;

        if event.event_type == EventType::Error {
            return device_error(event.payload);
        }
        Ok(event)
    }

    /// Wait for a specific event
    pub async fn wait_for_event(
        &self,
        event_type: Option<EventType>,
        filters: HashMap<String, String>,
        timeout: Duration,
    ) -> Result<MeshCoreEvent> {
        self.dispatcher
            .wait_for_event(event_type, filters, timeout)
            .await
            .ok_or_else(|| Error::timeout(awaited_name(event_type)))
    }

    /// Wait for any of the specified events
    pub async fn wait_for_any_event(
        &self,
        event_types: &[EventType],
        timeout: Duration,
    ) -> Result<MeshCoreEvent> {
        let mut rx = self.dispatcher.receiver();
        Self::wait_for_any_event_on(&mut rx, event_types, timeout).await
    }

    /// Wait for any of the specified events on an already-subscribed receiver.
    ///
    /// Callers that both trigger a response and then wait for it should subscribe with
    /// [`EventDispatcher::receiver`] *before* triggering it, then wait here -- see
    /// [`EventDispatcher::wait_for_event_on`] for why.
    async fn wait_for_any_event_on(
        rx: &mut broadcast::Receiver<MeshCoreEvent>,
        event_types: &[EventType],
        timeout: Duration,
    ) -> Result<MeshCoreEvent> {
        tokio::select! {
            _ = tokio::time::sleep(timeout) => {
                Err(Error::timeout("response"))
            }
            result = async {
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            if event_types.contains(&event.event_type) {
                                return Ok(event);
                            }
                        }
                        Err(_) => return Err(Error::Channel("Receiver closed".to_string())),
                    }
                }
            } => result,
        }
    }

    // ========== Device Commands ==========

    /// Send APPSTART command to initialise connection, named as the crate
    ///
    /// Format: [CMD_APP_START=0x01][reserved: 7 bytes][app_name]
    ///
    /// Use [`send_appstart_as`] to name the application being connected on
    /// behalf of, which is the more useful thing for the radio to report.
    ///
    /// [`send_appstart_as`]: CommandHandler::send_appstart_as
    pub async fn send_appstart(&self) -> Result<SelfInfo> {
        self.appstart(appstart_frame(env!("CARGO_PKG_NAME"))).await
    }

    /// Send APPSTART command to initialise connection, named after the
    /// application making it
    ///
    /// The name travels as free text and the firmware only logs it ("App %s
    /// connected"), which makes it the one place a node operator can tell what
    /// is talking to their radio. It replaces the crate name rather than being
    /// added to it: a name given here is the whole of what the radio reports,
    /// and an empty one leaves the radio with nothing to report.
    ///
    /// A name longer than [`MAX_APP_NAME_LEN`] is cut to fit, on a character
    /// boundary.
    pub async fn send_appstart_as(&self, app_name: &str) -> Result<SelfInfo> {
        self.appstart(appstart_frame(app_name)).await
    }

    /// Send a prepared APPSTART frame and read the radio's answer
    async fn appstart(&self, frame: Vec<u8>) -> Result<SelfInfo> {
        let event = self.send(&frame, Some(EventType::SelfInfo)).await?;

        match event.payload {
            EventPayload::SelfInfo(info) => Ok(info),
            _ => Err(Error::protocol("Unexpected response to APPSTART")),
        }
    }

    /// Query device info
    ///
    /// Format: [CMD_DEVICE_QUERY=0x16][protocol_version]
    pub async fn send_device_query(&self) -> Result<DeviceInfoData> {
        // Protocol version 8 is the current version
        let data = [CMD_DEVICE_QUERY, 8];
        let event = self.send(&data, Some(EventType::DeviceInfo)).await?;

        match event.payload {
            EventPayload::DeviceInfo(info) => Ok(info),
            _ => Err(Error::protocol("Unexpected response to device query")),
        }
    }

    /// Get battery level and storage info
    ///
    /// Format: [CMD_GET_BATT_AND_STORAGE=0x14]
    pub async fn get_bat(&self) -> Result<BatteryInfo> {
        let data = [CMD_GET_BATT_AND_STORAGE];
        let event = self.send(&data, Some(EventType::Battery)).await?;

        match event.payload {
            EventPayload::Battery(info) => Ok(info),
            _ => Err(Error::protocol("Unexpected response to battery query")),
        }
    }

    /// Get device time
    ///
    /// Format: [CMD_GET_DEVICE_TIME=0x05]
    pub async fn get_time(&self) -> Result<u32> {
        let data = [CMD_GET_DEVICE_TIME];
        let event = self.send(&data, Some(EventType::CurrentTime)).await?;

        match event.payload {
            EventPayload::Time(t) => Ok(t),
            _ => Err(Error::protocol("Unexpected response to time query")),
        }
    }

    /// Set device time
    ///
    /// Format: [CMD_SET_DEVICE_TIME=0x06][timestamp: u32]
    pub async fn set_time(&self, timestamp: u32) -> Result<MeshCoreEvent> {
        let mut data = vec![CMD_SET_DEVICE_TIME];
        data.extend_from_slice(&timestamp.to_le_bytes());
        self.send_checked(&data).await
    }

    /// Set the device name
    ///
    /// Format: [CMD_SET_ADVERT_NAME=0x08][name]
    pub async fn set_name(&self, name: &str) -> Result<MeshCoreEvent> {
        let mut data = vec![CMD_SET_ADVERT_NAME];
        data.extend_from_slice(name.as_bytes());
        self.send_checked(&data).await
    }

    /// Set device coordinates
    ///
    /// Format: [CMD_SET_ADVERT_LATLON=0x0E][lat: i32][lon: i32][alt: i32]
    pub async fn set_coords(&self, lat: f64, lon: f64) -> Result<MeshCoreEvent> {
        let lat_micro = to_microdegrees(lat);
        let lon_micro = to_microdegrees(lon);

        let mut data = vec![CMD_SET_ADVERT_LATLON];
        data.extend_from_slice(&lat_micro.to_le_bytes());
        data.extend_from_slice(&lon_micro.to_le_bytes());
        // Alt is optional, firmware handles len >= 9
        self.send_checked(&data).await
    }

    /// Set the node's other parameters, the fields `SelfInfo` reports
    ///
    /// Format: [CMD_SET_OTHER_PARAMS=0x26][manual_add_contacts][telemetry: base | loc << 2 | env << 4][advert_loc_policy][multi_acks]
    pub async fn set_other_params(&self, params: OtherParams) -> Result<MeshCoreEvent> {
        let modes = [
            params.telemetry_mode_base,
            params.telemetry_mode_loc,
            params.telemetry_mode_env,
        ];
        if modes.iter().any(|mode| *mode > TELEMETRY_MODE_MAX) {
            return Err(Error::invalid_param("telemetry modes are two bits"));
        }
        let telemetry = params.telemetry_mode_base
            | (params.telemetry_mode_loc << 2)
            | (params.telemetry_mode_env << 4);
        let data = [
            CMD_SET_OTHER_PARAMS,
            u8::from(params.manual_add_contacts),
            telemetry,
            params.advert_loc_policy,
            params.multi_acks,
        ];
        self.send_checked(&data).await
    }

    /// Set TX power
    ///
    /// Format: [CMD_SET_RADIO_TX_POWER=0x0C][power: u8]
    pub async fn set_tx_power(&self, power: u8) -> Result<MeshCoreEvent> {
        let data = [CMD_SET_RADIO_TX_POWER, power];
        self.send_checked(&data).await
    }

    /// Set radio parameters, with the frequency in kHz and the bandwidth in Hz
    ///
    /// As of firmware version `companion-v1.13.0`, the command also sets
    /// client repeat.  Older firmware ignores `repeat`.
    ///
    /// As of firmware version `companion-v1.17.1`, the device accepts `freq`
    /// 150000 to 2500000, `bw` 7000 to 500000, `sf` 5 to 12, and `cr` 5 to 8.
    ///
    /// Format: [CMD_SET_RADIO_PARAMS=0x0B][freq: u32][bw: u32][sf: u8][cr: u8][repeat: u8]
    pub async fn set_radio_params(
        &self,
        freq: u32,
        bw: u32,
        sf: u8,
        cr: u8,
        repeat: bool,
    ) -> Result<()> {
        let mut data = vec![CMD_SET_RADIO_PARAMS];
        data.extend_from_slice(&freq.to_le_bytes());
        data.extend_from_slice(&bw.to_le_bytes());
        data.extend_from_slice(&[sf, cr, repeat.into()]);
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Set the path hash mode, which is the path hash size in bytes less one,
    /// as in [`DeviceInfoData::path_hash_mode`]
    ///
    /// As of firmware version `companion-v1.17.1`, the device accepts modes
    /// 0 to 2.
    ///
    /// Format: [CMD_SET_PATH_HASH_MODE=0x3D][reserved: 0][mode: u8]
    pub async fn set_path_hash_mode(&self, mode: u8) -> Result<()> {
        let data = [CMD_SET_PATH_HASH_MODE, 0, mode];
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Send advertisement
    ///
    /// Format: [CMD_SEND_SELF_ADVERT=0x07][flood: optional]
    pub async fn send_advert(&self, flood: bool) -> Result<MeshCoreEvent> {
        let data = if flood {
            vec![CMD_SEND_SELF_ADVERT, 0x01]
        } else {
            vec![CMD_SEND_SELF_ADVERT]
        };
        self.send_checked(&data).await
    }

    /// Reboot device (no response expected)
    ///
    /// Format: [CMD_REBOOT=0x13]["reboot"]
    pub async fn reboot(&self) -> Result<()> {
        let data = [CMD_REBOOT, b'r', b'e', b'b', b'o', b'o', b't'];
        self.sender
            .send(data.to_vec())
            .await
            .map_err(|e| Error::Channel(e.to_string()))
    }

    /// Factory reset the device, erasing all data.
    ///
    /// **WARNING**: This will erase all contacts, channels, keys and
    /// settings on the device. The connection will be lost.
    ///
    /// Format: [CMD_FACTORY_RESET=0x33]
    pub async fn factory_reset(&self) -> Result<()> {
        let data = [CMD_FACTORY_RESET];
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Get custom variables
    ///
    /// Format: [CMD_GET_CUSTOM_VARS=0x28]
    pub async fn get_custom_vars(&self) -> Result<HashMap<String, String>> {
        let data = [CMD_GET_CUSTOM_VARS];
        let event = self.send(&data, Some(EventType::CustomVars)).await?;

        match event.payload {
            EventPayload::CustomVars(vars) => Ok(vars),
            _ => Err(Error::protocol("Unexpected response to custom vars query")),
        }
    }

    /// Get the radio's tuning parameters: the rx delay base and the airtime factor
    ///
    /// Introduced in companion firmware `companion-v1.7.3`.
    ///
    /// Format: [CMD_GET_TUNING_PARAMS=0x2B]
    pub async fn get_tuning_params(&self) -> Result<TuningParams> {
        let data = [CMD_GET_TUNING_PARAMS];
        let event = self.send_expecting(&data, EventType::TuningParams).await?;

        match event.payload {
            EventPayload::TuningParams(params) => Ok(params),
            _ => Err(Error::protocol("Unexpected response to get tuning params")),
        }
    }

    /// Set a custom variable
    ///
    /// Format: [CMD_SET_CUSTOM_VAR=0x29][key:value]
    ///
    /// The firmware splits at the first `:` and lists variables joined by `,`,
    /// so a key may not contain either and a value may not contain `,`.
    pub async fn set_custom_var(&self, key: &str, value: &str) -> Result<()> {
        if key.contains([':', ',']) || value.contains(',') {
            return Err(Error::invalid_param(
                "custom variable key may not contain ':' or ',' and value may not contain ','",
            ));
        }
        let mut data = vec![CMD_SET_CUSTOM_VAR];
        data.extend_from_slice(key.as_bytes());
        data.push(b':');
        data.extend_from_slice(value.as_bytes());
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Get channel info
    ///
    /// An index past the radio's channels is `Err(Error::Device(_))`.
    ///
    /// Format: [CMD_GET_CHANNEL=0x1F][channel_idx: u8]
    pub async fn get_channel(&self, channel_idx: u8) -> Result<ChannelInfoData> {
        let data = [CMD_GET_CHANNEL, channel_idx];
        let event = self.send_expecting(&data, EventType::ChannelInfo).await?;

        match event.payload {
            EventPayload::ChannelInfo(info) => Ok(info),
            _ => Err(Error::protocol("Unexpected response to channel query")),
        }
    }

    /// Set channel
    ///
    /// Format: [CMD_SET_CHANNEL=0x20][channel_idx][name: CHANNEL_NAME_LEN bytes][secret: CHANNEL_SECRET_LEN bytes]
    /// Note: name is null-terminated, so the max usable length is CHANNEL_NAME_LEN - 1 bytes
    pub async fn set_channel(
        &self,
        channel_idx: u8,
        name: &str,
        secret: &[u8; CHANNEL_SECRET_LEN],
    ) -> Result<()> {
        let mut data = vec![CMD_SET_CHANNEL, channel_idx];
        // Pad or truncate the name to CHANNEL_NAME_LEN bytes, reserving the last byte for null terminator
        let mut name_bytes = [0u8; CHANNEL_NAME_LEN];
        // The Max usable length is CHANNEL_NAME_LEN - 1 to ensure null termination
        let name_len = name.len().min(CHANNEL_NAME_LEN - 1);
        name_bytes[..name_len].copy_from_slice(&name.as_bytes()[..name_len]);
        // name_bytes[name_len..] is already zero (null terminator guaranteed)
        data.extend_from_slice(&name_bytes);
        data.extend_from_slice(secret);
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Get auto-add-contacts configuration: a bitmask of contact types
    /// eligible for automatic addition from overheard adverts (see
    /// [`crate::AUTO_ADD_CHAT`], [`crate::AUTO_ADD_REPEATER`],
    /// [`crate::AUTO_ADD_ROOM_SERVER`], [`crate::AUTO_ADD_SENSOR`], plus
    /// [`crate::AUTO_ADD_OVERWRITE_OLDEST`], which isn't a contact type but
    /// controls table-full behavior); 0 means disabled for every type.
    ///
    /// Introduced in companion firmware `companion-v1.12.0`
    /// (`FIRMWARE_VER_CODE` 8, from [`DeviceInfoData::fw_version_code`] after
    /// [`CommandHandler::send_device_query`]). On older firmware the command
    /// byte is unrecognized and the node replies with an error frame
    /// (`ERR_CODE_UNSUPPORTED_CMD`), surfaced here as `Err(Error::Device(_))`
    /// rather than a timeout.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # async fn example(handler: meshcore_rs::commands::CommandHandler) -> meshcore_rs::Result<()> {
    /// let flags = handler.get_autoadd_config().await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Format: [CMD_GET_AUTOADD_CONFIG=59]
    pub async fn get_autoadd_config(&self) -> Result<u8> {
        let data = [CMD_GET_AUTOADD_CONFIG];
        let event = self
            .send_multi(
                &data,
                &[EventType::AutoAddConfig, EventType::Error],
                self.default_timeout,
            )
            .await?;

        // e.g. the unsupported-command error frame on firmware older than
        // companion-v1.12.0 (see doc comment above).
        if event.event_type == EventType::Error {
            return device_error(event.payload);
        }
        match event.payload {
            EventPayload::AutoAddConfig { flags } => Ok(flags),
            _ => Err(Error::protocol(
                "Unexpected response to auto-add config query",
            )),
        }
    }

    /// Set auto-add-contacts configuration. `config` is built by OR-ing
    /// together the `AUTO_ADD_*` bit constants (e.g.
    /// `AUTO_ADD_REPEATER | AUTO_ADD_ROOM_SERVER`); `0` disables auto-add
    /// for every contact type. `max_hops`, if given, caps the hop count
    /// eligible for auto-adding; omitted, the firmware leaves its current
    /// value untouched.
    ///
    /// Introduced in companion firmware `companion-v1.12.0`
    /// (`FIRMWARE_VER_CODE` 8, from [`DeviceInfoData::fw_version_code`] after
    /// [`CommandHandler::send_device_query`]). On older firmware the command
    /// byte is unrecognized and the node replies with an error frame
    /// (`ERR_CODE_UNSUPPORTED_CMD`), surfaced here as `Err(Error::Device(_))`
    /// rather than a timeout.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use meshcore_rs::{AUTO_ADD_REPEATER, AUTO_ADD_ROOM_SERVER};
    /// # async fn example(handler: meshcore_rs::commands::CommandHandler) -> meshcore_rs::Result<()> {
    /// // Only auto-add repeaters and room servers, capped at 3 hops.
    /// handler
    ///     .set_autoadd_config(AUTO_ADD_REPEATER | AUTO_ADD_ROOM_SERVER, Some(3))
    ///     .await?;
    ///
    /// // Disable auto-add entirely.
    /// handler.set_autoadd_config(0, None).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Format: [CMD_SET_AUTOADD_CONFIG=58][config: u8]
    /// Format: [CMD_SET_AUTOADD_CONFIG=58][config: u8][max_hops: u8]
    pub async fn set_autoadd_config(&self, config: u8, max_hops: Option<u8>) -> Result<()> {
        let mut data = vec![CMD_SET_AUTOADD_CONFIG, config];
        if let Some(max_hops) = max_hops {
            data.push(max_hops);
        }
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Set flood scope (region code)
    ///
    /// Format: [CMD_SET_FLOOD_SCOPE=0x36][0][scope: 16 bytes]
    /// Format: [CMD_SET_FLOOD_SCOPE=0x36][0] (to reset flood scope)
    pub async fn set_flood_scope(&self, scope: Option<&str>) -> Result<()> {
        let mut data = vec![CMD_SET_FLOOD_SCOPE, 0];
        if let Some(scope) = scope {
            data.extend_from_slice(scope.as_bytes());
            data.resize(18, 0u8);
        }
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Send a path discovery request to a destination node.
    ///
    /// Sends the command and waits for a `PathDiscoveryResponse` event
    /// containing the outbound and inbound paths to the destination.
    ///
    /// Format: [CMD_PATH_DISCOVERY=0x34][0x00][pubkey: 32]
    pub async fn send_path_discovery(
        &self,
        dest: impl Into<Destination>,
    ) -> Result<PathDiscoveryResponseData> {
        self.send_path_discovery_with_timeout(dest, self.default_timeout)
            .await
    }

    /// Send a path discovery request with a custom timeout.
    pub async fn send_path_discovery_with_timeout(
        &self,
        dest: impl Into<Destination>,
        timeout: Duration,
    ) -> Result<PathDiscoveryResponseData> {
        let dest: Destination = dest.into();
        let pubkey = dest.public_key().ok_or_else(|| {
            Error::invalid_param("Path discovery requires a full 32-byte public key")
        })?;

        let mut data = vec![CMD_PATH_DISCOVERY, 0x00];
        data.extend_from_slice(&pubkey);

        // First wait for MsgSent confirmation
        self.send_with_timeout(&data, Some(EventType::MsgSent), timeout)
            .await?;

        // Then wait for the PathDiscoveryResponse
        let event = self
            .wait_for_event(
                Some(EventType::PathDiscoveryResponse),
                HashMap::new(),
                timeout,
            )
            .await?;

        match event.payload {
            EventPayload::PathDiscoveryResponse(resp) => Ok(resp),
            _ => Err(Error::protocol("Unexpected response to path discovery")),
        }
    }

    /// Send control data to the radio.
    ///
    /// Format: [CMD_SEND_CONTROL_DATA=0x37][data...]
    pub async fn send_control_data(&self, control_data: &[u8]) -> Result<()> {
        let mut data = vec![CMD_SEND_CONTROL_DATA];
        data.extend_from_slice(control_data);
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Get raw device stats for one category. `get_core_stats()`/
    /// `get_radio_stats()`/`get_packet_stats()` are typed convenience
    /// wrappers over this; call this directly if you want the raw
    /// [`StatsData::raw`] bytes (e.g. to log/forward them without decoding),
    /// or for a future [`StatsCategory`] that doesn't have a typed wrapper
    /// yet.
    ///
    /// Introduced in companion firmware `FIRMWARE_VER_CODE` 8+ (per the
    /// firmware's own inline comment on `CMD_GET_STATS`, from
    /// [`DeviceInfoData::fw_version_code`] after
    /// [`CommandHandler::send_device_query`]). On older firmware the command
    /// byte is unrecognized and the node replies with an error frame,
    /// surfaced here as `Err(Error::Device(_))` rather than a timeout.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use meshcore_rs::events::StatsCategory;
    /// # async fn example(handler: meshcore_rs::commands::CommandHandler) -> meshcore_rs::Result<()> {
    /// let stats = handler.get_stats(StatsCategory::Core).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Format: [CMD_GET_STATS=56][stats_type]
    pub async fn get_stats(&self, category: StatsCategory) -> Result<StatsData> {
        let data = [CMD_GET_STATS, category as u8];
        let event_type = match category {
            StatsCategory::Core => EventType::StatsCore,
            StatsCategory::Radio => EventType::StatsRadio,
            StatsCategory::Packets => EventType::StatsPackets,
        };
        let event = self
            .send_multi(&data, &[event_type, EventType::Error], self.default_timeout)
            .await?;

        if event.event_type == EventType::Error {
            return device_error(event.payload);
        }
        match event.payload {
            EventPayload::Stats(data) => Ok(data),
            _ => Err(Error::protocol("Unexpected response to stats query")),
        }
    }

    /// Get core device stats (battery, uptime, error count, queue length).
    /// See [`Self::get_stats`] for firmware-version/error-behavior notes.
    pub async fn get_core_stats(&self) -> Result<CoreStatsData> {
        self.get_stats(StatsCategory::Core).await?.as_core()
    }

    /// Get radio stats (noise floor, last RSSI/SNR, cumulative airtime).
    /// See [`Self::get_stats`] for firmware-version/error-behavior notes.
    pub async fn get_radio_stats(&self) -> Result<RadioStatsData> {
        self.get_stats(StatsCategory::Radio).await?.as_radio()
    }

    /// Get packet counters.
    /// See [`Self::get_stats`] for firmware-version/error-behavior notes.
    pub async fn get_packet_stats(&self) -> Result<PacketStatsData> {
        self.get_stats(StatsCategory::Packets).await?.as_packets()
    }

    /// Export private key
    ///
    /// Format: [CMD_EXPORT_PRIVATE_KEY=0x17]
    pub async fn export_private_key(&self) -> Result<[u8; 64]> {
        let data = [CMD_EXPORT_PRIVATE_KEY];
        let event = self
            .send_multi(
                &data,
                &[EventType::PrivateKey, EventType::Disabled],
                self.default_timeout,
            )
            .await?;

        match event.payload {
            EventPayload::PrivateKey(key) => Ok(key),
            EventPayload::String(msg) => Err(Error::Disabled(msg)),
            _ => Err(Error::protocol("Unexpected response to export private key")),
        }
    }

    /// Import private key
    ///
    /// Format: [CMD_IMPORT_PRIVATE_KEY=0x18][key: 64 bytes]
    pub async fn import_private_key(&self, key: &[u8; 64]) -> Result<()> {
        let mut data = vec![CMD_IMPORT_PRIVATE_KEY];
        data.extend_from_slice(key);
        self.send_checked(&data).await?;
        Ok(())
    }

    // ========== Contact Commands ==========

    /// Get the contact list
    pub async fn get_contacts(&self, last_modification_timestamp: u32) -> Result<Vec<Contact>> {
        self.get_contacts_with_timeout(last_modification_timestamp, self.default_timeout)
            .await
    }

    /// Get the contact list with a custom timeout
    ///
    /// Format: [CMD_GET_CONTACTS=0x04][last_mod_timestamp: u32]
    pub async fn get_contacts_with_timeout(
        &self,
        last_modification_timestamp: u32,
        timeout: Duration,
    ) -> Result<Vec<Contact>> {
        let mut data = vec![CMD_GET_CONTACTS];
        data.extend_from_slice(&last_modification_timestamp.to_le_bytes());
        let event = self
            .send_with_timeout(&data, Some(EventType::Contacts), timeout)
            .await?;

        match event.payload {
            EventPayload::Contacts(contacts) => Ok(contacts),
            _ => Err(Error::protocol("Unexpected response to get contacts")),
        }
    }

    /// Get one contact by public key
    ///
    /// Format: [CMD_GET_CONTACT_BY_KEY=0x1E][pubkey: 32]
    pub async fn get_contact_by_key(&self, public_key: &PublicKey) -> Result<Contact> {
        let mut data = vec![CMD_GET_CONTACT_BY_KEY];
        data.extend_from_slice(public_key);
        let event = self
            .send_multi(
                &data,
                &[EventType::NextContact, EventType::Error],
                self.default_timeout,
            )
            .await?;

        if event.event_type == EventType::Error {
            return device_error(event.payload);
        }
        let EventPayload::Contact(contact) = event.payload else {
            return Err(Error::protocol("Unexpected response to get contact"));
        };
        if contact.public_key != *public_key {
            return Err(Error::protocol("Contact does not match requested key"));
        }
        Ok(contact)
    }

    /// Get the path a contact's last advert arrived by, from the radio's recent-advert table
    ///
    /// Format: [CMD_GET_ADVERT_PATH=0x2A][reserved: u8][pubkey: 32]
    pub async fn get_advert_path(&self, public_key: &PublicKey) -> Result<AdvertPathData> {
        let mut data = vec![CMD_GET_ADVERT_PATH, ADVERT_PATH_RESERVED];
        data.extend_from_slice(public_key);
        let event = self
            .send_multi(
                &data,
                &[EventType::AdvertPath, EventType::Error],
                self.default_timeout,
            )
            .await?;

        if event.event_type == EventType::Error {
            return device_error(event.payload);
        }
        let EventPayload::AdvertPath(path) = event.payload else {
            return Err(Error::protocol("Unexpected response to get advert path"));
        };
        Ok(path)
    }

    /// Add or update a contact
    ///
    /// Format: [CMD_ADD_UPDATE_CONTACT=0x09][pubkey: 32][type: u8][flags: u8][path_len: u8][path: 64][name: 32][timestamp: u32][lat: i32][lon: i32]
    pub async fn add_contact(&self, contact: &Contact) -> Result<()> {
        let mut data = vec![CMD_ADD_UPDATE_CONTACT];
        data.extend_from_slice(&contact.public_key);
        data.push(contact.contact_type);
        data.push(contact.flags);
        data.push(contact.path_len as u8);

        // Pad path to the route field's size
        let mut path = [0u8; MAX_PATH_LEN];
        let path_len = contact.out_path.len().min(MAX_PATH_LEN);
        path[..path_len].copy_from_slice(&contact.out_path[..path_len]);
        data.extend_from_slice(&path);

        // Pad name to 32 bytes
        let mut name = [0u8; 32];
        let name_len = contact.adv_name.len().min(32);
        name[..name_len].copy_from_slice(&contact.adv_name.as_bytes()[..name_len]);
        data.extend_from_slice(&name);

        data.extend_from_slice(&contact.last_advert.to_le_bytes());
        data.extend_from_slice(&contact.adv_lat.to_le_bytes());
        data.extend_from_slice(&contact.adv_lon.to_le_bytes());

        self.send_checked(&data).await?;
        Ok(())
    }

    /// Remove a contact by public key
    ///
    /// Format: [CMD_REMOVE_CONTACT=0x0F][pubkey: 32]
    pub async fn remove_contact(&self, key: impl Into<Destination>) -> Result<()> {
        self.send_key_checked(CMD_REMOVE_CONTACT, key, "Remove contact")
            .await
    }

    /// Reset a contact's path so that messages to it are flooded
    ///
    /// Format: [CMD_RESET_PATH=0x0D][pubkey: 32]
    pub async fn reset_path(&self, key: impl Into<Destination>) -> Result<()> {
        self.send_key_checked(CMD_RESET_PATH, key, "Reset path")
            .await
    }

    async fn send_key_checked(
        &self,
        cmd: u8,
        key: impl Into<Destination>,
        what: &str,
    ) -> Result<()> {
        let dest: Destination = key.into();
        let pubkey = dest.public_key().ok_or_else(|| {
            Error::invalid_param(format!("{what} requires full 32-byte public key"))
        })?;

        let mut data = vec![cmd];
        data.extend_from_slice(&pubkey);
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Export contact as URI
    ///
    /// A contact the radio does not hold is `Err(Error::Device(_))`.
    ///
    /// Format: [CMD_EXPORT_CONTACT=0x11][pubkey: 32 optional]
    pub async fn export_contact(&self, key: Option<impl Into<Destination>>) -> Result<String> {
        let data = if let Some(k) = key {
            let dest: Destination = k.into();
            let pubkey = dest.public_key().ok_or_else(|| {
                Error::invalid_param("Export contact requires full 32-byte public key")
            })?;
            let mut d = vec![CMD_EXPORT_CONTACT];
            d.extend_from_slice(&pubkey);
            d
        } else {
            vec![CMD_EXPORT_CONTACT]
        };

        let event = self.send_expecting(&data, EventType::ContactUri).await?;

        match event.payload {
            EventPayload::String(uri) => Ok(uri),
            _ => Err(Error::protocol("Unexpected response to export contact")),
        }
    }

    /// Import contact from card data
    ///
    /// Format: [CMD_IMPORT_CONTACT=0x12][card_data]
    pub async fn import_contact(&self, card_data: &[u8]) -> Result<()> {
        let mut data = vec![CMD_IMPORT_CONTACT];
        data.extend_from_slice(card_data);
        self.send_checked(&data).await?;
        Ok(())
    }

    // ========== Messaging Commands ==========

    /// Get the next message from the queue
    ///
    /// Returns the event containing either a `ContactMessage` or `ChannelMessage` payload.
    /// Returns `None` if there are no more messages.
    ///
    /// The caller should check `event.event_type` to determine the message type:
    /// - `EventType::ContactMsgRecv` → `EventPayload::ContactMessage(msg)`
    /// - `EventType::ChannelMsgRecv` → `EventPayload::ChannelMessage(msg)`
    /// - `EventType::ChannelDataRecv` → `EventPayload::ChannelData(datagram)`
    pub async fn get_msg(&self) -> Result<Option<MeshCoreEvent>> {
        self.get_msg_with_timeout(self.default_timeout).await
    }

    /// Get the next message with a custom timeout
    ///
    /// Format: [CMD_SYNC_NEXT_MESSAGE=0x0A]
    pub async fn get_msg_with_timeout(&self, timeout: Duration) -> Result<Option<MeshCoreEvent>> {
        let data = [CMD_SYNC_NEXT_MESSAGE];
        let event = self
            .send_multi(
                &data,
                &[
                    EventType::ContactMsgRecv,
                    EventType::ChannelMsgRecv,
                    EventType::ChannelDataRecv,
                    EventType::NoMoreMessages,
                    EventType::Error,
                ],
                timeout,
            )
            .await?;

        match event.event_type {
            EventType::ContactMsgRecv | EventType::ChannelMsgRecv | EventType::ChannelDataRecv => {
                Ok(Some(event))
            }
            EventType::NoMoreMessages => Ok(None),
            EventType::Error => device_error(event.payload),
            _ => Err(Error::protocol("Unexpected event type")),
        }
    }

    /// Send a message to a contact
    ///
    /// Format: [CMD_SEND_TXT_MSG=0x02][txt_type][attempt][timestamp: u32][pubkey_prefix: 6][message]
    ///
    /// A retry should pass the next `attempt` (an ACK only uses the low two
    /// bits) and the first send's `timestamp`.
    pub async fn send_msg(
        &self,
        dest: impl Into<Destination>,
        msg: &str,
        attempt: u8,
        timestamp: Option<u32>,
    ) -> Result<MsgSentInfo> {
        let dest: Destination = dest.into();
        let prefix = dest.prefix()?;
        let ts = timestamp.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as u32
        });

        // TXT_TYPE_PLAIN = 0
        let mut data = vec![CMD_SEND_TXT_MSG, 0x00, attempt];
        data.extend_from_slice(&ts.to_le_bytes());
        data.extend_from_slice(&prefix);
        data.extend_from_slice(msg.as_bytes());

        let event = self
            .send_with_timeout(&data, Some(EventType::MsgSent), Duration::from_secs(10))
            .await?;

        if event.event_type == EventType::Error {
            return device_error(event.payload);
        }

        match event.payload {
            EventPayload::MsgSent(info) => Ok(info),
            _ => Err(Error::protocol("Unexpected response to send_msg")),
        }
    }

    /// Send a channel message
    ///
    /// Format: [CMD_SEND_CHANNEL_TXT_MSG=0x03][txt_type][channel_idx][timestamp: u32][message]
    pub async fn send_channel_msg(
        &self,
        channel: u8,
        msg: &str,
        timestamp: Option<u32>,
    ) -> Result<()> {
        let ts = timestamp.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as u32
        });

        // TXT_TYPE_PLAIN = 0
        let mut data = vec![CMD_SEND_CHANNEL_TXT_MSG, 0x00, channel];
        data.extend_from_slice(&ts.to_le_bytes());
        data.extend_from_slice(msg.as_bytes());

        self.send_checked(&data).await?;

        Ok(())
    }

    /// Send a binary datagram on a channel, flood routed
    ///
    /// Format: [CMD_SEND_CHANNEL_DATA=0x3E][channel_idx][path_len=0xFF][data_type: u16 LE][data]
    ///
    /// `data_type` identifies the application (`docs/number_allocations.md` in the
    /// firmware repo); 0 is reserved. Needs companion firmware v1.15.0 or later.
    pub async fn send_channel_data(&self, channel: u8, data_type: u16, data: &[u8]) -> Result<()> {
        if data_type == 0 {
            return Err(Error::invalid_param("data_type 0 is reserved"));
        }
        if data.len() > MAX_CHANNEL_DATA_LEN {
            return Err(Error::invalid_param(format!(
                "Channel data too large: {} > {}",
                data.len(),
                MAX_CHANNEL_DATA_LEN
            )));
        }

        let mut frame = vec![CMD_SEND_CHANNEL_DATA, channel, PATH_LEN_FLOOD];
        frame.extend_from_slice(&data_type.to_le_bytes());
        frame.extend_from_slice(data);

        self.send_checked(&frame).await?;
        Ok(())
    }

    /// Send login request
    ///
    /// A contact the radio does not hold is `Err(Error::Device(_))`.
    ///
    /// Format: [CMD_SEND_LOGIN=0x1A][pubkey: 32][password]
    pub async fn send_login(
        &self,
        dest: impl Into<Destination>,
        password: &str,
    ) -> Result<MsgSentInfo> {
        let dest: Destination = dest.into();
        let pubkey = dest
            .public_key()
            .ok_or_else(|| Error::invalid_param("Login requires full 32-byte public key"))?;

        let mut data = vec![CMD_SEND_LOGIN];
        data.extend_from_slice(&pubkey);
        data.extend_from_slice(password.as_bytes());

        let event = self.send_expecting(&data, EventType::MsgSent).await?;

        match event.payload {
            EventPayload::MsgSent(info) => Ok(info),
            _ => Err(Error::protocol("Unexpected response to send_login")),
        }
    }

    /// Send logout request
    ///
    /// Format: [CMD_LOGOUT=0x1D][pubkey: 32]
    pub async fn send_logout(&self, dest: impl Into<Destination>) -> Result<()> {
        let dest: Destination = dest.into();
        let pubkey = dest
            .public_key()
            .ok_or_else(|| Error::invalid_param("Logout requires full 32-byte public key"))?;

        let mut data = vec![CMD_LOGOUT];
        data.extend_from_slice(&pubkey);

        self.send_checked(&data).await?;
        Ok(())
    }

    // ========== Binary Commands ==========

    /// Send a binary request to a contact
    ///
    /// A contact the radio does not hold is `Err(Error::Device(_))`.
    ///
    /// Format: [CMD_SEND_BINARY_REQ=0x32][pubkey: 32][req_type]
    /// (Firmware and canonical meshcore_py use pubkey-then-type; see
    /// meshcore_py commands/base.py:244.)
    pub async fn send_binary_req(
        &self,
        dest: impl Into<Destination>,
        req_type: BinaryReqType,
    ) -> Result<MsgSentInfo> {
        let dest: Destination = dest.into();
        let pubkey = dest.public_key().ok_or_else(|| {
            Error::invalid_param("Binary request requires full 32-byte public key")
        })?;

        let mut data = vec![CMD_SEND_BINARY_REQ];
        data.extend_from_slice(&pubkey);
        data.push(req_type as u8);

        let event = self.send_expecting(&data, EventType::MsgSent).await?;

        match event.payload {
            EventPayload::MsgSent(info) => {
                // Register the binary request for response matching
                self.reader
                    .register_binary_request(
                        &info.expected_ack,
                        req_type,
                        pubkey.to_vec(),
                        Duration::from_millis(info.suggested_timeout as u64),
                        HashMap::new(),
                        false,
                    )
                    .await;
                Ok(info)
            }
            _ => Err(Error::protocol("Unexpected response to binary request")),
        }
    }

    /// Send a room server a keep-alive carrying the client's sync point
    ///
    /// Format: [CMD_SEND_BINARY_REQ=0x32][pubkey: 32][KEEP_ALIVE=0x02][sync_since: u32 LE]
    ///
    /// The server pushes a client only posts with a timestamp greater than
    /// its sync point, so [`STOP_PUSHES`] stops every push, and an earlier
    /// post's timestamp resumes them after that post.
    ///
    /// The server takes the sync point only from a keep-alive that arrived
    /// direct; a `message_type` of 1 means the radio flooded it.
    pub async fn send_keep_alive(
        &self,
        dest: impl Into<Destination>,
        sync_since: u32,
    ) -> Result<MsgSentInfo> {
        let dest: Destination = dest.into();
        let pubkey = dest
            .public_key()
            .ok_or_else(|| Error::invalid_param("Keep-alive requires full 32-byte public key"))?;

        let mut data = vec![CMD_SEND_BINARY_REQ];
        data.extend_from_slice(&pubkey);
        data.push(BinaryReqType::KeepAlive as u8);
        data.extend_from_slice(&sync_since.to_le_bytes());

        let event = self.send_expecting(&data, EventType::MsgSent).await?;

        match event.payload {
            EventPayload::MsgSent(info) => Ok(info),
            _ => Err(Error::protocol("Unexpected response to keep-alive")),
        }
    }

    /// Request status from a contact
    pub async fn request_status(&self, dest: impl Into<Destination>) -> Result<StatusData> {
        self.request_status_with_timeout(dest, self.default_timeout)
            .await
    }

    /// Request status with the custom timeout
    pub async fn request_status_with_timeout(
        &self,
        dest: impl Into<Destination>,
        timeout: Duration,
    ) -> Result<StatusData> {
        let sent = self.send_binary_req(dest, BinaryReqType::Status).await?;

        let mut filters = HashMap::new();
        filters.insert("tag".to_string(), hex_encode(&sent.expected_ack));

        let event = self
            .wait_for_event(Some(EventType::StatusResponse), filters, timeout)
            .await?;

        match event.payload {
            EventPayload::Status(status) => Ok(status),
            _ => Err(Error::protocol("Unexpected response to status request")),
        }
    }

    /// Request telemetry from a contact
    pub async fn request_telemetry(&self, dest: impl Into<Destination>) -> Result<Vec<u8>> {
        self.request_telemetry_with_timeout(dest, self.default_timeout)
            .await
    }

    /// Request telemetry with the custom timeout
    pub async fn request_telemetry_with_timeout(
        &self,
        dest: impl Into<Destination>,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let sent = self.send_binary_req(dest, BinaryReqType::Telemetry).await?;

        let mut filters = HashMap::new();
        filters.insert("tag".to_string(), hex_encode(&sent.expected_ack));

        let event = self
            .wait_for_event(Some(EventType::TelemetryResponse), filters, timeout)
            .await?;

        match event.payload {
            EventPayload::Telemetry(data) => Ok(data),
            _ => Err(Error::protocol("Unexpected response to telemetry request")),
        }
    }

    /// Request ACL from a contact
    pub async fn request_acl(&self, dest: impl Into<Destination>) -> Result<Vec<AclEntry>> {
        self.request_acl_with_timeout(dest, self.default_timeout)
            .await
    }

    /// Request ACL with the custom timeout
    pub async fn request_acl_with_timeout(
        &self,
        dest: impl Into<Destination>,
        timeout: Duration,
    ) -> Result<Vec<AclEntry>> {
        let sent = self.send_binary_req(dest, BinaryReqType::Acl).await?;

        let mut filters = HashMap::new();
        filters.insert("tag".to_string(), hex_encode(&sent.expected_ack));

        let event = self
            .wait_for_event(Some(EventType::AclResponse), filters, timeout)
            .await?;

        match event.payload {
            EventPayload::Acl(entries) => Ok(entries),
            _ => Err(Error::protocol("Unexpected response to ACL request")),
        }
    }

    /// Request neighbours from a contact.
    ///
    /// Defaults: `order_by = 0`, `pubkey_prefix_length = 4` (matches meshcore_py default).
    pub async fn request_neighbours(
        &self,
        dest: impl Into<Destination>,
        count: u8,
        offset: u16,
    ) -> Result<NeighboursData> {
        self.request_neighbours_with_timeout(dest, count, offset, 0, 4, self.default_timeout)
            .await
    }

    /// Request neighbours with custom timeout and options.
    ///
    /// Canonical wire format (matches meshcore_py `commands/binary.py::req_neighbours_async`):
    ///
    /// `[CMD_SEND_BINARY_REQ=0x32][pubkey: 32][type=NEIGHBOURS=0x06]`
    /// `[version: u8 = 0][count: u8][offset: u16 LE][order_by: u8][pk_plen: u8][nonce: u32 LE]`
    ///
    /// The firmware echoes `pk_plen` in the response's per-entry pubkey width;
    /// the reader reads that back via the `pubkey_prefix_length` context attribute
    /// so `parse_neighbours` uses the correct entry stride.
    pub async fn request_neighbours_with_timeout(
        &self,
        dest: impl Into<Destination>,
        count: u8,
        offset: u16,
        order_by: u8,
        pubkey_prefix_length: u8,
        timeout: Duration,
    ) -> Result<NeighboursData> {
        let dest: Destination = dest.into();
        let pubkey = dest.public_key().ok_or_else(|| {
            Error::invalid_param("Neighbours request requires full 32-byte public key")
        })?;

        if usize::from(pubkey_prefix_length) > PUBLIC_KEY_LEN {
            return Err(Error::invalid_param(
                "pubkey_prefix_length cannot exceed 32",
            ));
        }

        let nonce = {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(1);
            if n == 0 {
                1
            } else {
                n
            }
        };

        let mut data = vec![CMD_SEND_BINARY_REQ];
        data.extend_from_slice(&pubkey);
        data.push(BinaryReqType::Neighbours as u8);
        data.push(0u8); // version
        data.push(count);
        data.extend_from_slice(&offset.to_le_bytes());
        data.push(order_by);
        data.push(pubkey_prefix_length);
        data.extend_from_slice(&nonce.to_le_bytes());

        let event = self.send_expecting(&data, EventType::MsgSent).await?;
        let sent = match event.payload {
            EventPayload::MsgSent(info) => info,
            _ => return Err(Error::protocol("Unexpected response to neighbours request")),
        };

        let mut ctx = HashMap::new();
        ctx.insert(
            "pubkey_prefix_length".to_string(),
            pubkey_prefix_length.to_string(),
        );
        self.reader
            .register_binary_request(
                &sent.expected_ack,
                BinaryReqType::Neighbours,
                pubkey.to_vec(),
                timeout,
                ctx,
                false,
            )
            .await;

        let mut filters = HashMap::new();
        filters.insert("tag".to_string(), hex_encode(&sent.expected_ack));

        let event = self
            .wait_for_event(Some(EventType::NeighboursResponse), filters, timeout)
            .await?;

        match event.payload {
            EventPayload::Neighbours(data) => Ok(data),
            _ => Err(Error::protocol("Unexpected response to neighbours request")),
        }
    }

    // ========== Signing Commands ==========

    /// Start a signing session
    ///
    /// Format: [CMD_SIGN_START=0x21]
    pub async fn sign_start(&self) -> Result<u32> {
        let data = [CMD_SIGN_START];
        let event = self.send(&data, Some(EventType::SignStart)).await?;

        match event.payload {
            EventPayload::SignStart { max_length } => Ok(max_length),
            _ => Err(Error::protocol("Unexpected response to sign_start")),
        }
    }

    /// Send data chunk for signing
    ///
    /// Format: [CMD_SIGN_DATA=0x22][chunk]
    pub async fn sign_data(&self, chunk: &[u8]) -> Result<()> {
        let mut data = vec![CMD_SIGN_DATA];
        data.extend_from_slice(chunk);
        self.send_checked(&data).await?;
        Ok(())
    }

    /// Finish signing and get the signature
    ///
    /// Format: [CMD_SIGN_FINISH=0x23]
    pub async fn sign_finish(&self, timeout: Duration) -> Result<Vec<u8>> {
        let data = [CMD_SIGN_FINISH];
        let event = self
            .send_with_timeout(&data, Some(EventType::Signature), timeout)
            .await?;

        match event.payload {
            EventPayload::Signature(sig) => Ok(sig),
            _ => Err(Error::protocol("Unexpected response to sign_finish")),
        }
    }

    /// Sign data (high-level helper)
    pub async fn sign(&self, data_to_sign: &[u8], chunk_size: usize) -> Result<Vec<u8>> {
        let max_length = self.sign_start().await?;

        if data_to_sign.len() > max_length as usize {
            return Err(Error::invalid_param(format!(
                "Data too large: {} > {}",
                data_to_sign.len(),
                max_length
            )));
        }

        // Send data in chunks
        for chunk in data_to_sign.chunks(chunk_size) {
            self.sign_data(chunk).await?;
        }

        // Get signature with extended timeout
        let timeout = Duration::from_secs(30);
        self.sign_finish(timeout).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PathByte;
    use crate::STOP_PUSHES;
    use std::assert_matches;
    use tokio::time::timeout;

    use crate::testing::{PAUSE, TIMEOUT};
    use crate::{
        PacketType, AUTO_ADD_CHAT, AUTO_ADD_OVERWRITE_OLDEST, AUTO_ADD_REPEATER,
        AUTO_ADD_ROOM_SERVER,
    };

    const KEY: PublicKey = [7; PUBLIC_KEY_LEN];

    // ========== Destination Tests ==========

    #[test]
    fn test_destination_from_bytes_slice() {
        let bytes: &[u8] = &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let dest: Destination = bytes.into();
        assert_matches!(dest, Destination::Bytes(_));
    }

    #[test]
    fn test_destination_from_vec() {
        let bytes = vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06];
        let dest: Destination = bytes.into();
        assert_matches!(dest, Destination::Bytes(_));
    }

    #[test]
    fn test_destination_from_str() {
        let dest: Destination = "0102030405060708".into();
        assert_matches!(dest, Destination::Hex(_));
    }

    #[test]
    fn test_destination_from_string() {
        let dest: Destination = String::from("0102030405060708").into();
        assert_matches!(dest, Destination::Hex(_));
    }

    #[test]
    fn test_destination_from_contact() {
        let contact = Contact {
            public_key: [0xAA; PUBLIC_KEY_LEN],
            contact_type: 1,
            adv_name: "Test".to_string(),
            ..Default::default()
        };
        let dest: Destination = contact.into();
        assert_matches!(dest, Destination::Contact(_));
    }

    #[test]
    fn test_destination_from_contact_ref() {
        let contact = Contact {
            public_key: [0xBB; PUBLIC_KEY_LEN],
            contact_type: 1,
            adv_name: "Test".to_string(),
            ..Default::default()
        };
        let dest: Destination = (&contact).into();
        assert_matches!(dest, Destination::Contact(_));
    }

    #[test]
    fn test_destination_prefix_from_bytes() {
        let bytes = vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let dest: Destination = bytes.into();
        let prefix = dest.prefix().unwrap();
        assert_eq!(prefix, [0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
    }

    #[test]
    fn test_destination_prefix_from_bytes_too_short() {
        let bytes = vec![0x01, 0x02, 0x03];
        let dest: Destination = bytes.into();
        assert!(dest.prefix().is_err());
    }

    #[test]
    fn test_destination_prefix_from_hex() {
        let dest: Destination = "010203040506".into();
        let prefix = dest.prefix().unwrap();
        assert_eq!(prefix, [0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
    }

    #[test]
    fn test_destination_prefix_from_hex_too_short() {
        let dest: Destination = "0102".into();
        assert!(dest.prefix().is_err());
    }

    #[test]
    fn test_destination_prefix_from_contact() {
        let mut public_key = [0u8; PUBLIC_KEY_LEN];
        public_key[0..6].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        let contact = Contact {
            public_key,
            contact_type: 1,
            adv_name: "Test".to_string(),
            ..Default::default()
        };
        let dest: Destination = contact.into();
        let prefix = dest.prefix().unwrap();
        assert_eq!(prefix, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    }

    #[test]
    fn test_destination_public_key_from_bytes_32() {
        let bytes = vec![0xAA; PUBLIC_KEY_LEN];
        let dest: Destination = bytes.into();
        let key = dest.public_key().unwrap();
        assert_eq!(key, [0xAA; PUBLIC_KEY_LEN]);
    }

    #[test]
    fn test_destination_public_key_from_bytes_short() {
        let bytes = vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06];
        let dest: Destination = bytes.into();
        assert!(dest.public_key().is_none());
    }

    #[test]
    fn test_destination_public_key_from_hex_32() {
        // 32 bytes = 64 hex chars
        let hex = "aa".repeat(PUBLIC_KEY_LEN);
        let dest: Destination = hex.into();
        let key = dest.public_key().unwrap();
        assert_eq!(key, [0xAA; PUBLIC_KEY_LEN]);
    }

    #[test]
    fn test_destination_public_key_from_hex_short() {
        let dest: Destination = "010203040506".into();
        assert!(dest.public_key().is_none());
    }

    #[test]
    fn test_destination_public_key_from_contact() {
        let contact = Contact {
            public_key: [0xCC; PUBLIC_KEY_LEN],
            contact_type: 1,
            adv_name: "Test".to_string(),
            ..Default::default()
        };
        let dest: Destination = contact.into();
        let key = dest.public_key().unwrap();
        assert_eq!(key, [0xCC; PUBLIC_KEY_LEN]);
    }

    #[test]
    fn test_destination_clone() {
        let dest = Destination::Hex("0102030405060708".to_string());
        let cloned = dest.clone();
        assert_matches!(cloned, Destination::Hex(_));
    }

    #[test]
    fn test_destination_debug() {
        let dest = Destination::Bytes(vec![1, 2, 3]);
        let debug_str = format!("{:?}", dest);
        assert!(debug_str.contains("Bytes"));
    }

    // ========== Constants Tests ==========

    #[test]
    fn test_default_timeout() {
        assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(5));
    }

    #[test]
    fn test_command_constants() {
        assert_eq!(CMD_APP_START, 1);
        assert_eq!(CMD_SEND_TXT_MSG, 2);
        assert_eq!(CMD_SEND_CHANNEL_TXT_MSG, 3);
        assert_eq!(CMD_GET_CONTACTS, 4);
        assert_eq!(CMD_GET_DEVICE_TIME, 5);
        assert_eq!(CMD_SET_DEVICE_TIME, 6);
        assert_eq!(CMD_SEND_SELF_ADVERT, 7);
        assert_eq!(CMD_SET_ADVERT_NAME, 8);
        assert_eq!(CMD_ADD_UPDATE_CONTACT, 9);
        assert_eq!(CMD_SYNC_NEXT_MESSAGE, 10);
        assert_eq!(CMD_SET_RADIO_PARAMS, 11);
        assert_eq!(CMD_SET_RADIO_TX_POWER, 12);
        assert_eq!(CMD_SET_ADVERT_LATLON, 14);
        assert_eq!(CMD_REMOVE_CONTACT, 15);
        assert_eq!(CMD_EXPORT_CONTACT, 17);
        assert_eq!(CMD_IMPORT_CONTACT, 18);
        assert_eq!(CMD_REBOOT, 19);
        assert_eq!(CMD_GET_BATT_AND_STORAGE, 20);
        assert_eq!(CMD_DEVICE_QUERY, 22);
        assert_eq!(CMD_EXPORT_PRIVATE_KEY, 23);
        assert_eq!(CMD_IMPORT_PRIVATE_KEY, 24);
        assert_eq!(CMD_SEND_LOGIN, 26);
        assert_eq!(CMD_LOGOUT, 29);
        assert_eq!(CMD_GET_CHANNEL, 31);
        assert_eq!(CMD_SET_CHANNEL, 32);
        assert_eq!(CMD_SIGN_START, 33);
        assert_eq!(CMD_SIGN_DATA, 34);
        assert_eq!(CMD_SIGN_FINISH, 35);
        assert_eq!(CMD_GET_CUSTOM_VARS, 40);
        assert_eq!(CMD_SET_CUSTOM_VAR, 41);
        assert_eq!(CMD_SEND_BINARY_REQ, 50);
        assert_eq!(CMD_FACTORY_RESET, 51);
        assert_eq!(CMD_PATH_DISCOVERY, 52);
        assert_eq!(CMD_SEND_CONTROL_DATA, 55);
        assert_eq!(CMD_SET_PATH_HASH_MODE, 61);
    }

    // ========== CommandHandler Tests with Mock Infrastructure ==========

    fn create_test_handler() -> (
        CommandHandler,
        mpsc::Receiver<Vec<u8>>,
        Arc<EventDispatcher>,
    ) {
        let (sender, receiver) = mpsc::channel(16);
        let dispatcher = Arc::new(EventDispatcher::new());
        let reader = Arc::new(MessageReader::new(dispatcher.clone()));
        let handler = CommandHandler::new(sender, dispatcher.clone(), reader);
        (handler, receiver, dispatcher)
    }

    /// A handler whose radio answers the next command with `ERR_CODE_NOT_FOUND`
    fn create_refusing_handler() -> CommandHandler {
        let (handler, mut rx, dispatcher) = create_test_handler();
        tokio::spawn(async move {
            rx.recv().await.unwrap();
            dispatcher
                .emit(MeshCoreEvent::error(DeviceError::NotFound))
                .await;
        });
        handler
    }

    #[tokio::test]
    async fn test_command_handler_new() {
        let (handler, _rx, _dispatcher) = create_test_handler();
        assert_eq!(handler.default_timeout, DEFAULT_TIMEOUT);
    }

    #[tokio::test]
    async fn test_command_handler_set_default_timeout() {
        let (mut handler, _rx, _dispatcher) = create_test_handler();
        handler.set_default_timeout(Duration::from_secs(10));
        assert_eq!(handler.default_timeout, Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn test_command_handler_send_timeout() {
        let (handler, mut rx, _dispatcher) = create_test_handler();

        // Spawn a task to receive the data
        let recv_task = tokio::spawn(async move { rx.recv().await });

        // Send with a short timeout - should the timeout since no response comes
        let result = handler
            .send_with_timeout(&[0x01], Some(EventType::Ok), Duration::from_millis(10))
            .await;

        assert_eq!(result.unwrap_err().to_string(), "Timeout waiting for Ok");

        // Verify data was sent
        let sent = recv_task.await.unwrap();
        assert_eq!(sent, Some(vec![0x01]));
    }

    #[tokio::test]
    async fn test_command_handler_send_with_response() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        // Spawn a task that sends a response
        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            // Wait for the command to be sent
            let _sent = rx.recv().await;
            // Emit the expected response
            dispatcher_clone.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler
            .send_with_timeout(&[0x01], Some(EventType::Ok), Duration::from_millis(100))
            .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().event_type, EventType::Ok);
    }

    #[tokio::test(start_paused = true)]
    async fn test_command_handler_wait_for_event_timeout() {
        let (handler, _rx, _dispatcher) = create_test_handler();

        let result = handler
            .wait_for_event(
                Some(EventType::Ok),
                HashMap::new(),
                Duration::from_millis(10),
            )
            .await;

        assert_eq!(result.unwrap_err().to_string(), "Timeout waiting for Ok");
    }

    #[tokio::test(start_paused = true)]
    async fn test_command_handler_wait_for_event_none_timeout() {
        let (handler, _rx, _dispatcher) = create_test_handler();

        let result = handler
            .wait_for_event(None, HashMap::new(), Duration::from_millis(10))
            .await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "Timeout waiting for any event"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_command_handler_wait_for_event_success() {
        let (handler, _rx, dispatcher) = create_test_handler();

        // Emit an event
        tokio::spawn(async move {
            tokio::time::sleep(PAUSE).await;
            dispatcher.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler
            .wait_for_event(Some(EventType::Ok), HashMap::new(), TIMEOUT)
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_command_handler_wait_for_any_event() {
        let (handler, _rx, dispatcher) = create_test_handler();

        // Emit an error event
        tokio::spawn(async move {
            tokio::time::sleep(PAUSE).await;
            dispatcher
                .emit(MeshCoreEvent::error(DeviceError::NotFound))
                .await;
        });

        let result = handler
            .wait_for_any_event(&[EventType::Ok, EventType::Error], TIMEOUT)
            .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().event_type, EventType::Error);
    }

    #[tokio::test(start_paused = true)]
    async fn test_command_handler_wait_for_any_event_timeout() {
        let (handler, _rx, _dispatcher) = create_test_handler();

        let result = handler
            .wait_for_any_event(
                &[EventType::Ok, EventType::Error],
                Duration::from_millis(10),
            )
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_command_handler_send_multi() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        // Spawn responder
        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let _sent = rx.recv().await;
            dispatcher_clone
                .emit(MeshCoreEvent::error(DeviceError::BadState))
                .await;
        });

        let result = handler
            .send_multi(
                &[0x01],
                &[EventType::Ok, EventType::Error],
                Duration::from_millis(100),
            )
            .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().event_type, EventType::Error);
    }

    #[test]
    fn test_appstart_frame_layout() {
        let frame = appstart_frame("  my-app  ");

        assert_eq!(frame[0], CMD_APP_START);
        assert_eq!(&frame[1..8], &[0; 7], "reserved bytes");
        assert_eq!(&frame[8..], b"my-app", "the library adds nothing to it");
    }

    /// Nothing is added behind the caller's back, so an application that gives
    /// no name is reported as having none.
    #[test]
    fn test_appstart_frame_can_carry_no_name_at_all() {
        assert_eq!(appstart_frame("   ").len(), 8);
    }

    /// The firmware reads the name into a frame-sized buffer, so an app with a
    /// lot to say about itself must not be allowed to overrun it.
    #[test]
    fn test_appstart_frame_is_cut_to_fit() {
        // One byte and then two-byte characters, so that the limit falls in
        // the middle of one and cutting there would leave the name no longer a
        // string at all.
        let frame = appstart_frame(&format!("a{}", "ñ".repeat(MAX_APP_NAME_LEN)));

        let name = std::str::from_utf8(&frame[8..]).expect("whole characters");
        assert_eq!(name.len(), MAX_APP_NAME_LEN - 1, "half a character dropped");
    }

    #[tokio::test]
    async fn test_send_appstart_as_names_the_app() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_APP_START);
            assert_eq!(&sent[8..], b"my-app");

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::SelfInfo,
                    EventPayload::SelfInfo(SelfInfo::default()),
                ))
                .await;
        });

        assert!(handler.send_appstart_as("my-app").await.is_ok());
    }

    #[tokio::test]
    async fn test_send_appstart_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            // Verify the APPSTART command format
            assert_eq!(sent[0], CMD_APP_START);
            assert_eq!(&sent[8..], env!("CARGO_PKG_NAME").as_bytes());

            // Send SelfInfo response
            let info = SelfInfo {
                adv_type: 1,
                tx_power: 20,
                max_tx_power: 30,
                public_key: [0; PUBLIC_KEY_LEN],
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
                name: "TestDevice".to_string(),
            };
            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::SelfInfo,
                    EventPayload::SelfInfo(info),
                ))
                .await;
        });

        let result = handler.send_appstart().await;
        assert!(result.is_ok());
        let info = result.unwrap();
        assert_eq!(info.name, "TestDevice");
        assert_eq!(info.tx_power, 20);
    }

    #[tokio::test]
    async fn test_get_bat_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_GET_BATT_AND_STORAGE);

            let info = BatteryInfo {
                battery_mv: 4200,
                used_kb: Some(512),
                total_kb: Some(4096),
            };
            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::Battery,
                    EventPayload::Battery(info),
                ))
                .await;
        });

        let result = handler.get_bat().await;
        assert!(result.is_ok());
        let info = result.unwrap();
        assert_eq!(info.battery_mv, 4200);
        assert!((info.voltage() - 4.2).abs() < 0.001);
    }

    #[tokio::test]
    async fn test_get_time_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_GET_DEVICE_TIME);

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::CurrentTime,
                    EventPayload::Time(1234567890),
                ))
                .await;
        });

        let result = handler.get_time().await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 1234567890);
    }

    #[tokio::test]
    async fn test_set_time_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SET_DEVICE_TIME);
            // Verify the timestamp is included
            let ts = u32::from_le_bytes([sent[1], sent[2], sent[3], sent[4]]);
            assert_eq!(ts, 1234567890);

            dispatcher_clone.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler.set_time(1234567890).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_name_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SET_ADVERT_NAME);
            assert_eq!(&sent[1..], b"MyNode");

            dispatcher_clone.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler.set_name("MyNode").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn set_name_errors_on_device_error() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        tokio::spawn(async move {
            rx.recv().await.unwrap();
            dispatcher
                .emit(MeshCoreEvent::error(DeviceError::IllegalArgument))
                .await;
        });

        let result = timeout(Duration::from_secs(2), handler.set_name("MyNode"))
            .await
            .expect("setter should not wait for the default timeout");
        match result {
            Err(Error::Device(code)) => assert_eq!(code, DeviceError::IllegalArgument),
            other => panic!("expected Err(Error::Device(IllegalArgument)), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_set_coords_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SET_ADVERT_LATLON);
            // Verify coordinates are present (lat + lon = 8 bytes after command)
            assert!(sent.len() >= 9);

            dispatcher_clone.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler.set_coords(37.7749, -122.4194).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_tx_power_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SET_RADIO_TX_POWER);
            assert_eq!(sent[1], 20);

            dispatcher_clone.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler.set_tx_power(20).await;
        assert!(result.is_ok());
    }

    /// Answer frames with `event` and return the frames
    fn answer(
        mut rx: mpsc::Receiver<Vec<u8>>,
        dispatcher: Arc<EventDispatcher>,
        event: MeshCoreEvent,
    ) -> tokio::task::JoinHandle<Vec<Vec<u8>>> {
        tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(frame) = rx.recv().await {
                frames.push(frame);
                dispatcher.emit(event.clone()).await;
            }
            frames
        })
    }

    #[tokio::test]
    async fn set_radio_params_wire_format() {
        let (handler, rx, dispatcher) = create_test_handler();
        let frames = answer(rx, dispatcher, MeshCoreEvent::ok());

        for repeat in [false, true] {
            handler
                .set_radio_params(869_525, 250_000, 11, 5, repeat)
                .await
                .unwrap();
        }
        drop(handler);

        let mut off = vec![CMD_SET_RADIO_PARAMS];
        off.extend_from_slice(&869_525u32.to_le_bytes());
        off.extend_from_slice(&250_000u32.to_le_bytes());
        off.extend_from_slice(&[11, 5]);
        let mut on = off.clone();
        off.push(0);
        on.push(1);
        assert_eq!(frames.await.unwrap(), vec![off, on]);
    }

    #[tokio::test]
    async fn set_path_hash_mode_wire_format() {
        let (handler, rx, dispatcher) = create_test_handler();
        let frames = answer(rx, dispatcher, MeshCoreEvent::ok());

        handler.set_path_hash_mode(1).await.unwrap();
        drop(handler);

        let want = vec![vec![CMD_SET_PATH_HASH_MODE, 0, 1]];
        assert_eq!(frames.await.unwrap(), want);
    }

    fn contact() -> Contact {
        Contact {
            public_key: KEY,
            contact_type: 1,
            path_len: 2,
            out_path: vec![1, 2],
            adv_name: "c".to_string(),
            ..Default::default()
        }
    }

    fn next_contact_event() -> MeshCoreEvent {
        MeshCoreEvent::new(EventType::NextContact, EventPayload::Contact(contact()))
    }

    #[tokio::test]
    async fn get_contact_by_key() {
        let (handler, rx, dispatcher) = create_test_handler();
        let frames = answer(rx, dispatcher, next_contact_event());

        let got = handler.get_contact_by_key(&KEY).await.unwrap();
        drop(handler);

        assert_eq!(got.public_key, KEY);
        assert_eq!(got.path_len, 2);
        assert_eq!(got.out_path, [1, 2]);
        assert_eq!(got.adv_name, "c");
        let mut want = vec![CMD_GET_CONTACT_BY_KEY];
        want.extend_from_slice(&KEY);
        assert_eq!(frames.await.unwrap(), vec![want]);
    }

    #[tokio::test]
    async fn get_contact_by_key_not_found() {
        let (handler, rx, dispatcher) = create_test_handler();
        let _frames = answer(rx, dispatcher, MeshCoreEvent::error(DeviceError::NotFound));
        let r = handler.get_contact_by_key(&KEY).await;
        assert_matches!(r, Err(Error::Device(DeviceError::NotFound)));
    }

    #[tokio::test]
    async fn get_contact_by_key_bad_payload() {
        let (handler, rx, dispatcher) = create_test_handler();
        let event = MeshCoreEvent::new(EventType::NextContact, EventPayload::None);
        let _frames = answer(rx, dispatcher, event);
        let r = handler.get_contact_by_key(&KEY).await;
        assert_matches!(r, Err(Error::Protocol(_)));
    }

    #[tokio::test]
    async fn send_keep_alive_carries_the_sync_point() {
        let (handler, rx, dispatcher) = create_test_handler();
        let sent = MsgSentInfo {
            message_type: 0,
            expected_ack: [1, 2, 3, 4],
            suggested_timeout: 3000,
        };
        let event = MeshCoreEvent::new(EventType::MsgSent, EventPayload::MsgSent(sent));
        let frames = answer(rx, dispatcher, event);

        let info = handler
            .send_keep_alive(&KEY[..], 0x1234_5678)
            .await
            .unwrap();
        drop(handler);

        assert_eq!(info.message_type, 0);
        assert_eq!(info.expected_ack, [1, 2, 3, 4]);
        let mut want = vec![CMD_SEND_BINARY_REQ];
        want.extend_from_slice(&KEY);
        want.push(BinaryReqType::KeepAlive as u8);
        want.extend_from_slice(&[0x78, 0x56, 0x34, 0x12]);
        assert_eq!(frames.await.unwrap(), vec![want]);
    }

    #[tokio::test]
    async fn send_keep_alive_returns_the_error_frame() {
        let (handler, rx, dispatcher) = create_test_handler();
        let _frames = answer(rx, dispatcher, MeshCoreEvent::error(DeviceError::NotFound));
        let r = handler.send_keep_alive(&KEY[..], STOP_PUSHES).await;
        assert_matches!(r, Err(Error::Device(m)) if m == DeviceError::NotFound);
    }

    #[tokio::test]
    async fn send_keep_alive_with_prefix_only_errors() {
        let (handler, _rx, _dispatcher) = create_test_handler();
        // Only a 6-byte prefix -- not enough for the required 32-byte public key.
        let r = handler.send_keep_alive(&KEY[..6], 1).await;
        assert_matches!(r, Err(Error::InvalidParameter(_)));
    }

    #[tokio::test]
    async fn send_keep_alive_bad_payload() {
        let (handler, rx, dispatcher) = create_test_handler();
        let event = MeshCoreEvent::new(EventType::MsgSent, EventPayload::None);
        let _frames = answer(rx, dispatcher, event);
        let r = handler.send_keep_alive(&KEY[..], 1).await;
        assert_matches!(r, Err(Error::Protocol(_)));
    }

    #[tokio::test]
    async fn get_contact_by_key_wrong_contact() {
        let (handler, rx, dispatcher) = create_test_handler();
        let _frames = answer(rx, dispatcher, next_contact_event());
        let r = handler.get_contact_by_key(&[8; PUBLIC_KEY_LEN]).await;
        assert_matches!(r, Err(Error::Protocol(_)));
    }

    fn advert_path_event() -> MeshCoreEvent {
        let path = AdvertPathData {
            recv_timestamp: 1_700_000_000,
            path_len: 2,
            path_hash_len: 1,
            path: vec![0x33, 0xAB],
        };
        MeshCoreEvent::new(EventType::AdvertPath, EventPayload::AdvertPath(path))
    }

    #[tokio::test]
    async fn get_advert_path() {
        let (handler, rx, dispatcher) = create_test_handler();
        let frames = answer(rx, dispatcher, advert_path_event());

        let got = handler.get_advert_path(&KEY).await.unwrap();
        drop(handler);

        assert_eq!(got.recv_timestamp, 1_700_000_000);
        assert_eq!((got.path_len, got.path_hash_len), (2, 1));
        assert_eq!(got.path, [0x33, 0xAB]);
        let mut want = vec![CMD_GET_ADVERT_PATH, ADVERT_PATH_RESERVED];
        want.extend_from_slice(&KEY);
        assert_eq!(frames.await.unwrap(), vec![want]);
    }

    #[tokio::test]
    async fn get_advert_path_not_found() {
        let (handler, rx, dispatcher) = create_test_handler();
        let _frames = answer(rx, dispatcher, MeshCoreEvent::error(DeviceError::NotFound));
        let r = handler.get_advert_path(&KEY).await;
        assert_matches!(r, Err(Error::Device(m)) if m == DeviceError::NotFound);
    }

    #[tokio::test]
    async fn get_advert_path_bad_payload() {
        let (handler, rx, dispatcher) = create_test_handler();
        let event = MeshCoreEvent::new(EventType::AdvertPath, EventPayload::None);
        let _frames = answer(rx, dispatcher, event);
        let r = handler.get_advert_path(&KEY).await;
        assert_matches!(r, Err(Error::Protocol(_)));
    }

    #[tokio::test]
    async fn get_tuning_params() {
        let (handler, rx, dispatcher) = create_test_handler();
        let params = TuningParams {
            rx_delay_base: 1.5,
            airtime_factor: 2.0,
        };
        let event = MeshCoreEvent::new(EventType::TuningParams, EventPayload::TuningParams(params));
        let frames = answer(rx, dispatcher, event);

        let got = handler.get_tuning_params().await.unwrap();
        drop(handler);

        assert_eq!(got, params);
        // The literal wire value, so a wrong constant fails here
        assert_eq!(frames.await.unwrap(), vec![vec![43]]);
    }

    #[tokio::test]
    async fn get_tuning_params_device_error() {
        let (handler, rx, dispatcher) = create_test_handler();
        let _frames = answer(rx, dispatcher, MeshCoreEvent::error("\u{1}"));
        let r = handler.get_tuning_params().await;
        assert_matches!(r, Err(Error::Device(m)) if m == "\u{1}");
    }

    #[tokio::test]
    async fn get_tuning_params_bad_payload() {
        let (handler, rx, dispatcher) = create_test_handler();
        let event = MeshCoreEvent::new(EventType::TuningParams, EventPayload::None);
        let _frames = answer(rx, dispatcher, event);
        let r = handler.get_tuning_params().await;
        assert_matches!(r, Err(Error::Protocol(_)));
    }

    // Using a fake device that always returns failure, check that any operation returns an error.
    #[tokio::test]
    async fn setters_return_device_errors() {
        let (handler, rx, dispatcher) = create_test_handler();
        let _frames = answer(rx, dispatcher, MeshCoreEvent::error(DeviceError::TableFull));
        let bad = |r: Result<()>| matches!(r, Err(Error::Device(DeviceError::TableFull)));

        assert!(bad(handler.set_time(1).await.map(drop)));
        assert!(bad(handler.set_name("n").await.map(drop)));
        assert!(bad(handler.set_coords(1.0, 2.0).await.map(drop)));
        assert!(bad(handler.set_tx_power(20).await.map(drop)));
        let r = handler
            .set_radio_params(869_525, 250_000, 11, 5, false)
            .await;
        assert!(bad(r));
        assert!(bad(handler.set_path_hash_mode(1).await));
        assert!(bad(handler
            .set_channel(1, "c", &[0; CHANNEL_SECRET_LEN])
            .await));
        assert!(bad(handler.import_private_key(&[0; 64]).await));
        assert!(bad(handler.send_channel_data(1, 1, &[0xDE]).await));
        assert!(bad(handler
            .set_other_params(OtherParams::default())
            .await
            .map(drop)));
        let c = contact();
        assert!(bad(handler.add_contact(&c).await));
        assert!(bad(handler.remove_contact(&c).await));
        assert!(bad(handler.import_contact(&[1]).await));
        assert!(bad(handler.send_logout(&c).await));
        assert!(bad(handler.send_advert(true).await.map(drop)));
        assert!(bad(handler.factory_reset().await));
        assert!(bad(handler.set_custom_var("k", "v").await));
        assert!(bad(handler.set_autoadd_config(0, None).await));
        assert!(bad(handler.set_flood_scope(None).await));
        assert!(bad(handler.send_control_data(&[1]).await));
        assert!(bad(handler.send_channel_msg(1, "m", None).await));
        assert!(bad(handler.sign_data(&[1]).await));
        assert!(bad(handler.reset_path(&c).await));
    }

    // The firmware's error frame carries a numeric code, which must reach the
    // caller as a DeviceError rather than as a raw control byte.
    #[tokio::test]
    async fn add_contact_reports_device_error_code() {
        let (handler, mut rx, dispatcher) = create_test_handler();
        let reader = MessageReader::new(dispatcher);
        tokio::spawn(async move {
            rx.recv().await.unwrap();
            // ERR_CODE_TABLE_FULL: the device's contact table is full
            reader
                .handle_rx(vec![PacketType::Error as u8, 3])
                .await
                .unwrap();
        });

        let result = timeout(Duration::from_secs(2), handler.add_contact(&contact()))
            .await
            .expect("add_contact should not wait for the default timeout");
        match result {
            Err(err @ Error::Device(DeviceError::TableFull)) => {
                let msg = err.to_string();
                assert!(
                    !msg.chars().any(char::is_control),
                    "control character in {msg:?}"
                );
                assert_eq!(msg, "Device error: table full (code 3)");
            }
            other => panic!("expected Err(Error::Device(TableFull)), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_send_advert_flood() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SEND_SELF_ADVERT);
            assert_eq!(sent[1], 0x01); // flood flag

            dispatcher_clone.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler.send_advert(true).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_send_advert_no_flood() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SEND_SELF_ADVERT);
            assert_eq!(sent.len(), 1); // no flood flag

            dispatcher_clone.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler.send_advert(false).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_other_params_rejects_a_mode_over_two_bits() {
        let (handler, _rx, _dispatcher) = create_test_handler();
        let params = OtherParams {
            telemetry_mode_base: 4,
            ..OtherParams::default()
        };
        assert!(handler.set_other_params(params).await.is_err());
    }

    #[tokio::test]
    async fn test_set_other_params_wire_format() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent, vec![CMD_SET_OTHER_PARAMS, 1, 0b01_10_11, 1, 2]);

            dispatcher_clone
                .emit(MeshCoreEvent::new(EventType::Ok, EventPayload::None))
                .await;
        });

        handler
            .set_other_params(OtherParams {
                manual_add_contacts: true,
                telemetry_mode_base: 3,
                telemetry_mode_loc: 2,
                telemetry_mode_env: 1,
                advert_loc_policy: 1,
                multi_acks: 2,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_reboot() {
        let (handler, mut rx, _dispatcher) = create_test_handler();

        let recv_task = tokio::spawn(async move { rx.recv().await });

        let result = handler.reboot().await;
        assert!(result.is_ok());

        let sent = recv_task.await.unwrap().unwrap();
        assert_eq!(sent[0], CMD_REBOOT);
        assert_eq!(&sent[1..], b"reboot");
    }

    #[tokio::test]
    async fn test_factory_reset() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        tokio::spawn(async move {
            let _sent = rx.recv().await.unwrap();
            dispatcher.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler.factory_reset().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_send_control_data() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SEND_CONTROL_DATA);
            assert_eq!(&sent[1..], &[0x01, 0x02, 0x03]);
            dispatcher.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler.send_control_data(&[0x01, 0x02, 0x03]).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_get_stats_core_wire_format() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent, vec![CMD_GET_STATS, 0]); // stats_type=0 (Core)

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::StatsCore,
                    EventPayload::Stats(StatsData {
                        category: StatsCategory::Core,
                        raw: vec![0xAA],
                    }),
                ))
                .await;
        });

        let result = handler.get_stats(StatsCategory::Core).await;
        assert_eq!(result.unwrap().raw, vec![0xAA]);
    }

    #[tokio::test]
    async fn test_get_stats_unexpected_response_errors() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            rx.recv().await.unwrap();
            // Right EventType, wrong payload shape.
            dispatcher_clone
                .emit(MeshCoreEvent::new(EventType::StatsCore, EventPayload::None))
                .await;
        });

        let result = handler.get_stats(StatsCategory::Core).await;
        assert_matches!(result, Err(Error::Protocol(_)));
    }

    #[tokio::test]
    async fn test_get_stats_errors_on_unsupported_command() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            rx.recv().await.unwrap();

            // Firmware older than FIRMWARE_VER_CODE 8 doesn't recognize
            // CMD_GET_STATS and replies with an error frame instead of a
            // Stats* event.
            dispatcher_clone
                .emit(MeshCoreEvent::error(DeviceError::UnsupportedCommand))
                .await;
        });

        let result = handler.get_stats(StatsCategory::Core).await;
        assert_matches!(result, Err(Error::Device(DeviceError::UnsupportedCommand)));
    }

    #[tokio::test]
    async fn test_get_core_stats_wire_format_and_decoding() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent, vec![CMD_GET_STATS, 0]);

            // [battery_mv, uptime_secs, errors, queue_len]
            let mut raw = Vec::new();
            raw.extend_from_slice(&4012u16.to_le_bytes());
            raw.extend_from_slice(&123456u32.to_le_bytes());
            raw.extend_from_slice(&7u16.to_le_bytes());
            raw.push(3);

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::StatsCore,
                    EventPayload::Stats(StatsData {
                        category: StatsCategory::Core,
                        raw,
                    }),
                ))
                .await;
        });

        let stats = handler.get_core_stats().await.unwrap();
        assert_eq!(stats.battery_mv, 4012, "battery_mv");
        assert_eq!(stats.uptime_secs, 123456, "uptime_secs");
        assert_eq!(stats.errors, 7, "errors");
        assert_eq!(stats.queue_len, 3, "queue_len");
    }

    #[tokio::test]
    async fn test_get_radio_stats_wire_format() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent, vec![CMD_GET_STATS, 1]); // stats_type=1 (Radio)

            // [noise_floor, last_rssi, last_snr_scaled, tx_air_secs, rx_air_secs]
            let mut raw = Vec::new();
            raw.extend_from_slice(&(-100i16).to_le_bytes());
            raw.push((-70i8) as u8);
            raw.push(20i8 as u8); // 20 / 4.0 = 5.0 dB
            raw.extend_from_slice(&10u32.to_le_bytes());
            raw.extend_from_slice(&20u32.to_le_bytes());

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::StatsRadio,
                    EventPayload::Stats(StatsData {
                        category: StatsCategory::Radio,
                        raw,
                    }),
                ))
                .await;
        });

        let stats = handler.get_radio_stats().await.unwrap();
        assert_eq!(stats.noise_floor, -100, "noise_floor");
        assert_eq!(stats.last_rssi, -70, "last_rssi");
        assert_eq!(stats.last_snr, 5.0, "last_snr");
        assert_eq!(stats.tx_air_secs, 10, "tx_air_secs");
        assert_eq!(stats.rx_air_secs, 20, "rx_air_secs");
    }

    #[tokio::test]
    async fn test_get_packet_stats_wire_format() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent, vec![CMD_GET_STATS, 2]); // stats_type=2 (Packets)

            // [recv, sent, flood_tx, direct_tx, flood_rx, direct_rx]
            let mut raw = Vec::new();
            for value in [1000u32, 500, 100, 400, 200, 800] {
                raw.extend_from_slice(&value.to_le_bytes());
            }

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::StatsPackets,
                    EventPayload::Stats(StatsData {
                        category: StatsCategory::Packets,
                        raw,
                    }),
                ))
                .await;
        });

        let stats = handler.get_packet_stats().await.unwrap();
        assert_eq!(stats.recv, 1000, "recv");
        assert_eq!(stats.sent, 500, "sent");
        assert_eq!(stats.flood_tx, 100, "flood_tx");
        assert_eq!(stats.direct_tx, 400, "direct_tx");
        assert_eq!(stats.flood_rx, 200, "flood_rx");
        assert_eq!(stats.direct_rx, 800, "direct_rx");
        assert_eq!(stats.recv_errors, None, "recv_errors");
    }

    #[tokio::test]
    async fn test_get_contacts_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_GET_CONTACTS);

            let contacts = vec![Contact {
                public_key: [0xAA; PUBLIC_KEY_LEN],
                contact_type: 1,
                path_len: 2,
                adv_name: "Contact1".to_string(),
                ..Default::default()
            }];
            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::Contacts,
                    EventPayload::Contacts(contacts),
                ))
                .await;
        });

        let result = handler.get_contacts(0).await;
        assert!(result.is_ok());
        let contacts = result.unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].adv_name, "Contact1");
    }

    #[tokio::test]
    async fn test_export_contact_self() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_EXPORT_CONTACT);
            assert_eq!(sent.len(), 1); // no pubkey for self

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::ContactUri,
                    EventPayload::String("mod.rs://...".to_string()),
                ))
                .await;
        });

        let result: Result<String> = handler.export_contact(None::<&str>).await;
        assert!(result.is_ok());
        assert!(result.unwrap().starts_with("mod.rs://"));
    }

    #[tokio::test]
    async fn test_export_contact_with_key_sends_full_public_key() {
        // Regression test: this used to send only a 6-byte prefix, despite
        // the documented wire format requiring the full 32-byte public key.
        let (handler, mut rx, dispatcher) = create_test_handler();
        let pubkey_hex = "bb".repeat(PUBLIC_KEY_LEN);

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_EXPORT_CONTACT);
            assert_eq!(sent.len(), 1 + PUBLIC_KEY_LEN);
            assert_eq!(&sent[1..], [0xbbu8; PUBLIC_KEY_LEN].as_slice());

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::ContactUri,
                    EventPayload::String("mc://...".to_string()),
                ))
                .await;
        });

        let result: Result<String> = handler.export_contact(Some(pubkey_hex.as_str())).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_export_contact_with_prefix_only_errors() {
        let (handler, _rx, _dispatcher) = create_test_handler();
        // Only a 6-byte prefix (12 hex chars) -- not enough for the
        // required 32-byte public key.
        let result: Result<String> = handler.export_contact(Some("aabbccddeeff")).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_remove_contact_sends_full_public_key() {
        // Regression test: this used to send only a 6-byte prefix, despite
        // the documented wire format requiring the full 32-byte public key
        // -- causing the real firmware to never respond (timeout).
        let (handler, mut rx, dispatcher) = create_test_handler();
        let pubkey_hex = "aa".repeat(PUBLIC_KEY_LEN);

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_REMOVE_CONTACT);
            assert_eq!(sent.len(), 1 + PUBLIC_KEY_LEN);
            assert_eq!(&sent[1..], [0xaau8; PUBLIC_KEY_LEN].as_slice());

            dispatcher_clone
                .emit(MeshCoreEvent::new(EventType::Ok, EventPayload::None))
                .await;
        });

        let result = handler.remove_contact(pubkey_hex.as_str()).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_remove_contact_with_prefix_only_errors() {
        let (handler, _rx, _dispatcher) = create_test_handler();
        let result = handler.remove_contact("aabbccddeeff").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn reset_path_sends_full_public_key() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_RESET_PATH);
            assert_eq!(&sent[1..], [0xaau8; 32].as_slice());
            dispatcher.emit(MeshCoreEvent::ok()).await;
        });

        let key = "aa".repeat(32);
        assert!(handler.reset_path(key.as_str()).await.is_ok());
        assert!(handler.reset_path("aabbccddeeff").await.is_err());
    }

    #[tokio::test]
    async fn test_get_channel_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_GET_CHANNEL);
            assert_eq!(sent[1], 0); // channel idx

            let info = ChannelInfoData {
                channel_idx: 0,
                name: "General".to_string(),
                secret: [0; 16],
            };
            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::ChannelInfo,
                    EventPayload::ChannelInfo(info),
                ))
                .await;
        });

        let result = handler.get_channel(0).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().name, "General");
    }

    #[tokio::test]
    async fn test_get_channel_returns_the_error_frame() {
        let result = create_refusing_handler().get_channel(40).await;
        assert_matches!(result, Err(Error::Device(msg)) if msg == DeviceError::NotFound);
    }

    #[tokio::test]
    async fn test_export_contact_returns_the_error_frame() {
        let dest = vec![0xAAu8; PUBLIC_KEY_LEN];
        let result = create_refusing_handler().export_contact(Some(dest)).await;
        assert_matches!(result, Err(Error::Device(msg)) if msg == DeviceError::NotFound);
    }

    #[tokio::test]
    async fn test_send_login_returns_the_error_frame() {
        let dest = vec![0xAAu8; PUBLIC_KEY_LEN];
        let result = create_refusing_handler().send_login(dest, "secret").await;
        assert_matches!(result, Err(Error::Device(msg)) if msg == DeviceError::NotFound);
    }

    #[tokio::test]
    async fn test_send_binary_req_returns_the_error_frame() {
        let dest = vec![0xAAu8; PUBLIC_KEY_LEN];
        let result = create_refusing_handler()
            .send_binary_req(dest, BinaryReqType::Status)
            .await;
        assert_matches!(result, Err(Error::Device(msg)) if msg == DeviceError::NotFound);
    }

    #[tokio::test]
    async fn test_request_neighbours_returns_the_error_frame() {
        let dest = vec![0xAAu8; PUBLIC_KEY_LEN];
        let result = create_refusing_handler()
            .request_neighbours(dest, 8, 0)
            .await;
        assert_matches!(result, Err(Error::Device(msg)) if msg == DeviceError::NotFound);
    }

    #[tokio::test]
    async fn send_msg_wire_format() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SEND_TXT_MSG);
            assert_eq!(sent[1], 0); // TXT_TYPE_PLAIN
            assert_eq!(sent[2], 5); // attempt
            assert_eq!(&sent[3..7], &0x01020304u32.to_le_bytes());
            assert_eq!(&sent[7..13], &[0xAA; 6]);
            assert_eq!(&sent[13..], b"hi");

            let info = MsgSentInfo {
                message_type: 0,
                expected_ack: [0x01, 0x02, 0x03, 0x04],
                suggested_timeout: 5000,
            };
            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::MsgSent,
                    EventPayload::MsgSent(info),
                ))
                .await;
        });

        let dest = vec![0xAAu8; PUBLIC_KEY_LEN];
        let info = handler
            .send_msg(dest, "hi", 5, Some(0x01020304))
            .await
            .unwrap();
        assert_eq!(info.expected_ack, [0x01, 0x02, 0x03, 0x04]);
    }

    #[tokio::test]
    async fn test_send_channel_data_wire_format() {
        let (handler, mut rx, dispatcher) = create_test_handler();
        // A payload at the cap exactly
        let data: Vec<u8> = (0..MAX_CHANNEL_DATA_LEN).map(|i| i as u8).collect();
        let expected = data.clone();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SEND_CHANNEL_DATA);
            assert_eq!(sent[1], 3); // channel_idx
            assert_eq!(sent[2], PATH_LEN_FLOOD);
            assert_eq!(&sent[3..5], &0xFF42u16.to_le_bytes());
            assert_eq!(&sent[5..], &expected[..]);

            dispatcher_clone
                .emit(MeshCoreEvent::new(EventType::Ok, EventPayload::None))
                .await;
        });

        handler.send_channel_data(3, 0xFF42, &data).await.unwrap();
    }

    #[tokio::test]
    async fn test_send_channel_data_rejects_oversize_and_reserved_type() {
        let (handler, _rx, _dispatcher) = create_test_handler();
        let data = vec![0u8; MAX_CHANNEL_DATA_LEN + 1];
        assert!(handler.send_channel_data(0, 1, &data).await.is_err());
        assert!(handler.send_channel_data(0, 0, &[0xDE]).await.is_err());
    }

    #[tokio::test]
    async fn test_set_channel_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SET_CHANNEL);
            assert_eq!(sent[1], 1); // channel_idx
                                    // Verify name is padded to CHANNEL_NAME_LEN bytes
            assert_eq!(sent.len(), 1 + 1 + CHANNEL_NAME_LEN + CHANNEL_SECRET_LEN);
            // Check name starts with "Test"
            assert_eq!(&sent[2..6], b"Test");
            // Check the rest of the name is zero-padded
            assert!(sent[6..2 + CHANNEL_NAME_LEN].iter().all(|&b| b == 0));
            // Check secret
            assert_eq!(&sent[2 + CHANNEL_NAME_LEN..], &[0xAA; CHANNEL_SECRET_LEN]);

            dispatcher_clone
                .emit(MeshCoreEvent::new(EventType::Ok, EventPayload::None))
                .await;
        });

        let secret = [0xAA; CHANNEL_SECRET_LEN];
        let result = handler.set_channel(1, "Test", &secret).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_channel_name_truncation_with_null_terminator() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SET_CHANNEL);
            // Verify the total length is correct
            assert_eq!(sent.len(), 1 + 1 + CHANNEL_NAME_LEN + CHANNEL_SECRET_LEN);
            // Name should be truncated to CHANNEL_NAME_LEN - 1 byte to leave room for null
            let expected_name = b"This is a very long channel nam"; // 31 bytes
            assert_eq!(
                &sent[2..2 + CHANNEL_NAME_LEN - 1],
                &expected_name[..CHANNEL_NAME_LEN - 1]
            );
            // The last byte of the name field must be null terminator
            assert_eq!(
                sent[2 + CHANNEL_NAME_LEN - 1],
                0,
                "Last byte of name field must be null terminator"
            );

            dispatcher_clone
                .emit(MeshCoreEvent::new(EventType::Ok, EventPayload::None))
                .await;
        });

        let secret = [0xBB; CHANNEL_SECRET_LEN];
        // Name longer than CHANNEL_NAME_LEN - 1 should be truncated to ensure null termination
        let long_name = "This is a very long channel name that exceeds the limit";
        let result = handler.set_channel(2, long_name, &secret).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_get_autoadd_config_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent, vec![CMD_GET_AUTOADD_CONFIG]);

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::AutoAddConfig,
                    EventPayload::AutoAddConfig {
                        flags: AUTO_ADD_OVERWRITE_OLDEST | AUTO_ADD_CHAT,
                    },
                ))
                .await;
        });

        let result = handler.get_autoadd_config().await;
        assert_eq!(result.unwrap(), AUTO_ADD_OVERWRITE_OLDEST | AUTO_ADD_CHAT);
    }

    #[tokio::test]
    async fn test_get_autoadd_config_errors_on_mismatched_payload() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            rx.recv().await.unwrap();

            // Right EventType, wrong payload shape -- shouldn't happen via
            // the real reader (type and payload are always constructed
            // together), but exercises the defensive fallback arm.
            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::AutoAddConfig,
                    EventPayload::None,
                ))
                .await;
        });

        let result = handler.get_autoadd_config().await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_get_autoadd_config_errors_on_unsupported_command() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            rx.recv().await.unwrap();

            // Firmware older than companion-v1.12.0 doesn't recognize
            // CMD_GET_AUTOADD_CONFIG and replies with an error frame
            // (ERR_CODE_UNSUPPORTED_CMD) instead of AutoAddConfig.
            dispatcher_clone
                .emit(MeshCoreEvent::error(DeviceError::UnsupportedCommand))
                .await;
        });

        let result = handler.get_autoadd_config().await;
        match result {
            Err(Error::Device(code)) => assert_eq!(code, DeviceError::UnsupportedCommand),
            other => panic!("expected Err(Error::Device(UnsupportedCommand)), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_set_autoadd_config_without_max_hops_wire_format() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            // No max_hops byte -- exactly [CMD, config].
            assert_eq!(sent, vec![CMD_SET_AUTOADD_CONFIG, 0]);

            dispatcher_clone
                .emit(MeshCoreEvent::new(EventType::Ok, EventPayload::None))
                .await;
        });

        let result = handler.set_autoadd_config(0, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_autoadd_config_with_max_hops_wire_format() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        let config =
            AUTO_ADD_OVERWRITE_OLDEST | AUTO_ADD_CHAT | AUTO_ADD_REPEATER | AUTO_ADD_ROOM_SERVER;

        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent, vec![CMD_SET_AUTOADD_CONFIG, config, 5]);

            dispatcher_clone
                .emit(MeshCoreEvent::new(EventType::Ok, EventPayload::None))
                .await;
        });

        let result = handler.set_autoadd_config(config, Some(5)).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_autoadd_config_errors_on_unsupported_command() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            rx.recv().await.unwrap();

            // Firmware older than companion-v1.12.0 doesn't recognize
            // CMD_SET_AUTOADD_CONFIG and replies with an error frame
            // (ERR_CODE_UNSUPPORTED_CMD) instead of Ok.
            dispatcher_clone
                .emit(MeshCoreEvent::error(DeviceError::UnsupportedCommand))
                .await;
        });

        let result = handler.set_autoadd_config(0, None).await;
        match result {
            Err(Error::Device(code)) => assert_eq!(code, DeviceError::UnsupportedCommand),
            other => panic!("expected Err(Error::Device(UnsupportedCommand)), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_set_autoadd_config_errors_on_malformed_error_payload() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            rx.recv().await.unwrap();

            // Right EventType, wrong payload shape -- shouldn't happen via
            // the real reader (type and payload are always constructed
            // together), but exercises the defensive fallback arm.
            dispatcher_clone
                .emit(MeshCoreEvent::new(EventType::Error, EventPayload::None))
                .await;
        });

        let result = handler.set_autoadd_config(0, None).await;
        match result {
            Err(Error::Device(code)) => assert_eq!(code, DeviceError::Unspecified),
            other => panic!("expected Err(Error::Device(Unspecified)), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_sign_start_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SIGN_START);

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::SignStart,
                    EventPayload::SignStart { max_length: 4096 },
                ))
                .await;
        });

        let result = handler.sign_start().await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 4096);
    }

    #[tokio::test]
    async fn test_get_custom_vars_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_GET_CUSTOM_VARS);

            let mut vars = HashMap::new();
            vars.insert("key1".to_string(), "value1".to_string());
            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::CustomVars,
                    EventPayload::CustomVars(vars),
                ))
                .await;
        });

        let result = handler.get_custom_vars().await;
        assert!(result.is_ok());
        let vars = result.unwrap();
        assert_eq!(vars.get("key1"), Some(&"value1".to_string()));
    }

    #[tokio::test]
    async fn test_set_custom_var_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SET_CUSTOM_VAR);
            let payload = String::from_utf8_lossy(&sent[1..]);
            assert_eq!(payload, "mykey:myvalue");

            dispatcher_clone.emit(MeshCoreEvent::ok()).await;
        });

        let result = handler.set_custom_var("mykey", "myvalue").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_custom_var_rejects_delimiters() {
        let (handler, _rx, _dispatcher) = create_test_handler();
        assert!(handler.set_custom_var("a:b", "1").await.is_err());
        assert!(handler.set_custom_var("a,b", "1").await.is_err());
        assert!(handler.set_custom_var("gps", "1,2").await.is_err());
    }

    #[tokio::test]
    async fn test_get_msg_no_more() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent[0], CMD_SYNC_NEXT_MESSAGE);

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::NoMoreMessages,
                    EventPayload::None,
                ))
                .await;
        });

        let result = handler.get_msg().await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_get_msg_with_message() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let _sent = rx.recv().await.unwrap();

            let msg = ContactMessage {
                sender_prefix: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
                path_byte: PathByte(2),
                txt_type: 1,
                sender_timestamp: 1234567890,
                text: "Hello!".to_string(),
                snr: None,
                signature: None,
            };
            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::ContactMsgRecv,
                    EventPayload::ContactMessage(msg),
                ))
                .await;
        });

        let result = handler.get_msg().await;
        assert!(result.is_ok());
        let event = result.unwrap().unwrap();
        assert_eq!(event.event_type, EventType::ContactMsgRecv);
        match event.payload {
            EventPayload::ContactMessage(msg) => {
                assert_eq!(msg.text, "Hello!");
            }
            _ => panic!("Expected ContactMessage payload"),
        }
    }

    #[tokio::test]
    async fn test_send_binary_req_field_order() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            // Verify wire format: [CMD=0x32][pubkey:32][req_type]
            assert_eq!(sent[0], CMD_SEND_BINARY_REQ);
            // Bytes 1..33 should be the pubkey
            assert_eq!(&sent[1..33], &[0xAA; PUBLIC_KEY_LEN]);
            // Byte 33 should be the request type (Telemetry = 0x03)
            assert_eq!(sent[33], BinaryReqType::Telemetry as u8);

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::MsgSent,
                    EventPayload::MsgSent(MsgSentInfo {
                        message_type: 0,
                        expected_ack: [0x01, 0x02, 0x03, 0x04],
                        suggested_timeout: 5000,
                    }),
                ))
                .await;
        });

        let dest = vec![0xAAu8; PUBLIC_KEY_LEN];
        let result = handler
            .send_binary_req(dest, BinaryReqType::Telemetry)
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_request_neighbours_wire_format() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            let sent = rx.recv().await.unwrap();
            // Wire format: [CMD=0x32][pubkey:32][type=NEIGHBOURS=0x06]
            //              [version:u8=0][count:u8][offset:u16 LE]
            //              [order_by:u8][pk_plen:u8][nonce:u32 LE]
            assert_eq!(sent[0], CMD_SEND_BINARY_REQ);
            assert_eq!(&sent[1..33], &[0xBB; PUBLIC_KEY_LEN]);
            assert_eq!(sent[33], BinaryReqType::Neighbours as u8); // 0x06
            assert_eq!(sent[34], 0); // version
            assert_eq!(sent[35], 10); // count
            assert_eq!(u16::from_le_bytes([sent[36], sent[37]]), 5); // offset
            assert_eq!(sent[38], 2); // order_by
            assert_eq!(sent[39], 4); // pubkey_prefix_length
            let nonce = u32::from_le_bytes([sent[40], sent[41], sent[42], sent[43]]);
            assert_ne!(nonce, 0);
            assert_eq!(sent.len(), 44);

            // Subscribe for the response *before* emitting MsgSent, so we
            // don't miss the NeighboursResponse window.
            let mut resp_rx = dispatcher_clone.receiver();

            dispatcher_clone
                .emit(MeshCoreEvent::new(
                    EventType::MsgSent,
                    EventPayload::MsgSent(MsgSentInfo {
                        message_type: 0,
                        expected_ack: [0x01, 0x02, 0x03, 0x04],
                        suggested_timeout: 5000,
                    }),
                ))
                .await;

            // Wait until the caller has registered the binary request (it
            // emits MsgSent handling internally, then registers, then waits).
            // We detect readiness by watching for any activity after MsgSent.
            while let Ok(ev) = tokio::time::timeout(Duration::from_millis(50), resp_rx.recv()).await
            {
                if let Ok(e) = ev {
                    if e.event_type == EventType::MsgSent {
                        continue;
                    }
                }
            }

            dispatcher_clone
                .emit(
                    MeshCoreEvent::new(
                        EventType::NeighboursResponse,
                        EventPayload::Neighbours(NeighboursData {
                            total: 0,
                            neighbours: vec![],
                        }),
                    )
                    .with_attribute("tag", "01020304".to_string()),
                )
                .await;
        });

        let dest = vec![0xBBu8; PUBLIC_KEY_LEN];
        let result = handler
            .request_neighbours_with_timeout(dest, 10, 5, 2, 4, Duration::from_millis(500))
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_request_neighbours_invalid_pubkey_prefix_length() {
        let (handler, _rx, _dispatcher) = create_test_handler();
        let dest = vec![0xAAu8; PUBLIC_KEY_LEN];
        let result = handler
            .request_neighbours_with_timeout(dest, 10, 0, 0, 33, Duration::from_millis(100))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn test_send_path_discovery_wire_format() {
        let (handler, mut rx, _dispatcher) = create_test_handler();

        let dest = vec![0xAAu8; PUBLIC_KEY_LEN];
        // The command will timeout since no response comes, but we can
        // check the wire format of what was sent.
        let _result = handler
            .send_path_discovery_with_timeout(dest, Duration::from_millis(50))
            .await;

        // Verify the sent data format
        let sent = rx.recv().await.unwrap();
        assert_eq!(sent[0], CMD_PATH_DISCOVERY); // command byte
        assert_eq!(sent[1], 0x00); // reserved byte
        assert_eq!(&sent[2..34], &[0xAA; PUBLIC_KEY_LEN]);
        assert_eq!(sent.len(), 34); // total: 1 + 1 + 32
    }

    #[tokio::test(start_paused = true)]
    async fn test_send_path_discovery_success() {
        let (handler, mut rx, dispatcher) = create_test_handler();

        let dispatcher_clone = dispatcher.clone();
        tokio::spawn(async move {
            // Consume the sent command
            let _sent = rx.recv().await.unwrap();

            // Emit MsgSent response
            dispatcher_clone
                .emit(
                    MeshCoreEvent::new(
                        EventType::MsgSent,
                        EventPayload::MsgSent(MsgSentInfo {
                            message_type: 0,
                            expected_ack: [0x01, 0x02, 0x03, 0x04],
                            suggested_timeout: 5000,
                        }),
                    )
                    .with_attribute("tag", "01020304".to_string()),
                )
                .await;

            // Small delay then emit PathDiscoveryResponse
            tokio::time::sleep(PAUSE).await;
            dispatcher_clone
                .emit(
                    MeshCoreEvent::new(
                        EventType::PathDiscoveryResponse,
                        EventPayload::PathDiscoveryResponse(PathDiscoveryResponseData {
                            pubkey_prefix: [0xAA; 6],
                            out_path_len: 1,
                            out_path_hash_len: 1,
                            out_path: vec![0x11],
                            in_path_len: 0,
                            in_path_hash_len: 1,
                            in_path: vec![],
                        }),
                    )
                    .with_attribute("prefix", "aaaaaaaaaaaa".to_string()),
                )
                .await;
        });

        let dest = vec![0xAAu8; PUBLIC_KEY_LEN];
        let result = handler
            .send_path_discovery_with_timeout(dest, TIMEOUT)
            .await;
        assert!(result.is_ok());
        let resp = result.unwrap();
        assert_eq!(resp.pubkey_prefix, [0xAA; 6]);
        assert_eq!(resp.out_path_len, 1);
        assert_eq!(resp.out_path, vec![0x11]);
    }

    #[tokio::test]
    async fn test_send_path_discovery_requires_full_key() {
        let (handler, _rx, _dispatcher) = create_test_handler();

        // 6-byte prefix should fail -- path discovery needs full 32-byte key
        let dest: &[u8] = &[0xAA; 6];
        let result = handler
            .send_path_discovery_with_timeout(dest, Duration::from_millis(50))
            .await;
        assert!(result.is_err());
    }
}
