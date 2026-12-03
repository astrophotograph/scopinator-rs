//! An INDI camera through the neutral `Camera` trait, against a scripted
//! server.
#![cfg(feature = "indi")]

#[path = "../../scopinator-indi/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeIndi, describe, member};
use scopinator::backend::indi::IndiCamera;
use scopinator::{Camera, Device, ScopinatorError, WaitOptions, wait_for_image};
use scopinator_indi::protocol::property::PropertyState;
use scopinator_indi::{IndiClient, IndiClientConfig, IndiDevice};
use scopinator_types::{
    BayerPattern, CameraState, DeviceId, DeviceKind, ExposureSettings, FrameType, PixelFormat, Roi,
    SensorType,
};

const CAMERA: &str = "Camera";

/// A number vector: members as name, value, minimum and maximum.
fn numbers(name: &str, perm: &str, members: &[(&str, f64, f64, f64)]) -> String {
    let members: String = members
        .iter()
        .map(|(member, value, min, max)| {
            format!(
                r#"<defNumber name="{member}" format="%g" min="{min}" max="{max}" step="0">{value}</defNumber>"#
            )
        })
        .collect();
    format!(
        r#"<defNumberVector device="{CAMERA}" name="{name}" state="Idle" perm="{perm}">{members}</defNumberVector>"#
    )
}

fn switches(name: &str, rule: &str, members: &[(&str, bool)]) -> String {
    let members: String = members
        .iter()
        .map(|(member, on)| {
            format!(
                r#"<defSwitch name="{member}">{}</defSwitch>"#,
                if *on { "On" } else { "Off" }
            )
        })
        .collect();
    format!(
        r#"<defSwitchVector device="{CAMERA}" name="{name}" state="Idle" perm="rw" rule="{rule}">{members}</defSwitchVector>"#
    )
}

const CONNECTED: &str = r#"<setSwitchVector device="Camera" name="CONNECTION" state="Ok"><oneSwitch name="CONNECT">On</oneSwitch><oneSwitch name="DISCONNECT">Off</oneSwitch></setSwitchVector>"#;

