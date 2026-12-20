//! The image connection against the fake ASIAIR.

mod common;

use std::io::Write;
use std::time::Duration;

use common::{FakeAir, ImageHeader, SERVER_CONNECTED, Service, eventually};
use scopinator_asiair::AsiairError;
use scopinator_asiair::connection::{ImageConfig, ImageConnection, LinkState};

const WAIT: Duration = Duration::from_secs(5);

fn archive(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, data) in members {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// A frame as the service would send it.
fn frame(header: ImageHeader, id: u64, payload: &[u8]) -> Vec<u8> {
    let mut bytes = header.encode(payload.len() as u32, id).to_vec();
    bytes.extend_from_slice(payload);
    bytes
}

#[tokio::test]
async fn a_zipped_image_comes_back_as_its_member() {
    let air = FakeAir::start().await;
    let pixels: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
    air.set_image(
        "get_current_img",
        ImageHeader::zip(100, 100),
        archive(&[("raw_data", &pixels)]),
    );
    let image = ImageConnection::connect(air.image_addr, ImageConfig::default())
        .await
        .unwrap();

    let got = image.current_image(WAIT).await.unwrap();
    assert_eq!(got.header.width, 100);
    assert_eq!(got.header.height, 100);
    assert_eq!(got.files.len(), 1);
    assert_eq!(got.files[0].name, "raw_data");
    assert_eq!(&got.files[0].data[..], &pixels[..]);

    // The request is the app's: id 0, no params, no marker.
    let received = air.received_method(Service::Image, "get_current_img");
    assert_eq!(received.len(), 1);
    assert_eq!(received[0]["id"], 0);
    assert!(received[0].get("params").is_none());
    image.shutdown().await;
}

#[tokio::test]
async fn the_same_frame_has_the_same_digest_and_another_frame_another() {
    let air = FakeAir::start().await;
    let first: Vec<u8> = (0..50_000u32).map(|i| (i * 31 % 251) as u8).collect();
    let second: Vec<u8> = (0..50_000u32).map(|i| (i * 37 % 251) as u8).collect();
    let image = ImageConnection::connect(air.image_addr, ImageConfig::default())
        .await
        .unwrap();

    air.set_image(
        "get_current_img",
        ImageHeader::zip(250, 200),
        archive(&[("raw_data", &first)]),
    );
    let a = image.current_image(WAIT).await.unwrap();
    let again = image.current_image(WAIT).await.unwrap();
    air.set_image(
        "get_current_img",
        ImageHeader::zip(250, 200),
        archive(&[("raw_data", &second)]),
    );
    let b = image.current_image(WAIT).await.unwrap();

    // The headers do not tell them apart; the contents do.
    assert_eq!(a.header, b.header.clone_with_size(a.header.size));
    assert_eq!(a.content_digest(), again.content_digest());
    assert_ne!(a.content_digest(), b.content_digest());
    image.shutdown().await;
}

/// The header but for the payload size, which two archives need not share.
trait WithSize {
    fn clone_with_size(&self, size: u32) -> Self;
}

impl WithSize for scopinator_zwo::frame::FrameHeader {
    fn clone_with_size(&self, size: u32) -> Self {
        let mut header = self.clone();
        header.size = size;
        header
    }
}

#[tokio::test]
async fn no_image_and_other_refusals_are_told_apart() {
    let air = FakeAir::start().await;
    air.set_image(
        "get_current_img",
        ImageHeader::error_text(),
        b"there is no image now".to_vec(),
    );
    let image = ImageConnection::connect(air.image_addr, ImageConfig::default())
        .await
        .unwrap();
    let error = image.current_image(WAIT).await.unwrap_err();
    assert!(matches!(error, AsiairError::NoImage), "{error:?}");

    air.set_image(
        "get_current_img",
        ImageHeader::error_text(),
        b"unknown mothod".to_vec(),
    );
    match image.current_image(WAIT).await.unwrap_err() {
        AsiairError::ImageRequest(text) => assert_eq!(text, "unknown mothod"),
        other => panic!("{other:?}"),
    }
    // Neither is a fault of the connection.
    assert_eq!(image.state(), LinkState::Ready);
    image.shutdown().await;
}

#[tokio::test]
async fn a_heartbeat_reply_before_the_image_is_skipped() {
    let air = FakeAir::start().await;
    // The fake says nothing by itself: the test sends both replies.
    air.on_silence(Service::Image, "get_current_img");
    let image = ImageConnection::connect(air.image_addr, ImageConfig::default())
        .await
        .unwrap();
    let request = tokio::spawn(async move {
        let got = image.current_image(WAIT).await;
        image.shutdown().await;
        got
    });
    eventually(|| {
        !air.received_method(Service::Image, "get_current_img")
            .is_empty()
    })
    .await;

    air.send_raw(
        Service::Image,
        frame(ImageHeader::text(), 1, SERVER_CONNECTED.as_bytes()),
    );
    air.send_raw(
        Service::Image,
        frame(
            ImageHeader::zip(4, 2),
            0,
            &archive(&[("raw_data", b"12345678")]),
        ),
    );

    let got = request.await.unwrap().unwrap();
    assert_eq!(got.files[0].name, "raw_data");
    assert_eq!(&got.files[0].data[..], b"12345678");
}

#[tokio::test]
async fn an_idle_connection_sends_the_heartbeat_and_stays_usable() {
    // In real time, as the fake is on real sockets.
    let air = FakeAir::start().await;
    air.set_image(
        "get_current_img",
        ImageHeader::zip(4, 2),
        archive(&[("raw_data", b"12345678")]),
    );
    let mut config = ImageConfig::default();
    config.heartbeat = Duration::from_millis(200);
    let image = ImageConnection::connect(air.image_addr, config)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(900)).await;
    let beats = air.received_method(Service::Image, "test_connection");
    assert!((3..=5).contains(&beats.len()), "{} heartbeats", beats.len());
    assert_eq!(beats[0]["id"], 1);

    // Their replies were thrown away, not kept for the next request.
    let got = image.current_image(WAIT).await.unwrap();
    assert_eq!(got.files[0].name, "raw_data");
    assert_eq!(image.state(), LinkState::Ready);
    image.shutdown().await;
}

