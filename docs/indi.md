# The INDI backend

`scopinator` drives the devices of an INDI server (`indiserver`) through the same traits as a
Seestar or an Alpaca server: its telescope, cameras, focuser and filter wheel become a
`Backend` with a `Mount`, `Camera`s, a `Focuser` and a `FilterWheel` (feature `indi`).

```rust
let manager = scopinator::DeviceManager::new();
let id = manager.add_indi("192.168.1.60".parse()?, 7624).await?;
let observatory = manager.get(&id).expect("just added");
if let Some(mount) = observatory.mount() {
    mount.slew_to_coordinates(&target).await?;          // returns when accepted
    scopinator::wait_for_slew(mount.as_ref(), Default::default()).await?;
}
```

The command-line tool takes an INDI server as `--host indi://HOST[:PORT]` (or `--backend indi`
with a bare address; the port defaults to 7624):

```
scopinator status --host indi://192.168.1.60
scopinator unpark --host indi://192.168.1.60
scopinator goto   --host indi://192.168.1.60 --ra 5.588 --dec -5.39
scopinator park   --host indi://192.168.1.60
```

INDI has no discovery, so `scopinator discover` does not find INDI servers.

## How it differs from the other backends

- **Which devices.** A server fronts any number of drivers. The backend takes the first
  telescope, focuser and filter wheel by name, and every camera; `IndiConfig` names others. A
  driver says what it is in its `DRIVER_INTERFACE`, and one driver can be several things: the
  CCD simulator is also a filter wheel. A driver that is only a filter wheel is preferred to a
  wheel built into a camera.
- **Capabilities come from what the driver defines.** A mount without `TELESCOPE_PARK` cannot
  park, a camera without `CCD_COOLER` has no cooler. Most drivers define nearly everything only
  once they are connected, so connecting waits until the driver has stopped defining
  properties, and capabilities are looked up each time they are asked for.
- **No replies.** An INDI client asks for a property to change and the driver says what became
  of that by sending the property again, in its own time. A request that starts something (a
  slew, an exposure, a move) waits up to two seconds for that answer: `Alert` is the error,
  with the driver's message, and a driver that says nothing is taken to have started.
- **Events without polling.** The server sends every property as it changes; the backend turns
  the changes that mean something into the same events the other backends report.
- **Coordinates are of date.** `EQUATORIAL_EOD_COORD` is in the equinox of date (`Epoch::JNow`).
  Targets in J2000 are converted before they are sent.
