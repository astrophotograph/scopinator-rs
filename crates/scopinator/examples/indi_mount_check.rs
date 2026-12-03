//! Drive an INDI telescope through the neutral `Mount` trait and say what
//! it did. **It moves the mount**: meant for `indi_simulator_telescope`.
//!
//! ```text
//! cargo run -p scopinator --features indi --example indi_mount_check -- \
//!     127.0.0.1:7624 ["Telescope Simulator"]
//! ```
//!
//! Each line that starts with `FAIL` is something that did not come out as
//! the trait promises; the exit status is the number of them.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use scopinator::backend::indi::IndiMount;
use scopinator::types::{
    Coordinates, DecDegrees, DeviceId, Epoch, MountAxis, RaDegrees, SiteLocation,
};
use scopinator::{Device, Mount, WaitOptions, wait_for_park, wait_for_slew};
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
    let name = args.next().unwrap_or("Telescope Simulator".into());
    let mut report = Report(0);

    let client = Arc::new(IndiClient::connect(addr, IndiClientConfig::default()).await?);
    let mount = IndiMount::new(
        IndiDevice::new(Arc::clone(&client), name),
        &DeviceId::new(format!("indi:{addr}")),
    );
    mount.connect().await?;
    println!("{:?}", mount.info());
    let capabilities = Mount::capabilities(&mount);
    println!("{capabilities:?}");
    report.check(capabilities.can_slew, "the mount can slew");

    if capabilities.can_set_site {
        mount
            .set_site(&SiteLocation::new(30.25, -97.5)?.with_elevation(150.0))
            .await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let site = mount.get_site().await?;
        println!("site {site:?}");
        report.check(
            (site.longitude_deg() + 97.5).abs() < 1e-6
                && (site.latitude_deg() - 30.25).abs() < 1e-6,
            "a west longitude comes back as it was set",
        );
    }
    if capabilities.can_set_time {
        let now = chrono::Utc::now();
        mount.set_utc(now).await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let clock = mount.get_utc().await?;
        report.check(
            (clock - now).num_seconds().abs() < 5,
            &format!("the clock reads what it was set to ({clock})"),
        );
    }

    if mount.is_parked().await? {
        mount.unpark().await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    report.check(!mount.is_parked().await?, "the mount is not parked");

    // A place that is up from the site and time just set, whatever the
    // hour: near the pole.
    let start = mount.get_coordinates().await?;
    println!("starts at {start:?}");
    let target = Coordinates::with_epoch(
        RaDegrees::from_hours((start.ra.as_hours() + 1.0).rem_euclid(24.0))?,
        DecDegrees::new(60.0)?,
        Epoch::J2000,
    );
    let options = WaitOptions::with_timeout(Duration::from_secs(120));
    mount.slew_to_coordinates(&target).await?;
    report.check(
        mount.is_slewing().await?,
        "slewing as soon as the slew is accepted",
    );
    wait_for_slew(&mount, options).await?;
    let arrived = mount
        .get_coordinates()
        .await?
        .to_epoch(Epoch::J2000, chrono::Utc::now());
    println!("asked for {target:?}\narrived at {arrived:?}");
    report.check(
        (arrived.dec.as_degrees() - 60.0).abs() < 0.05
            && (arrived.ra.as_hours() - target.ra.as_hours()).abs() < 0.01,
        "it arrives at the J2000 position it was sent to",
    );
    report.check(mount.is_tracking().await?, "it tracks after the slew");

    if capabilities.can_move_axis {
        for (axis, what) in [
            (MountAxis::Primary, "right ascension"),
            (MountAxis::Secondary, "declination"),
        ] {
            let value = |c: &Coordinates| match axis {
                MountAxis::Primary => c.ra.as_hours(),
                _ => c.dec.as_degrees(),
            };
            let before = mount.get_coordinates().await?;
            mount.move_axis(axis, 0.5).await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            mount.move_axis(axis, 0.0).await?;
            tokio::time::sleep(Duration::from_secs(1)).await;
            let after = mount.get_coordinates().await?;
            let change = value(&after) - value(&before);
            report.check(
                change > 0.0,
                &format!("a positive speed increases {what} (by {change:.4})"),
            );
            mount.move_axis(axis, -0.5).await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            mount.stop_motion().await?;
            tokio::time::sleep(Duration::from_secs(1)).await;
            let back = mount.get_coordinates().await?;
            let change = value(&back) - value(&after);
            report.check(
                change < 0.0,
                &format!("a negative speed decreases {what} (by {change:.4})"),
            );
            let still = mount.get_coordinates().await?;
            tokio::time::sleep(Duration::from_secs(1)).await;
            let later = mount.get_coordinates().await?;
            report.check(
                (value(&later) - value(&still)).abs() < 1e-3,
                &format!("stop_motion stops {what}"),
            );
        }
    }

    if capabilities.can_sync {
        let here = mount.get_coordinates().await?;
        let told = Coordinates::with_epoch(
            here.ra,
            DecDegrees::new(here.dec.as_degrees() - 1.0)?,
            Epoch::JNow,
        );
        mount.sync_to_coordinates(&told).await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let synced = mount.get_coordinates().await?;
        report.check(
            (synced.dec.as_degrees() - told.dec.as_degrees()).abs() < 0.05,
            &format!(
                "after a sync the mount reports what it was told ({:.3} for {:.3})",
                synced.dec.as_degrees(),
                told.dec.as_degrees()
            ),
        );
        // And the next coordinates are a slew again, not another sync.
        mount.slew_to_coordinates(&target).await?;
        report.check(
            mount.is_slewing().await?,
            "coordinates after a sync are a slew",
        );
        wait_for_slew(&mount, options).await?;
    }

    if capabilities.can_park {
        mount.park().await?;
        wait_for_park(&mount, options).await?;
        report.check(mount.is_parked().await?, "parked");
        let refused = mount.slew_to_coordinates(&target).await;
        report.check(
            matches!(refused, Err(scopinator::ScopinatorError::Parked)),
            &format!("a slew while parked is refused ({refused:?})"),
        );
        mount.unpark().await?;
    }
    println!("{:?}", mount.get_mount_status().await?);
    mount.disconnect().await?;
    client.shutdown().await;
    println!("{} failed", report.0);
    Ok(std::process::ExitCode::from(report.0))
}
