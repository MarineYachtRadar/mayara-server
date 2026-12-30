# ARPA Target Tracking

The tracking system is a full ARPA (Automatic Radar Plotting Aid) implementation located in `src/lib/radar/target/`. It uses IMM (Interacting Multiple Model) Kalman filtering for motion estimation.

## Key Files

| File         | Purpose                                                         |
| ------------ | --------------------------------------------------------------- |
| `tracker.rs` | Core state machine, candidate matching, lifecycle               |
| `blob.rs`    | Blob detection from radar pixels, guard zone checks             |
| `kalman.rs`  | 4-state Extended Kalman Filter (lat, lon, vlat, vlon in meters) |
| `motion.rs`  | IMM combining 3 Kalman filters (CV, CA, CT)                     |
| `manager.rs` | Multi-radar management, MARPA requests, Signal K broadcasting   |
| `cpa.rs`     | CPA/TCPA collision avoidance calculations                       |

## Pipeline

1. **Fixed echoes** (`--stationary` only) -- `radar/fixed_echoes.rs` learns where land, buoys and moored vessels are and hides them from the steps below; the picture still shows them
2. **Blob detection** -- each spoke is processed pixel-by-pixel; strong pixels are grouped into connected blobs (5-1000m, >= 25 pixels)
3. **Acquisition** -- blobs become `TargetCandidate`s via: guard zones (automatic), Doppler (if enabled), MARPA (manual click), or matching an existing target
4. **Association** -- candidates are matched to existing `ActiveTarget`s using physics-based distance: `max(50m, max_speed * dt * 1.5)`. Turn rejection (more than 90 deg, for targets above 5 m/s) prevents false matches
5. **Motion estimation** -- an IMM filter runs 3 concurrent Kalman filters: Constant Velocity (60%), Constant Acceleration (20%), Coordinated Turn (20%). After each measurement, Bayesian probability update selects the best model mix
6. **Lifecycle** -- a target starts as `Acquiring`, a guess; it becomes `Tracking` once enough echoes in a row have shown that it moves like one object; a tracked target whose echo stays away becomes `Lost` and is then removed, later for a stationary one. Only a confirmed target, or one the user acquired by hand, raises alarms and has a course, speed and CPA. Whether clients hear of a target before it is confirmed is the radar's `arpaShowAcquiring` control; see [Target reports](../api/README.md#target-reports). Duplicate young targets close together are merged
7. **CPA/TCPA** -- relative velocity approach computes closest point of approach and time to it; only reported when vessels are closing
8. **Signal K output** -- tracked targets are broadcast as deltas with position, bearing, distance, SOG, COG, CPA, TCPA

## Multi-Radar Modes

- **Merged** (`--merge-targets`) -- single shared tracker, global IDs (1-99M). It is meant for the ranges of one antenna, which see the same water from the same place, not for antennas mounted apart. The radars divide the water between them, so that a target gets one echo a sweep: the radar with the shorter reach keeps what its picture covers but for the outer 5%, and a radar that reaches farther takes the rest (`leaves_echo_to` in `manager.rs`). A radar that has sent no echo for 10 s covers nothing. An echo is not left to a radar that would not acquire it: one in a guard zone of its own radar, or a Doppler-marked one when only its own radar acquires by Doppler. There both radars still update the target, which is then confirmed sooner than six sweeps. A radar's no-transmit sector is not taken into account: the other radar does not fill it in. Each radar's clients get a target's bearing and distance from that radar's own antenna (own ship's position moved by the radar's antenna offset); a radar that has said nothing for 10 s, as in standby, gets them from the antenna that reports
- **Per-radar** -- separate tracker per radar, IDs partitioned by radar index (N * 100M)

## Design Decisions and Their Trade-offs

Each rule below was added for a case in a recording and scored on all scenarios in `tests/arpa`. The constants named are in `tracker.rs` unless said otherwise; their doc comments hold the detail. Read the PR before changing one: most have a cost, and several alternatives were tried and dropped.