- **Images arrive by themselves**, as FITS, when an exposure ends. The driver must send them to
  the client (INDI's upload mode "Client" or "Both", the default). One that only saves them on
  its own disk never delivers, and the exposure never becomes ready.
- **No authentication, and no choice of address.** `indiserver` listens on every interface and
  lets any client move the telescope. That is INDI's design, not something this library can
  change: keep the server on a network you trust.

Not there yet: switches (an INDI driver is made of switch properties; which of them are a
neutral `Switch` is undecided), alt-az slews, homing, focus offsets per filter, compressed
(`.fits.z`) images.

## Testing against the INDI simulators

The backend's ordinary tests run against a fake server that lives in this repository
(`crates/scopinator-indi/tests/common`). It was written by the same hands as the client, so it
cannot catch a misreading of INDI. For that there is a second suite,
`crates/scopinator/tests/indi_sim.rs`, which runs against `indiserver` with the simulator
drivers that come with INDI (`indi_simulator_telescope`, `indi_simulator_ccd`,
`indi_simulator_focus`, `indi_simulator_wheel`).

```
just indi-sim-test        # or: tools/indi-sim.sh
```

Because `indiserver` listens on every interface, the script never starts it on the machine's
own network. It uses one of two ways and says which:

- **namespace**: an installed `indiserver` (Debian and Ubuntu: `apt install indi-bin`) in a
  private network namespace with only a loopback interface (`unshare -rn`), with the tests run
  inside the same namespace. Nothing outside it can reach the server.
- **docker**: a container built from `tools/indi-sim/Dockerfile` (a pinned Debian 13 with
  `indi-bin`), with its port published on `127.0.0.1` only.

Either way the drivers get an empty home directory, so each run starts from their default
state and nothing is read from or written to your own `~/.indi`.

`tools/indi-sim.sh start` leaves the server running (`test` runs the suite against it, `run
CMD...` runs any command where the server can be reached, `stop` ends it). `INDI_SIM_PORT`
changes the port, `INDI_SIM_MODE=namespace|docker` forces a way. For example, with a server
started:

```
tools/indi-sim.sh run cargo run -q -p scopinator --features indi --example indi_info -- 127.0.0.1 7624
```

To use a server started some other way, set `INDI_SIM_URL=indi://<ipv4>:<port>` and run

```
cargo test -p scopinator --features indi --test indi_sim -- --ignored --test-threads=1
```

The suite runs nightly in CI (`.github/workflows/extended.yml`, job `indi-sim`, the docker
way).

### What it covers

Through the neutral traits only, against INDI **1.9.9** (Debian 13) on Linux x86-64:

- the server's devices are found and connected, and the dedicated filter wheel is chosen over
  the camera's built-in one;
- mount: site (a west longitude) and clock set and read back, a slew to a J2000 position that
  returns on acceptance and is waited for, arrival within one arcminute of the position of
  date, tracking afterwards, each axis moved by hand in both directions and stopped, sync, a
  slew after a sync, park, the refusal of a slew while parked, unpark;
- camera: a one-second full frame (size, format, length, not blank), a binned subframe, the
  whole sensor again when no region is given, an aborted exposure, binning the camera does not
  have refused;
- focuser and filter wheel: an absolute and a relative move, a turn of the wheel with its
  name, and out-of-range requests refused;
- events: one `SlewStarted` and one `SlewCompleted` per slew, `Parked`, `Unparked`,
  `ExposureStarted`, `ExposureCompleted`, `ImageReady`, `FocuserMoveCompleted`,
  `FilterChanged`.

### What it found

- **Directions.** `MOTION_EAST` increases right ascension and `MOTION_NORTH` increases
  declination, so a positive `move_axis` speed is east and north. (The Alpaca adapter had its
  primary axis backwards until it met a simulator; this one was written after looking.)
- **A device that never says it is busy.** The focuser and wheel simulators answer a move with
  the new position and `Ok`, never `Busy`. Events that waited for `Busy` to end never came, so
  a position or slot that changes while the property is at rest is now reported as a completed
  move too.
- **The camera is also a filter wheel.** `CCD Simulator` says it is a CCD, a guider and a
  filter wheel, and sorts before `Filter Simulator`. Taking "the first filter wheel by name"
  would have chosen the camera.
- **Most properties are defined only after connecting**: 20 before and 43 after for the
  telescope, 11 and 65 for the camera.
- **The frame is in unbinned pixels**: 400 by 300 at 2x2 binning is an image of 200 by 150.
- **The simulated mount lands late in right ascension by the length of the slew.** After a
  5.4 s slew it reported a position 5.1 s of time (0.6 arcminutes at +60 degrees) east of the
  target, with the declination exact. It slews to where the target was when it started. This
  is within the suite's one arcminute, and a longer slew on this simulator would not be.
- `CCD_COOLER` can be written and not read on the simulator, so whether the cooler is on is
  unknown there.

### What it does not cover

- Anything the simulators do not have: a Bayer or colour camera (`CCD_CFA`), gain and offset
  among `CCD_CONTROLS`, cooler power, three-plane and 8-bit images, `HORIZONTAL_COORD`, a
  focuser that can be halted or that only moves by amounts. Those run against the fake only.
- A move or exposure that fails or is refused, and the reconnection of a lost server: fake
  only.
- Image orientation. The suite checks size and that the image is not blank.
- Any real driver. Drivers differ from the simulators in what they define.
