//! The INDI backend against real INDI drivers.
//!
//! The other INDI tests run against a fake server written alongside the
//! client, so they share its misunderstandings. These run against
//! `indiserver` with its simulator drivers (`indi_simulator_telescope`,
//! `indi_simulator_ccd`, `indi_simulator_focus`, `indi_simulator_wheel`),
//! through the neutral traits only.
//!
//! They are ignored unless asked for, and need such a server at
//! `INDI_SIM_URL`. `tools/indi-sim.sh` (or `just indi-sim-test`) starts
//! one, runs these and stops it. Tested with INDI 1.9.9.
#![cfg(feature = "indi")]

use std::net::SocketAddrV4;
use std::sync::Arc;
use std::time::Duration;

use scopinator::backend::indi::{IndiBackend, IndiConfig};
use scopinator::{
    Backend, EventPayload, EventType, ScopinatorError, UnifiedEvent, UnifiedEventBus, WaitOptions,
    wait_for_filter_wheel, wait_for_focuser, wait_for_image, wait_for_park, wait_for_slew,
};
use scopinator_types::{
    Coordinates, DecDegrees, Epoch, ExposureSettings, MountAxis, PixelFormat, RaDegrees, Roi,
    SiteLocation, SlewState,
};
use tokio::sync::broadcast::Receiver;

/// Where the server is, from `INDI_SIM_URL` (`indi://127.0.0.1:7624`).
fn simulator() -> SocketAddrV4 {
    let url = std::env::var("INDI_SIM_URL")
        .expect("set INDI_SIM_URL to a running indiserver, e.g. indi://127.0.0.1:7624");
    url.trim_start_matches("indi://")
        .trim_end_matches('/')
        .parse()
        .unwrap_or_else(|e| panic!("INDI_SIM_URL `{url}` is not indi://<ipv4>:<port>: {e}"))
}

async fn connect() -> (IndiBackend, Receiver<UnifiedEvent>) {
    let address = simulator();
    let bus = Arc::new(UnifiedEventBus::new(1024));
    let events = bus.subscribe();
    let backend = IndiBackend::connect(*address.ip(), address.port(), IndiConfig::default(), bus)
        .await
        .expect("connect to the INDI server");
    (backend, events)
}

fn patient() -> WaitOptions {
    WaitOptions {
        poll_interval: Duration::from_millis(200),
        timeout: Duration::from_secs(120),
        settle: Duration::ZERO,
    }
}

/// Angle between two positions in the same system, in arcminutes.
fn separation_arcmin(a: Coordinates, b: Coordinates) -> f64 {
    let (ra1, dec1) = (
        a.ra.as_degrees().to_radians(),
        a.dec.as_degrees().to_radians(),
    );
    let (ra2, dec2) = (
        b.ra.as_degrees().to_radians(),
        b.dec.as_degrees().to_radians(),
    );
    let h = ((dec1 - dec2) / 2.0).sin().powi(2)
        + dec1.cos() * dec2.cos() * ((ra1 - ra2) / 2.0).sin().powi(2);
    (2.0 * h.sqrt().asin()).to_degrees() * 60.0
}

/// Every event already on the bus, plus those of the next half second.
async fn collect(events: &mut Receiver<UnifiedEvent>) -> Vec<UnifiedEvent> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while let Ok(Ok(event)) = tokio::time::timeout_at(deadline, events.recv()).await {
        seen.push(event);
    }
    seen
}

fn types(events: &[UnifiedEvent]) -> Vec<EventType> {
    events
        .iter()
        .map(|event| event.event_type.clone())
        .collect()
}

fn count(events: &[UnifiedEvent], wanted: &EventType) -> usize {
    events
        .iter()
        .filter(|event| &event.event_type == wanted)
        .count()
}

#[tokio::test]
#[ignore = "needs indiserver at INDI_SIM_URL; run tools/indi-sim.sh"]
async fn the_server_hands_out_a_mount_camera_focuser_and_filter_wheel() {
    let (backend, _events) = connect().await;
    assert_eq!(backend.kind(), "indi");

    let mount = backend.mount().expect("the server has a telescope");
    assert!(mount.is_connected());
    let caps = mount.capabilities();
    assert!(caps.can_slew && caps.can_sync && caps.can_park && caps.can_unpark);
    assert!(caps.can_move_axis && caps.can_track);
    assert_eq!(caps.equatorial_system, Epoch::JNow);
    println!("mount: {:?}\n  {caps:?}", mount.info());

    let cameras = backend.cameras().await.unwrap();
    assert_eq!(cameras.len(), 1);
    let camera_caps = cameras[0].capabilities();
    assert!(camera_caps.max_width.is_some() && camera_caps.max_height.is_some());
    assert!(camera_caps.can_expose && camera_caps.can_abort_exposure);
    println!("camera: {:?}\n  {camera_caps:?}", cameras[0].info());

    let focuser = backend.focuser().expect("the server has a focuser");
    assert!(focuser.capabilities().absolute);
    println!(
        "focuser: {:?}\n  {:?}",
        focuser.info(),
        focuser.capabilities()
    );
    // The CCD simulator has a filter wheel of its own; the wheel is the
    // driver that is only a wheel.
    let wheel = backend.filter_wheel().expect("the server has a wheel");
    assert!(wheel.capabilities().slot_count > 1);
    assert_ne!(
        wheel.info().name,
        cameras[0].info().name,
        "the camera's built-in wheel was chosen over the filter wheel driver"
    );
    println!("wheel: {:?}\n  {:?}", wheel.info(), wheel.capabilities());
}

