# Emulating a Radar for Another Brand's Chartplotter

`src/lib/output/` is the mirror image of a brand in `src/lib/brand/`. A brand
receives a proprietary protocol and feeds it into `RadarInfo`; an emulation
subscribes to `RadarInfo` and emits a proprietary protocol. See
[the setup guide](../emulate.md) for what it does for a user.

## Shared core

`RadarInfo::start_outputs()` starts whatever republishes a radar's spokes
outside the Signal K API — `--output` on stdout and `--emulate`. Every brand
calls it once the radar is registered with `SharedRadars`, which is what makes
an emulation brand-agnostic: nothing in `src/lib/output/` knows which brand
produced the spokes it is converting.

`output/mod.rs` decides what happens to each radar found:

- **Which radar.** `Selection` shows a lone radar, or the one named with
  `--emulate-radar`. A second radar with none named stops the emulation again
  and logs the ids to choose from: the first radar found differs from one start
  to the next, so it is not a choice to make for the user. A radar of the
  plotter's own brand is never a candidate. The locator keeps looking until the
  named radar is found (`SharedRadars::keep_looking`), asking only the brands
  it has no radar of yet, so a Raymarine radar already found is not sent its
  wake burst again (`requests_due` in `locator.rs`). A radar mayara
  forgets takes its emulation with it, so it starts afresh when found again,
  once the old one has ended and let go of its ports.
- **Whether a plotter listens.** `PlotterWatch` is stamped by whatever the
  brand's module hears from a plotter. `stream.rs` subscribes to the radar's
  spokes only while one was heard in the last `PLOTTER_TIMEOUT`. Auto standby
  counts those subscriptions, so an emulated radar is watched exactly while a
  plotter is on the network.
- **Self-discovery.** The emulated radar is announced on multicast groups
  mayara also listens to. `locator::is_own_emulated_radar()` drops beacons from
  the address the emulation sends from. The filter is that narrow on purpose:
  every local address would also cover a second mayara on the same host, which
  shares them and is a display, not an echo of ourselves.

`samples.rs` turns samples into echo strengths. mayara spokes carry legend
indices, not echo strength: index `n` means "the n-th colour of this radar's
legend", and how many there are depends on the radar. `intensity_table()`
builds a 256-entry lookup from the `Legend`, scaling the normal colours
linearly onto `0..=255`. The Doppler bands above them become plain echoes:
approaching and receding at full strength, Furuno's rain class at the legend's
own notion of a medium return. Trail and history indices become nothing.
`echo_strengths()` also shortens a spoke that is longer than a plotter draws,
keeping the strongest sample of each group.

`stream.rs` paces the packets. Radars deliver spokes in bursts — a Furuno hands
over some 1500 every 450 ms — while a real radar trickles them out one at a
time. A burst is buffered and drained over the time it took to arrive, so the
plotter sees a sweep that turns steadily. The pace is remeasured on every
burst; nothing has to know the antenna's rotation speed. A radar's legend and
spoke count are not final when it is discovered, so the brand's `SpokeEncoder`
is configured again every few seconds.

# Garmin: a GMR xHD

`src/lib/output/garmin_xhd/` speaks the Garmin enhanced radar protocol as a GMR
xHD does; `research/garmin/enhanced-radar-protocol.md` has the wire format.

## Tasks

Five subsystems run. Each owns its socket; none of them shares one.

| Module       | Direction | Endpoint             | Contents                     |
| ------------ | --------- | -------------------- | ---------------------------- |
| `cdm.rs`     | out       | `239.254.2.2:50050`  | discovery heartbeat `0x038e` |
| `cdm.rs`     | in, out   | `<local addr>:50051` | product data on request      |
| `status.rs`  | out       | `239.254.2.0:50100`  | settings and state reports   |
| `convert.rs` | out       | `239.254.2.0:50102`  | sweep data `0x0998`          |
| `command.rs` | in        | `<local addr>:50101` | control changes from plotter |

A plotter that hears the heartbeat asks the sender who it is with a `0x0391`
on port 50051, and keeps asking with every heartbeat. `cdm.rs` answers with a
`0x0392` that names a GMR 18 xHD. Of that message only the product id and the
two name fields are understood; the rest is filled in as a Fantom 18x does.
These requests, and the commands on 50101, are what stamps `PlotterWatch`. A
GPSMAP also sends `0x0396` (software version) and `0x039a` requests when it
first sees the radar; their answers are not known and they get none.

