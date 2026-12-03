//! Take exposures with an INDI camera through the neutral `Camera` trait
//! and say what came back. Meant for `indi_simulator_ccd`.
//!
//! ```text
//! cargo run -p scopinator --features indi --example indi_camera_check -- \
//!     127.0.0.1:7624 ["CCD Simulator"]
//! ```
//!
//! Each line that starts with `FAIL` is something that did not come out as
//! the trait promises; the exit status is the number of them.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use scopinator::backend::indi::IndiCamera;
use scopinator::types::{DeviceId, ExposureSettings, Roi};
use scopinator::{Camera, Device, WaitOptions, wait_for_image};
use scopinator_indi::{IndiClient, IndiClientConfig, IndiDevice};

struct Report(u8);

impl Report {
    fn check(&mut self, ok: bool, what: &str) {
        if ok {
            println!("ok    {what}");
        } else {
            println!("FAIL  {what}");
            self.0 += 1;
        }
    }
}

#[tokio::main]
async fn main() -> Result<std::process::ExitCode, Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let addr: SocketAddr = args.next().unwrap_or("127.0.0.1:7624".into()).parse()?;
    let name = args.next().unwrap_or("CCD Simulator".into());
    let mut report = Report(0);

    let client = Arc::new(IndiClient::connect(addr, IndiClientConfig::default()).await?);
    let camera = IndiCamera::new(
        IndiDevice::new(Arc::clone(&client), name),
        &DeviceId::new(format!("indi:{addr}")),
    );
    camera.connect().await?;
    println!("{:?}", camera.info());
    let caps = Camera::capabilities(&camera);
    println!("{caps:?}");
    println!("{:?}", camera.get_camera_status().await?);
    let (Some(width), Some(height)) = (caps.max_width, caps.max_height) else {
        println!("FAIL  the camera does not say how large its sensor is");
        return Ok(std::process::ExitCode::from(1));
    };
    let wait = WaitOptions::with_timeout(Duration::from_secs(60));

    // The whole sensor.
    let started = Instant::now();
    camera.start_exposure(&ExposureSettings::new(1.0)).await?;
    report.check(
        camera.is_exposing().await?,
        "exposing as soon as the exposure is accepted",
    );
    report.check(!camera.image_ready().await?, "no image yet");
    wait_for_image(&camera, wait).await?;
    let image = camera.get_image().await?;
    println!(
        "{}x{} {:?} in {:.1} s, {:?}",
        image.width,
        image.height,
        image.format,
        started.elapsed().as_secs_f64(),
        image.metadata
    );
    report.check(
        (image.width, image.height) == (width, height),
        "a full frame is the size of the sensor",
    );
    report.check(image.has_expected_len(), "the data is as long as it says");
    report.check(
        image.data.iter().any(|byte| *byte != image.data[0]),
        "the image is not blank",
    );
    report.check(!camera.image_ready().await?, "taking the image leaves none");
    report.check(!camera.is_exposing().await?, "not exposing afterwards");

    // Binned, part of the sensor: the region is in unbinned pixels.
    camera
        .start_exposure(
            &ExposureSettings::new(0.5)
                .with_binning(2)
                .with_roi(Roi::new(100, 200, 400, 300)?),
        )
        .await?;
    wait_for_image(&camera, wait).await?;
    let image = camera.get_image().await?;
    report.check(
        (image.width, image.height) == (200, 150),
        &format!(
            "400x300 unbinned pixels binned 2x2 is 200x150 (got {}x{})",
            image.width, image.height
        ),
    );
    report.check(
        (image.metadata.bin_x, image.metadata.bin_y) == (2, 2),
        "the frame says how it was binned",
    );

    // And back to the whole sensor without being told the region.
    camera.start_exposure(&ExposureSettings::new(0.5)).await?;
    wait_for_image(&camera, wait).await?;
    let image = camera.get_image().await?;
    report.check(
        (image.width, image.height) == (width, height),
        &format!(
            "with no region the whole sensor is read again (got {}x{})",
            image.width, image.height
        ),
    );

    if caps.can_abort_exposure {
        camera.start_exposure(&ExposureSettings::new(20.0)).await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        camera.abort_exposure().await?;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let exposing = camera.is_exposing().await;
        let ready = camera.image_ready().await;
        report.check(
            matches!(exposing, Ok(false)) && matches!(ready, Ok(false)),
            &format!("an aborted exposure is over and leaves no image ({exposing:?}, {ready:?})"),
        );
    }

    let refused = camera
        .start_exposure(&ExposureSettings::new(1.0).with_binning(64))
        .await;
    report.check(
        matches!(refused, Err(scopinator::ScopinatorError::OutOfRange(_))),
        &format!("binning the camera does not have is out of range ({refused:?})"),
    );

    println!("{:?}", camera.get_camera_status().await?);
    camera.disconnect().await?;
    client.shutdown().await;
    println!("{} failed", report.0);
    Ok(std::process::ExitCode::from(report.0))
}
