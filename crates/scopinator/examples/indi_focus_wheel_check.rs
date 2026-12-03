//! Move an INDI focuser and turn an INDI filter wheel through the neutral
//! traits and say what they did. **It moves both**: meant for
//! `indi_simulator_focus` and `indi_simulator_wheel`.
//!
//! ```text
//! cargo run -p scopinator --features indi --example indi_focus_wheel_check -- \
//!     127.0.0.1:7624 ["Focuser Simulator" ["Filter Simulator"]]
//! ```
//!
//! Each line that starts with `FAIL` is something that did not come out as
//! the traits promise; the exit status is the number of them.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use scopinator::backend::indi::{IndiFilterWheel, IndiFocuser};
use scopinator::types::DeviceId;
use scopinator::{
    Device, FilterWheel, Focuser, ScopinatorError, WaitOptions, wait_for_filter_wheel,
    wait_for_focuser,
};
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
    let focuser_name = args.next().unwrap_or("Focuser Simulator".into());
    let wheel_name = args.next().unwrap_or("Filter Simulator".into());
    let mut report = Report(0);
    let wait = WaitOptions::with_timeout(Duration::from_secs(60));

    let client = Arc::new(IndiClient::connect(addr, IndiClientConfig::default()).await?);
    let backend_id = DeviceId::new(format!("indi:{addr}"));

    let focuser = IndiFocuser::new(
        IndiDevice::new(Arc::clone(&client), focuser_name),
        &backend_id,
    );
    focuser.connect().await?;
    let caps = Focuser::capabilities(&focuser);
    println!("{:?}\n{caps:?}", focuser.info());
    let start = focuser.focuser_position().await?;
    println!("{start:?}");
    if caps.absolute {
        let top = caps.max_position.unwrap_or(start.position + 2000);
        let target = if start.position + 1000 <= top {
            start.position + 1000
        } else {
            start.position - 1000
        };
        focuser.move_to(target).await?;
        wait_for_focuser(&focuser, wait).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let position = focuser.focuser_position().await?.position;
        report.check(
            position == target,
            &format!("the focuser goes to {target} (it reads {position})"),
        );
        focuser.move_relative(-250).await?;
        wait_for_focuser(&focuser, wait).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let position = focuser.focuser_position().await?.position;
        report.check(
            position == target - 250,
            &format!("a move of -250 from there reads {position}"),
        );
        let refused = focuser.move_to(top.saturating_add(1)).await;
        report.check(
            matches!(refused, Err(ScopinatorError::OutOfRange(_))),
            &format!("a position past the travel is refused ({refused:?})"),
        );
        let refused = focuser.move_to(-1).await;
        report.check(
            matches!(refused, Err(ScopinatorError::OutOfRange(_))),
            "a negative position is refused",
        );
        focuser.move_to(start.position).await?;
        wait_for_focuser(&focuser, wait).await?;
    } else {
        focuser.move_relative(100).await?;
        wait_for_focuser(&focuser, wait).await?;
        focuser.move_relative(-100).await?;
        wait_for_focuser(&focuser, wait).await?;
        report.check(true, "a relative focuser moved out and back in");
    }
    let halted = focuser.halt().await;
    println!("halt: {halted:?}");
    focuser.disconnect().await?;

    let wheel = IndiFilterWheel::new(
        IndiDevice::new(Arc::clone(&client), wheel_name),
        &backend_id,
    );
    wheel.connect().await?;
    let slots = FilterWheel::capabilities(&wheel).slot_count;
    let names = wheel.get_filter_names().await?;
    println!("{:?}\n{slots} slots: {names:?}", wheel.info());
    report.check(
        names.len() == slots as usize && slots > 1,
        "one name for each slot",
    );
    let start = wheel.filter_position().await?;
    println!("starts at {start:?}");
    for position in [slots - 1, 0, 1] {
        wheel.set_filter_position(position).await?;
        wait_for_filter_wheel(&wheel, wait).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = wheel.filter_position().await?;
        report.check(
            now.as_ref().map(|filter| filter.position) == Some(position)
                && now.as_ref().and_then(|filter| filter.name.as_ref())
                    == names.get(position as usize),
            &format!("position {position} is reached and named ({now:?})"),
        );
    }
    let refused = wheel.set_filter_position(slots).await;
    report.check(
        matches!(refused, Err(ScopinatorError::OutOfRange(_))),
        &format!("position {slots} of {slots} is refused ({refused:?})"),
    );
    if let Some(start) = start {
        wheel.set_filter_position(start.position).await?;
        wait_for_filter_wheel(&wheel, wait).await?;
    }
    wheel.disconnect().await?;

    client.shutdown().await;
    println!("{} failed", report.0);
    Ok(std::process::ExitCode::from(report.0))
}
