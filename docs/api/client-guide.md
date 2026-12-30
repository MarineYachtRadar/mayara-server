# Writing a client

This guide is for anyone building their own client on mayara's radar API: a chart plotter plugin, an
anchor-watch app, a web page. It covers the things that are easy to get wrong. For endpoints,
message formats and subscription options, see the [API reference](README.md).

A typical client does this:

1. `GET /signalk/v2/api/vessels/self/radars` lists the radars, keyed by radar id.
2. `GET .../radars/{id}/capabilities` returns the geometry, the legend and the definition of every
   control. It holds no current values.
3. Open `/signalk/v1/stream` for control values, targets and notifications.
4. Open `.../radars/{id}/spokes` for the picture, if you draw one.

A radar is listed as soon as it is discovered, which can be before its ranges are known. If
`supportedRanges` is empty, fetch the capabilities again later.

## Controls

### Build the UI from the capabilities

Do not keep a list of controls per brand. Which controls a radar has, and their limits, depend on
the model, its firmware and how mayara was started. Read `controls` from the capabilities and create
a widget for each entry from its `dataType`:

| `dataType` | Widget | Fields to read |
| ---------- | ------ | -------------- |
| `number`   | slider or number box | `minValue`, `maxValue`, `stepValue`, `units`, `validValues` |
| `enum`     | list or button group | `descriptions`, `validValues` |
| `string`   | text | |
| `button`   | button; has no value | |
| `sector`   | start and end angle, on/off | `minValue`, `maxValue` |
| `zone`     | angles plus distances, on/off | the same, and `maxDistance` |
| `rect`     | rectangle, on/off | `maxDistance` |

`name` and `description` are texts you can show, and `category` (`base`, `targets`, `trails`,
`advanced`, `installation`, `info`) helps with grouping. Fields that do not apply are left out, so
treat a missing `isReadOnly` as false.

### `id` is a display order, not an identifier

Each control's definition has a numeric `id`. Despite its name it does not identify the control: it
is the position mayara gives the control in a list, and the order its own viewer shows them in.
Sort by it within a category if you want the same order.

- Identify a control by its key in `controls`, such as `gain` or `arpaShowAcquiring`. That name is
  what the stream paths and the REST paths use, and it does not change.
- Do not store the number or send it. It changes whenever a release adds a control earlier in the
  list, so `15` may mean one control in this release and another in the next.
- The server accepts a number where a control name is expected, for example
  `.../controls/15`. That is a leftover, kept for now, and it carries the same risk: use the name.

### Enums: look up by value

`descriptions` maps a **value** to its label; it is not an array of positions. `validValues`, when
present, lists the values that can be set. A HALO without Buoy mode looks like this:

```json
{
  "dataType": "enum",
  "descriptions": {"0": "Custom", "1": "Harbor", "2": "Offshore", "3": "Buoy",
                   "4": "Weather", "5": "Bird", "6": "Bird+"},
  "validValues": [0, 1, 2, 4, 5]
}
```

- Offer only `validValues`, but use all of `descriptions` to display the current value. Power, for
  example, can report values that cannot be set.
- A value outside `validValues` is refused.
- Send whole numbers. A fractional enum value is truncated, not rounded, when it is checked against
  `validValues`: 2.7 counts as 2.
- The label itself is accepted too, ignoring case.

Numbers work differently: a number outside `validValues` is moved to the nearest valid one. That
makes it safe to ask for any range, but show the range the radar reports, not the one you asked for.

### Locked and read-only controls

There are two separate flags, in two places:

- **`isReadOnly`** is in the control's *definition*. It is set on informational controls such as
  `targetTracking`, on most controls during a replay, and on controls that go to the radar while the
  radar cannot be reached.
- **`allowed`** travels with the control's *value*. A HALO in any mode other than Custom reports
  `"allowed": false` on `noiseRejection`, `targetExpansion`, `targetSeparation`,
  `localInterferenceRejection` and `scanSpeed`. A missing `allowed` means the control is not locked.