/// The exposure as the driver sends it again: the seconds left.
fn exposure(state: &str, left: f64, message: &str) -> String {
    let message = if message.is_empty() {
        String::new()
    } else {
        format!(r#" message="{message}""#)
    };
    format!(
        r#"<setNumberVector device="{CAMERA}" name="CCD_EXPOSURE" state="{state}"{message}><oneNumber name="CCD_EXPOSURE_VALUE">{left}</oneNumber></setNumberVector>"#
    )
}

/// A 1280x1024 colour camera with its own gain and offset, a cooler and
/// everything else, without the properties named in `without`, and with
/// `extra` definitions.
fn define_camera(fake: &FakeIndi, without: &[&str], extra: &[String]) {
    let definitions = [
        (
            "CONNECTION",
            switches(
                "CONNECTION",
                "OneOfMany",
                &[("CONNECT", false), ("DISCONNECT", true)],
            ),
        ),
        (
            "DRIVER_INFO",
            format!(
                r#"<defTextVector device="{CAMERA}" name="DRIVER_INFO" state="Idle" perm="ro"><defText name="DRIVER_NAME">CCD Simulator</defText><defText name="DRIVER_VERSION">1.0</defText><defText name="DRIVER_INTERFACE">2</defText></defTextVector>"#
            ),
        ),
        (
            "CCD_EXPOSURE",
            numbers(
                "CCD_EXPOSURE",
                "rw",
                &[("CCD_EXPOSURE_VALUE", 1.0, 0.01, 3600.0)],
            ),
        ),
        (
            "CCD_ABORT_EXPOSURE",
            switches("CCD_ABORT_EXPOSURE", "AtMostOne", &[("ABORT", false)]),
        ),
        (
            "CCD_FRAME",
            numbers(
                "CCD_FRAME",
                "rw",
                &[
                    ("X", 0.0, 0.0, 1279.0),
                    ("Y", 0.0, 0.0, 1023.0),
                    ("WIDTH", 1280.0, 1.0, 1280.0),
                    ("HEIGHT", 1024.0, 1.0, 1024.0),
                ],
            ),
        ),
        (
            "CCD_BINNING",
            numbers(
                "CCD_BINNING",
                "rw",
                &[("HOR_BIN", 1.0, 1.0, 4.0), ("VER_BIN", 1.0, 1.0, 4.0)],
            ),
        ),
        (
            "CCD_INFO",
            numbers(
                "CCD_INFO",
                "ro",
                &[
                    ("CCD_MAX_X", 1280.0, 1.0, 16000.0),
                    ("CCD_MAX_Y", 1024.0, 1.0, 16000.0),
                    ("CCD_PIXEL_SIZE", 5.2, 1.0, 40.0),
                    ("CCD_PIXEL_SIZE_X", 5.2, 1.0, 40.0),
                    ("CCD_PIXEL_SIZE_Y", 5.2, 1.0, 40.0),
                    ("CCD_BITSPERPIXEL", 16.0, 8.0, 64.0),
                ],
            ),
        ),
        (
            "CCD_FRAME_TYPE",
            switches(
                "CCD_FRAME_TYPE",
                "OneOfMany",
                &[
                    ("FRAME_LIGHT", true),
                    ("FRAME_BIAS", false),
                    ("FRAME_DARK", false),
                    ("FRAME_FLAT", false),
                ],
            ),
        ),
        (
            "CCD_TEMPERATURE",
            numbers(
                "CCD_TEMPERATURE",
                "rw",
                &[("CCD_TEMPERATURE_VALUE", -9.5, -50.0, 50.0)],
            ),
        ),
        (
            "CCD_COOLER",
            switches(
                "CCD_COOLER",
                "OneOfMany",
                &[("COOLER_ON", true), ("COOLER_OFF", false)],
            ),
        ),
        (
            "CCD_COOLER_POWER",
            numbers(
                "CCD_COOLER_POWER",
                "ro",
                &[("CCD_COOLER_VALUE", 42.0, 0.0, 100.0)],
            ),
        ),
        (
            "CCD_GAIN",
            numbers("CCD_GAIN", "rw", &[("GAIN", 90.0, 0.0, 300.0)]),
        ),
        (
            "CCD_OFFSET",
            numbers("CCD_OFFSET", "rw", &[("OFFSET", 10.0, 0.0, 255.0)]),
        ),
        (
            "CCD_CFA",
            format!(
                r#"<defTextVector device="{CAMERA}" name="CCD_CFA" state="Idle" perm="ro"><defText name="CFA_OFFSET_X">0</defText><defText name="CFA_OFFSET_Y">0</defText><defText name="CFA_TYPE">RGGB</defText></defTextVector>"#
            ),
        ),
        (
            "CCD1",
            format!(
                r#"<defBLOBVector device="{CAMERA}" name="CCD1" state="Idle" perm="ro"><defBLOB name="CCD1" label="Image"/></defBLOBVector>"#
            ),
        ),
    ];
    for (name, definition) in definitions {
        if !without.contains(&name) {
            fake.define(&definition);
        }
    }
    for definition in extra {
        fake.define(definition);
    }
    fake.on_new(CAMERA, "CONNECTION", CONNECTED);
    fake.on_new(CAMERA, "CCD_EXPOSURE", &exposure("Busy", 2.0, ""));
}

async fn camera_with(
    without: &[&str],
    extra: &[String],
) -> (FakeIndi, Arc<IndiClient>, IndiCamera) {
    let fake = FakeIndi::start().await;
    define_camera(&fake, without, extra);
    let client = Arc::new(
        IndiClient::connect(fake.addr, IndiClientConfig::default())
            .await
            .expect("connect"),
    );
    let backend_id = DeviceId::new(format!("indi:127.0.0.1:{}", fake.addr.port()));
    let camera = IndiCamera::new(IndiDevice::new(Arc::clone(&client), CAMERA), &backend_id);
    camera.connect().await.expect("the camera connects");
    (fake, client, camera)
}

async fn camera() -> (FakeIndi, Arc<IndiClient>, IndiCamera) {
    camera_with(&[], &[]).await
}

/// Wait until the fake has received `count` requests for `property`.
async fn requests(fake: &FakeIndi, property: &str, count: usize) -> Vec<String> {
    for _ in 0..400 {
        let got = fake.received_new(CAMERA, property);
        if got.len() >= count {
            assert_eq!(
                got.len(),
                count,
                "more requests for {property} than expected"
            );
            return got;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "{count} requests for {property} never came: {:?}",
        fake.received_new(CAMERA, property)
    );
}

/// Every property a request was received for, in order, but `CONNECTION`.
fn requested(fake: &FakeIndi) -> Vec<String> {
    fake.received()
        .iter()
        .filter_map(|element| {
            let (name, attributes) = describe(element);
            let property = attributes.get("name")?.clone();
            (name.starts_with("new") && property != "CONNECTION").then_some(property)
        })
        .collect()
}

async fn exposure_is(client: &IndiClient, state: PropertyState) {
    client
        .wait_for(CAMERA, "CCD_EXPOSURE", Duration::from_secs(2), |p| {
            p.state == state
        })
        .await
        .expect("the state arrives");
}

fn number(request: &str, name: &str) -> f64 {
    member(request, "oneNumber", name)
        .unwrap_or_else(|| panic!("no {name} in {request}"))
        .parse()
        .unwrap()
}

/// Standard base64, wrapped at 72 columns as `indiserver` wraps it.
fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if index <= chunk.len() {
                out.push(ALPHABET[((n >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out.as_bytes()
        .chunks(72)
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

fn blob_message(format: &str, data: &[u8]) -> String {
    format!(
        "<setBLOBVector device=\"{CAMERA}\" name=\"CCD1\" state=\"Ok\">\n<oneBLOB name=\"CCD1\" size=\"{}\" format=\"{format}\">\n{}\n</oneBLOB>\n</setBLOBVector>\n",
        data.len(),
        base64(data)
    )
}

/// A FITS file of `width` by `height` in `planes` planes; `samples` are the
/// values in file order (all of the first plane, then the next).
fn fits_file(
    width: usize,
    height: usize,
    planes: usize,
    bits: usize,
    extra: &[(&str, &str)],
    samples: &[u16],
) -> Vec<u8> {
    assert_eq!(samples.len(), width * height * planes);
    let (width, height, planes_text) = (width.to_string(), height.to_string(), planes.to_string());
    let bits_text = bits.to_string();
    let mut cards = vec![
        ("SIMPLE", "T"),
        ("BITPIX", bits_text.as_str()),
        ("NAXIS", if planes == 1 { "2" } else { "3" }),
        ("NAXIS1", width.as_str()),
        ("NAXIS2", height.as_str()),
    ];
    if planes > 1 {
        cards.push(("NAXIS3", planes_text.as_str()));
    }
    if bits == 16 {
        cards.push(("BZERO", "32768"));
        cards.push(("BSCALE", "1"));
    }
    cards.extend_from_slice(extra);
    let mut bytes = Vec::new();
    for (keyword, value) in cards {
        let card = format!("{keyword:<8}= {value:>20}");
        bytes.extend_from_slice(format!("{card:<80}").as_bytes());
    }
    bytes.extend_from_slice(format!("{:<80}", "END").as_bytes());
    bytes.resize(2880, b' ');
    for sample in samples {
        if bits == 16 {
            bytes.extend_from_slice(&((i32::from(*sample) - 32768) as i16).to_be_bytes());
        } else {
            bytes.push(u8::try_from(*sample).unwrap());
        }
    }
    bytes.resize(bytes.len().div_ceil(2880) * 2880, 0);
    bytes
}

fn sample16(data: &[u8], index: usize) -> u16 {
    u16::from_le_bytes([data[index * 2], data[index * 2 + 1]])
}

#[tokio::test]
async fn the_camera_says_what_its_driver_has_defined() {
    let (fake, _client, camera) = camera().await;
    assert_eq!(
        camera.id().to_string(),
        format!("indi:127.0.0.1:{}:camera:Camera", fake.addr.port())
    );
    let info = camera.info();
    assert_eq!(info.kind, DeviceKind::Camera);
    assert_eq!(info.driver.as_deref(), Some("CCD Simulator 1.0"));
    assert!(camera.is_connected());

    let caps = Camera::capabilities(&camera);
    assert!(caps.can_expose && caps.can_abort_exposure && !caps.can_stream);
    assert_eq!((caps.max_width, caps.max_height), (Some(1280), Some(1024)));
    assert_eq!(
        (caps.pixel_size_x_um, caps.pixel_size_y_um),
        (Some(5.2), Some(5.2))
    );
    assert_eq!(caps.bit_depth, Some(16));
    assert_eq!(
        caps.sensor_type,
        Some(SensorType::Bayer(BayerPattern::Rggb))
    );
    assert_eq!(caps.gain_range, Some((0, 300)));
    assert_eq!(caps.offset_range, Some((0, 255)));
    assert_eq!(caps.exposure_range_s, Some((0.01, 3600.0)));
    assert_eq!(caps.max_bin, Some(4));
    assert!(caps.can_set_roi && caps.has_cooler && caps.can_set_temperature);

    // The images were asked for.
    for _ in 0..200 {
        if fake.count("enableBLOB") == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(fake.count("enableBLOB"), 1);

    let status = camera.get_camera_status().await.unwrap();
    assert_eq!(status.state, CameraState::Idle);
    assert_eq!(status.temperature, Some(-9.5));
    assert_eq!(status.cooler_on, Some(true));
    assert_eq!(status.cooler_power, Some(42.0));
    assert_eq!(status.gain, Some(90));
    assert_eq!(camera.cooler_power().await.unwrap(), 42.0);
}

#[tokio::test]
async fn gain_among_the_controls_is_found_and_a_camera_without_gain_has_none() {
    let controls = numbers(
        "CCD_CONTROLS",
        "rw",
        &[
            ("Gain", 120.0, 0.0, 570.0),
            ("Offset", 30.0, 0.0, 100.0),
            ("USBTraffic", 40.0, 0.0, 100.0),
        ],
    );
    let (fake, _client, grouped) = camera_with(
        &["CCD_GAIN", "CCD_OFFSET", "CCD_CFA", "CCD_COOLER"],
        &[controls],
    )
    .await;
    let caps = Camera::capabilities(&grouped);
    assert_eq!(caps.gain_range, Some((0, 570)));
    assert_eq!(caps.offset_range, Some((0, 100)));
    // No `CCD_CFA`: not a colour camera. No cooler either.
    assert_eq!(caps.sensor_type, Some(SensorType::Mono));
    assert!(!caps.has_cooler);
    assert_eq!(grouped.get_camera_status().await.unwrap().gain, Some(120));
    assert_eq!(grouped.get_camera_status().await.unwrap().cooler_on, None);
    assert!(
        grouped
            .set_cooler(true)
            .await
            .unwrap_err()
            .is_not_supported()
    );

    // Gain is written where the driver keeps it, and only gain.
    grouped
        .start_exposure(&ExposureSettings::new(1.0).with_gain(200))
        .await
        .unwrap();
    let sent = requests(&fake, "CCD_CONTROLS", 1).await;
    assert_eq!(number(&sent[0], "Gain"), 200.0);
    assert!(member(&sent[0], "oneNumber", "Offset").is_none());

    let (fake, _client, plain) =
        camera_with(&["CCD_GAIN", "CCD_OFFSET", "CCD_COOLER_POWER"], &[]).await;
    let caps = Camera::capabilities(&plain);
    assert_eq!((caps.gain_range, caps.offset_range), (None, None));
    assert_eq!(plain.get_camera_status().await.unwrap().gain, None);
    assert!(plain.cooler_power().await.unwrap_err().is_not_supported());
    let error = plain
        .start_exposure(&ExposureSettings::new(1.0).with_gain(10))
        .await
        .expect_err("no gain to set");
    assert!(error.is_not_supported(), "{error}");
    assert!(requested(&fake).is_empty());
}

#[tokio::test]
async fn an_exposure_sends_binning_then_the_frame_then_the_duration_and_only_what_changed() {
    let (fake, client, camera) = camera().await;
    let settings = ExposureSettings::new(2.0)
        .with_binning(2)
        .with_roi(Roi::new(100, 200, 400, 300).unwrap());
    camera.start_exposure(&settings).await.unwrap();

    let binning = requests(&fake, "CCD_BINNING", 1).await;
    assert_eq!(number(&binning[0], "HOR_BIN"), 2.0);
    assert_eq!(number(&binning[0], "VER_BIN"), 2.0);
    // The region in unbinned pixels, as it was given.
    let frame = requests(&fake, "CCD_FRAME", 1).await;
    assert_eq!(
        ["X", "Y", "WIDTH", "HEIGHT"].map(|name| number(&frame[0], name)),
        [100.0, 200.0, 400.0, 300.0]
    );
    let exposure_sent = requests(&fake, "CCD_EXPOSURE", 1).await;
    assert_eq!(number(&exposure_sent[0], "CCD_EXPOSURE_VALUE"), 2.0);
    // A light frame, no gain, no offset: none of those were touched.
    assert_eq!(
        requested(&fake),
        ["CCD_BINNING", "CCD_FRAME", "CCD_EXPOSURE"]
    );

    // The driver takes the settings; the same exposure again sends only
    // the duration.
    fake.send(&format!(
        r#"<setNumberVector device="{CAMERA}" name="CCD_BINNING" state="Ok"><oneNumber name="HOR_BIN">2</oneNumber><oneNumber name="VER_BIN">2</oneNumber></setNumberVector>"#
    ));
    fake.send(&format!(
        r#"<setNumberVector device="{CAMERA}" name="CCD_FRAME" state="Ok"><oneNumber name="X">100</oneNumber><oneNumber name="Y">200</oneNumber><oneNumber name="WIDTH">400</oneNumber><oneNumber name="HEIGHT">300</oneNumber></setNumberVector>"#
    ));
    client
        .wait_for(CAMERA, "CCD_FRAME", Duration::from_secs(2), |p| {
            p.number("WIDTH") == Some(400.0)
        })
        .await
        .unwrap();
    camera.start_exposure(&settings).await.unwrap();
    requests(&fake, "CCD_EXPOSURE", 2).await;
    assert_eq!(
        requested(&fake),
        ["CCD_BINNING", "CCD_FRAME", "CCD_EXPOSURE", "CCD_EXPOSURE"]
    );

    // A dark frame with a gain and an offset: those three, then the
    // duration. No region asked for: the whole sensor again.
    camera
        .start_exposure(
            &ExposureSettings::new(5.0)
                .with_binning(2)
                .with_gain(150)
                .with_offset(20)
                .with_frame_type(FrameType::Dark),
        )
        .await
        .unwrap();
    let frame = requests(&fake, "CCD_FRAME", 2).await;
    assert_eq!(
        ["X", "Y", "WIDTH", "HEIGHT"].map(|name| number(&frame[1], name)),
        [0.0, 0.0, 1280.0, 1024.0]
    );
    let kind = requests(&fake, "CCD_FRAME_TYPE", 1).await;
    assert_eq!(
        member(&kind[0], "oneSwitch", "FRAME_DARK").as_deref(),
        Some("On")
    );
    assert_eq!(
        member(&kind[0], "oneSwitch", "FRAME_LIGHT").as_deref(),
        Some("Off")
    );
    assert_eq!(
        number(&requests(&fake, "CCD_GAIN", 1).await[0], "GAIN"),
        150.0
    );
    assert_eq!(
        number(&requests(&fake, "CCD_OFFSET", 1).await[0], "OFFSET"),
        20.0
    );
    requests(&fake, "CCD_EXPOSURE", 3).await;
    assert_eq!(
        requested(&fake)[4..],
        [
            "CCD_FRAME",
            "CCD_FRAME_TYPE",
            "CCD_GAIN",
            "CCD_OFFSET",
            "CCD_EXPOSURE"
        ]
    );
}

#[tokio::test]
async fn an_exposure_is_busy_then_delivers_a_bayer_image_that_is_taken_once() {
    let (fake, client, camera) = camera().await;
    assert!(!camera.is_exposing().await.unwrap());
    assert!(!camera.image_ready().await.unwrap());
    assert!(matches!(
        camera.get_image().await,
        Err(ScopinatorError::InvalidState(_))
    ));

    camera
        .start_exposure(&ExposureSettings::new(2.0).with_gain(120))
        .await
        .unwrap();
    assert!(camera.is_exposing().await.unwrap());
    assert!(!camera.image_ready().await.unwrap());
    assert_eq!(
        camera.get_camera_status().await.unwrap().state,
        CameraState::Exposing
    );

    // The exposure ends before its image is here.
    fake.send(&exposure("Ok", 0.0, ""));
    exposure_is(&client, PropertyState::Ok).await;
    assert!(camera.is_exposing().await.unwrap(), "the image is awaited");
    assert_eq!(
        camera.get_camera_status().await.unwrap().state,
        CameraState::Downloading
    );

    let values: [u16; 12] = [
        0, 1, 2, 3, 1000, 2000, 3000, 4000, 32767, 32768, 65534, 65535,
    ];
    let file = fits_file(
        4,
        3,
        1,
        16,
        &[
            ("BAYERPAT", "'GRBG    '"),
            ("EXPTIME", "2.0"),
            ("CCD-TEMP", "-9.5"),
        ],
        &values,
    );
    fake.send(&blob_message(".fits", &file));
    wait_for_image(&camera, WaitOptions::with_timeout(Duration::from_secs(3)))
        .await
        .unwrap();
    assert!(camera.image_ready().await.unwrap());
    assert!(!camera.is_exposing().await.unwrap());

    let image = camera.get_image().await.unwrap();
    assert_eq!((image.width, image.height), (4, 3));
    // The file's own word on its mosaic, not the driver's `CCD_CFA`.
    assert_eq!(image.format, PixelFormat::Bayer16(BayerPattern::Grbg));
    assert!(image.has_expected_len());
    for (index, value) in values.iter().enumerate() {
        assert_eq!(sample16(&image.data, index), *value, "pixel {index}");
    }
    assert_eq!(image.metadata.exposure_seconds, Some(2.0));
    assert_eq!(image.metadata.gain, Some(120));
    assert_eq!(image.metadata.sensor_temperature_c, Some(-9.5));
    assert!(image.metadata.timestamp.is_some());

    // Taken: there is none now.
    assert!(!camera.image_ready().await.unwrap());
    assert!(matches!(
        camera.get_image().await,
        Err(ScopinatorError::InvalidState(_))
    ));

    // An image nobody here asked for is not kept.
    fake.send(&blob_message(".fits", &file));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!camera.image_ready().await.unwrap());
}

#[tokio::test]
async fn three_planes_come_out_as_three_samples_a_pixel() {
    let (fake, _client, camera) = camera().await;
    camera
        .start_exposure(&ExposureSettings::new(1.0))
        .await
        .unwrap();
    // 2x2: red 1..4, green 11..14, blue 21..24, each plane row by row.
    let file = fits_file(
        2,
        2,
        3,
        16,
        &[],
        &[1, 2, 3, 4, 11, 12, 13, 14, 21, 22, 23, 24],
    );
    fake.send(&blob_message(".fits", &file));
    wait_for_image(&camera, WaitOptions::with_timeout(Duration::from_secs(3)))
        .await
        .unwrap();
    let image = camera.get_image().await.unwrap();
    assert_eq!(image.format, PixelFormat::Rgb16);
    assert_eq!((image.width, image.height), (2, 2));
    assert!(image.has_expected_len());
    let samples: Vec<u16> = (0..12).map(|index| sample16(&image.data, index)).collect();
    assert_eq!(samples, [1, 11, 21, 2, 12, 22, 3, 13, 23, 4, 14, 24]);

    // And eight bits, from a camera that says nothing of a mosaic there.
    camera
        .start_exposure(&ExposureSettings::new(1.0))
        .await
        .unwrap();
    let file = fits_file(2, 1, 3, 8, &[], &[1, 2, 11, 12, 21, 22]);
    fake.send(&blob_message(".fits", &file));
    wait_for_image(&camera, WaitOptions::with_timeout(Duration::from_secs(3)))
        .await
        .unwrap();
    let image = camera.get_image().await.unwrap();
    assert_eq!(image.format, PixelFormat::Rgb8);
    assert_eq!(&image.data[..], [1, 11, 21, 2, 12, 22]);
}

#[tokio::test]
async fn a_mono_file_from_a_colour_camera_takes_the_mosaic_the_driver_gave() {
    let (fake, _client, camera) = camera().await;
    camera
        .start_exposure(&ExposureSettings::new(1.0))
        .await
        .unwrap();
    // No BAYERPAT in the file; the driver's `CCD_CFA` says RGGB.
    fake.send(&blob_message(
        ".fits",
        &fits_file(2, 2, 1, 8, &[], &[5, 6, 7, 8]),
    ));
    wait_for_image(&camera, WaitOptions::with_timeout(Duration::from_secs(3)))
        .await
        .unwrap();
    let image = camera.get_image().await.unwrap();
    assert_eq!(image.format, PixelFormat::Bayer8(BayerPattern::Rggb));
    assert_eq!(&image.data[..], [5, 6, 7, 8]);

    // A file that is not FITS is an error that names what it is.
    camera
        .start_exposure(&ExposureSettings::new(1.0))
        .await
        .unwrap();
    fake.send(&blob_message(".jpg", &[0xff, 0xd8, 0xff]));
    wait_for_image(&camera, WaitOptions::with_timeout(Duration::from_secs(3)))
        .await
        .unwrap();
    let error = camera.get_image().await.unwrap_err();
    assert!(error.to_string().contains(".jpg"), "{error}");
}

#[tokio::test]
async fn settings_outside_what_the_camera_takes_are_refused_and_nothing_is_sent() {
    let (fake, _client, camera) = camera().await;
    for settings in [
        ExposureSettings::new(4000.0),
        ExposureSettings::new(0.001),
        ExposureSettings::new(1.0).with_gain(301),
        ExposureSettings::new(1.0).with_gain(-1),
        ExposureSettings::new(1.0).with_offset(256),
        ExposureSettings::new(1.0).with_binning(5),
        ExposureSettings::new(1.0).with_roi(Roi::new(1000, 0, 400, 300).unwrap()),
    ] {
        let error = camera
            .start_exposure(&settings)
            .await
            .expect_err("out of range");
        assert!(
            matches!(error, ScopinatorError::OutOfRange(_)),
            "{settings:?}: {error}"
        );
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(requested(&fake).is_empty(), "{:?}", requested(&fake));
    assert!(!camera.is_exposing().await.unwrap());
}

#[tokio::test]
async fn a_failed_exposure_is_told_once_and_an_abort_leaves_nothing_ready() {
    let (fake, client, camera) = camera().await;
    camera
        .start_exposure(&ExposureSettings::new(2.0))
        .await
        .unwrap();
    fake.send(&exposure("Alert", 0.0, "Exposure failed: shutter stuck"));
    exposure_is(&client, PropertyState::Alert).await;
    let error = camera.image_ready().await.expect_err("it failed");
    assert!(error.to_string().contains("shutter stuck"), "{error}");
    assert!(!camera.image_ready().await.unwrap());
    assert!(!camera.is_exposing().await.unwrap());
    assert_eq!(
        camera.get_camera_status().await.unwrap().state,
        CameraState::Error
    );

    // Refused outright: the error comes from the request itself.
    fake.on_new(
        CAMERA,
        "CCD_EXPOSURE",
        &exposure("Alert", 0.0, "Camera is busy"),
    );
    let error = camera
        .start_exposure(&ExposureSettings::new(2.0))
        .await
        .expect_err("refused");
    assert!(error.to_string().contains("Camera is busy"), "{error}");
    assert!(!camera.image_ready().await.unwrap());

    // Aborted: no image, and the one that still arrives is not kept.
    fake.on_new(CAMERA, "CCD_EXPOSURE", &exposure("Busy", 2.0, ""));
    camera
        .start_exposure(&ExposureSettings::new(2.0))
        .await
        .unwrap();
    assert!(camera.is_exposing().await.unwrap());
    camera.abort_exposure().await.unwrap();
    let abort = requests(&fake, "CCD_ABORT_EXPOSURE", 1).await;
    assert_eq!(
        member(&abort[0], "oneSwitch", "ABORT").as_deref(),
        Some("On")
    );
    fake.send(&exposure("Alert", 0.0, "Exposure aborted"));
    exposure_is(&client, PropertyState::Alert).await;
    fake.send(&blob_message(
        ".fits",
        &fits_file(2, 2, 1, 8, &[], &[1, 2, 3, 4]),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!camera.image_ready().await.unwrap());
    assert!(!camera.is_exposing().await.unwrap());
}

#[tokio::test]
async fn the_cooler_is_switched_and_given_a_temperature() {
    let (fake, _client, camera) = camera().await;
    camera.set_cooler(false).await.unwrap();
    let cooler = requests(&fake, "CCD_COOLER", 1).await;
    assert_eq!(
        member(&cooler[0], "oneSwitch", "COOLER_OFF").as_deref(),
        Some("On")
    );
    assert_eq!(
        member(&cooler[0], "oneSwitch", "COOLER_ON").as_deref(),
        Some("Off")
    );
    camera.set_target_temperature(-15.0).await.unwrap();
    let target = requests(&fake, "CCD_TEMPERATURE", 1).await;
    assert_eq!(number(&target[0], "CCD_TEMPERATURE_VALUE"), -15.0);
    // Colder than the driver takes.
    assert!(matches!(
        camera.set_target_temperature(-80.0).await,
        Err(ScopinatorError::OutOfRange(_))
    ));
}
