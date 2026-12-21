//! One ASIAIR as an instrument: its connections, and what they allow.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use scopinator_asiair::InteropKey;
use scopinator_asiair::camera::CameraClient;
use scopinator_asiair::connection::{
    ControlConfig, ControlConnection, ImageConfig, ImageConnection, LinkState,
};
use scopinator_asiair::focuser::FocuserClient;
use scopinator_types::{DeviceId, SiteLocation};
use tokio::sync::broadcast;

use super::{
    AsiairCamera, AsiairCameraTiming, AsiairFocuser, AsiairFocuserTiming, AsiairMount,
    AsiairMountTiming, neutral,
};
use crate::backend::Backend;
use crate::device::{Camera, Device, FilterWheel, Focuser, Mount};
use crate::error::ScopinatorError;
use crate::event::UnifiedEventBus;

/// Why a backend without a key has no camera, focuser or filter wheel.
pub const MAIN_SERVICE_NEEDS_A_KEY: &str = "the ASIAIR serves its cameras, focuser and filter wheel only to a client verified \
     with an interop key, and none was given (AsiairConfig::with_key)";

/// How to connect to an ASIAIR.
///
/// Without a [`key`](Self::key) the backend has the mount and nothing else:
/// the ASIAIR's mount service takes any client, and its main service, where
/// the cameras, the focuser and the filter wheel are, takes only one that
/// has signed its challenge. This library contains no key. Each user
/// supplies their own; see [`InteropKey`] for the notice that goes with it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AsiairConfig {
    /// The key to verify with on the main service.
    pub key: Option<InteropKey>,
    /// Where the telescope is. Attaching a mount makes the ASIAIR forget
    /// its site, so the mount is given this one again each time.
    pub site: Option<SiteLocation>,
    /// The main service: cameras, focuser, filter wheel. 4700 on a device.
    pub main_port: u16,
    /// The mount service. 4400 on a device.
    pub mount_port: u16,
    /// The main camera's images. 4800 on a device.
    pub image_port: u16,
    /// How long opening each socket may take.
    pub connect_timeout: Duration,
    /// How long a request waits for its reply, unless it says otherwise.
    pub request_timeout: Duration,
    /// How long the mount waits for the ASIAIR to attach it and to keep
    /// its site.
    pub mount_timing: AsiairMountTiming,
    /// The camera to use as the main camera, by the name the ASIAIR lists
    /// it under. `None`: the one with the largest sensor.
    pub camera: Option<String>,
    /// How long the camera waits for the ASIAIR between exposures and for
    /// an exposure to be reported on.
    pub camera_timing: AsiairCameraTiming,
    /// Which of the ASIAIR's focusers to use, by its number: 0 is the
    /// first.
    pub focuser: u32,
    /// How long the focuser waits for the ASIAIR to open it and to start
    /// a move.
    pub focuser_timing: AsiairFocuserTiming,
}

impl AsiairConfig {
    pub const MAIN_PORT: u16 = 4700;
    pub const MOUNT_PORT: u16 = 4400;
    pub const IMAGE_PORT: u16 = 4800;

    pub fn with_key(mut self, key: InteropKey) -> Self {
        self.key = Some(key);
        self
    }

    pub fn with_site(mut self, site: SiteLocation) -> Self {
        self.site = Some(site);
        self
    }

