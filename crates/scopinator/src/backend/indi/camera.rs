use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use scopinator_indi::protocol::message::Blob;
use scopinator_indi::protocol::property::PropertyState;
use scopinator_indi::protocol::xml::BlobMode;
use scopinator_indi::standard::ccd as names;
use scopinator_indi::{IndiDevice, IndiError, Property, fits};
use scopinator_types::{
    BayerPattern, CameraState, DeviceId, DeviceInfo, DeviceKind, ExposureSettings, FrameKind,
    FrameMetadata, FrameType, ImageData, PixelFormat, SensorType,
};

use super::{ANSWER_TIMEOUT, CONNECT_TIMEOUT, has_member, is_on, neutral, require, writable};
use crate::device::capabilities::CameraCapabilities;
use crate::device::status::{CameraStatus, DeviceStatus};
use crate::device::traits::{Camera, Device};
use crate::error::ScopinatorError;

/// An INDI CCD device as a neutral camera: single exposures with a
/// duration, gain, offset, binning and subframe, delivered as FITS.
///
/// What the camera can do follows from the properties its driver has
/// defined; [`capabilities`](Camera::capabilities) looks each time it is
/// asked.
///
/// The image comes to the client by itself when the exposure is over, as a
/// BLOB, and is kept here until [`get_image`](Camera::get_image) takes it.
/// The driver must be set to send its images to the client (INDI's upload
/// mode "Client" or "Both", the default): one that only saves them on its
/// own disk never delivers, and an exposure then never becomes ready.
pub struct IndiCamera {
    device: IndiDevice,
    id: DeviceId,
    frame: Arc<Mutex<Frame>>,
    /// The task that takes the camera's BLOBs as they arrive.
    listener: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// The exposure sent from here last, and what has come of it.
#[derive(Default)]
struct Frame {
    /// An exposure was started and has neither delivered nor failed.
    awaited: bool,
    /// The image that arrived for it, until it is taken.
    image: Option<Blob>,
    /// What it was started with.
    metadata: Option<FrameMetadata>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl IndiCamera {
    /// The camera `device` on the server whose backend id is `backend_id`
    /// (`indi:<host>:<port>`). Nothing is sent until
    /// [`connect`](Device::connect).
    pub fn new(device: IndiDevice, backend_id: &DeviceId) -> Self {
        let id = DeviceId::new(format!("{backend_id}:camera:{}", device.name()));
        Self {
            device,
            id,
            frame: Arc::new(Mutex::new(Frame::default())),
            listener: Mutex::new(None),
        }
    }

    /// The INDI device, for what the neutral trait does not cover.
    pub fn device(&self) -> &IndiDevice {
        &self.device
    }

    /// Keep whatever image the camera sends for an exposure that is
    /// awaited. Listening from the time of connecting, so that no camera is
    /// fast enough to deliver before anyone listens.
    fn listen(&self) {
        let mut listener = lock(&self.listener);
        if listener.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let mut blobs = self.device.client().blob_listener();
        let frame = Arc::clone(&self.frame);
        let name = self.device.name().to_string();
        *listener = Some(tokio::spawn(async move {
            loop {
                match blobs
                    .next(&name, names::CCD1, Duration::from_secs(3600))
                    .await
                {
                    Ok(blob) => {
                        let mut frame = lock(&frame);
                        // An image nobody asked for from here (another
                        // client's, or one that was aborted) is not kept.
                        if frame.awaited {
                            frame.awaited = false;
                            frame.image = Some(blob);
                        }
                    }
                    Err(IndiError::Timeout) => {}
                    Err(_) => break,
                }
            }
        }));
    }

    fn limits(&self, property: &str, member: &str) -> Option<(f64, f64)> {
        super::limits(&self.device, property, member)
    }

    /// Where the driver keeps `what` ("Gain" or "Offset"): in a property of
    /// its own, or among its `CCD_CONTROLS`.
    fn control(
        &self,
        own: (&'static str, &'static str),
        what: &str,
    ) -> Option<(&'static str, String)> {
        if has_member(&self.device, own.0, own.1) {
            return Some((own.0, own.1.to_string()));
        }
        let controls = self.device.property(names::CCD_CONTROLS)?;
        controls
            .members
            .iter()
            .find(|member| member.name.eq_ignore_ascii_case(what))
            .map(|member| (names::CCD_CONTROLS, member.name.clone()))
    }

    fn gain_control(&self) -> Option<(&'static str, String)> {
        self.control((names::CCD_GAIN, names::GAIN), "Gain")
    }

    fn offset_control(&self) -> Option<(&'static str, String)> {
        self.control((names::CCD_OFFSET, names::OFFSET), "Offset")
    }

    fn whole_range(&self, control: Option<(&'static str, String)>) -> Option<(i32, i32)> {
        let (property, member) = control?;
        let (low, high) = self.limits(property, &member)?;
        // Gains and offsets are small whole numbers.
        #[allow(clippy::cast_possible_truncation)]
        Some((low.ceil() as i32, high.floor() as i32))
    }

    /// The colour filter mosaic the driver describes in `CCD_CFA`.
    fn mosaic(&self) -> Option<BayerPattern> {
        let cfa = self.device.property(names::CCD_CFA)?;
        let offset = |member: &str| {
            cfa.text(member)
                .and_then(|text| text.trim().parse::<u32>().ok())
                .unwrap_or(0)
        };
        shifted(
            bayer_pattern(cfa.text(names::CFA_TYPE)?)?,
            offset(names::CFA_OFFSET_X),
            offset(names::CFA_OFFSET_Y),
        )
    }

    /// The failure of the awaited exposure, if the driver has reported one.
    /// It is told once.
    fn take_failure(&self, exposure: &Property) -> Option<ScopinatorError> {
        if exposure.state != PropertyState::Alert {
            return None;
        }
        let mut frame = lock(&self.frame);
        if !frame.awaited {
            return None;
        }
        frame.awaited = false;
        Some(ScopinatorError::Backend(format!(
            "the exposure failed: {}",
            exposure.message.as_deref().unwrap_or("no reason given")
        )))
    }

    /// Write the numbers of `property` that differ from what it has now.
    /// Nothing is sent when none does.
    async fn set_changed(
        &self,
        property: &str,
        wanted: &[(&str, f64)],
    ) -> Result<(), ScopinatorError> {
        let current = require(&self.device, property)?;
        if wanted.iter().all(|(member, value)| {
            current
                .number(member)
                .is_some_and(|now| (now - value).abs() < 1e-9)
        }) {
            return Ok(());
        }
        super::set_numbers(&self.device, property, wanted).await
    }
}

impl Drop for IndiCamera {
    fn drop(&mut self) {
        if let Some(task) = lock(&self.listener).take() {
            task.abort();
        }
    }
}

/// `RGGB` and its three relatives, as FITS and INDI spell them.
fn bayer_pattern(text: &str) -> Option<BayerPattern> {
    match text.trim().to_ascii_uppercase().as_str() {
        "RGGB" => Some(BayerPattern::Rggb),
        "GRBG" => Some(BayerPattern::Grbg),
        "GBRG" => Some(BayerPattern::Gbrg),
        "BGGR" => Some(BayerPattern::Bggr),
        _ => None,
    }
}

/// The mosaic as it reads from a first pixel that is (`x`, `y`) into
/// `pattern`: one column in swaps the columns, one row down swaps the rows.
fn shifted(pattern: BayerPattern, x: u32, y: u32) -> Option<BayerPattern> {
    let swap_columns = |pattern| match pattern {
        BayerPattern::Rggb => Some(BayerPattern::Grbg),
        BayerPattern::Grbg => Some(BayerPattern::Rggb),
        BayerPattern::Gbrg => Some(BayerPattern::Bggr),
        BayerPattern::Bggr => Some(BayerPattern::Gbrg),
        _ => None,
    };
    let swap_rows = |pattern| match pattern {
        BayerPattern::Rggb => Some(BayerPattern::Gbrg),
        BayerPattern::Gbrg => Some(BayerPattern::Rggb),
        BayerPattern::Grbg => Some(BayerPattern::Bggr),
        BayerPattern::Bggr => Some(BayerPattern::Grbg),
        _ => None,
    };
    let pattern = if x % 2 == 1 {
        swap_columns(pattern)?
    } else {
        pattern
    };
    if y % 2 == 1 {
        swap_rows(pattern)
    } else {
        Some(pattern)
    }
}

/// Check `value` against a range the camera reported, if it reported one.
fn in_range<T: PartialOrd + std::fmt::Display>(
    what: &str,
    value: T,
    range: Option<(T, T)>,
) -> Result<(), ScopinatorError> {
    match range {
        Some((low, high)) if value < low || value > high => Err(ScopinatorError::OutOfRange(
            format!("{what} {value} (the camera takes {low} to {high})"),
        )),
        _ => Ok(()),
    }
}

/// Three planes one after another (FITS) as three samples a pixel.
fn interleave(planes: &[u8], bytes_per_sample: usize) -> Vec<u8> {
    let plane = planes.len() / 3;
    let mut pixels = Vec::with_capacity(planes.len());
    for sample in 0..plane / bytes_per_sample {
        let at = sample * bytes_per_sample;
        for colour in 0..3 {
            let start = colour * plane + at;
            pixels.extend_from_slice(&planes[start..start + bytes_per_sample]);
        }
    }
    pixels
}

/// The image in a camera's BLOB.
fn image_from(blob: &Blob, sensor: Option<SensorType>) -> Result<ImageData, ScopinatorError> {
    if !blob.format.trim().eq_ignore_ascii_case(".fits") {
        return Err(ScopinatorError::Backend(format!(
            "the camera sent a {} file, and only .fits is read (a .z ending is INDI's \
             compression, which can be turned off in the driver)",
            blob.format
        )));
    }
    let image = fits::decode(&blob.data).map_err(neutral)?;
    // What the file says of its mosaic goes before what the driver said.
    let mosaic = image
        .bayer
        .as_deref()
        .and_then(bayer_pattern)
        .or(match sensor {
            Some(SensorType::Bayer(pattern)) => Some(pattern),
            _ => None,
        });
    let (format, pixels) = match (image.planes, image.bits_per_pixel, mosaic) {
        (1, 8, Some(pattern)) => (PixelFormat::Bayer8(pattern), image.pixels),
        (1, 8, None) => (PixelFormat::Mono8, image.pixels),
        (1, 16, Some(pattern)) => (PixelFormat::Bayer16(pattern), image.pixels),
        (1, 16, None) => (PixelFormat::Mono16, image.pixels),
        (3, 8, _) => (PixelFormat::Rgb8, interleave(&image.pixels, 1)),
        (3, 16, _) => (PixelFormat::Rgb16, interleave(&image.pixels, 2)),
        (planes, bits, _) => {
            return Err(ScopinatorError::Backend(format!(
                "an image with {planes} planes of {bits} bits"
            )));
        }
    };
    // INDI camera drivers write the top row first; nothing is flipped.
    let mut data = ImageData::new(
        image.width,
        image.height,
        pixels.into(),
        format,
        FrameKind::Preview,
    );
    data.metadata.exposure_seconds = image.exposure_s;
    #[allow(clippy::cast_possible_truncation)]
    {
        data.metadata.gain = image.gain.map(|gain| gain.round() as i32);
    }
    data.metadata.sensor_temperature_c = image.temperature_c;
    Ok(data)
}

fn frame_type_member(frame_type: FrameType) -> Option<&'static str> {
    match frame_type {
        FrameType::Light => Some(names::FRAME_LIGHT),
        FrameType::Dark => Some(names::FRAME_DARK),
        FrameType::Bias => Some(names::FRAME_BIAS),
        FrameType::Flat => Some(names::FRAME_FLAT),
        _ => None,
    }
}

#[async_trait]
impl Device for IndiCamera {
    fn id(&self) -> DeviceId {
        self.id.clone()
    }

