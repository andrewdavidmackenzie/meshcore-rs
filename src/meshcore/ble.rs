use crate::events::EventPayload;
use crate::{Error, EventType, MeshCore, MeshCoreEvent};
use btleplug::api::{
    Central, CentralEvent, Characteristic, Manager as _, Peripheral as _, PeripheralProperties,
    ScanFilter, WriteType,
};
use btleplug::platform::{Manager, Peripheral};
use futures::stream::StreamExt;
use std::future::Future;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Receiver;
use uuid::Uuid;

// MeshCore BLE service and characteristic UUIDs
// These are the standard UUIDs used by MeshCore devices
const MESHCORE_SERVICE_UUID: Uuid = Uuid::from_u128(0x6e400001_b5a3_f393_e0a9_e50e24dcca9e);
const MESHCORE_TX_CHAR_UUID: Uuid = Uuid::from_u128(0x6e400002_b5a3_f393_e0a9_e50e24dcca9e);
const MESHCORE_RX_CHAR_UUID: Uuid = Uuid::from_u128(0x6e400003_b5a3_f393_e0a9_e50e24dcca9e);

/// How long [MeshCore::find_peripheral] scans for a peripheral the adapter does
/// not already know
const PERIPHERAL_SCAN_TIMEOUT: Duration = Duration::from_secs(6);

impl MeshCore {
    /// Find MeshCore radios on BTLE upto the time specified by `scan_duration` and return their names
    pub async fn ble_discover(scan_duration: Duration) -> crate::Result<Vec<String>> {
        // Get the Bluetooth adapter
        let manager = Manager::new()
            .await
            .map_err(|e| Error::connection(format!("Failed to create BLE manager: {}", e)))?;

        let adapters = manager
            .adapters()
            .await
            .map_err(|e| Error::connection(format!("Failed to get BLE adapters: {}", e)))?;

        let adapter = adapters
            .into_iter()
            .next()
            .ok_or_else(|| Error::connection("No BLE adapters found"))?;

        // Subscribe to adapter events
        let mut events = adapter
            .events()
            .await
            .map_err(|e| Error::connection(format!("Failed to get adapter events: {}", e)))?;

        // Start scanning
        adapter
            .start_scan(ScanFilter {
                services: vec![MESHCORE_SERVICE_UUID],
            })
            .await
            .map_err(|e| Error::connection(format!("Failed to start BLE scan: {}", e)))?;

        tracing::info!("Scanning for MeshCore devices...");

        let mut discovered_meshcore_radios = Vec::new();

        let _ = tokio::time::timeout(scan_duration, async {
            while let Some(event) = events.next().await {
                if let CentralEvent::DeviceDiscovered(id) = event {
                    if let Ok(peripheral) = adapter.peripheral(&id).await {
                        if let Ok(Some(props)) = peripheral.properties().await {
                            if let Some(name) = &props.local_name {
                                discovered_meshcore_radios.push(name.clone());
                            }
                        }
                    }
                }
            }
        })
        .await;

        // Stop scanning
        let _ = adapter.stop_scan().await;
        tracing::info!("Stopped scanning for MeshCore devices...");

        Ok(discovered_meshcore_radios)
    }

