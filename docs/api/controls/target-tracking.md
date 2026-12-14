### Target tracking control

| Control        | Type | Read-only |
|----------------|------|-----------|
| targetTracking | enum | yes       |

`targetTracking` tells a client whether target tracking can work on a radar, so
a GUI can grey out the actions that need it before anyone tries them. Mayara
offers it on every radar when it runs with ARPA target tracking (`--targets arpa`,
the default).

| Value | Description                                             | Meaning                                                                 |
|-------|---------------------------------------------------------|-------------------------------------------------------------------------|
| 0     | Available                                               | Tracking has everything it needs.                                       |
| 1     | CPA/TCPA unavailable: no speed and course over ground   | Targets are tracked, but without own-ship SOG and COG no CPA or TCPA is calculated. A stationary radar (`--stationary`) never reports this. |
| 2     | Unavailable: no GPS position                            | No echo can be placed on the chart, so nothing is tracked.              |
| 3     | Unavailable: no true heading                            | No echo has a true bearing, so nothing is tracked. A magnetic heading only counts once magnetic variation is known. |
| 4     | Unavailable: no GPS position or true heading            | Both of the above.                                                      |

The descriptions are also in the control's `descriptions` in the capabilities,
so a client can show them as they are.

#### When it updates

While the radar transmits, it sets the value once per antenna revolution,
from the inputs that revolution had. While it does not (in standby, or with no
revolution for 3 seconds), the server rechecks the inputs every 5 seconds
instead, so a GPS fix that returns in standby is seen without transmitting.
Either way the value is set whether or not anything uses tracking at the time.
It arrives on the delta stream like any control value, as
`radars.{id}.controls.targetTracking`, and only when it changes.

In standby the radar's own heading cannot be seen, as it comes with the
spokes. The server counts a true heading as present when the navigation data
has one, or when the radar's spokes had one the last time it transmitted.

The control has a value within about 5 seconds of the radar being found,
whether or not it ever transmits. Clients should treat a missing value as
unknown, not as unavailable; the server does too.

#### What the server refuses

While the value is 2 or more, the server refuses the actions that need
tracking, over REST and over the stream alike:

- enabling a guard zone (`guardZone1` or `guardZone2` with `"enabled": true`
  while the zone is off);
- turning `dopplerAutoTrack` on;
- MARPA acquisition (`POST .../radars/{id}/targets`).

The answer is HTTP 400 (or a `FAILED` stream response with status code 400),
with a message made from the control's description, for example:

```json
{
  "state": "FAILED",
  "statusCode": 400,
  "message": "Target tracking unavailable: no GPS position"
}
```

Switching a guard zone or Doppler auto-track off stays allowed, and so does
editing a guard zone's shape, so a user can always undo what was set while
tracking worked.

#### The targetTracking notification

Separately, the notification `notifications.radar.{id}.targetTracking` warns
the user that tracking lacks inputs, but only while tracking is in use: while a
guard zone is enabled, Doppler auto-track is on, or the radar has a target. Its
state is `alarm` when position or heading is missing and `warn` when only
speed and course over ground are. It is repeated every revolution (every 5
seconds while the radar does not transmit) while inputs are missing, so a
client that connects later sees it too, and returns to
`normal` once the inputs are back or tracking is no longer in use. The control, by contrast, always
reports the state, whether or not tracking is in use.
