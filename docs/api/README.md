# Mayara API

Mayara implements the [Signal K Radar API](https://github.com/SignalK/signalk-server/blob/master/docs/develop/rest-api/radar_api.md).

## Base URL

All radar API endpoints are under:

```
/signalk/v2/api/vessels/self/radars
```

## OpenAPI Specification

The full OpenAPI specification is available at runtime:

```
GET /signalk/v2/api/vessels/self/radars/resources/openapi.json
```

Or generate it with:

```bash
mayara-server --openapi
```

## Quick Reference

### REST Endpoints

| Method | Endpoint                                                     | Description                                        |
| ------ | ------------------------------------------------------------ | -------------------------------------------------- |
| GET    | `/signalk/v2/api/vessels/self/radars`                        | List all detected radars                           |
| GET    | `/signalk/v2/api/vessels/self/radars/interfaces`             | List network interfaces and radar discovery status |
| GET    | `/signalk/v2/api/vessels/self/radars/diagnostics`            | Download a gzipped JSON network diagnostics snapshot |
| GET    | `/signalk/v2/api/vessels/self/radars/status`                 | Whether settings can be stored, radars seen before, and the brands this build supports |
| GET    | `/signalk/v2/api/vessels/self/radars/network-check/{kind}`   | Whether this host's network can reach a given kind of radar |
| GET    | `/signalk/v2/api/vessels/self/radars/telemetry`              | Whether to ask the user about anonymous usage reports |
| PUT    | `/signalk/v2/api/vessels/self/radars/telemetry`              | Store the user's answer to that question |
| GET    | `/signalk/v2/api/vessels/self/radars/{id}/capabilities`      | Get radar capabilities and legend                  |
| GET    | `/signalk/v2/api/vessels/self/radars/{id}/controls`          | Get all control values                             |
| PUT    | `/signalk/v2/api/vessels/self/radars/{id}/controls`          | Set several control values in one request          |
| GET    | `/signalk/v2/api/vessels/self/radars/{id}/controls/{cid}`    | Get specific control value                         |
| PUT    | `/signalk/v2/api/vessels/self/radars/{id}/controls/{cid}`    | Set control value                                  |
| GET    | `/signalk/v2/api/vessels/self/radars/{id}/targets`           | List tracked targets                               |
| POST   | `/signalk/v2/api/vessels/self/radars/{id}/targets`           | Acquire target at position; answers with the new target's `targetId` |
| DELETE | `/signalk/v2/api/vessels/self/radars/{id}/targets/{tid}`     | Delete tracked target                              |
| GET    | `/signalk/v2/api/vessels/self/radars/resources/openapi.json` | OpenAPI specification                              |
| GET    | `/signalk/v2/api/resources/routes/{id}`                      | A route from the upstream Signal K server, for drawing the active route (needs a `ws:`/`wss:` or discovered upstream) |

### WebSocket Streams

| Endpoint                                          | Description                                    |
| ------------------------------------------------- | ---------------------------------------------- |
| `/signalk/v1/stream`                              | Signal K delta stream (controls, targets, AIS) |
| `/signalk/v2/api/vessels/self/radars/{id}/spokes` | Binary spoke data stream (protobuf)            |

### Recording & Playback

Endpoints under `/v2/api/vessels/self/radars/recordings`:

| Method | Endpoint                               | Description                 |
| ------ | -------------------------------------- | --------------------------- |
| GET    | `.../recordings/radars`                | List recordable radars      |
| POST   | `.../recordings/record/start`          | Start recording             |
| POST   | `.../recordings/record/stop`           | Stop recording              |
| GET    | `.../recordings/record/status`         | Get recording status        |
| POST   | `.../recordings/playback/load`         | Load recording for playback |
| POST   | `.../recordings/playback/play`         | Start/resume playback       |
| POST   | `.../recordings/playback/pause`        | Pause playback              |
| POST   | `.../recordings/playback/stop`         | Stop playback               |
| POST   | `.../recordings/playback/seek`         | Seek to position            |
| PUT    | `.../recordings/playback/settings`     | Update playback settings    |
| GET    | `.../recordings/playback/status`       | Get playback status         |
| GET    | `.../recordings/files`                 | List recording files        |
| GET    | `.../recordings/files/{name}`          | Get recording metadata      |
| PUT    | `.../recordings/files/{name}`          | Rename recording            |
| DELETE | `.../recordings/files/{name}`          | Delete recording            |
| GET    | `.../recordings/files/{name}/download` | Download recording file     |
| POST   | `.../recordings/files/upload`          | Upload recording file       |
| GET    | `.../recordings/directories`           | List recording directories  |
| POST   | `.../recordings/directories`           | Create recording directory  |
| DELETE | `.../recordings/directories/{name}`    | Delete directory            |

## WebSocket Protocol

### Connecting

```
ws://localhost:6502/signalk/v1/stream?subscribe=self&sendCachedValues=true
```

Query parameters:

| Parameter          | Values                | Default | Description                            |
| ------------------ | --------------------- | ------- | -------------------------------------- |
| `subscribe`        | `none`, `self`, `all` | `self`  | Baseline subscription (see below)      |
| `sendCachedValues` | `true`, `false`       | `true`  | Send current control values on connect |

The `subscribe` parameter is a **baseline context filter**, matching Signal K's
streaming model:

| Value  | Streams                                                                                          |
| ------ | ----------------------------------------------------------------------------------------------- |
| `none` | nothing until you send explicit `subscribe` messages (below)                                     |
| `self` | all **own-ship** data — radar controls/targets, `navigation.*`, `notifications.*` (the default)  |
| `all`  | everything `self` streams **plus** other contexts (AIS vessels, `vessels.*`)                      |

Explicit `subscribe` messages are **additive**: they add paths on top of the
baseline without replacing it. To receive exactly one set of paths and nothing
else, connect with `subscribe=none` and subscribe to just those paths (this is
what the built-in GUI does, and what a Signal K server bridging mayara should do
so it does not re-import its own navigation). See
[Subscribe](#client--server-subscribe) / [Unsubscribe](#client--server-unsubscribe).

### Server → Client: Delta Updates

Control value changes and target updates are sent as delta messages. Each delta
carries a `context` (the Signal K vessel it applies to): own-ship data uses the
detected own-ship context, falling back to `vessels.self`; AIS uses the observed
vessel's context.

```json
{
  "context": "vessels.self",
  "updates": [{
    "$source": "mayara",
    "timestamp": "2024-01-15T10:30:00Z",
    "values": [
      {"path": "radars.nav1034A.controls.gain", "value": {"value": 50, "auto": false, "timestamp": "2024-01-15T10:30:00Z"}},
      {"path": "radars.nav1034A.controls.sea", "value": {"value": 30, "auto": true, "timestamp": "2024-01-15T10:30:00Z"}}
    ]
  }]
}
```

A control's `value` is the same object that `GET …/controls/{control}` returns.

Target updates use the same format with paths like `radars.{id}.targets.{tid}`.
See [Target reports](#target-reports) for what a client must do with them.
AIS vessel updates arrive under their own context, e.g. `"context":
"vessels.urn:mrn:imo:mmsi:{mmsi}"`, and only when subscribed (baseline `all`, or
an explicit `vessels.*` subscription).

The stream opens with a hello carrying `name`, `version`, `roles`, and `self`
(the own-ship context). On first connection (when `sendCachedValues=true`),
metadata describing each control is sent in a `meta` array.

**A `meta` array can arrive at any time, not only on connection.** A control's
definition is not fixed for the life of the stream: mayara marks controls
`isReadOnly` when it discovers the radar cannot be commanded, and settable
again when it can, and range and value limits are narrowed once a radar's model
is known. Clients must apply meta updates as they arrive and re-render
accordingly — a client that reads the definitions once at connect time will
show controls that no longer match the radar.

### Target reports

A target's value on `radars.{id}.targets.{tid}` is the same object that
`GET …/targets` lists, or `null` when the target is gone. Its `status` says
how far the server trusts it:

| `status`    | Meaning                                                                                   |
| ----------- | ----------------------------------------------------------------------------------------- |
| `acquiring` | An echo the server picked up itself and has seen three times in a row. No `motion`, no CPA, no alarm. It may be a wave. Only reported while the radar's `arpaShowAcquiring` control is on. |
| `tracking`  | Confirmed: it has `motion` and can raise a guard-zone alarm. `danger` is there only while own ship's position, course and speed are known. |
| `lost`      | A confirmed target whose echo is missing. It is removed (`null`) if the echo stays away.   |

**Do not treat the first report of a target ID as a new target to announce.**
With the control `arpaShowAcquiring` ("Show acquiring targets") on, a target is
reported while it is still `acquiring`, so that a vessel shows on the display
several seconds before it is confirmed. The control is off unless a user or a
client turns it on, per radar, and it is stored; so a client that never sets it
can still meet acquiring targets. Most acquiring targets
are never confirmed: in a seaway the server reports a new one every few seconds and
withdraws it (`null`) a few seconds later, without it ever having been
`tracking` or `lost`. A client that beeps, logs or raises an alarm for every
new ID will do so a hundred times as often as there are vessels. Instead:

- draw an `acquiring` target differently (mayara's viewer uses a broken
  outline) and show no course, speed or CPA for it;
- announce a target, by sound or otherwise, when it first reports `tracking`;
- take alarms from the `notifications.radar.{id}.guardZone.{n}` paths, which
  only confirmed targets raise;
- ignore `acquiring` targets altogether if the display has no use for them.

Turning the control off withdraws (`null`) the acquiring targets that had been
reported.

Radars that share their targets (`--merge-targets`) share this too: acquiring
targets are reported under every one of them while any has the control on, and
are withdrawn when the last one turns it off.

A target acquired by hand (`acquisition: "manual"`) is reported from the
click whatever the control says. It also starts as `acquiring`, until enough
echoes have followed the click, but unlike the others it may carry `motion`
and `danger` and can raise an alarm from the start.

**Subscribable path prefixes:**

| Prefix           | Data                                    | Context   |
| ---------------- | --------------------------------------- | --------- |
| `radars.*`       | radar controls and ARPA targets         | own-ship  |
| `navigation.*`   | own-ship heading, position, COG/SOG, and the active course (`navigation.course.activeRoute`, `.nextPoint`, `.previousPoint`, relayed from the upstream Signal K Course API) | own-ship  |
| `notifications.*`| radar alarms and reachability           | own-ship  |
| `vessels.*`      | AIS vessels                             | other     |

### Notifications

Notifications follow Signal K conventions: `state` is `alarm` while the
condition holds and `normal` when it clears, and `message` is human-readable.

| Path                                          | Meaning                                                                   |
| --------------------------------------------- | ------------------------------------------------------------------------ |
| `notifications.radar.{id}.error.{code}`        | A fault **the radar reported about itself**; `code` is the vendor's code  |
| `notifications.radar.{id}.unreachable`         | The radar cannot be commanded from this host — see below                  |
| `notifications.radar.{id}.guardZone.{n}`       | A guard zone alarm                                                        |
| `notifications.radar.{id}.targetTracking`      | Target tracking in use lacks a GPS position or true heading (`alarm`), or speed and course over ground (`warn`) — see [Target tracking](controls/target-tracking.md) |

`unreachable` is raised when a radar's command address is on a subnet this host
has no address on. The radar's picture and status still arrive, because those
are multicast, but commands are unicast and would be routed away, so mayara
refuses them and marks the radar's controls `isReadOnly` until the addressing is
fixed. The message names both addresses and the interface, and suggests how to
reach the radar — give this host an address in the radar's subnet, or add a host
route to it.

When this state changes, mayara pushes the affected control definitions again as
`meta` deltas, so a client that renders controls from `meta` must be prepared for
those to arrive at any time, not only on connection.

### Client → Server: Set Control Value

```json
{
  "path": "radars.nav1034A.controls.gain",
  "value": 50
}
```

For guard zones, include additional fields:

```json
{
  "path": "radars.nav1034A.controls.guardZone1",
  "value": 0,
  "endValue": 90,
  "startDistance": 100,
  "endDistance": 500,
  "enabled": true
}
```

Enabling a guard zone, turning on `dopplerAutoTrack` and acquiring a target are
refused while the read-only `targetTracking` control is 2 or more; see
[Target tracking](controls/target-tracking.md).

### Client → Server: Subscribe

Subscribe to specific paths with optional rate limiting:

```json
{
  "subscribe": [
    {"path": "radars.*.controls.*", "period": 1000},
    {"path": "radars.nav1034A.controls.gain", "policy": "instant"}
  ]
}
```

Subscriptions work for controls, targets, navigation, and AIS:

```json
{
  "subscribe": [
    {"path": "radars.*.controls.*"},
    {"path": "radars.nav1034A.targets.*"},
    {"path": "navigation.*"},
    {"path": "vessels.*"}
  ]
}
```

Path patterns support wildcards:

- `radars.*.controls.*` — all controls on all radars
- `radars.nav1034A.controls.gain` — specific control on a specific radar
- `radars.nav1034A.targets.*` — all targets on a specific radar
- `radars.*.targets.*` — all targets on all radars
- `navigation.*` — heading, position, speed updates
- `vessels.*` — AIS vessel updates

Subscription options:

| Field       | Description                                                       |
| ----------- | ----------------------------------------------------------------- |
| `path`      | Path pattern (required, supports `*` wildcards)                   |
| `policy`    | `instant` (on change), `ideal` (rate-limited), `fixed` (periodic) |
| `period`    | Update interval in ms (for `fixed` policy)                        |
| `minPeriod` | Minimum interval between updates in ms (for `ideal`)              |

Pacing applies to controls and navigation — values that stand between updates,
so holding one back only delays it. Guard-zone notifications and target reports
are events: each carries a transition that cannot be inferred from the next (an
alarm clearing, a target lost), so they are always delivered as they happen,
whatever policy is asked for.

These options apply on any stream. A path a subscription names is delivered on
the terms it names; a path no subscription mentions is left to the
`?subscribe=` baseline, which delivers as values change.

### Client → Server: Unsubscribe

```json
{
  "desubscribe": [
    {"path": "radars.*.controls.gain"}
  ]
}
```

## See Also

- [Writing a client](client-guide.md) — practical guide and pitfalls for building your own client
- [Signal K Radar API Specification](https://github.com/SignalK/signalk-server/blob/master/docs/develop/rest-api/radar_api.md) — full API specification
- [Power Control](controls/power.md) — power/transmit control details
- [Range Control](controls/range.md) — range control details
- [Target Tracking Control](controls/target-tracking.md) — whether target tracking can work, and what the server refuses when it cannot