    /// Other ports than the ASIAIR's own, for one reached through a
    /// forwarder (or a simulated one).
    pub fn with_ports(mut self, main: u16, mount: u16, image: u16) -> Self {
        self.main_port = main;
        self.mount_port = mount;
        self.image_port = image;
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn with_mount_timing(mut self, timing: AsiairMountTiming) -> Self {
        self.mount_timing = timing;
        self
    }

    pub fn with_camera(mut self, name: impl Into<String>) -> Self {
        self.camera = Some(name.into());
        self
    }

    pub fn with_camera_timing(mut self, timing: AsiairCameraTiming) -> Self {
        self.camera_timing = timing;
        self
    }

    pub fn with_focuser(mut self, id: u32) -> Self {
        self.focuser = id;
        self
    }

    pub fn with_focuser_timing(mut self, timing: AsiairFocuserTiming) -> Self {
        self.focuser_timing = timing;
        self
    }
}

impl Default for AsiairConfig {
    fn default() -> Self {
        let control = ControlConfig::default();
        Self {
            key: None,
            site: None,
            main_port: Self::MAIN_PORT,
            mount_port: Self::MOUNT_PORT,
            image_port: Self::IMAGE_PORT,
            connect_timeout: control.connect_timeout,
            request_timeout: control.request_timeout,
            mount_timing: AsiairMountTiming::default(),
            camera: None,
            camera_timing: AsiairCameraTiming::default(),
            focuser: 0,
            focuser_timing: AsiairFocuserTiming::default(),
        }
    }
}

/// One of the ASIAIR's control services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AirService {
    /// Mount and guiding (port 4400).
    Mount,
    /// Cameras, focuser, filter wheel (port 4700).
    Main,
}

/// The main service's two connections. There with a key, absent without.
struct MainLink {
    control: Arc<ControlConnection>,
    image: Arc<ImageConnection>,
    camera: Arc<AsiairCamera>,
    /// There when the ASIAIR opened one as the backend connected.
    focuser: Option<Arc<AsiairFocuser>>,
}

/// The main service's connections, before the devices on them exist.
struct MainSockets {
    control: Arc<ControlConnection>,
    image: Arc<ImageConnection>,
}

/// A ZWO ASIAIR as a backend.
///
/// The backend owns the connections: one to the mount service always, and,
/// given a key, one to the main service and one to the image service. Each
/// reconnects by itself. The ASIAIR may have restarted in between and
/// forgotten which devices were open, so [`restored`](Self::restored) says
/// when a control service has come back.
///
/// The phone app drives the same ASIAIR through the same state (which page
/// it is on, which devices are open). Using both at once is not supported.
pub struct AsiairBackend {
    id: DeviceId,
    host: Ipv4Addr,
    event_bus: Arc<UnifiedEventBus>,
    site: Option<SiteLocation>,
    mount: Arc<ControlConnection>,
    mount_device: Arc<AsiairMount>,
    main: Option<MainLink>,
    restored: broadcast::Sender<AirService>,
    watchers: Vec<tokio::task::JoinHandle<()>>,
}

impl AsiairBackend {
    /// The id of the backend for the ASIAIR at `host`.
    pub fn id_for(host: Ipv4Addr) -> DeviceId {
        DeviceId::new(format!("asiair:{host}"))
    }

