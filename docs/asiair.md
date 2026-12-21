# The ASIAIR backend

`scopinator` connects to a ZWO ASIAIR (a standalone Mini, Plus or Pro, or a camera with one
built in) over the ASIAIR's own network protocol, the one its phone app uses (feature `asiair`,
off by default).

**State of this backend.** It is being built, and nothing in it has been run against a real
ASIAIR yet: everything is tested against a simulated one. Today the backend has the mount, the
focuser and the main camera, the camera **without decoded images**: see "The camera". There is
no filter wheel yet: `filter_wheel()` returns nothing. What is known about
the protocol comes from <https://github.com/cpius/air-control>, which documents it from the
app and from one rig (an ASI585MC Air with an AM5N, firmware 43.97).

```rust
use scopinator::backend::asiair::{AsiairConfig, InteropKey};

let manager = scopinator::DeviceManager::new();

// The mount only: no key needed.
let id = manager.add_asiair("192.168.1.70".parse()?).await?;

// Mount, cameras, focuser and filter wheel: with your key.
let key = InteropKey::from_pem(&std::fs::read_to_string(key_path)?)?;
let config = AsiairConfig::default().with_key(key);
let id = manager.add_asiair_with_config("192.168.1.70".parse()?, config).await?;
```

## The services

| Port | Verification | What it serves | Connected |
|---:|---|---|---|
| 4400 | none | mount and guiding | always |
| 4700 | RSA challenge | cameras, focuser, filter wheel, plate solving | with a key |
| 4800 | none | the main camera's images | with a key |

The ASIAIR closes a control socket that has been idle for about 15 seconds and resets an image
socket that has been silent for about 4, so each connection sends a small request of its own
when nothing else is going over it. A connection that is lost is opened again, and verified
again, by itself. The ASIAIR may have restarted in between, and one that has restarted has no
mount attached and no camera open; `AsiairBackend::restored()` reports each time a control
service has come back.

## The key

The main service serves only a client that has signed its challenge (`get_verify_str`, then
`verify_client`) with an RSA key. An unverified client is not refused: its requests are
dropped without an answer.

This library contains no key. Each user supplies their own, as a PEM file, through
`AsiairConfig::with_key`. Keep the key out of any repository.

Without a key, connecting is not an error. The backend then has the mount service only, and
`AsiairBackend::unavailable()` gives the reason there is no camera, focuser or filter wheel.
A key that the ASIAIR refuses is an error (`AsiairError::AuthFailed`), and nothing stays
connected.

### Interoperability notice

The key and the challenge signing are used for interoperability purposes under 17 U.S.C.
§ 1201(f) (the DMCA interoperability exemption), enabling independent programs to interoperate
with ZWO devices via the challenge-response authentication their firmware requires.

The legality of key use varies by jurisdiction. You are solely responsible for ensuring
compliance with the laws of your region.

## The phone app

The ASIAIR has one state, and every client shares it: which page it is on (preview, focus,
autorun, ...), which camera and focuser are open, what the camera is doing. The phone app
changes that state as it is used, and so does this backend. Running both at the same time is
not supported: each will find the device in a state the other left it in.

## The mount

`backend.mount()` is the mount the ASIAIR has attached, as a `Mount`.

- **Connecting.** When the backend connects, the ASIAIR is asked to attach its mount, unless
  one is attached already. An ASIAIR without a mount is not an error: the mount is handed out
  unconnected, and `connect()` on it can be tried again. Disconnecting the backend leaves the
  mount attached; `mount.disconnect()` detaches it.
- **The site.** Attaching a mount makes the ASIAIR forget its site, some seconds *after* it has
  reported the mount attached, and a site written in between is undone. With
  `AsiairConfig::with_site`, the mount writes the site and reads it back until it has stayed
  for six seconds (it gives up after thirty), on connecting and each time the ASIAIR comes
  back from a restart. `set_site` does the same. An ASIAIR with no site holds latitude 0,
  longitude 0: `get_site` then answers `NotReady`, and every altitude and azimuth is wrong.
