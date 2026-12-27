#![cfg(feature = "emulator")]

//! The emulator's boats, acquired in a guard zone all round: boats on steady
//! courses at 5 and 10 kn, boats passing at 40 kn, and one that never stops
//! turning.

#[path = "arpa/emulator.rs"]
mod emulator;

use mayara::radar::RadarInfo;
use mayara::radar::settings::ControlId;
use serde_json::json;
use std::f64::consts::PI;

/// ARPA Max Speed Fast, for the 40 kn boats, and guard zone 1 all round
/// from 150 m to 1,200 m.
///
/// Sea control is set by hand to 20. On auto the emulator takes five steps
/// off an echo within some 385 m, which leaves a boat there below the
/// strength an echo needs to be a target: the 40 kn boats, 300 m off at
/// their closest, lost their track as they passed.
fn configure(radar: &RadarInfo) {
    emulator::set(radar, ControlId::ArpaDetectMaxSpeed, json!({ "value": 2 }));
    emulator::set(radar, ControlId::Sea, json!({ "value": 20, "auto": false }));
    emulator::set(
        radar,
        ControlId::GuardZone1,
        json!({ "value": -PI, "endValue": PI,
                "startDistance": 150.0, "endDistance": 1200.0, "enabled": true }),
    );
}

#[tokio::test(start_paused = true)]
async fn a_guard_zone_tracks_the_emulators_boats() {
    emulator::run(configure, "tests/arpa/emulator-baseline.json").await;
}
