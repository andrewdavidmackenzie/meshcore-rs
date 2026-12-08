//! Example showing how to connect to a MeshCore device via Bluetooth Low Energy (BLE)
//!
//! This example demonstrates connecting to a MeshCore device over BLE instead of serial.
//! It will connect to the first MeshCore radio found
//!
//! Usage:
//!   cargo run --example btle

use futures::StreamExt;
use meshcore_rs::MeshCore;
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    // Connect via BLE
    let radios = MeshCore::ble_discover(Duration::from_secs(4)).await?;

    if radios.is_empty() {
        eprintln!("No compatible meshcore radios found via BlueTooth Low Energy!");
        return Ok(());
    }

    let meshcore = MeshCore::ble_connect(radios.first().unwrap(), None).await?;

    println!("Connected via BLE!");

    // Send APPSTART to initialise connection and get device info
    // An application names itself here, and the radio logs what it is told.
    // `CARGO_BIN_NAME` is this example's own name, and would be yours.
    let self_info = meshcore
        .commands()
        .lock()
        .await
        .send_appstart_as(env!("CARGO_BIN_NAME"))
        .await?;
    println!("Connected to device: {}", self_info.name);
    println!("  Public key: {:02x?}", &self_info.public_key[..6]);
    println!("  TX power: {}", self_info.tx_power);
    println!(
        "  Location: {:.6}, {:.6}",
        self_info.adv_lat as f64 / 1_000_000.0,
        self_info.adv_lon as f64 / 1_000_000.0
    );

    // Get battery info
    let battery = meshcore.commands().lock().await.get_bat().await?;
    println!(
        "  Battery: {}mV ({:.2}V, {}%)",
        battery.battery_mv,
        battery.voltage(),
        battery.percentage()
    );

    // Get contacts (use longer timeout for BLE - contacts can take a while)
    println!("\nFetching contacts...");
    let contacts = meshcore
        .commands()
        .lock()
        .await
        .get_contacts_with_timeout(0, Duration::from_secs(30))
        .await?;
    println!("Found {} contacts:", contacts.len());

    for contact in &contacts {
        println!(
            "  - {} (prefix: {})",
            contact.adv_name,
            contact.prefix_hex()
        );
    }

    // Subscribe to incoming messages
    println!("\nStreaming events from the radio (press Ctrl+C to exit)...");

    let mut stream = meshcore.event_stream();
    while let Some(event) = stream.next().await {
        println!("Received: {:?}", event.event_type);
    }

    // Keep running until Ctrl+C
    tokio::signal::ctrl_c().await?;

    println!("\nDisconnecting...");
    meshcore.disconnect().await?;

    Ok(())
}