Disable the widget in both cases. Do not count on the server to refuse a control that has `allowed:
false`; it does not check that flag.

### Controls can change while you are connected

A definition can change, and a control can appear, after the radar was found: for instance once its
model or capabilities are known, when `rangeUnits` changes the list of ranges, or when the radar
becomes unreachable. The stream announces this in a `meta` array. Apply `meta` **whenever it
arrives**, not only at connect: replace the definition you had, or add the control if it is new.

### Setting a value

```http
PUT /signalk/v2/api/vessels/self/radars/nav1034A/controls/gain
Content-Type: application/json

{"value": 50, "auto": false}
```

- A refusal is an HTTP 400 with the reason in `message`. Show it to the user. An unknown radar or
  control is a 404.
- A 200 does not prove that the radar applied the value. The server waits only briefly for an error.
  Wait for the new value on the stream, and go back to the last reported value if it does not come.
- Never assume you are the only client. Another display can change a control at any time.

### Auto and manual

`hasAuto` says whether a control has an automatic mode. Always send `auto` explicitly when you set
such a control: on some radars, leaving it out means manual.

When `hasAutoAdjustable` is true the user can also shift the automatic level. The shift is
`autoValue`, with limits `autoAdjustMinValue` and `autoAdjustMaxValue`. It is separate from `value`,
the manual setting. HALO sea clutter, for example, runs from 0 to 100 in manual and from -50 to +50
in auto:

```json
{"auto": true, "autoValue": -20}
```

### Units

The API uses SI units: meters, radians, meters per second, seconds and kelvin. A control's `units`
names the unit of its value and limits (`m`, `rad`, `m/s`, `s`, `K`). Convert to nautical miles,
degrees or knots only for display. Latitude and longitude are in decimal degrees.

### Zones

`guardZone1` and `guardZone2` exist on every radar. A zone is a ring segment:

| Field | Meaning |
| ----- | ------- |
| `value` | start angle, radians from the bow, -π to π |
| `endValue` | end angle, clockwise from the start |
| `startDistance`, `endDistance` | inner and outer radius in meters |
| `enabled` | whether the zone is active |

- A zone may run across the stern or the bow, so `value` can be larger than `endValue`. Do not swap
  them.
- Equal start and end angles mean the **full circle**, not an empty zone.
- Fields you leave out of a zone update keep their value, so you can send only `{"enabled": false}`.

When mayara runs with `--stationary`, there are also `exclusionZone1` to `exclusionZone4`, with the
same fields, and `exclusionRect1` to `exclusionRect4`. Echoes inside them are removed. A rectangle
has one edge from `x1`,`y1` to `x2`,`y2`, and extends from that edge by `width`. These are meters
from the radar, with x positive to the east and y positive to the north.

No-transmit sectors (`noTransmitSector1` and up) use `value`, `endValue` and `enabled`. Send all
three together, as fields left out are not always kept.

### Power

`power` has the values 0 Off, 1 Standby, 2 Transmit, 3 Preparing and 4 Fault. Usually only Standby
and Transmit can be set; some Raymarine radars accept Off.

**Transmit is not instant.** A magnetron has to warm up and an antenna has to spin up. The radar may
report Preparing for a while, and some have a `warmupTime` control with the time left. Show the
reported state, not the requested one. See [Power control](controls/power.md).

### Auto standby

Radars that support it have an `autoStandby` control: the radar may stand down when nobody has
watched it for the chosen time. It is **on by default, at 1 minute**. Watching means having a spoke
stream open on that antenna. A request to transmit restarts the time, but the state stream, REST
reads, tracked targets and armed guard zones do not count.

This matters for an anchor watch that only listens for alarms: keep a spoke stream open, or let the
user set `autoStandby` to Off.

### Dual-range radars