| Decision | What it buys | What it costs | PR |
| --- | --- | --- | --- |
| A target is confirmed on its sixth echo at the earliest (`MIN_UPDATES_FOR_TRACKING`) | Wake, sea and specks fade before they count; on the #722 voyage 6 instead of 4 halves the false tracks and the IDs a vessel goes through | A vessel is tracked two sweeps later, 12 to 15 s after its first echo on a 24 rpm radar | |
| A target may be shown from its third echo as `acquiring` (`MIN_UPDATES_TO_SHOW`, control `arpaShowAcquiring`, default off) | A vessel shows 5 to 10 s sooner, without lowering the confirmation count | Many more target IDs are reported, most of which never become tracked; a client that announces every new ID sounds far too often | #1084, #1086 |
| A target sits at the mean of its echo, not the middle of its extent (`blob.rs`) | Steadier fixes, steadier course, vessels picked up sooner | Steadier fixes let more clutter pass the steady-motion test, so `MAX_MISFIT_SIGMAS` went from 1.3 to 0.9; a vessel inside the guard zone's inner edge is no longer tracked (KIAPA NUI, Furuno guard zone) | #1044 |
| A target takes one echo per sweep, the one that fits best (`SAME_SWEEP_MS`) | No double updates from two echoes in one gate; a fast vessel beside a second echo is confirmed 50 s sooner | Tracks that used to fail confirmation by accident now pass, so false tracks rose in three scenarios; the losing echo starts no target of its own | #1057 |
| A confirmed target's turn is judged only over a leg longer than twice the echo's position uncertainty (`MIN_TURN_LEG_SIGMAS`) | A track is not dropped when its echo merges with a buoy's for a sweep or two | Confirmed tracks on clutter are broken up less often too | #1058 |
| A young target is gated by its own speed from its third echo (`MIN_UPDATES_FOR_OWN_SPEED`) | A target cannot hop along a reef or breakwater and be confirmed at 10 or 20 m/s | | #1059 |
| A Doppler-acquired target is confirmed only when five of its last six echoes are Doppler-marked, and given up after eight echoes with under half marked (`MIN_DOPPLER_FIX_SHARE`, `UPDATES_TO_JUDGE_DOPPLER`) | Buoys, moored boats and breaking waves, which the radar marks now and then, are not tracked: about nine false targets in ten gone at Lauwersoog | A vessel that is marked unsteadily is confirmed later or not at all; neither rule alone was enough | #1050, #1068 |
| No target starts on an echo within 60 m of the range and 7 deg of the bearing of a confirmed target (`SIDE_LOBE_RANGE_M`, `SIDE_LOBE_BEARING_DEG`) | A strong vessel gets no second, false target from the antenna's side lobe | A second vessel abreast of a confirmed one at the same range is not acquired until they separate; no scenario has that case | #1069 |
| On a stationary radar, a spot with an echo in 7 of 10 sweeps over 5 minutes is fixed, with the samples next to it, and hidden from tracking (`FIXED_SHARE`, `LEARN_MS` in `fixed_echoes.rs`) | At the Lauwersoog arrival the time on false tracks falls from 1821 to 501 s, that on land from 533 to 83 s, and the fast vessel is confirmed 66 s sooner | A moored vessel is no target until it leaves, unless acquired by hand; nothing is hidden in the first 5 minutes on a range. Keeping Doppler-marked echoes on fixed spots, always or only where they are unusual, brought false tracks back: a HALO marks the clutter around itself as moving in every sweep | #1120 |
| A target that has come from elsewhere keeps the water it lies in from being learned (`HeldSpot`, `MIN_TRAVEL_M`) | A vessel that stops keeps its track | No scenario has a vessel stopping in open water; a false track that wanders far enough holds its water too | #1120 |