- **Slews.** `slew_to_coordinates` returns when the ASIAIR has accepted the slew. The ASIAIR
  then reports on it in events, and `is_slewing` goes by those. A mount that refuses a goto
  (the ASIAIR's code 300, a known state of an AM5) is an error with that code, and the goto
  is not sent again.
- **Parking.** `park` sends the ASIAIR's park, which on an AM5 is "go home". The ASIAIR is not
  known to say whether a mount is parked, so `is_parked` is true only after a park started
  from this program has ended, until this program moves the mount or sees it slew.
- **Moving by hand.** `move_axis` moves at the rate selected on the ASIAIR, whatever speed is
  asked for, and **keeps moving until `stop_motion`**. Stopping one axis stops both.
- Not available: unpark, find home, side of pier, pulse guiding, slewing to an altitude and
  azimuth.

## The camera

`backend.cameras()` is the ASIAIR's main camera, as a `Camera` (with a key).

- **Which camera.** The one named with `AsiairConfig::with_camera`, or else the one with the
  largest sensor of those the ASIAIR sees (the other is, as a rule, the guide camera). It is
  opened when the backend connects, unless it is open already. Disconnecting the backend
  stops an exposure that is under way and leaves the camera open.
- **Exposures.** `start_exposure` takes one light frame on the ASIAIR's preview page: it
  stops whatever exposure there is, sets the binning, the gain (if given) and the exposure
  time, and starts. Only the whole sensor, with the same binning on both axes; an offset, a
  part of the sensor, a read-out mode or another frame type is refused before anything is
  sent.
- **The wait between exposures.** On the preview page the ASIAIR plate solves and annotates
  every frame, some six seconds of work, and an exposure started during it is accepted and
  silently dropped. A new exposure is therefore held back until the ASIAIR reports that work
  over, or for ten seconds. An exposure that is dropped all the same, or one whose end is
  never reported, is told as a failure by `image_ready`.
- **Images are not decoded yet.** What the ASIAIR's image file contains has not been recorded
  from a device, and its layout is not guessed at. `get_image` fetches the frame, checks it,
  and answers `NotSupported`. `AsiairCamera::fetch_frame` (through
  `AsiairBackend::asiair_camera`) gives the files of the archive as they came.
- **Stale frames.** The ASIAIR's reply cannot tell a new frame from the one before, so the
  contents are compared: the frame of an earlier exposure, served again, is an error.
- **After the ASIAIR's own autofocus** every exposure fails with its code 238 until the camera
  is closed and opened again. On a 238 the camera does that, once, and says so in the error.
- No cooler control.

## The focuser

`backend.focuser()` is the focuser the ASIAIR drives (a ZWO EAF), as a `Focuser`, when a key was
given and the ASIAIR opened a focuser as the backend connected. An ASIAIR without one has
`None`. The first focuser is used; `AsiairConfig::with_focuser` takes another by its number.

- Positions are absolute steps from 0 to the focuser's `max_step`. A position outside that is
  refused before anything is sent.
- **No backlash compensation.** Neither this backend nor the ASIAIR takes up the slack of the
  gears. A program that needs repeatable positions arrives from one side itself.
- `is_moving` goes by the ASIAIR's `FocuserMove` event when it reports a move complete or
  failed, and otherwise by the focuser's own state.
- `halt` uses a request (`stop_focuser`) whose name has not been seen to work on a device. On
  an ASIAIR that does not know it, `halt` is `NotSupported`.

## Events

The backend puts on the event bus what the ASIAIR reports, with the instrument's id
(`asiair:<host>`) and the device as the source:

| The ASIAIR reports | Event |
| --- | --- |
| a slew under way (the first report of it) | `SlewStarted` |
| a slew complete | `SlewCompleted`, with the position if given |
| a slew failed | `SlewFailed`, with its words and code |
| a park, asked for through this library, complete | `Parked` |
| a park failed | `Error` (`park`) |
| an exposure started | `ExposureStarted` |
| an exposure complete | `ExposureCompleted`, then `ImageReady` |
| an exposure failed | `Error` (`exposure`) |
| a focuser move complete | `FocuserMoveCompleted`, with the position if given |
| a focuser move failed | `Error` (`focuser move`) |
| a connection lost | `Disconnected`, once until all are back |
| all connections up | `Connected` |

These come from the ASIAIR's own reports, so a slew or an exposure started in the phone app
is told like one started here, and an exposure the ASIAIR accepts and drops has no
`ExposureStarted`. Its plate solving, annotating, guiding and health reports are not
translated. A deliberate `disconnect()` emits nothing.

## Finding an ASIAIR, and the command-line tool

An ASIAIR has no discovery protocol of its own that is known. It answers the ASCOM Alpaca
discovery broadcast (it serves its cameras over Alpaca), so `discover_all` asks each host that
answers that broadcast, on port 4400, whether it is an ASIAIR, and reports those that are with
`backend_kind` `asiair`. This needs the `alpaca` feature as well; without it no ASIAIR is
found. The same host is also reported as an `alpaca` server, since both backends can reach it.
What is found has no name. Nothing is swept: an ASIAIR that does not answer the broadcast is
reached by its address (`DeviceManager::add_asiair`).

The command-line tool takes an ASIAIR as `--host asiair://HOST` (or `--backend asiair`), with
no port:

```sh
scopinator status --host asiair://192.168.1.70
scopinator goto   --host asiair://192.168.1.70 --ra 5.588 --dec -5.39
scopinator park   --host asiair://192.168.1.70
```

Without `--interop-pem` it reaches the mount only.

## Units

The ASIAIR's mount coordinates are of date (JNow), right ascension in hours and declination in
degrees. Exposure times are in microseconds on the wire. The backend converts to the units of
the neutral traits.
