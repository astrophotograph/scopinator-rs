//! Print what an INDI server has, through the neutral traits. Nothing is
//! moved: the only thing written is `CONNECTION` on each device used.
//!
//! ```text
//! cargo run -p scopinator --features indi --example indi_info -- 127.0.0.1 [PORT]
//! ```
//!
//! The port defaults to 7624. With `--watch SECONDS` it then prints the
//! events the devices report for that long.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use scopinator::backend::indi::{IndiBackend, IndiConfig};
use scopinator::{Backend, UnifiedEventBus};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut host = Ipv4Addr::LOCALHOST;
    let mut port = 7624;
    let mut watch = None;
    let mut positional = 0;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--watch" {
            watch = Some(Duration::from_secs(
                args.next().ok_or("--watch takes seconds")?.parse()?,
            ));
        } else {
            match positional {
                0 => host = arg.parse()?,
                _ => port = arg.parse()?,
            }
            positional += 1;
        }
    }

    let bus = Arc::new(UnifiedEventBus::new(256));
    let mut events = bus.subscribe();
    let backend = IndiBackend::connect(host, port, IndiConfig::default(), bus).await?;
    println!("{} ({})", backend.id(), backend.kind());
    println!("devices on the server: {:?}", backend.client().devices());

    if let Some(mount) = backend.mount() {
        println!("\nmount   {:?}", mount.info());
        println!("        {:?}", mount.capabilities());
        println!("        {:?}", mount.get_mount_status().await?);
        println!("        site {:?}", mount.get_site().await.ok());
    }
    for camera in backend.cameras().await? {
        println!("\ncamera  {:?}", camera.info());
        println!("        {:?}", camera.capabilities());
        println!("        {:?}", camera.get_camera_status().await?);
    }
    if let Some(focuser) = backend.focuser() {
        println!("\nfocuser {:?}", focuser.info());
        println!("        {:?}", focuser.capabilities());
        println!("        {:?}", focuser.focuser_position().await?);
    }
    if let Some(wheel) = backend.filter_wheel() {
        println!("\nwheel   {:?}", wheel.info());
        println!("        {:?}", wheel.capabilities());
        println!("        {:?}", wheel.get_filter_names().await?);
        println!("        {:?}", wheel.filter_position().await?);
    }

    if let Some(duration) = watch {
        println!("\nevents for {duration:?}:");
        let deadline = tokio::time::Instant::now() + duration;
        while let Ok(Ok(event)) = tokio::time::timeout_at(deadline, events.recv()).await {
            println!(
                "  {:?} from {} {:?}",
                event.event_type,
                event
                    .source
                    .map_or_else(|| "the backend".to_string(), |id| id.to_string()),
                event.payload
            );
        }
    }
    backend.disconnect().await?;
    Ok(())
}