Things that hold across these:

- **False tracks and delay pull against each other.** Almost every rule that removes false tracks delays some vessel, and the reverse. A change that improves one scenario usually moves another; judge it on all of them.
- **A rule that looks wrong may be doing a second job.** The old turn check and the double updates both broke up clutter tracks by accident. Removing them was right, and false tracks rose until another rule took over that job.
- **Doppler is evidence, not proof.** One marked sweep says little; a steady run of them says a lot.
- **Merged tracking (`--merge-targets`) is the less travelled path.** Guard zones, alarms and report paths are per radar; a rule added for one radar needs a second look there. One scenario scores it: the Lauwersoog arrival with both ranges of the antenna tracking as one.

## Scoring

Each `tests/arpa_*.rs` replays a recording, or runs the emulator, through the whole server and compares the scores with a committed baseline in `tests/arpa/*-baseline.json`. A test fails when a score gets worse by more than its tolerance, and also when it gets better at all or goes missing, so that every gain is committed and held.

The tolerances are in `tolerance()` in `tests/arpa/rig.rs`: 10 m on a position error, 5 s on a delay, 2 deg on a course error, 0.2 m/s on a speed error, 0.02 on coverage, 30 s on track time, and none on counts of tracks. A passing test therefore does not show that nothing got worse: a position error may have grown by 9 m. The line a test prints for each score shows its value beside the baseline's.

```sh
export MAYARA_RADAR_RECORDINGS=~/src/radar-recordings   # a checkout of the radar-recordings repo
MAYARA_REQUIRE_RECORDINGS=1 cargo test --features pcap-replay --test 'arpa_*'
UPDATE_ARPA_BASELINE=1 MAYARA_REQUIRE_RECORDINGS=1 cargo test --features pcap-replay --test 'arpa_*'   # re-record
```

Without the recordings only the emulator scenario runs. The rig turns `arpaShowAcquiring` on in every scenario, so `shown_delay_s` and `ids_broadcast` are scored with it on.

What the scores do not say:

- **`position_error_m` is not the tracker's error alone.** The reference is the vessel's AIS position, which is its GPS antenna, and the echo is the part of the hull facing the radar. 30 to 70 m on a ferry is partly geometry. The emulator knows the truth, and there the error is under 2 m.
- **`false.*` counts tracks on no AIS vessel.** A vessel without AIS, or a buoy, counts as false.
- **`delay_s` on the Lauwersoog recordings counts from when the vessel gets under way** (#1054), because that station acquires by Doppler alone.
- **A baseline is one run.** The replay is repeatable, but a score at the edge of a rule can flip on an unrelated change.

To compare a branch with `main`: make a worktree of `main`, check out the branch's `tests/arpa*` and `src/lib/brand/emulator` into it, patch what does not compile (the rig uses the newest controls), and record baselines there. The difference between the two sets of baseline files is the comparison. Run the test binaries with a scratch `HOME` if the emulator scenario on that commit still reads stored settings.

## Known Open Cases

- **Quantum:** position errors are 10 to 20 m worse than before these changes, and it is not known why.
- **Fast vessel, Lauwersoog arrival:** confirmed about 95 s after getting under way.
- **A vessel between quays:** MONNIK loses her track in the harbour basin before she berths. At 2.3 km the quays' echoes are as wide as the basin, so little of her own echo is left.
- **A vessel inside a guard zone's inner edge** is not acquired by that zone (KIAPA NUI, 141 m from the radar, zone from 300 m).
- **Echoes merging at a buoy:** two tracks can still swap echoes when a vessel passes a tracked buoy closely (#1030).
- **Merged tracking:** a target's CPA and TCPA are worked out from the antenna of the radar that reports, and the same go to every radar.
- **Emulator:** automatic sea control erases boats within about 385 m of own ship; there are no scenarios yet for two vessels abreast, a vessel passing a buoy, or a clutter patch.