Each outgoing socket binds the well-known port it sends to. The plotter
identifies a stream by its source port and ignores traffic from an ephemeral
one, which is why `network::create_multicast_send()` is used rather than a
plain bind. The outgoing interface is pinned with `IP_MULTICAST_IF` rather than
left to the routing table, which on a host whose Garmin network is not its
default route would send the traffic out of the wrong interface.

Multicast loopback is left on, so a display on the same host, such as an
OpenCPN with radar_pi, sees the emulated radar too. A second mayara on the
same host does not: its Garmin locator ignores heartbeats from any of the
host's own addresses.

## Spoke conversion

**Spokes go out as the radar sent them.** An xHD turns 1440 spokes of 695
samples, but the format carries each spoke's angle in 1/8 degree and its own
sample count, and a GPSMAP 723xsv draws what it is given. Tried with the
built-in emulator as the source:

| Spokes a turn × samples                                       | On the GPSMAP        |
| ------------------------------------------------------------- | -------------------- |
| 250 × 252, 720 × 512, 1440 × 695, 2048 × 1024, 4096 and 8192 × 1024 | full picture   |
| 2048 × 64                                                     | picture, very blocky |
| 2048 × 1436 and longer                                        | nothing              |

The plotter fills in between spokes itself, so `XhdEncoder` merges and repeats
nothing: it converts the angle from the picture's spoke count
(`RadarInfo::picture_spokes()`, not the radar's own, which differs for a radar
mayara resamples) and caps the length at `MAX_SAMPLES`.

**The two range fields.** `range_meters` is the range the plotter displays and
is always an entry of the xHD range table. `display_meters` is the distance the
samples actually cover, which is what the plotter scales the image by. They are
not the same number on every radar: a Furuno keeps sweeping past the range it
was set to and delivers the overshoot, so its `spoke.range` is roughly 1.78× the
range in use. Passing `spoke.range` through as `display_meters` is what makes
the chart overlay line up, on any brand, without knowing which brand it is.

## Controls

A plotter command becomes a control change through the same entry point the
REST and WebSocket API use, so it is validated and unit-converted exactly as a
request from mayara's own GUI would be. The plotter shows a new setting only
once the radar confirms it, so an accepted command is echoed on the report
stream, by the task that owns that stream's socket.

Range needs one thing more. Between the plotter's command and the radar acting
on it, the Range control still holds the old value, and a report stream that
told the truth would make the plotter's range ring snap back. `Shared` therefore
remembers the range the plotter asked for and reports it until the radar
confirms it or `RANGE_CONFIRM_TIMEOUT` passes — after which a command the radar
ignored stops being reported as though it had worked.

Rain clutter has no automatic mode on an xHD: it is off, or it is set to a
level. On a radar with a switch of its own for rain filtering (a Raymarine)
the two map onto the switch and the level. On the others "off" becomes a rain
value of 0, and switching it on without a level becomes 50%.

## What is not emulated

The `0x09B1` capability bitmap is what a display reads to decide which controls
to offer, so `emulated_capabilities()` in `status.rs` builds it from the
controls the source radar actually has, rather than from a fixed list or a
capture replayed verbatim. A radar with no rain control does not get a rain
menu on the plotter; a gain that cannot be switched to automatic does not get a
gain mode. Three kinds of bit go into it (see
`research/garmin/feature-detection.md`):

- **Command gates**, one per control the emulation translates — transmit, range,
  and the gain, sea and rain controls of range A. A bit claimed here but
  ignored in `command.rs` would be a knob on the plotter that does nothing.
- **Group bits**, one per block of controls. The MFD checks a control bit and
  its group bit together, so `RANGE_A_GAIN` without `GAIN_GROUP` is a gain the
  plotter never sends.
- **Class bits**, `CLASS_CAPABILITIES`, which say what protocol is being
  spoken rather than what can be adjusted. The MFD reduces them to a radar
  class and draws anything below class 2 with the legacy two-colour ramp
  however many bits per sample the spokes carry, so the emulation always claims
  them — a real GMR xHD does too.

For comparison, `capabilities::LEGACY_HD_BITS` is what a Garmin MFD hardcodes
for a legacy HD radar, which is likewise single-range and Doppler-less.

Left out, and why:

- **Dual range.** The emulation presents a single range whatever the source radar
  supports. The GMR xHD in the capture claims dual range despite having none —
  the MFD appears to set that whole capability word unconditionally — and a
  display that believes it offers a second range that stays black. mayara's own
  Garmin receiver registers a phantom Range B radar when told this.
- **Doppler.** An xHD has none; see `samples.rs` above.
- **Timed transmit, no-transmit zones, rotation speed, park position.** The
  source radar may well support these, but the emulation does not forward them.