#[tokio::test]
async fn the_default_heartbeat_is_inside_the_four_seconds() {
    assert!(ImageConfig::default().heartbeat < Duration::from_secs(4));
}

#[tokio::test]
async fn a_payload_over_the_limit_is_refused_and_the_connection_reopened() {
    let air = FakeAir::start().await;
    air.set_image(
        "get_current_img",
        ImageHeader::zip(100, 100),
        vec![0u8; 5_000],
    );
    let mut config = ImageConfig::default();
    config.max_payload = 1_000;
    let image = ImageConnection::connect(air.image_addr, config)
        .await
        .unwrap();
    let mut states = image.watch_state();

    // What is left on the socket is not a header: it cannot go on.
    let error = image.current_image(WAIT).await.unwrap_err();
    assert!(matches!(error, AsiairError::Disconnected), "{error:?}");

    air.set_image(
        "get_current_img",
        ImageHeader::zip(4, 2),
        archive(&[("raw_data", b"12345678")]),
    );
    tokio::time::timeout(WAIT, states.wait_for(|state| *state == LinkState::Ready))
        .await
        .expect("reopened")
        .unwrap();
    let got = image.current_image(WAIT).await.unwrap();
    assert_eq!(&got.files[0].data[..], b"12345678");
    image.shutdown().await;
}

#[tokio::test]
async fn a_request_that_times_out_closes_the_socket_so_a_late_reply_is_not_the_next_answer() {
    let air = FakeAir::start().await;
    air.on_silence(Service::Image, "get_current_img");
    let image = ImageConnection::connect(air.image_addr, ImageConfig::default())
        .await
        .unwrap();
    let mut states = image.watch_state();

    let error = image
        .current_image(Duration::from_millis(200))
        .await
        .unwrap_err();
    match error {
        AsiairError::Timeout { method, after } => {
            assert_eq!(method, "get_current_img");
            assert_eq!(after, Duration::from_millis(200));
        }
        other => panic!("{other:?}"),
    }

    // The old frame arrives late, on a socket nobody reads any more.
    air.send_raw(
        Service::Image,
        frame(ImageHeader::zip(4, 2), 0, &archive(&[("stale", b"old")])),
    );

    tokio::time::timeout(WAIT, states.wait_for(|state| *state == LinkState::Ready))
        .await
        .expect("reopened")
        .unwrap();
    eventually(|| air.connection_count(Service::Image) == 1).await;
    air.set_image(
        "get_current_img",
        ImageHeader::zip(4, 2),
        archive(&[("fresh", b"new")]),
    );
    // `set_image` takes the place of the silence only if silence is lifted.
    air.on(Service::Image, "get_current_img", serde_json::Value::Null);
    let got = image.current_image(WAIT).await.unwrap();
    assert_eq!(got.files[0].name, "fresh");
    image.shutdown().await;
}

#[tokio::test]
async fn a_dropped_connection_fails_the_request_in_flight_and_comes_back() {
    let air = FakeAir::start().await;
    air.on_silence(Service::Image, "get_current_img");
    let image = std::sync::Arc::new(
        ImageConnection::connect(air.image_addr, ImageConfig::default())
            .await
            .unwrap(),
    );
    let mut states = image.watch_state();
    let waiting = {
        let image = std::sync::Arc::clone(&image);
        tokio::spawn(async move { image.current_image(Duration::from_secs(30)).await })
    };
    eventually(|| {
        !air.received_method(Service::Image, "get_current_img")
            .is_empty()
    })
    .await;

    air.drop_connections(Service::Image);

    let failed = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("ends with the connection")
        .unwrap();
    assert!(
        matches!(failed, Err(AsiairError::Disconnected)),
        "{failed:?}"
    );
    tokio::time::timeout(WAIT, states.wait_for(|state| *state == LinkState::Ready))
        .await
        .expect("reopened")
        .unwrap();
    image.shutdown().await;
}

#[tokio::test]
async fn shutdown_leaves_no_open_socket() {
    let air = FakeAir::start().await;
    let image = ImageConnection::connect(air.image_addr, ImageConfig::default())
        .await
        .unwrap();
    eventually(|| air.connection_count(Service::Image) == 1).await;

    image.shutdown().await;

    assert_eq!(image.state(), LinkState::Closed);
    eventually(|| air.connection_count(Service::Image) == 0).await;
    let error = image.current_image(WAIT).await.unwrap_err();
    assert!(matches!(error, AsiairError::Disconnected), "{error:?}");
    image.shutdown().await;
}