    /// Connect to the ASIAIR at `host`.
    ///
    /// The mount service is always connected to. With a key in `config`,
    /// so are the main service, verified with the key, and the image
    /// service. Connecting without a key is not an error: the backend then
    /// has the mount only, and [`unavailable`](Self::unavailable) says so.
    /// A key the ASIAIR refuses is an error, and nothing stays connected.
    ///
    /// The mount is connected as [`AsiairMount`]'s `connect` describes: the
    /// ASIAIR is asked to attach it unless it is attached, and given the
    /// configured site. An ASIAIR may have no mount, so a mount that cannot
    /// be attached is logged and is not an error here: the backend still
    /// hands the mount out, and its `connect` can be tried again.
    pub async fn connect(
        host: Ipv4Addr,
        config: AsiairConfig,
        event_bus: Arc<UnifiedEventBus>,
    ) -> Result<Self, ScopinatorError> {
        let addr = |port: u16| SocketAddr::V4(SocketAddrV4::new(host, port));
        let control = |mut service: ControlConfig| {
            service.connect_timeout = config.connect_timeout;
            service.request_timeout = config.request_timeout;
            service
        };

        let mount =
            ControlConnection::connect(addr(config.mount_port), control(ControlConfig::mount()))
                .await
                .map_err(neutral)?;
        let main = match &config.key {
            None => None,
            Some(key) => match Self::open_main(&config, key, addr, control).await {
                Ok(sockets) => Some(sockets),
                Err(error) => {
                    mount.shutdown().await;
                    return Err(neutral(error));
                }
            },
        };

        let mount = Arc::new(mount);
        let (restored, _) = broadcast::channel(16);
        let mut watchers = vec![tokio::spawn(watch_restored(
            AirService::Mount,
            Arc::clone(&mount),
            restored.clone(),
        ))];
        if let Some(main) = &main {
            watchers.push(tokio::spawn(watch_restored(
                AirService::Main,
                Arc::clone(&main.control),
                restored.clone(),
            )));
        }

        let id = Self::id_for(host);
        // Before any device is asked for anything, so that no event of
        // theirs is missed.
        let translator = super::events::spawn(
            id.clone(),
            Arc::clone(&event_bus),
            Arc::clone(&mount),
            main.as_ref().map(|main| Arc::clone(&main.control)),
        );
        watchers.push(translator);
        let mut mount_device = AsiairMount::new(Arc::clone(&mount), &id, Arc::clone(&event_bus))
            .with_timing(config.mount_timing);
        if let Some(site) = config.site {
            mount_device = mount_device.with_site(site);
        }
        if let Err(error) = mount_device.connect().await {
            tracing::warn!(backend = %id, %error, "the ASIAIR's mount could not be connected");
        }
        let main = match main {
            None => None,
            Some(MainSockets { control, image }) => {
                let mut camera = AsiairCamera::new(
                    CameraClient::new(Arc::clone(&control)),
                    Arc::clone(&image),
                    &id,
                )
                .with_timing(config.camera_timing);
                if let Some(name) = &config.camera {
                    camera = camera.with_name(name.clone());
                }
                if let Err(error) = camera.connect().await {
                    tracing::warn!(backend = %id, %error, "the ASIAIR's camera could not be opened");
                }
                let focuser = AsiairFocuser::new(FocuserClient::new(Arc::clone(&control)), &id)
                    .with_focuser(config.focuser)
                    .with_timing(config.focuser_timing);
                // An ASIAIR without a focuser refuses to open one.
                let focuser = match focuser.connect().await {
                    Ok(()) => Some(Arc::new(focuser)),
                    Err(error) => {
                        tracing::info!(backend = %id, %error, "the ASIAIR has no focuser to open");
                        None
                    }
                };
                Some(MainLink {
                    control,
                    image,
                    camera: Arc::new(camera),
                    focuser,
                })
            }
        };

        Ok(Self {
            id,
            host,
            event_bus,
            site: config.site,
            mount,
            mount_device: Arc::new(mount_device),
            main,
            restored,
            watchers,
        })
    }

    /// The main service, verified, then the image service.
    async fn open_main(
        config: &AsiairConfig,
        key: &InteropKey,
        addr: impl Fn(u16) -> SocketAddr,
        control: impl Fn(ControlConfig) -> ControlConfig,
    ) -> Result<MainSockets, scopinator_asiair::AsiairError> {
        let main = ControlConnection::connect(
            addr(config.main_port),
            control(ControlConfig::main(key.clone())),
        )
        .await?;
        let mut image_config = ImageConfig::default();
        image_config.connect_timeout = config.connect_timeout;
        match ImageConnection::connect(addr(config.image_port), image_config).await {
            Ok(image) => Ok(MainSockets {
                control: Arc::new(main),
                image: Arc::new(image),
            }),
            Err(error) => {
                main.shutdown().await;
                Err(error)
            }
        }
    }

    /// The ASIAIR's address.
    pub fn host(&self) -> Ipv4Addr {
        self.host
    }

    pub fn event_bus(&self) -> &Arc<UnifiedEventBus> {
        &self.event_bus
    }

    /// The site the backend was configured with.
    pub fn site(&self) -> Option<SiteLocation> {
        self.site
    }