- **Bearing alignment.** Deliberate: the source radar has already applied its
  own before it hands over a spoke, so the emulated radar reports itself as
  aligned and offers no control to change that.
- **The quick-adjust panel.** `QUICK_ADJUST_PANEL` gates the on-screen
  sliders, but which control each of its three slots adjusts is not known, and
  a slot guessed wrong is a slider that moves the wrong setting.

# Navico: a Broadband 3G

`src/lib/output/navico/` poses as a 3G on the multicast groups scanner A of a
real one uses. A 3G rather than a 4G or HALO because it has one range and no
Doppler, so the plotter offers nothing the emulation would have to fake.

| Module       | Direction | Endpoint          | Contents                       |
| ------------ | --------- | ----------------- | ------------------------------ |
| `beacon.rs`  | in, out   | `236.6.7.5:6878`  | answers `0xB101` with `0xB201` |
| `report.rs`  | out       | `236.6.7.9:6679`  | state reports `0xC4xx`         |
| `spokes.rs`  | out       | `236.6.7.8:6678`  | frames of 32 spokes            |
| `command.rs` | in        | `236.6.7.10:6680` | commands and queries           |

**Beacon.** Built field by field and identical to a real 3G's but for the
serial number and address; a test compares the two. It lists four service
groups, of which only the radar service is served.

**Reports.** `0xC403`, `0xC404`, `0xC407`, `0xC408` and `0xC409` say what the
radar is and are a real 3G's, byte for byte. `0xC401` and `0xC402` carry the
source radar's power, range, gain, sea and rain. Everything goes out once a
second, and the two state reports again right after any command or query, so
the plotter sees its change confirmed. `PendingRange` covers the time the
radar needs to take a new range.

A radar that warms up is status 3 in `0xC401`, with the seconds left as a
32-bit number at byte 10, which a plotter reads in that status only. Both are
from the plotter's own code; a 3G warms up too briefly to capture it. Status 5
is "detecting scanner" on the plotter, not warming up.

**Commands.** A plotter showing a radar sends `0xC1A0` pings and `0xC2xx`
queries to the command group several times a second. That is what stamps
`PlotterWatch`: the discovery query cannot be used, because mayara's own
Navico locator sends it too. Transmit, range and the three `0xC106` gain
commands are passed on; the rest is ignored.

**Spokes.** The frame format fixes 32 spokes of 1024 four-bit samples, so
`Encoder` resamples every spoke to 1024 samples and sends a frame when it has
32. The angle is per spoke, in 1/4096 of a turn, and is taken from the
picture's spoke count. The range fields say how far the 1024 samples reach,
at 500 to the metre, which is the scale a plotter draws by: found with fixed
echoes on a B&G Vulcan, and the same for a real 4G.

A second mayara started with `--brand navico` finds the emulated radar as a
"3G" and shows its picture and settings, which makes a quick check without a
plotter.

# Raymarine: a Quantum Q24C

`src/lib/output/raymarine/` poses as a first-generation Quantum on a cable. A
Q24C rather than a Quantum 2 or Cyclone because it has one range, no Doppler
and no target tracking, and sends a spoke to a packet.

| Module       | Direction | Endpoint            | Contents                     |
| ------------ | --------- | ------------------- | ---------------------------- |
| `beacon.rs`  | out       | `224.0.0.1:5800`    | six beacons a second         |
| `report.rs`  | out       | `232.1.<n>.1:2574`  | features, attributes, status |
| `spokes.rs`  | out       | `232.1.<n>.1:2574`  | one spoke a packet           |
| `command.rs` | in        | own address, `2575` | commands and heartbeats      |

`<n>` is the last number of mayara's address, as on a real Quantum. Unlike
the other brands the plotter sends its commands unicast, so the emulation
needs an address on the plotters' network, `198.18.0.0/21`.

**Beacons.** A Quantum announces two units, the radar and its network
adapter ("Quantum_W3"), each with an address, an identity and a sidecar
beacon. They are built field by field and compared with a real Q24C's in a
test. The four bytes that identify a unit, the link id, are its serial number
packed with Raymarine's product number:

```text
bit 31: set   30..22: product (302 Q24C, 303 its adapter)
21..8: sequence   7..4: month   3..0: last digit of the year
```

An Axiom unpacks them to name the scanner — "Quantum Radome (-00002)" is the
product and the last five digits of the serial number — and leaves a radar
whose id is not a valid serial number out of its scanner list, although it
does send it heartbeats. The serial number is made from mayara's address.

