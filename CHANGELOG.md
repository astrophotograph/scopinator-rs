# Changelog

Notable changes to the scopinator workspace. All crates share one version and are released
together. Versions before 1.0 may break API in a minor release; each entry says when it does.

## [Unreleased]

### Added

- New crate `scopinator-zwo`: the wire-level code that a Seestar shares with other ZWO
  devices, moved out of `scopinator-seestar` so that an ASIAIR backend can use it without
  depending on the Seestar crate. It holds the 80-byte image-socket header (`frame`), the
  JSON-line helpers and `MAX_LINE_BYTES` (`json_rpc`), `Registry`, `ReconnectPolicy` and the
  stall limits (`stall`). `scopinator-seestar` re-exports all of it under the paths it had
  (`protocol::frame`, `protocol::json_rpc`, `connection::registry`, `connection::reconnect`),
  so nothing in its API has moved. When releasing, publish `scopinator-zwo` before
  `scopinator-seestar`.
- `scopinator-zwo::key`: `InteropKey` and `sign_challenge` (RSA PKCS#1 v1.5 over SHA-1, the
  signature `verify_client` takes), moved out of `scopinator-seestar::auth`, which re-exports
  `InteropKey`. The key also gains `unwrap_oaep_sha256`, which is what the Seestar crate uses
  to open firmware 10.03's key envelope.
- New crate `scopinator-asiair`, for the ZWO ASIAIR's own protocol. So far it holds only its
  error type and, for its tests, a scriptable fake ASIAIR (`tests/common`): the main, mount
  and image services on loopback ports, with the main service's RSA challenge gate.
- `scopinator-asiair::connection::ControlConnection`: one JSON-line socket to an ASIAIR's
  main (4700) or mount (4400) service. With a key it signs the ASIAIR's challenge before
  anything else is sent; it sends a keepalive request when the socket would otherwise sit
  idle (the ASIAIR hangs up after about 15 s); and when the socket closes or goes quiet it
  fails the requests that were waiting with `Disconnected` and reconnects, verifying again.
  A key refused on a reconnect ends the attempts. Tested against the fake only.
- `scopinator-asiair::connection::ImageConnection`: the ASIAIR's image socket (4800).
  `current_image` fetches the frame the device holds as an `AirFrame`: the header and the
  members of the zip archive, by name, not decoded (what the image file is has yet to be
  captured from a device). `there is no image now` is `AsiairError::NoImage`. A
  `test_connection` heartbeat keeps the socket from being reset; a request that times out
  closes and reopens the socket, since a late reply cannot be told from the next one;
  `AirFrame::content_digest` tells two frames apart by their contents. Tested against the
  fake only.
- `scopinator-asiair::mount::MountClient`: the mount service's requests (attach, pointing,
  state, tracking, goto, sync, park, abort, directional moves, site, clock), with the unit
  in the name of every field (right ascension in hours, the rest in degrees, of date) and
  targets, sites and times checked before they are sent. `scopinator-asiair::event::MountEvent`
  for `ScopeGoto`, `ScopeHome` and the attach events; `AirErrorCode` names the ASIAIR's
  error codes. Tested against the fake only.
- `scopinator-asiair::camera::CameraClient` and `scopinator-asiair::focuser::FocuserClient`:
  the main service's requests for the main camera (open by name, page, binning, exposure as
  a `Duration` sent in microseconds, gain, start and stop) and the focuser (open by id,
  position, state, absolute move), and `event::MainEvent` for `Exposure`, `FocuserMove`,
  `PlateSolve`, `Annotate` and `PiStatus`. Tested against the fake only.
- `scopinator`: feature `asiair` (off by default) and `backend::asiair::AsiairBackend`, a
  ZWO ASIAIR as a `Backend`, with `DeviceManager::add_asiair` and `add_asiair_with_config`.
  So far it opens and keeps the connections: the mount service always, and the main and
  image services when `AsiairConfig` has an interop key. Without a key it connects with the
  mount service only and `unavailable()` says why; a refused key is an error. `restored()`
  reports each time a control service has been reconnected to. The devices come later:
  `mount()`, `cameras()`, `focuser()` and `filter_wheel()` return nothing yet. See
  `docs/asiair.md`. `ScopinatorError::Asiair` is the new error variant under the feature.
- `scopinator`: `backend::asiair::AsiairMount`, the mount attached to an ASIAIR as a `Mount`,
  handed out by `AsiairBackend::mount()`. Targets are converted to the equinox of date
  before they are sent; a slew's end and failure come from the ASIAIR's events; the site
  given in `AsiairConfig` is written until it stays, on connecting and after the ASIAIR
  restarts. `is_parked` knows only of parks started from this program, and `move_axis` moves
  at the rate selected on the ASIAIR until `stop_motion`. Tested against the fake only: it
  has not moved a real mount.
- `scopinator`: `backend::asiair::AsiairCamera`, the ASIAIR's main camera as a `Camera`,
  handed out by `AsiairBackend::cameras()` when a key was given. It takes single light frames
  on the preview page, holds a new exposure back while the ASIAIR works on the frame before
  (which would otherwise make it drop the exposure silently), reports a dropped or failed
  exposure through `image_ready`, and refuses a frame the ASIAIR has served before.
  **`get_image` does not decode yet** and answers `NotSupported`: the image file's contents
  have not been recorded from a device. `fetch_frame` gives the file as it came. Tested
  against the fake only.
- `scopinator`: `backend::asiair::AsiairFocuser`, the focuser an ASIAIR drives as a
  `Focuser`, handed out by `AsiairBackend::focuser()` when the ASIAIR has one. Absolute
  moves within the focuser's range, relative moves from its position, no backlash
  compensation; `halt` is `NotSupported` on an ASIAIR that does not know `stop_focuser`.
  Tested against the fake only.
- `scopinator`: the ASIAIR backend emits unified events from what the ASIAIR reports: slew
  started, completed and failed, exposure started and completed, image ready, focuser move
  completed, errors, and `Connected`/`Disconnected` once per instrument. See "Events" in
  `docs/asiair.md`. `AsiairCamera::new` and `AsiairFocuser::new` take no event bus: a device
  built outside an `AsiairBackend` emits nothing (the mount still emits `Parked`).
- `scopinator-cli`: an ASIAIR as a target, `--host asiair://192.168.1.70` or
  `--backend asiair`, for `status`, `goto`, `park` and `unpark`. It takes no port.
  `--interop-pem` supplies the key for its main service; without it only the mount is
  reached.
- `scopinator`: `discover_all` finds ASIAIRs (`backend_kind` `asiair`) among the hosts that
  answer Alpaca discovery, by asking each on port 4400; `backend::asiair::AsiairDiscoverer`
  and `is_asiair`. It needs the `alpaca` feature too. An ASIAIR is now reported twice, as
  `asiair` and as `alpaca`.
- `scopinator-asiair`: `ControlConnection::session`, the number of the socket in use, which
  goes up on each reconnect; and `InteropKey` re-exported at the crate root.

### Changed