    /// Why this backend has no camera, focuser or filter wheel, when it
    /// has none because of how it was connected: it was given no key.
    /// `None` when the main service is connected.
    pub fn unavailable(&self) -> Option<&'static str> {
        self.main.is_none().then_some(MAIN_SERVICE_NEEDS_A_KEY)
    }

    /// The connection to the mount service, for what the neutral traits do
    /// not cover (with [`scopinator_asiair::mount::MountClient`]).
    pub fn mount_connection(&self) -> &Arc<ControlConnection> {
        &self.mount
    }

    /// The mount as its concrete type.
    pub fn asiair_mount(&self) -> &Arc<AsiairMount> {
        &self.mount_device
    }

    /// The main camera as its concrete type, if a key was given.
    pub fn asiair_camera(&self) -> Option<&Arc<AsiairCamera>> {
        self.main.as_ref().map(|main| &main.camera)
    }

    /// The focuser as its concrete type, if the ASIAIR has one.
    pub fn asiair_focuser(&self) -> Option<&Arc<AsiairFocuser>> {
        self.main.as_ref()?.focuser.as_ref()
    }

    /// The connection to the main service, if a key was given.
    pub fn main_connection(&self) -> Option<&Arc<ControlConnection>> {
        self.main.as_ref().map(|main| &main.control)
    }

    /// The connection to the image service, if a key was given.
    pub fn image_connection(&self) -> Option<&Arc<ImageConnection>> {
        self.main.as_ref().map(|main| &main.image)
    }

    /// Told each time a control service is connected to again after its
    /// socket was lost. The ASIAIR may have restarted in between, and one
    /// that has restarted has no mount attached and no camera or focuser
    /// open: whoever opened them opens them again on hearing this.
    ///
    /// No reconnect is left out, however quickly it happens. A receiver
    /// that falls more than sixteen behind is told it has lagged, and
    /// should take that as both services having come back.
    pub fn restored(&self) -> broadcast::Receiver<AirService> {
        self.restored.subscribe()
    }
}

/// Tell `restored` each time `connection` has a new socket.
async fn watch_restored(
    service: AirService,
    connection: Arc<ControlConnection>,
    restored: broadcast::Sender<AirService>,
) {
    let mut states = connection.watch_state();
    let mut seen = connection.session();
    loop {
        // The session number goes up before the state says `Ready`, so a
        // drop and return too quick to be seen as two states still shows
        // here.
        let (state, session) = (*states.borrow_and_update(), connection.session());
        if session != seen && state == LinkState::Ready {
            seen = session;
            tracing::info!(?service, session, "the ASIAIR is connected to again");
            let _ = restored.send(service);
        }
        if matches!(state, LinkState::Closed | LinkState::AuthFailed)
            || states.changed().await.is_err()
        {
            return;
        }
    }
}

impl Drop for AsiairBackend {
    fn drop(&mut self) {
        for watcher in &self.watchers {
            watcher.abort();
        }
    }
}

#[async_trait::async_trait]
impl Backend for AsiairBackend {
    fn id(&self) -> DeviceId {
        self.id.clone()
    }

    fn kind(&self) -> &'static str {
        "asiair"
    }

    fn mount(&self) -> Option<Arc<dyn Mount>> {
        Some(Arc::clone(&self.mount_device) as Arc<dyn Mount>)
    }

    /// The main camera, with a key; nothing without one.
    async fn cameras(&self) -> Result<Vec<Arc<dyn Camera>>, ScopinatorError> {
        Ok(self
            .main
            .iter()
            .map(|main| Arc::clone(&main.camera) as Arc<dyn Camera>)
            .collect())
    }

    /// The focuser, if a key was given and the ASIAIR opened one when the
    /// backend connected.
    fn focuser(&self) -> Option<Arc<dyn Focuser>> {
        let focuser = self.main.as_ref()?.focuser.as_ref()?;
        Some(Arc::clone(focuser) as Arc<dyn Focuser>)
    }

    fn filter_wheel(&self) -> Option<Arc<dyn FilterWheel>> {
        None
    }

    /// Close every connection, and return once they are closed. The mount
    /// stays attached to the ASIAIR: detaching it would make the ASIAIR
    /// forget its site (`mount().disconnect()` does detach it).
    async fn disconnect(&self) -> Result<(), ScopinatorError> {
        for watcher in &self.watchers {
            watcher.abort();
        }
        if let Some(main) = &self.main {
            // An exposure left running would wedge the ASIAIR.
            main.camera.release().await;
            main.image.shutdown().await;
            main.control.shutdown().await;
        }
        self.mount.shutdown().await;
        Ok(())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
