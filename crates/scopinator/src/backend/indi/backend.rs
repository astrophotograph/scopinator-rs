//! One INDI server as an instrument.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use scopinator_indi::protocol::property::interface;
use scopinator_indi::standard::general;
use scopinator_indi::{IndiClient, IndiClientConfig, IndiDevice};
use scopinator_types::DeviceId;

use super::events::{self, Watched};
use super::{IndiCamera, IndiFilterWheel, IndiFocuser, IndiMount, neutral};
use crate::backend::Backend;
use crate::device::{Camera, Device, FilterWheel, Focuser, Mount};
use crate::error::ScopinatorError;
use crate::event::UnifiedEventBus;

/// Which devices of an INDI server to use, and how long to wait for them.
///
/// An INDI server fronts any number of drivers. Left alone, the backend
/// takes the first telescope, focuser and filter wheel by name and every
/// camera; name a device here to take another.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct IndiConfig {
    /// How long to wait for the server to say what devices it has.
    pub device_timeout: Duration,
    /// The server has said what it has when no new device has appeared for
    /// this long.
    pub settle_time: Duration,
    /// The device to use as the mount, by its INDI name.
    pub telescope: Option<String>,
    /// The devices to use as cameras, in this order. `None`: all of them,
    /// by name.
    pub cameras: Option<Vec<String>>,
    pub focuser: Option<String>,
    pub filter_wheel: Option<String>,
}

impl Default for IndiConfig {
    fn default() -> Self {
        Self {
            device_timeout: Duration::from_secs(10),
            settle_time: Duration::from_secs(1),
            telescope: None,
            cameras: None,
            focuser: None,
            filter_wheel: None,
        }
    }
}

impl IndiConfig {
    pub fn with_device_timeout(mut self, timeout: Duration) -> Self {
        self.device_timeout = timeout;
        self
    }

    pub fn with_settle_time(mut self, settle: Duration) -> Self {
        self.settle_time = settle;
        self
    }

    pub fn with_telescope(mut self, device: impl Into<String>) -> Self {
        self.telescope = Some(device.into());
        self
    }