- **Breaking, in type only:** `InteropKey::from_pem` returns `scopinator_zwo::key::KeyError`
  where it returned `SeestarError::InteropKeyLoad`. The message is the same, and
  `SeestarError` implements `From<KeyError>`, so a `?` in a function that returns
  `SeestarError` (or a boxed or `anyhow` error) compiles as before. Code that matched on
  `Err(SeestarError::InteropKeyLoad(_))` straight from `from_pem` needs to match `KeyError`.

### Fixed

- A Seestar that hung, or dropped off the network without closing its sockets, was never
  noticed: the client stayed "connected", every command ran out its response timeout, and no
  reconnect was tried. A connection on which the telescope has sent something and then sends
  nothing for `RECEIVE_TIMEOUT` (30 s; it answers a heartbeat every 5 s) is now closed and
  opened again, as is one where a write waits longer than `WRITE_TIMEOUT` (10 s). Both the
  control and the imaging connection do this. Commands waiting for a reply fail with
  `Disconnected` when it happens. A connection on which the telescope has never sent anything
  is left as it was. Tested against a simulated telescope only.

## [0.10.2] - 2026-12-21

A release of `scopinator-seestar` alone, made from 0.10.1 on the `release-0.10` branch with
this one fix. The other crates stayed at 0.10.1, and so do the version numbers on `main`:
the next release from `main` must be above 0.10.2.

### Fixed

- `scopinator-seestar`: the image socket is reconnected after the telescope (or a proxy in
  front of it) closes it. Before, the close made the imaging task panic (`JoinHandle polled
  after completion`) and end: no frames arrived again, and `is_imaging_connected()` went on
  answering `true`, until the client was disconnected and connected again. The same held
  for a read error and for the receive timeout on that socket.

## [0.10.1] - 2026-12-03

### Fixed

- `SeestarClient::shutdown` left the control socket open: the task reading from it was never
  stopped, so the connection lasted until the program ended and went on holding one of the
  telescope's few client places. `shutdown` now closes both sockets and returns once they
  are closed (waiting at most `SHUTDOWN_TIMEOUT`, 2 s). It also ends a connection attempt,
  a handshake or a reconnect wait at once, where before each ran its course first, and
  abandons a write in progress, so a telescope that has stopped reading cannot hold it up.
  Checked on a Seestar S50: two connections established before the call, none after.

### Changed

- The examples of `scopinator` that need the `seestar` or `alpaca` feature now say so
  (`required-features`), so a build without the feature skips them instead of failing.

## [0.10.0] - 2026-12-03

### Added

- `SeestarClient::access_point`: the name and password of the telescope's own Wi-Fi network.
  Firmware 9.75 and later give the password as a protected string (`enc1`), which the client
  now opens with the session of the handshake's key envelope; older firmware gives it as it
  is. `scopinator_seestar::rpc1::Fields` and `FieldContext` are the codec. Reading only: there
  is still no call that changes the telescope's network. Read on a Seestar S30 on firmware 9.75 (`probe_access_point` example).
- `sequencer::Sequence::finished_at`: when a sequence ended, however it ended.
- Fuzz targets for the INDI stream parser, the FITS reader and the `rpc1` record opener, run
  nightly with the others.

### Changed

- `scopinator_seestar::auth::Negotiated` is now `#[non_exhaustive]`, and has a new field,
  `encrypt_messages`. Its `session` is now present whenever the telescope's key envelope
  could be opened (firmware 9.75 too), not only when messages are to be encrypted; test
  `encrypt_messages` for that.
- On firmware 9.75 the client now opens the key envelope it used to ignore. An envelope that
  does not open is not an error there.

### Fixed

- Sequencer: a sequence paused while its last command ran never completed. Its task ended
  without finishing it, and resuming left it "running" for good. It now waits to be resumed
  and then completes.
- Sequencer: a command failing at the moment a sequence was stopped could turn "cancelled"
  into "failed". What a sequence ended as now stays.
- Sequencer: `completed_at` was only ever set by `stop`. It still is (it is a public field
  the running task cannot reach); `finished_at()` is set for every ending.
- `scopinator-indi`: the parser's limit on the size of one element was applied only to an
  element that arrived in pieces, so one that came whole in a single read passed however
  large. It now applies either way. Not reachable in practice (the client reads 64 KiB at a
  time against a 64 MiB limit), but the limit now means what it says.

### Documentation

- `SeestarClient::view_plan_state` says what the spec has since learned about plans: the view
  state is not the plan's and reads `cancel` at every hand-off between targets.

### Tests

- Property tests of the sequencer's start, pause, resume and stop in any order, of the
  backends' conversion helpers (Alpaca axis rates, INDI slew rates, longitudes, image planes
  and mosaics), and that an INDI stream gives the same messages wherever it is cut.

## [0.9.0] - 2026-12-03

An INDI backend, and support for the encrypted control connection of Seestar firmware 10.03.