    fn info(&self) -> DeviceInfo {
        let mut info = DeviceInfo::new(self.id.clone(), DeviceKind::Camera, self.device.name());
        info.driver = self.device.driver();
        info
    }

    /// Connect the driver to its camera, ask the server for the camera's
    /// images, and wait until the driver has defined what it has.
    async fn connect(&self) -> Result<(), ScopinatorError> {
        super::connect(&self.device, &[names::CCD_EXPOSURE]).await?;
        self.listen();
        self.device
            .client()
            .enable_blobs(self.device.name(), BlobMode::Also)
            .await
            .map_err(neutral)
    }

    async fn disconnect(&self) -> Result<(), ScopinatorError> {
        self.device
            .disconnect(CONNECT_TIMEOUT)
            .await
            .map_err(neutral)
    }

    /// Whether the driver says, right now, that it is connected to its
    /// camera, over a connection to the server that is up.
    fn is_connected(&self) -> bool {
        super::connected(&self.device)
    }

    async fn get_status(&self) -> Result<DeviceStatus, ScopinatorError> {
        Ok(DeviceStatus {
            connected: self.is_connected(),
            name: Some(self.device.name().to_string()),
            description: self.device.driver(),
        })
    }
}

#[async_trait]
impl Camera for IndiCamera {
    /// Apply the settings that differ from what the camera has (binning,
    /// subframe, kind of frame, gain, offset), then start the exposure.
    /// Everything is checked against what the driver defined before
    /// anything is sent.
    ///
    /// Returns when the driver has answered: an answer of `Alert` is the
    /// error, with the driver's message. A driver that says nothing within
    /// two seconds is taken to have started.
    async fn start_exposure(&self, settings: &ExposureSettings) -> Result<(), ScopinatorError> {
        let device = &self.device;
        require(device, names::CCD_EXPOSURE)?;
        let caps = self.capabilities();
        if settings.readout_mode.is_some() {
            return Err(ScopinatorError::NotSupported(
                "choosing a read-out mode".into(),
            ));
        }
        if settings.bin_x == 0 || settings.bin_y == 0 {
            return Err(ScopinatorError::InvalidArgument("binning of zero".into()));
        }
        in_range(
            "binning",
            settings.bin_x.max(settings.bin_y),
            caps.max_bin.map(|max| (1, max)),
        )?;
        in_range("exposure", settings.duration_seconds, caps.exposure_range_s)?;
        let gain = match settings.gain {
            Some(gain) => {
                in_range("gain", gain, caps.gain_range)?;
                let control = self
                    .gain_control()
                    .ok_or_else(|| ScopinatorError::NotSupported("gain".into()))?;
                Some((control, gain))
            }
            None => None,
        };
        let offset = match settings.offset {
            Some(offset) => {
                in_range("offset", offset, caps.offset_range)?;
                let control = self
                    .offset_control()
                    .ok_or_else(|| ScopinatorError::NotSupported("offset".into()))?;
                Some((control, offset))
            }
            None => None,
        };
        let sensor = caps.max_width.zip(caps.max_height);
        // With no subframe asked for, the whole sensor, if its size is
        // known; otherwise the frame is left as it is.
        let region = match (settings.roi, sensor) {
            (Some(roi), sensor) => {
                if let Some((sensor_width, sensor_height)) = sensor
                    && !roi.fits(sensor_width, sensor_height)
                {
                    return Err(ScopinatorError::OutOfRange(format!(
                        "a {}x{} region at ({}, {}) on a {sensor_width}x{sensor_height} sensor",
                        roi.width(),
                        roi.height(),
                        roi.x(),
                        roi.y()
                    )));
                }
                if !caps.can_set_roi {
                    return Err(ScopinatorError::NotSupported("a subframe".into()));
                }
                Some((roi.x(), roi.y(), roi.width(), roi.height()))
            }
            (None, Some((width, height))) if caps.can_set_roi => Some((0, 0, width, height)),
            (None, _) => None,
        };
        let binned = settings.bin_x != 1 || settings.bin_y != 1;
        if binned && !writable(device, names::CCD_BINNING) {
            return Err(ScopinatorError::NotSupported("binning".into()));
        }
        let frame_type = frame_type_member(settings.frame_type).ok_or_else(|| {
            ScopinatorError::NotSupported(format!("a {:?} frame", settings.frame_type))
        })?;

        if device.has(names::CCD_BINNING) {
            self.set_changed(
                names::CCD_BINNING,
                &[
                    (names::HOR_BIN, f64::from(settings.bin_x)),
                    (names::VER_BIN, f64::from(settings.bin_y)),
                ],
            )
            .await?;
        }
        // In unbinned pixels, as the neutral subframe is.
        if let Some((x, y, width, height)) = region {
            self.set_changed(
                names::CCD_FRAME,
                &[
                    (names::X, f64::from(x)),
                    (names::Y, f64::from(y)),
                    (names::WIDTH, f64::from(width)),
                    (names::HEIGHT, f64::from(height)),
                ],
            )
            .await?;
        }
        if has_member(device, names::CCD_FRAME_TYPE, frame_type)
            && !is_on(device, names::CCD_FRAME_TYPE, frame_type)
        {
            super::select(device, names::CCD_FRAME_TYPE, Some(frame_type)).await?;
        }
        for ((property, member), value) in gain.iter().chain(&offset) {
            self.set_changed(property, &[(member.as_str(), f64::from(*value))])
                .await?;
        }

        let mut metadata = FrameMetadata::default();
        metadata.timestamp = Some(chrono::Utc::now());
        metadata.exposure_seconds = Some(settings.duration_seconds);
        metadata.gain = settings.gain;
        metadata.bin_x = settings.bin_x;
        metadata.bin_y = settings.bin_y;
        // Awaited before it is asked for: the image of a short exposure can
        // be here before the answer to the request.
        *lock(&self.frame) = Frame {
            awaited: true,
            image: None,
            metadata: Some(metadata),
        };
        let mut messages = device.client().subscribe();
        let sent = super::set_numbers(
            device,
            names::CCD_EXPOSURE,
            &[(names::CCD_EXPOSURE_VALUE, settings.duration_seconds)],
        )
        .await;
        let refusal = match sent {
            Err(error) => Some(error),
            Ok(()) => {
                let deadline = tokio::time::Instant::now() + ANSWER_TIMEOUT;
                match super::next_update(device, &mut messages, names::CCD_EXPOSURE, deadline).await
                {
                    Err(error) => Some(error),
                    Ok(Some(answer)) if answer.state == Some(PropertyState::Alert) => {
                        Some(ScopinatorError::Backend(format!(
                            "{} refused the exposure: {}",
                            device.name(),
                            answer.message.as_deref().unwrap_or("no reason given")
                        )))
                    }
                    Ok(_) => None,
                }
            }
        };
        match refusal {
            Some(error) => {
                lock(&self.frame).awaited = false;
                Err(error)
            }
            None => Ok(()),
        }
    }