    pub fn with_cameras<I, S>(mut self, devices: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.cameras = Some(devices.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_focuser(mut self, device: impl Into<String>) -> Self {
        self.focuser = Some(device.into());
        self
    }

    pub fn with_filter_wheel(mut self, device: impl Into<String>) -> Self {
        self.filter_wheel = Some(device.into());
        self
    }
}

/// The interfaces this library has a device for.
const DRIVEN: u32 = interface::TELESCOPE | interface::CCD | interface::FOCUSER | interface::FILTER;

/// The devices that have `flag`, those that are nothing else this library
/// drives first, then by name.
///
/// A camera driver can have a filter wheel built in, and says so
/// (`indi_simulator_ccd` does). Beside a driver that is only a filter
/// wheel, the wheel is that one.
fn candidates(devices: &[(String, u32)], flag: u32) -> Vec<String> {
    let mut having: Vec<&(String, u32)> = devices
        .iter()
        .filter(|(_, interfaces)| interfaces & flag != 0)
        .collect();
    having.sort_by_key(|(name, interfaces)| (interfaces & DRIVEN != flag, name.clone()));
    having.into_iter().map(|(name, _)| name.clone()).collect()
}

/// The device to use as a `kind`: the one asked for, which must be there
/// and be one, or the first candidate.
fn choose(
    kind: &str,
    present: &[String],
    wanted: Option<&String>,
) -> Result<Option<String>, ScopinatorError> {
    match wanted {
        None => Ok(present.first().cloned()),
        Some(name) if present.contains(name) => Ok(Some(name.clone())),
        Some(name) => Err(ScopinatorError::InvalidArgument(format!(
            "the server has no {kind} called {name:?} (it has {present:?})"
        ))),
    }
}

/// An INDI server (`indiserver`) as a backend: a mount, cameras, a focuser
/// and a filter wheel, as far as the server has drivers for them.
///
/// What the devices do is reported on the event bus as the server sends
/// it; nothing is polled.
pub struct IndiBackend {
    id: DeviceId,
    client: Arc<IndiClient>,
    event_bus: Arc<UnifiedEventBus>,
    mount: Option<Arc<IndiMount>>,
    cameras: Vec<Arc<IndiCamera>>,
    focuser: Option<Arc<IndiFocuser>>,
    filter_wheel: Option<Arc<IndiFilterWheel>>,
    events: tokio::task::JoinHandle<()>,
}

impl IndiBackend {
    /// The id of the backend for the server at `host:port`.
    pub fn id_for(host: Ipv4Addr, port: u16) -> DeviceId {
        DeviceId::new(format!("indi:{host}:{port}"))
    }

    /// Connect to the server at `host:port`, find its devices, and connect
    /// each one that is used. INDI's usual port is 7624
    /// ([`scopinator_indi::client::DEFAULT_PORT`]).
    ///
    /// A device asked for by name that the server does not have, or that
    /// is not of that kind, is `InvalidArgument`. A server with nothing
    /// this library drives is an error.
    pub async fn connect(
        host: Ipv4Addr,
        port: u16,
        config: IndiConfig,
        event_bus: Arc<UnifiedEventBus>,
    ) -> Result<Self, ScopinatorError> {
        let id = Self::id_for(host, port);
        let addr = SocketAddr::V4(SocketAddrV4::new(host, port));
        let client_config = IndiClientConfig::default().with_connect_timeout(config.device_timeout);
        let client = Arc::new(
            IndiClient::connect(addr, client_config)
                .await
                .map_err(neutral)?,
        );
        let devices = Self::devices(&client, &config).await;
        if devices.is_empty() {
            client.shutdown().await;
            return Err(ScopinatorError::Backend(format!(
                "the INDI server at {addr} described no device within {:?}",
                config.device_timeout
            )));
        }
        match Self::assemble(id, Arc::clone(&client), &devices, &config, event_bus).await {
            Ok(backend) => Ok(backend),
            Err(error) => {
                client.shutdown().await;
                Err(error)
            }
        }
    }

    /// The server's devices and what each says it is, once no new one has
    /// appeared for the settle time, or the timeout has run out.
    async fn devices(client: &IndiClient, config: &IndiConfig) -> Vec<(String, u32)> {
        let described = || -> Vec<(String, u32)> {
            client
                .devices()
                .into_iter()
                .filter_map(|name| {
                    let interfaces = client
                        .property(&name, general::DRIVER_INFO)?
                        .text(general::DRIVER_INTERFACE)?
                        .trim()
                        .parse()
                        .ok()?;
                    Some((name, interfaces))
                })
                .collect()
        };
        let deadline = tokio::time::Instant::now() + config.device_timeout;
        let mut known = described();
        let mut quiet_since = tokio::time::Instant::now();
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline || (!known.is_empty() && now - quiet_since >= config.settle_time) {
                return known;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            let current = described();
            if current != known {
                known = current;
                quiet_since = tokio::time::Instant::now();
            }
        }
    }

    async fn assemble(
        id: DeviceId,
        client: Arc<IndiClient>,
        devices: &[(String, u32)],
        config: &IndiConfig,
        event_bus: Arc<UnifiedEventBus>,
    ) -> Result<Self, ScopinatorError> {
        let telescope = choose(
            "telescope",
            &candidates(devices, interface::TELESCOPE),
            config.telescope.as_ref(),
        )?;
        let focuser = choose(
            "focuser",
            &candidates(devices, interface::FOCUSER),
            config.focuser.as_ref(),
        )?;
        let filter_wheel = choose(
            "filter wheel",
            &candidates(devices, interface::FILTER),
            config.filter_wheel.as_ref(),
        )?;
        let mut present_cameras = candidates(devices, interface::CCD);
        let camera_names = match &config.cameras {
            // All of them, by name alone.
            None => {
                present_cameras.sort();
                present_cameras
            }
            Some(wanted) => {
                for name in wanted {
                    choose("camera", &present_cameras, Some(name))?;
                }
                wanted.clone()
            }
        };
        if telescope.is_none()
            && focuser.is_none()
            && filter_wheel.is_none()
            && camera_names.is_empty()
        {
            let names: Vec<&str> = devices.iter().map(|(name, _)| name.as_str()).collect();
            return Err(ScopinatorError::Backend(format!(
                "the INDI server has no telescope, camera, focuser or filter wheel (it has {names:?})"
            )));
        }
        for (name, interfaces) in devices {
            if interfaces & DRIVEN == 0 {
                tracing::debug!(backend = %id, device = %name, interfaces,
                    "INDI device of a kind this library does not drive");
            }
        }

        let device = |name: &str| IndiDevice::new(Arc::clone(&client), name);
        let mount = match &telescope {
            Some(name) => {
                let mount = IndiMount::new(device(name), &id);
                mount.connect().await?;
                Some(Arc::new(mount))
            }
            None => None,
        };
        let mut cameras = Vec::with_capacity(camera_names.len());
        for name in &camera_names {
            let camera = IndiCamera::new(device(name), &id);
            camera.connect().await?;
            cameras.push(Arc::new(camera));
        }
        let focuser = match &focuser {
            Some(name) => {
                let focuser = IndiFocuser::new(device(name), &id);
                focuser.connect().await?;
                Some(Arc::new(focuser))
            }
            None => None,
        };
        let filter_wheel = match &filter_wheel {
            Some(name) => {
                let wheel = IndiFilterWheel::new(device(name), &id);
                wheel.connect().await?;
                Some(Arc::new(wheel))
            }
            None => None,
        };

        let watched = Watched {
            backend_id: id.clone(),
            mount: mount
                .as_ref()
                .map(|mount| (mount.device().name().to_string(), mount.id())),
            cameras: cameras
                .iter()
                .map(|camera| (camera.device().name().to_string(), camera.id()))
                .collect(),
            focuser: focuser
                .as_ref()
                .map(|focuser| (focuser.device().name().to_string(), focuser.id())),
            filter_wheel: filter_wheel
                .as_ref()
                .map(|wheel| (wheel.device().name().to_string(), wheel.id())),
        };
        let events = tokio::spawn(events::run(
            Arc::clone(&client),
            watched,
            Arc::clone(&event_bus),
        ));

        Ok(Self {
            id,
            client,
            event_bus,
            mount,
            cameras,
            focuser,
            filter_wheel,
            events,
        })
    }

    /// The connection to the server, for what the neutral traits do not
    /// cover: any property of any device.
    pub fn client(&self) -> &Arc<IndiClient> {
        &self.client
    }

    pub fn event_bus(&self) -> &Arc<UnifiedEventBus> {
        &self.event_bus
    }

    /// The mount as its concrete type.
    pub fn indi_mount(&self) -> Option<&Arc<IndiMount>> {
        self.mount.as_ref()
    }

    /// The cameras as their concrete type, main camera first.
    pub fn indi_cameras(&self) -> &[Arc<IndiCamera>] {
        &self.cameras
    }
}

impl Drop for IndiBackend {
    fn drop(&mut self) {
        self.events.abort();
    }
}

#[async_trait::async_trait]
impl Backend for IndiBackend {
    fn id(&self) -> DeviceId {
        self.id.clone()
    }

    fn kind(&self) -> &'static str {
        "indi"
    }

    fn mount(&self) -> Option<Arc<dyn Mount>> {
        self.mount.clone().map(|mount| mount as Arc<dyn Mount>)
    }

    async fn cameras(&self) -> Result<Vec<Arc<dyn Camera>>, ScopinatorError> {
        Ok(self
            .cameras
            .iter()
            .map(|camera| Arc::clone(camera) as Arc<dyn Camera>)
            .collect())
    }

    fn focuser(&self) -> Option<Arc<dyn Focuser>> {
        self.focuser
            .clone()
            .map(|focuser| focuser as Arc<dyn Focuser>)
    }

    fn filter_wheel(&self) -> Option<Arc<dyn FilterWheel>> {
        self.filter_wheel
            .clone()
            .map(|wheel| wheel as Arc<dyn FilterWheel>)
    }

    /// Disconnect every driver from its hardware (each is tried; the first
    /// error is returned), then close the connection to the server.
    async fn disconnect(&self) -> Result<(), ScopinatorError> {
        self.events.abort();
        let mut first_error = None;
        let mut note = |result: Result<(), ScopinatorError>| {
            if let Err(e) = result {
                first_error.get_or_insert(e);
            }
        };
        if let Some(mount) = &self.mount {
            note(mount.disconnect().await);
        }
        for camera in &self.cameras {
            note(camera.disconnect().await);
        }
        if let Some(focuser) = &self.focuser {
            note(focuser.disconnect().await);
        }
        if let Some(wheel) = &self.filter_wheel {
            note(wheel.disconnect().await);
        }
        self.client.shutdown().await;
        first_error.map_or(Ok(()), Err)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> Vec<(String, u32)> {
        vec![
            // As the simulators describe themselves.
            ("CCD Simulator".into(), 22),
            ("Filter Simulator".into(), 16),
            ("Focuser Simulator".into(), 8),
            ("Telescope Simulator".into(), 5),
            ("Weather".into(), interface::WEATHER),
        ]
    }

    #[test]
    fn a_device_that_is_only_a_wheel_goes_before_a_camera_that_has_one() {
        assert_eq!(
            candidates(&devices(), interface::FILTER),
            ["Filter Simulator", "CCD Simulator"]
        );
        assert_eq!(candidates(&devices(), interface::CCD), ["CCD Simulator"]);
        // A guider port beside it does not make a telescope less of one.
        assert_eq!(
            candidates(&devices(), interface::TELESCOPE),
            ["Telescope Simulator"]
        );
        assert!(candidates(&devices(), interface::DOME).is_empty());
        // Among equals, by name.
        let two = vec![("Zeta".to_string(), 2), ("Alpha".to_string(), 2)];
        assert_eq!(candidates(&two, interface::CCD), ["Alpha", "Zeta"]);
    }

    #[test]
    fn a_device_asked_for_must_be_there_and_be_of_that_kind() {
        let wheels = candidates(&devices(), interface::FILTER);
        assert_eq!(
            choose("filter wheel", &wheels, None).unwrap().as_deref(),
            Some("Filter Simulator")
        );
        let camera = "CCD Simulator".to_string();
        assert_eq!(
            choose("filter wheel", &wheels, Some(&camera))
                .unwrap()
                .as_deref(),
            Some("CCD Simulator")
        );
        let error = choose(
            "filter wheel",
            &wheels,
            Some(&"Telescope Simulator".to_string()),
        )
        .unwrap_err();
        assert!(matches!(error, ScopinatorError::InvalidArgument(_)));
        assert!(error.to_string().contains("Filter Simulator"), "{error}");
        assert_eq!(choose("dome", &[], None).unwrap(), None);
    }
}
