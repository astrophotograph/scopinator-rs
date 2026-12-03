//! Read the telescope's own Wi-Fi network through
//! `SeestarClient::access_point`, and say how the password arrived.
//!
//! Firmware 9.75 and later send the password as a protected string
//! (`enc1`), readable only on a connection made with an interop key. The
//! password itself is not printed unless `--show` is given.
//!
//! ```text
//! SEESTAR_INTEROP_PEM=client.pem cargo run -p scopinator-seestar \
//!     --example probe_access_point -- 192.168.x.x [--show]
//! ```

use std::time::Duration;

use scopinator_seestar::{InteropKey, SeestarClient, SeestarConfig, rpc1};

type Err = Box<dyn std::error::Error>;

#[tokio::main]
async fn main() -> Result<(), Err> {
    let mut args = std::env::args().skip(1);
    let host = args
        .next()
        .ok_or("usage: probe_access_point <host> [--show]")?;
    let show = args.next().as_deref() == Some("--show");

    let interop_key = match std::env::var("SEESTAR_INTEROP_PEM") {
        Ok(path) => Some(InteropKey::from_pem(&std::fs::read_to_string(path)?)?),
        Err(_) => None,
    };
    let client = SeestarClient::connect_with_config(
        host.parse()?,
        SeestarConfig {
            interop_key,
            ..Default::default()
        },
    )
    .await?;
    client.wait_for_connection(Duration::from_secs(10)).await?;
    println!("verification: {:?}", client.verification());
    println!("messages encrypted: {}", client.is_encrypted());

    // What the telescope sends, before this crate reads it.
    let state = client
        .send_raw_and_validate(
            "get_device_state",
            Some(serde_json::json!({"keys": ["ap"]})),
        )
        .await?;
    match state.get("ap").and_then(|ap| ap.as_object()) {
        Some(ap) => {
            let names: Vec<&str> = ap.keys().map(String::as_str).collect();
            println!("ap members: {names:?}");
            match ap.get("passwd").and_then(|value| value.as_str()) {
                Some(token) if rpc1::is_field(token) => {
                    println!("passwd: protected string, {} characters", token.len());
                }
                Some(plain) => println!("passwd: plain, {} characters", plain.len()),
                None => println!("passwd: absent"),
            }
        }
        None => println!("no ap section"),
    }

    let outcome = client.access_point().await;
    client.shutdown().await;
    let ap = outcome?;
    println!("ssid: {}", ap.ssid);
    match &ap.password {
        Some(password) if show => println!("password: {password}"),
        Some(password) => println!("password: read, {} characters", password.len()),
        None => println!("password: not given"),
    }
    Ok(())
}