    /// Connect to a Btle peripheral that is a MeshCore radio and return the [MeshCore] to use to
    /// communicate with it
    async fn ble_connect_peripheral(
        peripheral: Peripheral,
    ) -> crate::Result<(MeshCore, Receiver<Vec<u8>>, Characteristic)> {
        // Check if already connected, disconnect first if so
        if peripheral.is_connected().await.unwrap_or(false) {
            let _ = peripheral.disconnect().await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        // Connect to the device with retry
        let mut connect_attempts = 0;
        const MAX_CONNECT_ATTEMPTS: u32 = 3;

        loop {
            connect_attempts += 1;
            tracing::info!(
                "Connecting to device (attempt {}/{})",
                connect_attempts,
                MAX_CONNECT_ATTEMPTS
            );

            match peripheral.connect().await {
                Ok(_) => {
                    tracing::info!("Connected to MeshCore device");
                    break;
                }
                Err(e) => {
                    tracing::warn!("Connection attempt {} failed: {}", connect_attempts, e);
                    if connect_attempts >= MAX_CONNECT_ATTEMPTS {
                        return Err(Error::connection(format!(
                            "Failed to connect after {} attempts: {}",
                            MAX_CONNECT_ATTEMPTS, e
                        )));
                    }
                    // Short delay before retry
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                }
            }
        }

        // Discover services
        peripheral
            .discover_services()
            .await
            .map_err(|e| Error::connection(format!("Failed to discover services: {}", e)))?;

        // Find the MeshCore service and characteristics
        let services = peripheral.services();
        let meshcore_service = services
            .iter()
            .find(|s| s.uuid == MESHCORE_SERVICE_UUID)
            .ok_or_else(|| Error::connection("MeshCore service not found on device"))?;

        let tx_char = meshcore_service
            .characteristics
            .iter()
            .find(|c| c.uuid == MESHCORE_TX_CHAR_UUID)
            .ok_or_else(|| Error::connection("TX characteristic not found"))?
            .clone();

        let rx_char = meshcore_service
            .characteristics
            .iter()
            .find(|c| c.uuid == MESHCORE_RX_CHAR_UUID)
            .ok_or_else(|| Error::connection("RX characteristic not found"))?
            .clone();

        // Subscribe to notifications on RX characteristic
        peripheral
            .subscribe(&rx_char)
            .await
            .map_err(|e| Error::connection(format!("Failed to subscribe to RX: {}", e)))?;

        tracing::info!("Subscribed to MeshCore notifications");

        let (tx, rx) = mpsc::channel::<Vec<u8>>(64);
        let meshcore = MeshCore::new_with_sender(tx);
        *meshcore.peripheral.lock().await = Some(peripheral);
        Ok((meshcore, rx, tx_char))
    }

    /// Given a peripheral's name, its mac address (as a &str formatted thus
    /// "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}" using BDAddr.to_string()) or
    /// its btleplug id (`PeripheralId::to_string()`), return the [Peripheral]
    /// struct
    ///
    /// The adapter's known peripherals are checked before a scan starts, since
    /// one the host has already seen may not be reported as discovered again.
    async fn find_peripheral(
        target_name_or_mac: &str,
        peripheral_scan_timeout: Duration,
    ) -> crate::Result<Peripheral> {
        let manager = Manager::new()
            .await
            .map_err(|e| Error::connection(format!("Failed to create BLE manager: {}", e)))?;

        let adapters = manager
            .adapters()
            .await
            .map_err(|e| Error::connection(format!("Failed to get BLE adapters: {}", e)))?;

        let adapter = adapters
            .into_iter()
            .next()
            .ok_or_else(|| Error::connection("No BLE adapters found"))?;

        let known = adapter.peripherals().await.unwrap_or_default();
        if let Some(peripheral) = first_matching(known, target_name_or_mac).await {
            return Ok(peripheral);
        }

        // Subscribe to adapter events
        let mut events = adapter
            .events()
            .await
            .map_err(|e| Error::connection(format!("Failed to get adapter events: {}", e)))?;

        adapter
            .start_scan(ScanFilter {
                services: vec![MESHCORE_SERVICE_UUID],
            })
            .await
            .map_err(|e| Error::connection(format!("Failed to start BLE scan: {}", e)))?;

        let target_peripheral: Option<Peripheral> = {
            let timeout = scan_timeout(peripheral_scan_timeout, async {
                while let Some(event) = events.next().await {
                    if let CentralEvent::DeviceDiscovered(id) = event {
                        if let Ok(peripheral) = adapter.peripheral(&id).await {
                            let props = peripheral.properties().await.ok().flatten();
                            if is_target(&id.to_string(), props, target_name_or_mac) {
                                return Some(peripheral);
                            }
                        }
                    }
                }
                None
            })
            .await;

            timeout.unwrap_or_else(|_| None)
        };

        adapter
            .stop_scan()
            .await
            .map_err(|e| Error::connection(format!("Failed to stop BLE scan: {}", e)))?;

        target_peripheral.ok_or_else(|| Error::connection("MeshCore device not found"))
    }

    /// This method connects to a MeshCore radio by BTLE device name, mac
    /// address or btleplug peripheral id.
    /// `peripheral_scan_timeout` an optional timeout for how long [MeshCore::find_peripheral]
    /// scans for a peripheral the adapter does not already know
    pub async fn ble_connect(
        name: &str,
        peripheral_scan_timeout: Option<Duration>,
    ) -> crate::Result<MeshCore> {
        let timeout = peripheral_scan_timeout.unwrap_or(PERIPHERAL_SCAN_TIMEOUT);
        let peripheral = Self::find_peripheral(name, timeout).await?;

        // Clone peripheral for tasks
        let peripheral_write = peripheral.clone();
        let peripheral_read = peripheral.clone();

        let (meshcore, mut rx, tx_char) = Self::ble_connect_peripheral(peripheral).await?;

        // Spawn write task
        // BLE does NOT use framing - send raw payload directly (unlike serial which uses [0x3c][len][payload])
        let write_task = tokio::spawn(async move {
            while let Some(data) = rx.recv().await {
                tracing::debug!("BLE TX: {} bytes: {:02x?}", data.len(), &data);
                // BLE has MTU limits, so we may need to chunk the data
                for chunk in data.chunks(244) {
                    match peripheral_write
                        .write(&tx_char, chunk, WriteType::WithoutResponse)
                        .await
                    {
                        Ok(_) => tracing::trace!("BLE TX chunk: {} bytes sent", chunk.len()),
                        Err(e) => {
                            tracing::error!("BLE TX error: {}", e);
                            break;
                        }
                    }
                }
            }
        });

        // Spawn read task
        let msg_reader = meshcore.reader.clone();
        let connected = meshcore.connected.clone();
        let dispatcher = meshcore.dispatcher.clone();

        let read_task = tokio::spawn(async move {
            let mut notification_stream = match peripheral_read.notifications().await {
                Ok(stream) => stream,
                Err(_) => {
                    *connected.write().await = false;
                    dispatcher
                        .emit(MeshCoreEvent::new(
                            EventType::Disconnected,
                            EventPayload::None,
                        ))
                        .await;
                    return;
                }
            };

            while let Some(data) = notification_stream.next().await {
                // BLE does NOT use framing - each notification IS a complete packet
                // (unlike serial which uses [0x3c][len][payload])
                let frame = data.value;
                tracing::debug!(
                    "BLE RX: type=0x{:02x}, len={}, data={:02x?}",
                    frame.first().unwrap_or(&0),
                    frame.len(),
                    &frame
                );

                if !frame.is_empty() {
                    if let Err(e) = msg_reader.handle_rx(frame).await {
                        tracing::error!("Error handling BLE message: {}", e);
                    }
                }
            }

            // Notification stream ended - disconnected
            *connected.write().await = false;
            dispatcher
                .emit(MeshCoreEvent::new(
                    EventType::Disconnected,
                    EventPayload::None,
                ))
                .await;
        });

        meshcore.tasks.lock().await.push(write_task);
        meshcore.tasks.lock().await.push(read_task);

        *meshcore.connected.write().await = true;

        meshcore.setup_event_handlers().await;

        Ok(meshcore)
    }
}

/// A peripheral whose advertised properties can be read
///
/// The slice of btleplug's [Peripheral] that the lookup below needs, so that
/// lookup can be tested without a Bluetooth adapter.
trait AdvertisesProperties {
    // `impl Future` rather than `async fn`: the `+ Send` bound keeps the
    // futures of the public connect path `Send`, which a plain `async fn` in
    // a trait cannot promise.
    #[allow(clippy::manual_async_fn)]
    fn advertised_properties(&self) -> impl Future<Output = Option<PeripheralProperties>> + Send;