#[tokio::test]
#[ignore = "needs indiserver at INDI_SIM_URL; run tools/indi-sim.sh"]
async fn the_mount_slews_syncs_moves_and_parks() {
    let (backend, mut events) = connect().await;
    let mount = backend.mount().unwrap();

    // Somewhere to be, and the right time: a mount works out the sky from
    // them. A west longitude, which INDI counts the other way round.
    mount
        .set_site(
            &SiteLocation::new(30.25, -97.5)
                .unwrap()
                .with_elevation(150.0),
        )
        .await
        .unwrap();
    mount.set_utc(chrono::Utc::now()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let site = mount.get_site().await.unwrap();
    assert!((site.longitude_deg() + 97.5).abs() < 1e-6, "{site:?}");
    assert!((site.latitude_deg() - 30.25).abs() < 1e-6, "{site:?}");
    let clock = mount.get_utc().await.unwrap();
    assert!(
        (clock - chrono::Utc::now()).num_seconds().abs() < 10,
        "{clock}"
    );

    if mount.is_parked().await.unwrap() {
        mount.unpark().await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(!mount.is_parked().await.unwrap());
    collect(&mut events).await;

    // A J2000 target near the pole side of the sky, up at any hour from
    // +30 degrees of latitude.
    let start = mount.get_coordinates().await.unwrap();
    assert_eq!(start.epoch, Epoch::JNow);
    let target = Coordinates::with_epoch(
        RaDegrees::from_hours((start.ra.as_hours() + 1.0).rem_euclid(24.0)).unwrap(),
        DecDegrees::new(60.0).unwrap(),
        Epoch::J2000,
    );
    let sent_at = std::time::Instant::now();
    mount.slew_to_coordinates(&target).await.unwrap();
    assert!(mount.is_slewing().await.unwrap(), "slewing once accepted");
    assert_eq!(
        mount.get_mount_status().await.unwrap().slew_state,
        SlewState::Slewing
    );
    wait_for_slew(mount.as_ref(), patient()).await.unwrap();
    let arrived = mount.get_coordinates().await.unwrap();
    let of_date = target.to_epoch(Epoch::JNow, chrono::Utc::now());
    let off = separation_arcmin(arrived, of_date);
    println!(
        "slew took {:.1} s; arrived {off:.3} arcmin from the target of date \
         (RA {:+.5} h, Dec {:+.5} deg)",
        sent_at.elapsed().as_secs_f64(),
        arrived.ra.as_hours() - of_date.ra.as_hours(),
        arrived.dec.as_degrees() - of_date.dec.as_degrees()
    );
    assert!(off < 1.0, "{off} arcmin from the target of date");
    // Not the J2000 numbers taken as of date: the mount is nearer the
    // translated position than the untranslated one. How far apart the two
    // are depends on the target's right ascension, which follows the hour
    // the test runs at: at +60 degrees in the 2020s, between 2.6 arcmin
    // (near 18 h) and 18 arcmin (near 6 h), so with the mount within 1 arcmin
    // of the first it is always farther from the second.
    let untranslated = separation_arcmin(
        arrived,
        Coordinates::with_epoch(target.ra, target.dec, Epoch::JNow),
    );
    assert!(
        untranslated > off,
        "{untranslated} arcmin from the untranslated position, {off} from the translated one"
    );
    assert!(mount.is_tracking().await.unwrap(), "tracking after a slew");
    assert_eq!(
        mount.get_mount_status().await.unwrap().slew_state,
        SlewState::Tracking
    );
    let seen = collect(&mut events).await;
    assert_eq!(
        count(&seen, &EventType::SlewStarted),
        1,
        "{:?}",
        types(&seen)
    );
    assert_eq!(
        count(&seen, &EventType::SlewCompleted),
        1,
        "{:?}",
        types(&seen)
    );
    let completed = seen
        .iter()
        .find(|event| event.event_type == EventType::SlewCompleted)
        .unwrap();
    assert_eq!(completed.source, Some(mount.id()));
    assert!(matches!(completed.payload, EventPayload::Coordinates(_)));

    // By hand: positive is east (more right ascension) and north.
    for (axis, what) in [
        (MountAxis::Primary, "right ascension"),
        (MountAxis::Secondary, "declination"),
    ] {
        let value = |at: &Coordinates| match axis {
            MountAxis::Primary => at.ra.as_hours(),
            _ => at.dec.as_degrees(),
        };
        let before = mount.get_coordinates().await.unwrap();
        mount.move_axis(axis, 0.5).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        mount.move_axis(axis, 0.0).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let after = mount.get_coordinates().await.unwrap();
        let gained = value(&after) - value(&before);
        println!("{what}: +0.5 for 2 s changed it by {gained:+.4}");
        assert!(gained > 0.0, "a positive speed decreased {what}: {gained}");

        mount.move_axis(axis, -0.5).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        mount.stop_motion().await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let back = mount.get_coordinates().await.unwrap();
        let lost = value(&back) - value(&after);
        assert!(lost < 0.0, "a negative speed increased {what}: {lost}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let later = mount.get_coordinates().await.unwrap();
        assert!(
            (value(&later) - value(&back)).abs() < 1e-3,
            "{what} still moves after stop_motion"
        );
    }

    // Told it points a degree south of where it thinks: it then says so,
    // and the next coordinates are a slew again.
    let here = mount.get_coordinates().await.unwrap();
    let told = Coordinates::with_epoch(
        here.ra,
        DecDegrees::new(here.dec.as_degrees() - 1.0).unwrap(),
        Epoch::JNow,
    );
    mount.sync_to_coordinates(&told).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let synced = mount.get_coordinates().await.unwrap();
    assert!(
        separation_arcmin(synced, told) < 1.0,
        "{synced:?} after a sync to {told:?}"
    );
    collect(&mut events).await;
    mount.slew_to_coordinates(&target).await.unwrap();
    assert!(mount.is_slewing().await.unwrap(), "a slew after a sync");
    wait_for_slew(mount.as_ref(), patient()).await.unwrap();

    mount.park().await.unwrap();
    wait_for_park(mount.as_ref(), patient()).await.unwrap();
    assert!(mount.is_parked().await.unwrap());
    assert_eq!(
        mount.get_mount_status().await.unwrap().slew_state,
        SlewState::Parked
    );
    let refused = mount.slew_to_coordinates(&target).await;
    assert!(
        matches!(refused, Err(ScopinatorError::Parked)),
        "{refused:?}"
    );
    let seen = collect(&mut events).await;
    assert_eq!(count(&seen, &EventType::Parked), 1, "{:?}", types(&seen));

    // Left as it was found.
    mount.unpark().await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!mount.is_parked().await.unwrap());
    let seen = collect(&mut events).await;
    assert_eq!(count(&seen, &EventType::Unparked), 1, "{:?}", types(&seen));
}

#[tokio::test]
#[ignore = "needs indiserver at INDI_SIM_URL; run tools/indi-sim.sh"]
async fn the_camera_takes_a_frame_and_a_binned_subframe() {
    let (backend, mut events) = connect().await;
    let camera = backend.cameras().await.unwrap().remove(0);
    let caps = camera.capabilities();
    let (width, height) = (caps.max_width.unwrap(), caps.max_height.unwrap());
    collect(&mut events).await;

    camera
        .start_exposure(&ExposureSettings::new(1.0))
        .await
        .unwrap();
    assert!(
        camera.is_exposing().await.unwrap(),
        "exposing once accepted"
    );
    assert!(!camera.image_ready().await.unwrap());
    wait_for_image(camera.as_ref(), patient()).await.unwrap();
    let image = camera.get_image().await.unwrap();
    assert_eq!((image.width, image.height), (width, height));
    assert_eq!(image.format, PixelFormat::Mono16);
    assert!(image.has_expected_len());
    assert!(
        image.data.iter().any(|byte| *byte != image.data[0]),
        "a blank image"
    );
    assert_eq!(image.metadata.exposure_seconds, Some(1.0));
    assert!(!camera.image_ready().await.unwrap(), "taken once");
    assert!(!camera.is_exposing().await.unwrap());
    let seen = collect(&mut events).await;
    for wanted in [
        EventType::ExposureStarted,
        EventType::ExposureCompleted,
        EventType::ImageReady,
    ] {
        assert_eq!(count(&seen, &wanted), 1, "{wanted:?} in {:?}", types(&seen));
    }
    assert!(seen.iter().all(|event| event.source == Some(camera.id())));

    // The region is in unbinned pixels; the image is in binned ones.
    camera
        .start_exposure(
            &ExposureSettings::new(0.5)
                .with_binning(2)
                .with_roi(Roi::new(100, 200, 400, 300).unwrap()),
        )
        .await
        .unwrap();
    wait_for_image(camera.as_ref(), patient()).await.unwrap();
    let image = camera.get_image().await.unwrap();
    assert_eq!((image.width, image.height), (200, 150));
    assert_eq!((image.metadata.bin_x, image.metadata.bin_y), (2, 2));

    // With nothing said of a region, the whole sensor again.
    camera
        .start_exposure(&ExposureSettings::new(0.5))
        .await
        .unwrap();
    wait_for_image(camera.as_ref(), patient()).await.unwrap();
    let image = camera.get_image().await.unwrap();
    assert_eq!((image.width, image.height), (width, height));

    // Aborted: over, with no image.
    camera
        .start_exposure(&ExposureSettings::new(30.0))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    camera.abort_exposure().await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!camera.is_exposing().await.unwrap());
    assert!(!camera.image_ready().await.unwrap());

    let refused = camera
        .start_exposure(&ExposureSettings::new(1.0).with_binning(64))
        .await;
    assert!(
        matches!(refused, Err(ScopinatorError::OutOfRange(_))),
        "{refused:?}"
    );
}

#[tokio::test]
#[ignore = "needs indiserver at INDI_SIM_URL; run tools/indi-sim.sh"]
async fn the_focuser_moves_and_the_wheel_turns() {
    let (backend, mut events) = connect().await;
    let focuser = backend.focuser().unwrap();
    let wheel = backend.filter_wheel().unwrap();
    collect(&mut events).await;

    let start = focuser.focuser_position().await.unwrap();
    let top = start
        .max_position
        .expect("the focuser says how far it goes");
    let target = if start.position + 1000 <= top {
        start.position + 1000
    } else {
        start.position - 1000
    };
    focuser.move_to(target).await.unwrap();
    wait_for_focuser(focuser.as_ref(), patient()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(focuser.focuser_position().await.unwrap().position, target);
    focuser.move_relative(-250).await.unwrap();
    wait_for_focuser(focuser.as_ref(), patient()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        focuser.focuser_position().await.unwrap().position,
        target - 250
    );
    for position in [-1, top.saturating_add(1)] {
        let refused = focuser.move_to(position).await;
        assert!(
            matches!(refused, Err(ScopinatorError::OutOfRange(_))),
            "{position}: {refused:?}"
        );
    }
    let seen = collect(&mut events).await;
    let moves: Vec<&UnifiedEvent> = seen
        .iter()
        .filter(|event| event.event_type == EventType::FocuserMoveCompleted)
        .collect();
    assert_eq!(moves.len(), 2, "{:?}", types(&seen));
    assert_eq!(moves[0].source, Some(focuser.id()));
    assert!(
        matches!(moves[1].payload, EventPayload::FocuserPosition(at) if at == target - 250),
        "{:?}",
        moves[1].payload
    );
    focuser.move_to(start.position).await.unwrap();
    wait_for_focuser(focuser.as_ref(), patient()).await.unwrap();
    collect(&mut events).await;

    let slots = wheel.capabilities().slot_count;
    let names = wheel.get_filter_names().await.unwrap();
    assert_eq!(names.len(), slots as usize);
    let first = wheel.filter_position().await.unwrap().expect("a position");
    let other = (first.position + 2) % slots;
    wheel.set_filter_position(other).await.unwrap();
    wait_for_filter_wheel(wheel.as_ref(), patient())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let now = wheel.filter_position().await.unwrap().expect("a position");
    assert_eq!(now.position, other);
    assert_eq!(now.name.as_ref(), names.get(other as usize));
    let refused = wheel.set_filter_position(slots).await;
    assert!(
        matches!(refused, Err(ScopinatorError::OutOfRange(_))),
        "{refused:?}"
    );
    let seen = collect(&mut events).await;
    let changes: Vec<&UnifiedEvent> = seen
        .iter()
        .filter(|event| event.event_type == EventType::FilterChanged)
        .collect();
    assert_eq!(changes.len(), 1, "{:?}", types(&seen));
    assert_eq!(changes[0].source, Some(wheel.id()));
    assert!(
        matches!(&changes[0].payload, EventPayload::FilterPosition { position, name }
            if *position == other && name.as_ref() == names.get(other as usize)),
        "{:?}",
        changes[0].payload
    );
    wheel.set_filter_position(first.position).await.unwrap();
    wait_for_filter_wheel(wheel.as_ref(), patient())
        .await
        .unwrap();
}