A dual-range radar appears as two radars whose ids end in `A` and `B`. Each has its own controls and
spoke stream, but they share one antenna. Do not present them as independent hardware. A trailing
`A` alone does not prove there is a `B`; check the list of radars.

### Controls that deserve special treatment

| Control | Why |
| ------- | --- |
| `power` | Reports more states than can be set, and changes take time |
| `range` | Step through `validValues`; see [Range control](controls/range.md) |
| `rangeUnits` | Changes the ranges on offer |
| `mode` | Can lock other controls through `allowed` |
| zones, rectangles and sectors | Easiest to edit on the picture itself |
| `targetTracking` | Tells which actions to grey out; see [Target tracking](#target-tracking) |
| `autoStandby` | Can stop the radar when no spoke stream is open |

Everything else can use a generic widget.

## Data streams

### The state stream

`/signalk/v1/stream` carries Signal K deltas. By default (`subscribe=self`) you get all own-ship
data, with current control values at connect. Use `subscribe=none` and then subscribe to what you
need, or `subscribe=all` to add AIS vessels. `sendCachedValues=false` skips the initial control values; radar
error alarms that stand are sent either way, as far as you subscribed to them. See
[WebSocket Protocol](README.md#websocket-protocol).

Control definitions and values arrive like this:

```json
{
  "updates": [{
    "meta": [
      {"path": "radars.nav1034A.controls.gain",
       "value": {"name": "Gain", "dataType": "number", "minValue": 0, "maxValue": 100}}
    ],
    "values": [
      {"path": "radars.nav1034A.controls.gain", "value": {"value": 50, "auto": false}}
    ]
  }]
}
```

- `value` in a control update is an **object**, and the number is in its own `value` field. `auto`,
  `enabled`, `allowed` and the rest sit next to it.
- Either array can be missing. Apply `meta` before `values`.
- A control that has not reported yet has no inner `value`. Show it as unknown, not as zero.
- With `subscribe=none`, definitions arrive with the first control values you subscribe to.
- A lost target is first reported with `status` `lost`; a `null` value means it was deleted.

### Reconnecting

Reconnect with an increasing delay. The full set of definitions is sent once per radar **per
connection**, so expect all of it again, and replace your state rather than adding to it. Explicit
subscriptions are lost with the connection; send them again. Fetch the list of radars again too, as
one may have gone or appeared.

A client that reads too slowly misses messages: the server skips ahead rather than waiting. Keep
message handlers short.

### The spoke stream

Each binary message on `.../radars/{id}/spokes` is a protobuf `RadarMessage` with one or more
spokes. The schema is [RadarMessage.proto](../../src/lib/protos/RadarMessage.proto).

| Field | Meaning |
| ----- | ------- |
| `angle` | direction from the bow, clockwise |
| `bearing` | direction from true north, clockwise; optional |
| `range` | distance in meters of the last sample in `data` |
| `time` | milliseconds since 1970; optional |
| `lat`, `lon` | radar position; optional |
| `data` | one byte per sample, from the antenna outwards |

- `angle` and `bearing` count spokes, not degrees: they run from 0 up to `spokesPerRevolution`.
- Scale by the `range` of the spoke, not by the `range` control. The two differ for a moment around
  a range change.
- `data` is at most `maxSpokeLength` bytes. Do not assume every spoke is full.
- Do not assume every angle arrives. When `hasSparseSpokes` is true the radar sends fewer spokes
  than `spokesPerRevolution`, and you must fill the gaps.

### Heading

`bearing` is only there when a true heading is known, from the radar or from navigation data. The
heading is then:

```text
heading = (bearing - angle) modulo spokesPerRevolution
```

Use it for north-up, and use `angle` alone for head-up. Without `bearing` a north-up picture is not
possible; say so instead of assuming a heading of zero. In protobuf an absent `bearing` is different
from 0, which is north. Check that your decoder keeps that difference.

### The legend

A byte in `data` is not a color but an index into `legend.pixels`, where each entry has a `type` and
a suggested `color` (`#rrggbbaa`).

- Entries of type `normal` are echo strength. Index 0 is no echo, and `pixelColors` is the number of
  such entries.
- A higher index is a stronger echo, and the scale is used in full, so you can map it to your own
  palette. A Furuno DRS4W sends mostly weak echoes; mayara ranks them as Furuno's own plotter
  does, with all but the weakest at the top of the scale, so don't correct for this radar in your
  client.
- `lowReturn`, `mediumReturn` and `strongReturn` are the indices where those strengths begin.
- Higher indices are **categories**, not stronger echoes. Never compare them with a strength
  threshold.
- Doppler echoes have their own entries. `dopplerApproaching`, `dopplerReceding` and `dopplerRain`
  are each `[first index, count]`, or `null` if the radar does not have them. With a count above 1,
  a higher index is a stronger echo.
- Entries of type `staticBackground` are echoes that stay in place: land, buoys and moored vessels. The
  field `staticBackground` is the index of the first, and they run from weak to strong. Only a server
  started with `--stationary` has them; otherwise the field is left out. The control
  `colorFixedEchoes` turns them off, and those echoes are then sent as `normal`.
- Entries of type `history` are target trails, starting at `historyStart`.

The layout differs per radar and per server setting. Read it from the capabilities; do not hardcode
indices.

## Browser applications

### Choosing a renderer

| Renderer | For | Against |
| -------- | --- | ------- |
| Canvas 2D | Simple, works nearly everywhere | Polar to screen conversion runs on the CPU |
| WebGL 2 | The GPU does the conversion; works over plain HTTP | More code |
| WebGPU | Least GPU work in the measurement below | Needs a secure context |

A good approach on the GPU is a texture with one row per spoke and one byte per sample, plus a small
color table made from the legend. The shader turns each screen pixel into an angle and distance, and
looks up the color. mayara's own GUI does this in [render_webgl.js](../../web/gui/render_webgl.js)
and [render_webgpu.js](../../web/gui/render_webgpu.js).

- **Allocate the texture once** per geometry (`spokesPerRevolution` by `maxSpokeLength`). Update it
  with `texSubImage2D` or `writeTexture`. Do not reallocate it, or build mipmaps, on every update.
- Draw at most once per animation frame, however many messages came in.
- Be careful with smoothing. Interpolating between two echo strengths is fine, but between an echo
  and a Doppler index it gives an unrelated color.

### What it costs

Measured on an Apple-silicon Mac in Chrome, with the emulator's HALO: a 1024×2048 texture at about
26 updates per second, with a 15 second Instruments Metal System Trace per run.

| | GPU ms/s (fragment / vertex / compute) | CPU (GPU process / tab) |
|---|---|---|
| WebGL | ~60 / 44 / 12 | ~10 % / 7 % |
| WebGPU | 20.5 / 18.8 / 10.6 | 8.8 % / 10.1 % |

WebGPU did less than half of WebGL's GPU work (a third of the fragment work), with similar total
CPU. Both held 120 fps. This is one machine and one run of each, so treat it as an indication and
measure on your own hardware.

### WebGPU is often not available on a boat

Browsers offer WebGPU only in a secure context: HTTPS, or `localhost`. A boat display usually opens
`http://192.168.x.x` or `http://mayara.local`, and neither qualifies. Always have a WebGL fallback.
mayara can serve HTTPS with `--tls-cert` and `--tls-key`, but every display then has to trust the
certificate.

Test for the feature, not for the browser. Having `navigator.gpu` is not enough; `requestAdapter()`
can still return nothing.

### Hidden tabs

In a hidden tab the browser pauses `requestAnimationFrame` and slows down timers, while WebSocket
messages keep coming. Do not queue spokes for a later frame: that queue grows until the tab is shown
again. Either:

- keep reading and discard the spokes while `document.hidden` is true, which also keeps the radar
  watched for [auto standby](#auto-standby); or
- close the spoke stream and reopen it when the page becomes visible.

Clear the picture when the tab returns, so the user does not see old echoes. Do not rely on a
background tab for a safety alarm.

### Older displays

The browser built into a plotter can be years behind. Test on the real device, check for WebGL 2 and
WebGPU before using them, and remember that a browser without ES module support ignores `<script
type="module">` altogether. A short `nomodule` script can at least tell the user why the page stays
empty.

### URLs behind a proxy

A page may be served by mayara itself, or through a Signal K server under `/plugins/<id>/`. In the
second case a hardcoded `/signalk/...` path goes to the Signal K server instead of mayara. Derive
the prefix from the page's own address, as mayara's GUI does in [api.js](../../web/gui/api.js):

```js
// Served at /gui/... or at /plugins/<id>/gui/...
function basePrefix() {
  const m = window.location.pathname.match(/^(.*\/gui)(?:\/|$)/);
  return m && m[1] !== "/gui" ? m[1] : "";
}
const apiBase = (path) => basePrefix() + path;
const wsBase = (path) => {
  const scheme = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${scheme}//${window.location.host}${basePrefix()}${path}`;
};
```

Adapt the pattern to where your own page lives. Use `wss:` on an HTTPS page; browsers block `ws:`
there.

## Other

### Notifications

Alarms arrive on the state stream, with a `state`, a `method` and a readable `message`:

| Path | Raised when |
| ---- | ----------- |
| `notifications.radar.{id}.guardZone.{n}` | a guard zone raises an alarm |
| `notifications.radar.{id}.targetTracking` | tracking is in use but lacks an input |
| `notifications.radar.{id}.error.{code}` | the radar reports a fault; `code` is hexadecimal, such as `0x1a` |
| `notifications.radar.{id}.unreachable` | the radar cannot be commanded from this host |
| `notifications.mayara.settingsNotStored` | settings will be lost at a restart |

The alarm is over when the same path reports `normal`. Handle paths you do not know by showing their
`message`.

### Target tracking

Tracking needs a GPS position and a true heading. CPA and TCPA also need speed and course over
ground. Without position or heading, the server refuses to enable a guard zone, turn on
`dopplerAutoTrack` or acquire a target. Watch the `targetTracking` control, grey out those actions
when it is 2 or more, and show its description as the reason. Treat a missing value as unknown, not
as unavailable. [Target tracking control](controls/target-tracking.md) has the details.

### Be gentle with the radar

The server does not limit how often you set a control, and most requests become a command to the
radar.

- Send a slider's value when the user lets go. If you want live feedback, send a few values per
  second at most.
- Do not send a value that is already set, and do not repeat Transmit to keep a radar going. The
  server passes repeats on, and some radars react to them.
- Do not restore a saved set of controls at every connect. Another client may have changed them on
  purpose.
- Use the stream for updates instead of polling over REST.

### Testing without a radar

The emulator is a simulated radar with moving targets, position and heading. It is part of the
default build:

```bash
mayara-server --emulator
```

Add `--emulator-sparse-spokes` to test gap filling, and `--stationary` to get the exclusion zones.
`--emulator-spokes` and `--emulator-spoke-len` set the spokes a turn and the samples a spoke, to see
how a client draws a picture that is not a HALO's 2048 × 1024: a Quantum's is 250 × 252.

To test with a real radar's data, replay a capture. This needs a build with the `pcap-replay`
feature:

```bash
cargo run --features pcap-replay -- --pcap capture.pcap --repeat
```

Most controls are read-only during a replay, which is a good test of your read-only handling. The
repository has small captures of several brands in `testdata/pcap/`, and there are longer ones in
[radar-recordings](https://github.com/keesverruijt/radar-recordings). To make your own, see
[Capturing Radar Traffic](../capturing-traffic.md).

The emulator does not behave like every brand: it has no `mode` control, for instance, and no second
range. Also try a radar with a different number of spokes, a server restart while your client is
connected, and a boat without heading or position.