    /// Afterwards no image is ready, and one that still arrives is not
    /// kept.
    async fn abort_exposure(&self) -> Result<(), ScopinatorError> {
        {
            let mut frame = lock(&self.frame);
            frame.awaited = false;
            frame.image = None;
        }
        super::select(&self.device, names::CCD_ABORT_EXPOSURE, Some(names::ABORT)).await
    }

    /// True once the image of the last exposure has arrived, until it is
    /// taken. An exposure the driver reports as failed is the error, once.
    async fn image_ready(&self) -> Result<bool, ScopinatorError> {
        let exposure = require(&self.device, names::CCD_EXPOSURE)?;
        if let Some(failure) = self.take_failure(&exposure) {
            return Err(failure);
        }
        Ok(lock(&self.frame).image.is_some())
    }

    /// The image of the last exposure. Taking it leaves none:
    /// `InvalidState` if there is none.
    async fn get_image(&self) -> Result<ImageData, ScopinatorError> {
        let (blob, metadata) = {
            let mut frame = lock(&self.frame);
            (frame.image.take(), frame.metadata.clone())
        };
        let Some(blob) = blob else {
            return Err(ScopinatorError::InvalidState(
                "the camera has no image ready".into(),
            ));
        };
        let mut data = image_from(&blob, self.capabilities().sensor_type)?;
        if let Some(asked) = metadata {
            // What the file says of the frame goes before what was asked.
            let said = std::mem::replace(&mut data.metadata, asked);
            data.metadata.exposure_seconds =
                said.exposure_seconds.or(data.metadata.exposure_seconds);
            data.metadata.gain = said.gain.or(data.metadata.gain);
            data.metadata.sensor_temperature_c = said.sensor_temperature_c;
        }
        Ok(data)
    }