> **Firmware 10.03 support is untested on a telescope.** It was written from the
> [seestar-spec](https://github.com/zmerlynn/seestar-spec) and checked against that project's
> reference implementation and against a simulated telescope that enforces the firmware's
> rules as the spec describes them. No telescope running 10.03 has been tried with this
> release. If you have one, please report what `scopinator status` does. Telescopes on older
> firmware are handled as before.

The INDI backend has been run against INDI's simulator drivers only, not against real
hardware. `auth::Negotiated` gained a public field (see Changed).

### Added

- **Seestar firmware 10.03.** That firmware takes control requests only as encrypted records
  (`rpc1`) once the handshake is done, and closes the connection on anything else, so earlier
  releases cannot keep a control connection to it. The client now does this by itself: it
  unwraps the key envelope of the `verify_client` reply with the interop key it signed with,
  and from then on seals every request, the heartbeat included, and opens every reply and
  event. Nothing changes for older firmware, for a connection without an interop key, or for
  the wide camera's port. `SeestarClient::is_encrypted` says which it is, and
  `scopinator_seestar::rpc1` has the record format for anyone who needs it. This follows the
  [seestar-spec](https://github.com/zmerlynn/seestar-spec) at `cb1c987` and matches the known
  answer of its reference implementation; **it has not been run against a telescope on 10.03**.

- `scopinator-indi` can read what an INDI server sends: `protocol::message` (property
  definitions, updates, deletions, text messages) and `protocol::parse::StreamParser`, which
  takes the byte stream in pieces of any size and returns each message as it completes, with
  BLOBs decoded and a limit on how large one element may grow. `protocol::number` reads INDI's
  numbers, sexagesimal included.
- `scopinator_indi::IndiClient`: a connection to an `indiserver` that keeps a live copy of every
  property the server defines (`devices`, `property`, `properties`), sends new values
  (`set_numbers`, `set_switches`, `set_text`, each checked against the definition before
  anything is sent), waits for a property to reach a condition (`wait_for`), broadcasts every
  message (`subscribe`), and reconnects by itself.
- `scopinator_indi::IndiDevice`, a handle to one device (its interfaces and driver, connecting
  it, reading its values), `IndiClient::devices_with` to find devices by kind, and
  `scopinator_indi::standard`, the names of the standard INDI properties.
- BLOBs: `IndiClient::enable_blobs`, `blob_listener` and `next_blob` deliver a camera's frames
  without keeping them, and `scopinator_indi::fits::decode` reads the FITS file a camera sends
  (8 or 16 bits, one plane or three) into pixels.
- The client has been run against `indiserver` 1.9.9 with the telescope, CCD, focuser and
  filter wheel simulators (`examples/indi_check.rs`), and two captures of what that server
  sends are test fixtures. `examples/indi_dump.rs` lists what is in such a capture.
- `scopinator::backend::indi::IndiMount` (feature `indi`): an INDI telescope as a neutral
  `Mount`. Slew (tracking afterwards), sync, abort, park and unpark, tracking and its rate,
  moving an axis by hand, guide pulses, side of pier, site and clock. Targets are converted to
  the equinox of date, which is what INDI's `EQUATORIAL_EOD_COORD` is in. What the mount can
  do follows from the properties its driver has defined. A failed slew is reported once by
  `is_slewing`, and coordinates the driver refuses are an error from the slew itself.
  Checked against `indi_simulator_telescope` with `examples/indi_mount_check.rs`.
- `scopinator::backend::indi::IndiCamera` (feature `indi`): an INDI CCD as a neutral `Camera`.
  Exposures with a duration, binning, a subframe, kind of frame, gain and offset (wherever the
  driver keeps them), each setting sent only when it differs from what the camera has. The
  image arrives by itself as FITS and is kept until `get_image` takes it: 8 or 16 bits, mono,
  Bayer or three planes. Cooler, target temperature and cooler power where the driver has
  them. A failed exposure is reported once. Checked against `indi_simulator_ccd` with
  `examples/indi_camera_check.rs`.
- `scopinator::backend::indi::IndiFocuser` and `IndiFilterWheel` (feature `indi`). The
  focuser moves to a position when its driver has one and by amounts otherwise (inward for a
  negative offset), refuses a position outside its travel before sending anything, and halts
  where the driver can. The wheel counts positions from zero where INDI counts slots from one,
  and gives a filter with no name in the driver `Filter n`. A move or turn that fails is
  reported once. Checked against `indi_simulator_focus` and `indi_simulator_wheel` with
  `examples/indi_focus_wheel_check.rs`.
- `scopinator::backend::indi::IndiBackend` and `IndiConfig` (feature `indi`): one INDI server
  as a `Backend`. It finds the server's devices by what their drivers say they are, takes the
  first telescope, focuser and filter wheel and every camera (or the ones named in the
  configuration), and connects them. A filter wheel that is only a filter wheel is preferred
  to one built into a camera. `DeviceManager::add_indi` and `add_indi_with_config` add one,
  and `DeviceManager::connect` takes a `Discovered` of kind `indi`. INDI has no discovery, so
  there is no discoverer. `examples/indi_info.rs` prints what a server has.
- The INDI backend reports on the event bus what the server sends, without polling: slews
  started, completed and failed, parked and unparked, tracking, exposures started and
  completed, images ready, focuser moves completed, filters changed, and the server lost and
  found again. A property that only repeats itself (a tracking mount's position) is no event.
- `scopinator_indi::IndiClient::link_status`: the connection as it changes, with a count of
  reconnections, so that an outage too short to see is still known.
- The command line program takes an INDI server as `--host indi://HOST[:PORT]` (port 7624
  unless given) or `--backend indi`, for `status`, `goto`, `park` and `unpark`.
- `tools/indi-sim.sh` (`just indi-sim-test`) runs the INDI backend against `indiserver` with
  the telescope, CCD, focuser and filter wheel simulators: an installed `indiserver` in a
  private network namespace, or a container published on 127.0.0.1. The suite is
  `crates/scopinator/tests/indi_sim.rs`, and runs nightly in the `Extended` workflow.
  `docs/indi.md` describes the backend, the run and what it found.
- Not there yet for INDI: switches.

### Fixed

- `scopinator_indi::protocol::xml::serialize_command` escapes names and values, so a device
  name or text value with `"`, `<` or `&` in it no longer produces broken XML.
- `scopinator-indi`: an update for a property that was defined as another kind of vector (a
  `setNumberVector` for a switch, say) is ignored. It used to put its values into the property,
  and stopped a debug build. Found by a property test of the store against a model.
- INDI events: a focuser whose driver never reports `Busy` (the simulator's) now reports its
  moves. Found by the run against the simulators.
- `scopinator-seestar`: when the control connection is lost, the task that writes to it is
  stopped before the requests still waiting are answered with `Disconnected`. It could pick up
  one more command after that, which then waited out its whole response timeout. Found by
  reading the code for a loom model, which now shows it (`just loom`).

### Changed

- `scopinator_seestar::auth::Negotiated` has a new public field, `session`. Code that builds
  one by hand needs it.

### Tests

- Property tests of the Seestar backend's autofocus, plate solve and goto bookkeeping against
  any order of events, and of the INDI property store against a model of the protocol.
- `just loom` checks every interleaving of a request being sent, answered and flushed on the
  Seestar control connection. It is not part of `just ci`.

## [0.8.4] - 2026-11-27

### Added

- `SeestarClient::set_identity` and `ClientIdentity`: tell the telescope this client's name and
  id (`cli_name`, `cli_uuid`). It is sent at once and again whenever the control connection is
  re-established, and `identity()` reads it back. A Seestar S30 on firmware 9.75 accepts it;
  the 6.70 and 7.06 captures show it refused, which `set_identity` reports as an error. Guest
  mode and the master role are not covered.
- `seestar_verify` has an `identity` stage.

### Verified

- `sync_to_coordinates` over Alpaca on a Seestar S30: an Alpaca slew from park was 2.03 degrees
  off; after a sync to the plate-solved position the same slew was 0.028 degrees off, and six
  returns from a few degrees away stayed within 0.042 degrees.

## [0.8.3] - 2026-11-27

### Added

- `examples/alpaca_verify.rs`: an Alpaca server's mount and camera through the neutral traits,
  one stage at a time (slew, sync, tracking, axis moves, guide pulse, abort, camera options,
  park), with the backend's events printed. `seestar_verify` has a `view` stage.

### Fixed

- `Mount::move_axis` on an equatorial Alpaca mount moved the primary axis the wrong way: a
  positive speed decreased the right ascension, where the trait says it increases it. A
  positive Alpaca rate turns that axis towards increasing hour angle, so the rate is now sent
  with its sign reversed on a mount aligned `Polar` or `GermanPolar`. Alt-az mounts, and mounts
  that do not report their alignment, are driven as before. **Code that had compensated for
  the wrong direction needs its sign turned back.**

### Verified

- More of the Alpaca backend on a Seestar S30: tracking, axis moves, guide pulses, abort, gain,
  exposure abort and every poller event. A slew made after the telescope has centred a target
  natively landed 0.011 degrees from where it was sent, which also confirms the server's
  coordinates are of date. The S30's server ignores subframes. See
  `docs/protocol/hardware-observations.md`.

## [0.8.2] - 2026-11-27

### Added

- Alpaca `switch` devices. `scopinator-alpaca` has `AlpacaSwitch` (the switches of one device
  by id: name, description, value, range, step, whether it can be written) and
  `AlpacaClient::get_property_with` for properties that take parameters. An `AlpacaBackend`
  connects every switch device on the server: `Backend::switch()` is the lowest-numbered one,
  as an `AlpacaSwitchDevice`, and `AlpacaBackend::alpaca_switches()` has them all. What each
  switch is gets read once, on connecting; a switch that gives no range counts as on/off.
  Tested against the OmniSim simulator.
- `examples/alpaca_info.rs` prints what an Alpaca server has through the neutral traits, and
  with `--exercise` uses everything but the mount; `--mount RA DEC` unparks, slews, takes a
  frame and parks.

### Verified

- The Alpaca backend against real hardware for the first time: a Seestar S30's built-in Alpaca
  server (1.3.1-1). Camera, focuser, filter wheel and switch were read and used, and the mount
  unparked, slewed and parked. A slew through Alpaca is not centred by plate solving, so it
  lands less exactly than a goto through the Seestar backend. See
  `docs/protocol/hardware-observations.md`.

## [0.8.1] - 2026-11-27

### Fixed

- `PlateSolver::start_solve` on a Seestar always ended in "the solve finished without a
  position". The telescope reports a finished solve twice, and for a solve asked for by hand
  only the first report has the position; the second replaced it with a failure. The first is
  now kept. Solves the telescope ran itself during a goto were not affected.

### Added

- A Seestar's `PlateSolution` has `field_of_view_deg`, from the telescope's solve result.

## [0.8.0] - 2026-11-27

Stacking moves to where it belongs. A Seestar's camera is its live view; its stack is its
`LiveStacker`; and the sequencer uses whichever the instrument has. **Breaking**: see the
upgrade notes.

### Breaking

- `SeestarCamera` no longer stacks. `start_exposure` starts the star view (if none is running)
  and its frame stream, and does not send `iscope_start_stack`; `get_image` returns the next
  frame of the live view, not the stack; `image_ready` is true while a view runs;
  `abort_exposure` stops the stream and leaves the view. Starting the view does not move the
  mount, and a view left by a goto keeps its target.
- `CameraStatus::stacked_frames` and `dropped_frames` are gone. `LiveStacker::progress` has
  them.
- `ExecutionContext` (the sequencer's devices) is `#[non_exhaustive]` and has more members:
  observer, live stacker, autofocus, focuser, filter wheel and a frame sink. Build it with
  `ExecutionContext::from_backend(&backend).await?`, or `ExecutionContext::new(mount)` and the
  `with_` methods.
- The sequencer's `StartImaging` honours `count`, which it used to ignore. With a live stacker
  it starts a stack and, given a count, waits for that many frames and stops it. Without one it
  takes single exposures with the camera and hands each to the context's `FrameSink`: `count`
  of them, or in the background until `StopImaging` when there is no count. It used to start
  one exposure and return.
- The sequencer's `GoToTarget` uses the instrument's `Observer` when it has one, and waits until
  the telescope is on target. On a Seestar that includes plate solving: a goto that cannot
  solve now fails the command, where it used to count as arrived once the mount stopped.
- `SequencerCommand` is `#[non_exhaustive]`.
- `scopinator_seestar::event::AutoFocusEventData` has `error` and `code` members, so code that
  builds one by hand needs them.

### Added

- A Seestar has a focuser and a filter wheel as a `Backend`: `SeestarFocuser` (absolute, in
  motor steps; `halt` stops a move; a position beyond the travel is `OutOfRange`, where the
  telescope itself would run to the end) and `SeestarFilterWheel` (the telescope's own names,
  `dark`, `IRCUT` and `LP` on an S30, at positions counted from zero). Their ids end in
  `:focuser` and `:filterwheel`. `Backend::focuser()` and `filter_wheel()` returned `None` for
  a Seestar before.
- `Switch`, a device trait for outputs that are switched or set (dew heaters, power ports, a
  flat panel's brightness): `switches`, `get`, `set`, and `get_bool` / `set_bool` on top of
  them, with `SwitchInfo` in `scopinator-types`. `Backend::switch()` hands one out; it is `None`
  unless a backend provides it.
- A Seestar's dew heater is switch 0 of `SeestarSwitch` (`seestar::DEW_HEATER`), on or off.
- Sequencer commands `AutoFocus`, `SetFilter` (by `position` or `name`), `Park` and `Unpark`.
- `FrameSink`, for receiving the frames of a camera imaging run in a sequence.
- `seestar_verify` has `camera`, `focuser`, `wheel` and `switch` stages.
- A Seestar's `FilterChanged` event carries the position the wheel arrived at
  (`EventPayload::FilterPosition`, counted from zero, no name) and comes from the
  `:filterwheel` device. It had no payload.

### Fixed

- A failed Seestar autofocus says why when the telescope does: `autofocus failed: no star is
  detected (code 279)`, where it was only `autofocus failed`.
- After a Seestar goto failed, `Observer::acquisition` read `Centring` and `Mount::is_slewing`
  read true for about two seconds, until the failed goto left the telescope's view state. Both
  now read as over once the failure has been reported.

### Verified

- A Seestar takes and reports coordinates in the equinox of date, as the library has assumed
  since 0.7.0: checked on an S30 (firmware 9.75) under the sky. A goto that plate-solves, an
  autofocus that completes and a stack that returns an image were seen there too. See
  `docs/protocol/hardware-observations.md`.

### Changed

- Dependencies no crate used are gone: `socket2` from the workspace, `scopinator-types` from
  `scopinator-alpaca` and `scopinator-indi`, `serde_json`, `tokio` and `tracing` from
  `scopinator-indi`. `serde_json` is a development dependency of `scopinator-types`.

### Upgrading from 0.7

- To stack on a Seestar, use `backend.live_stacker()`: `start_stacking`, `progress`,
  `stacked_image`, `stop_stacking`. Code that called `camera.start_exposure` to start a stack
  and `camera.get_image` to fetch it now gets the live view and one raw frame of it.
- Replace `ExecutionContext { mount, camera }` with
  `ExecutionContext::new(mount).with_camera(camera)`, or `from_backend`.
- A sequence that relied on `StartImaging` returning at once should leave out `count`. With a
  count, the command now runs until the frames are in.

## [0.7.1] - 2026-11-26

Fixes found by running the smart-telescope traits against a Seestar S30 (firmware 9.75) indoors,
where every plate solve fails. Nothing breaks; all the changes are in `scopinator`. Whether a
Seestar takes goto coordinates in the equinox of date is still unconfirmed: that needs stars.

### Fixed

- A Seestar goto that never plate-solves is reported as failed. The telescope tries for about
  six minutes, says so in one event, and goes on showing its live view as it does after a
  success; `Observer::acquisition` answered `OnTarget` and `wait_for_acquisition` returned `Ok`.
  They now return the failure once ("goto failed at AutoGoto: solve failed (code 251)"), and
  `acquisition` is `Idle` after it, not `OnTarget`. `Mount::is_slewing` reports it the same way.
- A plate solve or autofocus that fails in the middle of a Seestar goto no longer ends it. The
  telescope retries with a longer exposure; `acquisition` and `is_slewing` reported a failed
  goto, or `Idle`, while it was still working.
- `SeestarMount::is_parked` is true only when the mount has stopped. The telescope reports its
  arm closed about 35 seconds before a park finishes, so `wait_for_park` returned early.
  `get_mount_status` says `Slewing`, not `Parked`, while a park or a goto from the park position
  is under way.
- `SeestarStacker::progress` says `Stacking` while the telescope prepares a stack (it focuses
  first, for over a minute). It said `Idle`, so `wait_for_frames` gave up after a few seconds.
- `Observer::acquisition` says `Slewing`, not `Centring`, in the first seconds of a Seestar
  goto, before the mount moves.

### Added

- `crates/scopinator/examples/seestar_verify.rs` runs the smart-telescope traits against a real
  Seestar stage by stage (readiness, goto, plate solve, autofocus, stack, park) and prints what
  the telescope and the traits say at each change. **It moves the telescope.**

## [0.7.0] - 2026-11-26

One set of device traits for any telescope, and a second backend to prove it: an ASCOM Alpaca server is now a `Backend` beside the Seestar, with real mount, camera, focuser and filter wheel implementations, tested nightly against the ASCOM Omni Simulators. The traits for smart telescopes (`Observer`, `LiveStacker`, `AutoFocus`, `PlateSolver`) are here too, with Seestar implementations. **It has breaking changes** — see the upgrade section.

### Breaking

- `ExposureSettings` has `frame_type: FrameType` (light, dark, bias, flat) in place of
  `light: bool`, and new `roi` and `readout_mode` fields. It is `#[non_exhaustive]`: build it
  with `ExposureSettings::new(seconds)` and the `with_` methods.
- `CameraCapabilities::pixel_size_um` is split into `pixel_size_x_um` and `pixel_size_y_um`.
- The Seestar cameras refuse an exposure that asks for a dark, bias or flat frame or for a
  region of interest, with `NotSupported`. They used to ignore the request and start a view.
- `UnifiedEvent` has a `source` field (the device of the instrument the event is about) and is
  `#[non_exhaustive]`: build one with `UnifiedEvent::new`. `EventPayload::Error` has a `kind`
  field.
- A Seestar goto that fails is reported as `EventType::SlewFailed`, not `EventType::Error`.
- `Focuser::get_position` is now `focuser_position`, returning a `FocuserPosition`;
  `FilterWheel::get_position` and `set_position` are now `filter_position` (a `FilterPosition`,
  or `None` while the wheel turns) and `set_filter_position`. Filter positions count from zero
  for every backend. Both traits have a required `capabilities()`, with `FocuserCapabilities`
  and `FilterWheelCapabilities`. `FocuserPosition::max_position` is an `Option`.
- `ImageData` describes its pixels with `format: PixelFormat` (`Mono8`, `Mono16`, `Bayer8`,
  `Bayer16`, `Rgb8`, `Rgb16`, `Jpeg`) in place of `bit_depth`, `is_color` and `bayer_pattern`,
  which could not tell an RGB image from a Bayer mosaic. It also has `metadata: FrameMetadata`,
  `expected_len()` and `has_expected_len()`, and is built with `ImageData::new`.
- `SeestarCamera::get_image` returns a JPEG frame as `PixelFormat::Jpeg` instead of failing, and
  fails on a frame whose size does not match its header.
- `DeviceManager` holds any kind of telescope. `add_seestar` and `add_seestar_with_config`
  return the backend's id; `seestar_mount` and `seestar_camera` are gone: use
  `manager.get(&id)` and the `Backend` it returns. `list_backends` returns `DeviceId`s and is no
  longer async, and `disconnect_all` returns a `Result` and empties the manager.
- The device traits have required state queries for operations that take time:
  `Mount::is_slewing`, `Mount::is_parked`, `Camera::image_ready`, `Focuser::is_moving` and
  `FilterWheel::is_moving`. The methods that start those operations are now documented to
  return when the device accepts the request, for every backend; see `docs/device-contract.md`.
- `SeestarMount::is_tracking` returns an error when the device state has no `mount.tracking`
  member, instead of `false`.
- `Device` has two new required methods, `id()` and `info()`. A Seestar's mount and cameras now
  have their own ids under the telescope's (`seestar:<ip>:mount`, `seestar:<ip>:camera`,
  `seestar:<ip>:wide`); the mount and main camera used to report the telescope's id as their
  name. Events still carry the telescope's id.
- `MountCapabilities`, `CameraCapabilities`, `DeviceStatus`, `MountStatus`, `CameraStatus` and
  `ScopinatorError` are `#[non_exhaustive]`, so that fields and variants can be added for other
  telescope backends without another breaking release. Code outside the `scopinator` crate can
  no longer build the structs with a literal: start from `Default::default()` and set fields. A
  `match` on `ScopinatorError` needs a wildcard arm.

### Changed

- `scopinator goto --dec -5.4` works. A negative declination was taken for an option and
  rejected unless written `--dec=-5.4`.
- `AlpacaMount::move_axis` keeps to the rates the mount offers. A mount can list its axis rates
  as separate ranges; a speed that fell between two of them was refused by the mount.
- `SeestarMount::slew_to_coordinates` converts its target to the equinox of date before sending
  it, and `get_coordinates` labels the position it returns `Epoch::JNow`. The epoch of a
  `Coordinates` used to be ignored, so a J2000 position was sent as it was, about 0.37 degrees
  off in 2026. That a Seestar works in the equinox of date comes from the protocol
  specification and has not yet been confirmed on a telescope. `MountCapabilities` has a new
  `equatorial_system` field. `scopinator goto` is unchanged: it still sends the coordinates it
  is given.
- The sequencer's `GoToTarget` waits for the mount to arrive before the next command runs. It
  used to return as soon as the mount accepted the slew, so a following `StartImaging` began
  during the slew. It has two new optional fields, `timeout_seconds` (default 300) and
  `settle_seconds`; code that builds the variant must add them, JSON without them still loads.
- `SeestarMount::get_mount_status` reports `Slewing` and `Parked`. It could only say `Tracking`
  or `Idle` before.
- `scopinator goto` sets the telescope's clock when it is clearly wrong, using this computer's
  local time and time zone. Some models lose their clock when powered off, and a goto does
  nothing without it. `--sync-clock` sets it regardless and no longer switches the telescope to
  UTC; `--no-sync-clock` only warns.
- `scopinator goto` waits for the outcome instead of stopping at "accepted": it reports that the
  mount is slewing, or exits with an error naming the failed stage and code (for example
  `ScopeGoto: mount goto failed (code 501)`), or says the mount never started moving.

### Added

- Traits for smart telescopes, which a `Backend` hands out when its instrument has them:
  `Observer` (readiness, and finding and centring a `Target`), `LiveStacker`, `AutoFocus` and
  `PlateSolver`, with their types in `scopinator-types`, wait helpers (`wait_for_ready`,
  `wait_for_acquisition`, `wait_for_frames`, `wait_for_autofocus`, `wait_for_solution`) and
  the `ScopinatorError::NotReady` kind.
- The Seestar backend implements them: `SeestarStacker` (`LiveStacker`: sub-exposure, LP
  filter, gain and restart applied before `iscope_start_stack`; progress from the view state;
  the stacked image), `SeestarObserver` (`Observer`: clock and site readiness, sky,
  solar-system and scenery targets, acquisition stages), `SeestarAutoFocus` and
  `SeestarPlateSolver`. `SeestarCamera` is unchanged for now and still starts a stack.
- `scopinator` (the command-line tool) works with Alpaca mounts: `--host alpaca://HOST:PORT`,
  or `--backend alpaca` with `--port`, on `status`, `goto`, `park` and the new `unpark`.
  `goto` on an Alpaca mount takes J2000 coordinates (`--jnow` for the equinox of date), turns
  tracking on if needed, waits for arrival (`--timeout`) and reports where the mount ended up.
  `discover` lists Alpaca servers as well as Seestars, with addresses in the form `--host`
  takes. Commands for a Seestar behave as before.
- `tools/alpaca-sim.sh` (`just alpaca-sim-test`) runs the Alpaca backend against the ASCOM
  Alpaca Omni Simulators: it downloads a pinned release, starts it on localhost in its default
  state, runs `crates/scopinator/tests/alpaca_omnisim.rs` and stops it. It runs nightly in CI.
  See `docs/alpaca.md`.
- `scopinator::backend::alpaca::AlpacaBackend`: a whole Alpaca server as a `Backend`. It asks
  the server what devices it has, connects its mount, cameras, focuser and filter wheel
  (`AlpacaConfig` chooses among several), and polls them to put the same events on the bus that
  a Seestar reports by itself: slews, parking, tracking, exposures, focuser and filter moves,
  and the server going away and coming back. `DeviceManager::add_alpaca` connects one;
  `AlpacaDiscoverer` makes Alpaca servers show up in `discover_all`.
- `scopinator::backend::alpaca::AlpacaCameraDevice`: an Alpaca camera as a neutral `Camera`,
  taking real single exposures. It checks the settings against the ranges the camera reports,
  applies binning, subframe, gain and offset, and returns the image as 16-bit samples in rows
  with its `PixelFormat` and metadata. `AlpacaFocuserDevice` and `AlpacaFilterWheelDevice` are
  the first implementations of the neutral `Focuser` and `FilterWheel`.
- `scopinator::backend::alpaca::AlpacaMount` (feature `alpaca`): an ASCOM Alpaca telescope as a
  neutral `Mount`. It reads the mount's capabilities at connect, converts slew and sync targets
  to the equatorial system the mount works in, and maps Alpaca's error numbers onto
  `ScopinatorError` kinds (`Parked`, `NotSupported`, `OutOfRange`, ...).
- `scopinator-alpaca` has typed clients for the four Alpaca device types a telescope setup is
  made of: `AlpacaTelescope`, `AlpacaCamera`, `AlpacaFocuser` and `AlpacaFilterWheel`, over the
  existing raw property client. `AlpacaCamera::image_bytes` fetches an image in the binary
  ImageBytes encoding, and `AlpacaImage::to_row_major_u16` reorders it from Alpaca's
  column-by-column layout into rows. `AlpacaError::NotImplemented` separates "the device does
  not have this" (error 0x400) from other device errors.
- `CameraCapabilities` describes the sensor: type, gain, offset and exposure ranges, maximum
  binning, full well, electrons per ADU, and whether the camera has a region of interest and a
  cooler. `Camera` has `set_cooler`, `set_target_temperature` and `cooler_power`, and
  `CameraStatus` reports the cooler. New types `FrameType`, `Roi` and `SensorType`.
- Event types `SlewFailed`, `Parked`, `Unparked`, `PierSideChanged`, `ImageReady`,
  `FocuserMoveCompleted`, `FilterChanged` and `OperationProgress`, and payloads
  `FocuserPosition`, `FilterPosition` and `Progress`. The Seestar backend emits `Parked`,
  `SlewFailed`, `FocuserMoveCompleted`, `FilterChanged` and progress for autofocus and plate
  solving.
- `scopinator::discovery`: a `Discoverer` trait, `discover_all` to search for every kind of
  instrument at once, and `DeviceManager::connect` to connect to what was found.
  `SeestarDiscoverer` wraps the Seestar's UDP discovery.
- More optional `Mount` members, answering `NotSupported` unless a backend provides them:
  `get_alt_az`, `slew_to_alt_az`, `set_tracking_rate`, `side_of_pier`, `find_home`,
  `is_at_home`, `pulse_guide` and `alignment_mode`, with matching capability flags,
  `GuideDirection`, `AlignmentMode` and a checked `AltAzCoordinates::new`. The Seestar mount
  provides `get_alt_az` and `alignment_mode`.
- `Mount::get_site`, `set_site`, `get_utc` and `set_utc`, with `SiteLocation` and the
  capability flags `can_set_site` and `can_set_time`. On a Seestar, `set_utc` keeps the
  telescope's time zone: it sends local time in the zone the telescope already has. This adds
  the `chrono-tz` dependency to the `seestar` feature.
- `Mount::sync_to_coordinates`, `unpark`, `move_axis` and `stop_motion`, which answer
  `NotSupported` unless a backend provides them, with `MountAxis` and
  `MountCapabilities::can_unpark`. The Seestar mount provides sync (`scope_sync`) and axis
  motion (`scope_speed_move`); it has no unpark request.
- The `Backend` trait: one connected instrument, handing out its mount, cameras, focuser and
  filter wheel as the neutral device traits. `SeestarBackend` implements it, and
  `DeviceManager::add` takes any implementation.
- `wait_for_slew`, `wait_for_park`, `wait_for_image`, `wait_for_focuser` and
  `wait_for_filter_wheel`, with `WaitOptions` (poll interval, timeout, settle time), wait for an
  operation to finish on any backend.
- `Coordinates::to_epoch` converts between J2000 and the equinox of date (precession only).
- `DeviceKind` and `DeviceInfo` (id, kind, name, model, firmware, driver) in `scopinator-types`.
- `ScopinatorError` has kinds a caller can match on for any backend: `Busy`, `Parked`,
  `InvalidState`, `OutOfRange` and `ConnectionLost`, plus `Alpaca` and `Indi` variants behind
  those features and `is_not_supported()`.
- `ScopeGotoEventData` carries `error` and `code` for a failed slew.

### Upgrading from 0.6.0

Nearly all of the breaking changes are in `scopinator` and `scopinator-types`. `scopinator-indi` is unchanged. The other two crates have one small break each:

- `scopinator-alpaca`: `AlpacaError` has a new variant, `NotImplemented`, so an exhaustive `match` needs another arm. Alpaca error 0x400 now arrives as `NotImplemented` rather than `Device { code: 0x400, .. }`.
- `scopinator-seestar`: `ScopeGotoEventData` has two new fields, `error` and `code`, which code building one with a literal must add.

`scopinator` and `scopinator-types`:

- **`DeviceManager`:** `seestar_mount(name)` and `seestar_camera(name)` are gone. Keep the id that `add_seestar` returns and ask for the backend: `manager.get(&id)`, then `backend.mount()`, `backend.cameras()` and so on. `list_backends()` is no longer async and returns `DeviceId`s; `disconnect_all()` returns a `Result`.
- **Structs built with a literal:** `ExposureSettings`, `UnifiedEvent`, `ImageData`, `MountCapabilities`, `CameraCapabilities`, `DeviceStatus`, `MountStatus` and `CameraStatus` are `#[non_exhaustive]`. Use `ExposureSettings::new(seconds)` with the `with_` methods, `UnifiedEvent::new`, `ImageData::new`, and `Default::default()` plus field assignment for the rest. A `match` on `ScopinatorError`, `EventType` or `EventPayload` needs a wildcard arm.
- **`ExposureSettings`:** `light: bool` is `frame_type: FrameType`. A Seestar camera now answers `NotSupported` to a dark, bias or flat frame or a region of interest, where it used to ignore the request.
- **`ImageData`:** read `format: PixelFormat` in place of `bit_depth`, `is_color` and `bayer_pattern`. `SeestarCamera::get_image` can return `PixelFormat::Jpeg`; check the format before treating the bytes as samples.
- **`CameraCapabilities`:** `pixel_size_um` is `pixel_size_x_um` and `pixel_size_y_um`.
- **Focuser and filter wheel:** `Focuser::get_position` is `focuser_position` (a `FocuserPosition`); `FilterWheel::get_position` / `set_position` are `filter_position` / `set_filter_position`, counting from zero. Implementations must add `capabilities()`.
- **Implementing the device traits:** `Device` needs `id()` and `info()`; `Mount` needs `is_slewing` and `is_parked`; `Camera` needs `image_ready`; `Focuser` and `FilterWheel` need `is_moving`. `docs/device-contract.md` says what each method promises.
- **Events:** a failed Seestar goto arrives as `EventType::SlewFailed`, not `EventType::Error`. `UnifiedEvent` has a `source` field and `EventPayload::Error` a `kind` field.
- **Device ids:** a Seestar's mount and cameras have their own ids (`seestar:<ip>:mount`, `seestar:<ip>:camera`, `seestar:<ip>:wide`). Events still carry the telescope's id.
- **`SeestarMount::is_tracking`** returns an error, not `false`, when the device does not report tracking.
- **Sequencer:** code that builds `GoToTarget` must add `timeout_seconds` and `settle_seconds` (both `Option`). The command now waits for the mount to arrive. Saved JSON loads unchanged.
- **Seestar goto coordinates** through the `Mount` trait are now converted to the equinox of date: see the notes.

### Notes

- **Not yet confirmed on a telescope:** that a Seestar takes goto coordinates in the equinox of date (JNow) comes from the protocol specification. `SeestarMount::slew_to_coordinates` converts a J2000 target on that basis, a shift of about 0.37 degrees in 2026. If your gotos land that far off after upgrading, pass `Coordinates` already marked `Epoch::JNow` to send them unchanged, and please report it. `SeestarClient::goto` and `scopinator goto` send what they are given, as in 0.6.0.
- Also written from the specification and recorded sessions, without a run on hardware in this release: `Slewing` and `Parked` in `SeestarMount::get_mount_status`, and `SeestarStacker`, `SeestarObserver`, `SeestarAutoFocus` and `SeestarPlateSolver`.
- The Alpaca backend is tested against the ASCOM Alpaca Omni Simulators, not against a physical mount or camera. See `docs/alpaca.md`.
- `SeestarCamera` still starts a stack for an exposure. That changes in 0.8.0, where stacking moves to `SeestarStacker`.

## [0.6.0] - 2026-11-15

An audit of the Seestar client against the [seestar-spec](https://github.com/zmerlynn/seestar-spec) protocol specification and two real telescopes (S50 on firmware 6.70, S30 on firmware 9.75). 0.5.0 could not talk to firmware 9.75 at all and sent several requests no firmware accepts; this release fixes that. **It has breaking changes** — see the upgrade section.

### Fixed

- **Firmware 9.75 works.** The client now negotiates verification at connect: the RSA handshake when an interop key is configured, the `verify` marker on firmware that still accepts it. On 9.75 the marker no longer passes, so a key is required; without one the client reports `SeestarError::VerificationRequired` instead of timing out on every command.
- **Goto works.** `goto_target` does not exist on the device (it returns "method not found"). The new `SeestarClient::goto` slews with `iscope_start_view`, and the mount backend uses it.
- **`set_setting` tells the truth.** Under the marker the device applies a setting and still reports failure; the new `SeestarClient::set_setting` returns a `SettingOutcome` that says what actually happened.
- **One-shot images** are requested on the image socket, where the device serves them (`request_image`, `get_stacked_image`), and zipped replies (9.75) are unpacked. The image frame header is parsed in full.
- **A queued command is no longer sent after its caller gave up**, which could replay a stale command after a reconnect.
- **An unreadable response fails at once** (`SeestarError::MalformedResponse`) instead of leaving the caller to wait out the timeout.
- **Unknown events are kept**, with their name and payload, instead of being dropped; unknown `state` and charger values parse as `Other`.
- The heartbeat follows the connection's verification mode; reconnects have jitter; "too many clients" (Alert 429) is reported as `SeestarError::ConnectionLimit` and backed off.
- `set_sequence_setting` and `get_annotate_result` use forms the device accepts.
- Alpaca: `ConfiguredDevice` reads `UniqueID` as the ASCOM management API sends it.
- The workspace builds without OpenSSL (reqwest uses rustls).

### Added

- **Wide camera** (two-camera models): `SeestarClient::connect_wide`, and `SeestarBackend::second_camera()` for a second streaming camera. On the S30 the wide camera streams only; imaging from it (Pro models) is not implemented.
- **View plans:** typed `ViewPlan`, with `set_view_plan`, `restart_view_plan`, `stop_view_plan`, `clear_view_plan` and `view_plan_state`.
- **Raw commands:** `send_raw` / `send_raw_with` / `send_raw_and_validate` send any method through the negotiated framing, and `scopinator-cli raw` does the same from the shell.
- **Clock sync at connect**, opt-in via `SeestarConfig::clock_sync` (`ClockSync::Off` by default). A Seestar whose clock is unset accepts a goto and does not move; the CLI's `goto --sync-clock` sets it and warns when the clock looks wrong.
- **Device information:** `device_info()`, `verification()`, `firmware_version()` and `product_model()` report what the device said at connect.
- **Typed error codes** (`ErrorCode`), and eleven more typed events (`Version`, `Target`, `Sequence`, `MeridianFlip`, `Settle`, `MountSettle`, `Dither`, `FindStar`, `BalanceSensor`, `AutoExp`, `Station`), plus typed `ViewPlan` and `SecondView`.
- **`EventType::ViewChanged`** on the unified event bus, for a view starting or stopping on either camera.

### Upgrading from 0.5.0

`scopinator-seestar`:

- **Removed commands**, none of which any firmware has: `Command::GotoTarget`, `Command::GetStackedImage` (control port), `GetStackSetting`, `SetStackSetting`. Use `SeestarClient::goto`, `SeestarClient::get_stacked_image` / `request_image`, and `SeestarClient::set_setting`.
- `serialize_command(cmd, id, firmware)` is now `serialize_command(cmd, id, &WireProfile)`. `auth::authenticate` is replaced by `auth::negotiate`.
- `SeestarConfig` has new fields (`clock_sync`); construct it with `..Default::default()`.
- `Command::method()` returns `&str` rather than `&'static str`.
- `SeestarEvent::Unknown` is now `Unknown { name, payload }`; `SeestarEvent::Internal` is gone (such a message parses as `Unknown`).
- Event and state fields that were `String` are typed: `EventState` and `ChargerStatus` gained `Other(String)` (and `EventState::Idle`), and `ScopeTrack.state` is a `TrackState`. Matches on these enums need a wildcard arm.
- `Command::SetViewPlan` takes a typed `ViewPlan` instead of a JSON value; `StopStage` has more variants.
- `DeviceStateResult`, `ViewStateResult` and related response structs were corrected against real replies; some fields changed type or became optional.
- `SeestarError` has new variants: `VerificationRequired`, `ConnectionLimit`, `MalformedResponse`, `ImageRequest`, `ImagePayload`.

`scopinator`:

- `EventType` has a new variant, `ViewChanged`; `EventPayload` has `View`.
- `SeestarMount::abort_slew` now cancels the goto and then leaves the view.
- Reading coordinates returns an error when the device omits them, instead of zeros.

### Notes

- **Interop key:** firmware 9.75 needs `SeestarConfig::interop_key`. Firmware 6.70 works with or without it.
- `ClockSync::Utc` sets the telescope's time zone to UTC, which changes the zone the official app shows. Use `ClockSync::With` to send local time with a zone name.
- Goto coordinates are passed through as given; J2000 versus JNow has not been settled against hardware.
- What was observed on each telescope is in [`docs/protocol/hardware-observations.md`](https://github.com/astrophotograph/scopinator-rs/blob/v0.6.0/docs/protocol/hardware-observations.md).

## [0.5.0] - 2026-06-22

Helpers for auto-focus, scope startup and polar alignment. Nothing breaks.

### Added

- `SeestarClient::start_auto_focus()` and `stop_auto_focus()`. Auto-focus needs polar alignment
  to succeed.
- `SeestarClient::startup(lat, lon)` sets the telescope clock (UTC) and the observing location,
  and returns the `pi_is_verified` status. `SetTimeParams::from_unix_utc(secs)`.
- `Command::StartPolarAlign(PolarAlignParams)` and `SeestarClient::start_polar_align` for
  three-point polar alignment in EQ mode.

## [0.4.0] - 2026-06-22

A typed API for manual movement, checked against a Seestar S50 on firmware 6.70 in EQ mode.

### Added

- `Direction` (`North`, `South`, `East`, `West`) with `Direction::angle()`, the
  `scope_speed_move` angle for each cardinal in EQ mode (West 0°, North 90°, East 180°,
  South 270°). Alt-az mode is not verified.
- `SpeedMoveParams::toward` and `SpeedMoveParams::stop`.
- `SeestarClient::jog` and `stop_jog`: open-loop slewing that needs no polar alignment.
- Examples `probe_move`, `probe_goto` and `probe_escape`.

## [0.3.0] - 2026-06-22

Image-socket commands and frame classification. **Breaking.**

### Changed

- `Command::BeginStreaming` and `Command::StopStreaming` are removed: they are image-socket
  (port 4800) commands, and the control port rejects them. Use
  `SeestarClient::begin_streaming()` or `send_imaging(ImagingCommand::...)`.
- `FrameKind` has a new variant, `Status`.

### Added

- `ImagingCommand` (`BeginStreaming`, `StopStreaming`, `TestConnection`),
  `SeestarClient::send_imaging` and `begin_streaming`.
- `FrameKind::is_image()`.
- Examples `probe_proxy` and `probe_trigger`.

### Fixed

- Every frame that was not a stack was labelled a preview, so heartbeat echoes looked like
  images. Frames are now `Preview`, `Stack` or `Status`.

## [0.2.0] - 2026-06-19

Command and event modelling checked against captured sessions from a Seestar S30 (firmware
7.06) and S50 (firmware 6.70). **Breaking.**

### Changed

- `Command::IscopeStopView` takes `Option<StopViewParams>`; firmware 6.70 sends it with no
  parameters.
- `Command` has new variants (`PlaySound`, `PiStationState`, `SetSequenceSetting`).
- `SeestarConfig` has a new field, `response_timeout`.

### Added

- `SequenceSettingParams`, `PlaySoundParams`.
- `SeestarClient::connect_with_ports_and_config` and a per-command response timeout
  (30 s by default).
- `command_method_names()` and `known_event_names()`.
- A sanitized session corpus with replay tests, property tests, fuzz targets, and a parity
  harness against pyscopinator.

## [0.1.2] - 2026-04-17

### Added

- `send_imaging_command`, for writing to port 4800 ([#3](https://github.com/astrophotograph/scopinator-rs/pull/3)).

## [0.1.1] - 2026-04-16

### Added

- RSA interop-key authentication for Seestar firmware 7.18 and later ([#1](https://github.com/astrophotograph/scopinator-rs/pull/1)).
- More settings ([#2](https://github.com/astrophotograph/scopinator-rs/pull/2)).

[Unreleased]: https://github.com/astrophotograph/scopinator-rs/compare/v0.10.1...HEAD
[0.10.1]: https://github.com/astrophotograph/scopinator-rs/compare/v0.10.0...v0.10.1
[0.10.0]: https://github.com/astrophotograph/scopinator-rs/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/astrophotograph/scopinator-rs/compare/v0.8.4...v0.9.0
[0.8.4]: https://github.com/astrophotograph/scopinator-rs/compare/v0.8.3...v0.8.4
[0.8.3]: https://github.com/astrophotograph/scopinator-rs/compare/v0.8.2...v0.8.3
[0.8.2]: https://github.com/astrophotograph/scopinator-rs/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/astrophotograph/scopinator-rs/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/astrophotograph/scopinator-rs/compare/v0.7.1...v0.8.0
[0.7.1]: https://github.com/astrophotograph/scopinator-rs/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/astrophotograph/scopinator-rs/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/astrophotograph/scopinator-rs/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/astrophotograph/scopinator-rs/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/astrophotograph/scopinator-rs/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/astrophotograph/scopinator-rs/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/astrophotograph/scopinator-rs/compare/v0.1.2...v0.2.0
[0.1.2]: https://github.com/astrophotograph/scopinator-rs/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/astrophotograph/scopinator-rs/commits/v0.1.1