    /// The peripheral's btleplug id, as `PeripheralId::to_string()` gives it
    fn id_string(&self) -> String;
}

impl AdvertisesProperties for Peripheral {
    #[allow(clippy::manual_async_fn)]
    fn advertised_properties(&self) -> impl Future<Output = Option<PeripheralProperties>> + Send {
        async { self.properties().await.ok().flatten() }
    }

    fn id_string(&self) -> String {
        self.id().to_string()
    }
}

/// The first peripheral in `peripherals` whose advertised name, MAC address
/// or id is `target_name_or_mac`, in the order given — the adapter's known
/// peripherals first, so one the host has already seen is returned without a
/// scan
async fn first_matching<P: AdvertisesProperties>(
    peripherals: Vec<P>,
    target_name_or_mac: &str,
) -> Option<P> {
    for peripheral in peripherals {
        let props = peripheral.advertised_properties().await;
        if is_target(&peripheral.id_string(), props, target_name_or_mac) {
            return Some(peripheral);
        }
    }
    None
}

/// Whether a peripheral's id, local name or MAC address is `target_name_or_mac`
fn is_target(id: &str, props: Option<PeripheralProperties>, target_name_or_mac: &str) -> bool {
    id == target_name_or_mac
        || props.is_some_and(|props| {
            props.local_name.as_deref() == Some(target_name_or_mac)
                || props.address.to_string() == target_name_or_mac
        })
}

/// The [tokio::time::timeout] over a scan for a peripheral the adapter does
/// not already know: the scan's outcome, or an error when the window elapsed
/// first
fn scan_timeout<F: Future>(peripheral_scan_timeout: Duration, scan: F) -> tokio::time::Timeout<F> {
    tokio::time::timeout(peripheral_scan_timeout, scan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use btleplug::api::BDAddr;

    #[test]
    fn test_is_target_matches_the_name_the_mac_or_the_id() {
        let props = PeripheralProperties {
            address: BDAddr::from([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]),
            local_name: Some("MeshCore-Node".to_string()),
            ..Default::default()
        };
        assert!(is_target("id-1", Some(props.clone()), "MeshCore-Node"));
        assert!(is_target("id-1", Some(props.clone()), "AA:BB:CC:DD:EE:FF"));
        assert!(is_target("id-1", Some(props.clone()), "id-1"));
        assert!(is_target("id-1", None, "id-1"));
        assert!(!is_target("id-1", Some(props), "MeshCore-Other"));
        assert!(!is_target("id-1", None, "MeshCore-Node"));
    }

    /// A peripheral that advertises fixed properties, standing in for a real
    /// one in [`first_matching`] tests
    #[derive(Clone, Debug)]
    struct FakePeripheral {
        /// Told apart by this in assertions on which one matched
        n: usize,
        props: Option<PeripheralProperties>,
    }

    impl AdvertisesProperties for FakePeripheral {
        #[allow(clippy::manual_async_fn)]
        fn advertised_properties(
            &self,
        ) -> impl Future<Output = Option<PeripheralProperties>> + Send {
            async { self.props.clone() }
        }

        fn id_string(&self) -> String {
            format!("id-{}", self.n)
        }
    }

    /// A peripheral numbered `n` advertising the given name and MAC address
    fn fake(n: usize, name: Option<&str>, address: [u8; 6]) -> FakePeripheral {
        FakePeripheral {
            n,
            props: Some(PeripheralProperties {
                address: BDAddr::from(address),
                local_name: name.map(str::to_string),
                ..Default::default()
            }),
        }
    }

    #[tokio::test]
    async fn first_matching_returns_the_first_name_match() {
        let other = fake(1, Some("MeshCore-Other"), [1, 1, 1, 1, 1, 1]);
        let target = fake(2, Some("MeshCore-Node"), [2, 2, 2, 2, 2, 2]);
        let later_target = fake(3, Some("MeshCore-Node"), [3, 3, 3, 3, 3, 3]);

        let matched = first_matching(vec![other, target, later_target], "MeshCore-Node").await;

        assert_eq!(matched.unwrap().n, 2);
    }

    #[tokio::test]
    async fn first_matching_returns_a_mac_match() {
        let target = fake(
            1,
            Some("MeshCore-Node"),
            [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
        );

        let matched = first_matching(vec![target], "AA:BB:CC:DD:EE:FF").await;

        assert_eq!(matched.unwrap().n, 1);
    }

    #[tokio::test]
    async fn first_matching_tells_two_peripherals_with_one_name_apart_by_id() {
        let first = fake(1, Some("MeshCore-Node"), [0; 6]);
        let second = fake(2, Some("MeshCore-Node"), [0; 6]);

        let matched = first_matching(vec![first, second], "id-2").await;

        assert_eq!(matched.unwrap().n, 2);
    }

    #[tokio::test]
    async fn first_matching_skips_a_peripheral_without_properties() {
        let no_props = FakePeripheral { n: 1, props: None };
        let target = fake(2, Some("MeshCore-Node"), [3, 3, 3, 3, 3, 3]);

        let matched = first_matching(vec![no_props, target], "MeshCore-Node").await;

        assert_eq!(matched.unwrap().n, 2);
    }

    #[tokio::test]
    async fn first_matching_returns_none_when_nothing_matches() {
        let other = fake(1, Some("MeshCore-Other"), [1, 1, 1, 1, 1, 1]);

        assert!(first_matching(vec![other], "MeshCore-Node").await.is_none());
        assert!(
            first_matching(Vec::<FakePeripheral>::new(), "MeshCore-Node")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn scan_timeout_gives_up_when_the_window_elapses() {
        let found = scan_timeout(Duration::from_millis(10), futures::future::pending::<()>()).await;

        assert!(found.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn scan_timeout_holds_for_a_first_advert_late_in_the_window() {
        // The slowest first advert measured was 2.761 s: past the 2 s window
        // this scan window replaces, within the 6 s one
        let first_advert = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            "the peripheral"
        };

        let found = scan_timeout(PERIPHERAL_SCAN_TIMEOUT, first_advert).await;

        assert_eq!(found.unwrap(), "the peripheral");
    }
}