    /// True while the driver says the exposure is `Busy`, and after that
    /// until its image has arrived.
    async fn is_exposing(&self) -> Result<bool, ScopinatorError> {
        let exposure = require(&self.device, names::CCD_EXPOSURE)?;
        if let Some(failure) = self.take_failure(&exposure) {
            return Err(failure);
        }
        Ok(exposure.state == PropertyState::Busy || lock(&self.frame).awaited)
    }

    async fn set_cooler(&self, on: bool) -> Result<(), ScopinatorError> {
        let member = if on {
            names::COOLER_ON
        } else {
            names::COOLER_OFF
        };
        super::select(&self.device, names::CCD_COOLER, Some(member)).await
    }

    async fn set_target_temperature(&self, celsius: f64) -> Result<(), ScopinatorError> {
        super::set_numbers(
            &self.device,
            names::CCD_TEMPERATURE,
            &[(names::CCD_TEMPERATURE_VALUE, celsius)],
        )
        .await
    }

    async fn cooler_power(&self) -> Result<f64, ScopinatorError> {
        require(&self.device, names::CCD_COOLER_POWER)?
            .number(names::CCD_COOLER_VALUE)
            .ok_or_else(|| ScopinatorError::NotSupported("cooler power".into()))
    }

    /// From the properties the driver has defined by now.
    fn capabilities(&self) -> CameraCapabilities {
        let device = &self.device;
        let info = device.property(names::CCD_INFO);
        let info_number = |member: &str| info.as_ref().and_then(|info| info.number(member));
        // Sizes and depths are small whole numbers.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let whole = |value: f64| (value >= 1.0).then_some(value.round() as u32);
        let max_bin = self
            .limits(names::CCD_BINNING, names::HOR_BIN)
            .zip(self.limits(names::CCD_BINNING, names::VER_BIN))
            .and_then(|((_, x), (_, y))| whole(x.min(y)));
        let mosaic = self.mosaic();
        CameraCapabilities {
            can_expose: writable(device, names::CCD_EXPOSURE),
            can_abort_exposure: writable(device, names::CCD_ABORT_EXPOSURE),
            can_stream: false,
            max_width: info_number(names::CCD_MAX_X).and_then(whole),
            max_height: info_number(names::CCD_MAX_Y).and_then(whole),
            pixel_size_x_um: info_number(names::CCD_PIXEL_SIZE_X).filter(|size| *size > 0.0),
            pixel_size_y_um: info_number(names::CCD_PIXEL_SIZE_Y).filter(|size| *size > 0.0),
            bit_depth: info_number(names::CCD_BITSPERPIXEL).and_then(whole),
            // A driver for a colour camera says so in `CCD_CFA`.
            sensor_type: match mosaic {
                Some(pattern) => Some(SensorType::Bayer(pattern)),
                None => info.is_some().then_some(SensorType::Mono),
            },
            gain_range: self.whole_range(self.gain_control()),
            offset_range: self.whole_range(self.offset_control()),
            exposure_range_s: self.limits(names::CCD_EXPOSURE, names::CCD_EXPOSURE_VALUE),
            max_bin,
            can_set_roi: writable(device, names::CCD_FRAME),
            has_cooler: device.has(names::CCD_COOLER),
            can_set_temperature: writable(device, names::CCD_TEMPERATURE),
            ..CameraCapabilities::default()
        }
    }