**Reports.** Features (`0x280007`) and attributes (`0x280001`) say what the
radar is; status (`0x280002`) is a real Q24C's with the source radar's power,
range, gain, sea and rain written into it. All three go out once a second and
the status again right after any command: a Quantum acknowledges a command in
no other way. The Axiom tried needs none of a Quantum's other reports.

**Commands.** Eight bytes, see `command.rs`. The plotter's one-second
heartbeat to the command port is what stamps `PlotterWatch`. Power, range and
the gain, sea and rain commands are passed on; the rest is logged at debug
level and ignored. The range is a place in the table the status report
carries, in thousandths of a nautical mile.

**Spokes.** `Encoder` merges the radar's spokes to 250 a turn, keeping the
strongest sample, and scales each to 252 samples of which 168 lie within the
range reported in the status. That ratio is the scale a plotter draws by, so
the range is read from the same place for both. Runs of equal samples are
shortened as a Quantum does.

A second mayara started with `--brand raymarine` finds the emulated radar as
a "Quantum Q24C" and shows its picture and settings, which makes a quick
check without a plotter.

# Furuno: a DRS4DL+

`src/lib/output/furuno/` poses as a DRS4DL+ radome: one range and no Target
Analyzer, on the network Furuno equipment numbers itself on, `172.31.0.0/16`.

| Module       | Direction | Endpoint                 | Contents                          |
| ------------ | --------- | ------------------------ | --------------------------------- |
| `beacon.rs`  | in/out    | `172.31.255.255:10010`   | the radar's name and model        |
| `command.rs` | in        | own address, TCP `10010` | login: says where commands go     |
| `command.rs` | in/out    | own address, TCP `10100` | `$S` and `$R` in, `$N` out        |
| `spokes.rs`  | out       | `239.255.0.2:10024`      | frames of up to eight spokes      |

A Furuno display works its radar over TCP, which the other brands do not, so
the emulation is a server: every display has a connection of its own, and a
`Connection` keeps what that display was last told.

**Beacons.** The name report goes out every 16 seconds and when asked for;
the 170-byte model report only when asked. Both are a real radome's, compared
in tests, with `MAYARA` as the host name (a radome says `RADAR`), `DRS4DL` as
the model and a hardware address made from mayara's own. The name report
ends in the functions the host offers; function 1, radar, is what puts a
host in a display's list of radars. mayara's Furuno locator sends the same
requests, so they do not count as a display being there.

A Furuno device keeps one entry for a host name and one for an address, the
last sender winning. So the locator does not send its own `MAYARA`
announcement while mayara poses as a Furuno radar, and a second mayara on
the network would take the emulated radar's place in a display's list.

**Login.** A display quotes Furuno's copyright line at TCP port 10010 and is
answered with the port commands are taken on, as an offset from 10000.

**Commands.** Lines of text, `$S` to set, `$R` to ask, `$N` for what the
radar reports; the number after the letter says what, and is the same for all
three. A radar speaks first, with the part number a display takes the model
from (`$N96,0359367-01.03`). A set is passed on to the source radar and
echoed as a report; power (`69`), range (`62`), gain (`63`), sea (`64`) and
rain (`65`) are, the rest is ignored. Once a second a connection compares the
radar's state with what it last told its display and reports what changed,
which covers changes made from anywhere. Lines about a second range are left
unanswered: a DRS4DL+ has one. The sector blanking request (`77`) is
answered with no sector and the hour counters (`8E`, `8F`) with the source
radar's, because TimeZero otherwise keeps showing those of the radar it
showed before; the 130 or so other settings TimeZero
asks for every five seconds go unanswered, which it tolerates.

A display can stay silent for half a minute, longer than `PlotterWatch`
waits, so an open command connection is what counts as a display listening.

**Ranges.** A range is a place in a table, with the unit the table is in
(nautical miles, kilometres, statute miles, kiloyards). The radar's range is
reported in the unit the display last set one in.

**Spokes.** Every spoke is scaled to 884 samples of which 496 lie within the
range the frame names, a radome's own shape and the scale a display draws by.
Runs of equal samples are shortened (encoding 3, without reference to the
spoke before). A frame takes eight spokes, fewer when they would not fit one
packet. A spoke that came with a bearing carries the heading, the bearing
less the spoke's angle, and a frame says its headings are valid when all its
spokes have one.

**Open.** With a Raymarine Quantum as the source, TimeZero repeats its
transmit line (`$S69,2`) every 15 to 20 seconds while the radar transmits,
although every report says it does. A Navico 4G does not trigger it and
sending more spokes a turn does not stop it. The radar's state is not
affected. The Quantum in question had a no-transmit sector set, the 4G none;
whether that is the cause is not established.