    async fn get_camera_status(&self) -> Result<CameraStatus, ScopinatorError> {
        let device = &self.device;
        let exposure = require(device, names::CCD_EXPOSURE)?;
        let state = match exposure.state {
            PropertyState::Busy => CameraState::Exposing,
            PropertyState::Alert => CameraState::Error,
            // Exposed, and the image is on its way.
            _ if lock(&self.frame).awaited => CameraState::Downloading,
            _ => CameraState::Idle,
        };
        // A cooler that can only be written does not say whether it is on.
        let cooler_on = device
            .property(names::CCD_COOLER)
            .filter(|cooler| {
                cooler.permission != scopinator_indi::protocol::message::Permission::WriteOnly
            })
            .map(|cooler| cooler.is_on(names::COOLER_ON));
        #[allow(clippy::cast_possible_truncation)]
        let gain = self
            .gain_control()
            .and_then(|(property, member)| device.number(property, &member))
            .map(|gain| gain.round() as i32);
        Ok(CameraStatus {
            state,
            temperature: device.number(names::CCD_TEMPERATURE, names::CCD_TEMPERATURE_VALUE),
            cooler_on,
            cooler_power: device.number(names::CCD_COOLER_POWER, names::CCD_COOLER_VALUE),
            gain,
            ..CameraStatus::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mosaic_is_read_from_its_four_letters() {
        assert_eq!(bayer_pattern("RGGB"), Some(BayerPattern::Rggb));
        assert_eq!(bayer_pattern(" grbg "), Some(BayerPattern::Grbg));
        assert_eq!(bayer_pattern("GBRG"), Some(BayerPattern::Gbrg));
        assert_eq!(bayer_pattern("BGGR"), Some(BayerPattern::Bggr));
        assert_eq!(bayer_pattern("RGBG"), None);
        assert_eq!(bayer_pattern(""), None);
    }

    /// RGGB is
    ///
    /// ```text
    ///   R G
    ///   G B
    /// ```
    ///
    /// Starting one column in, the first row reads G R; one row down, G B.
    #[test]
    fn offsets_shift_the_mosaic() {
        let rggb = BayerPattern::Rggb;
        assert_eq!(shifted(rggb, 0, 0), Some(BayerPattern::Rggb));
        assert_eq!(shifted(rggb, 1, 0), Some(BayerPattern::Grbg));
        assert_eq!(shifted(rggb, 0, 1), Some(BayerPattern::Gbrg));
        assert_eq!(shifted(rggb, 1, 1), Some(BayerPattern::Bggr));
        assert_eq!(shifted(rggb, 2, 2), Some(BayerPattern::Rggb));
        // Shifting twice the same way is no shift, from any of the four.
        for pattern in [
            BayerPattern::Rggb,
            BayerPattern::Grbg,
            BayerPattern::Gbrg,
            BayerPattern::Bggr,
        ] {
            let once = shifted(pattern, 1, 1).unwrap();
            assert_ne!(once, pattern);
            assert_eq!(shifted(once, 1, 1), Some(pattern));
        }
    }

    #[test]
    fn planes_become_pixels() {
        // Two pixels of 8 bits: R R, G G, B B.
        assert_eq!(
            interleave(&[1, 2, 11, 12, 21, 22], 1),
            [1, 11, 21, 2, 12, 22]
        );
        // Two pixels of 16 bits: each sample keeps its two bytes together.
        assert_eq!(
            interleave(&[1, 0, 2, 0, 11, 0, 12, 0, 21, 0, 22, 0], 2),
            [1, 0, 11, 0, 21, 0, 2, 0, 12, 0, 22, 0]
        );
        assert!(interleave(&[], 2).is_empty());
    }

    #[test]
    fn a_value_outside_a_reported_range_is_out_of_range() {
        assert!(in_range("gain", 50, Some((0, 100))).is_ok());
        assert!(matches!(
            in_range("gain", 101, Some((0, 100))),
            Err(ScopinatorError::OutOfRange(_))
        ));
        assert!(in_range("gain", 9999, None).is_ok());
    }

    #[test]
    fn a_file_that_is_not_fits_is_named_in_the_error() {
        let blob = Blob {
            format: ".fits.z".into(),
            data: vec![1, 2, 3],
        };
        let error = image_from(&blob, None).unwrap_err();
        assert!(error.to_string().contains(".fits.z"), "{error}");
    }

    mod prop {
        use proptest::prelude::*;

        use super::*;

        const PATTERNS: [BayerPattern; 4] = [
            BayerPattern::Rggb,
            BayerPattern::Grbg,
            BayerPattern::Gbrg,
            BayerPattern::Bggr,
        ];

        proptest! {
            #[test]
            fn interleaving_moves_every_sample_and_loses_none(
                pixels in 0usize..40,
                wide in any::<bool>(),
                seed in any::<u8>(),
            ) {
                let size = if wide { 2 } else { 1 };
                let planes: Vec<u8> = (0..pixels * 3 * size)
                    .map(|index| seed.wrapping_add(index as u8))
                    .collect();
                let out = interleave(&planes, size);
                prop_assert_eq!(out.len(), planes.len());
                // Sample `colour` of pixel `pixel` comes from plane `colour`.
                for pixel in 0..pixels {
                    for colour in 0..3 {
                        let from = (colour * pixels + pixel) * size;
                        let to = (pixel * 3 + colour) * size;
                        prop_assert_eq!(&out[to..to + size], &planes[from..from + size]);
                    }
                }
            }

            #[test]
            fn a_mosaic_shifted_twice_the_same_way_is_itself(
                which in 0usize..4,
                x in 0u32..9,
                y in 0u32..9,
            ) {
                let pattern = PATTERNS[which];
                let once = shifted(pattern, x, y).unwrap();
                prop_assert_eq!(shifted(once, x, y), Some(pattern));
                // Only whether each offset is odd matters.
                prop_assert_eq!(shifted(pattern, x % 2, y % 2), Some(once));
                // And columns then rows is rows then columns.
                let columns_first = shifted(shifted(pattern, x, 0).unwrap(), 0, y);
                let rows_first = shifted(shifted(pattern, 0, y).unwrap(), x, 0);
                prop_assert_eq!(columns_first, rows_first);
                prop_assert_eq!(columns_first, Some(once));
            }

            #[test]
            fn any_bytes_are_an_image_or_an_error_and_never_a_panic(
                data in proptest::collection::vec(any::<u8>(), 0..400),
            ) {
                let blob = Blob { format: ".fits".into(), data };
                let _ = image_from(&blob, None);
            }
        }
    }
}
