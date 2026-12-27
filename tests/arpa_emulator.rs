#![cfg(feature = "emulator")]

//! The emulator's boats, acquired in its two guard zones: boats on steady
//! courses at 5 and 10 kn, boats passing at 40 kn, and one that never stops
//! turning.

#[path = "arpa/emulator.rs"]
mod emulator;

/// The guard zones the emulator starts with.
fn guard_zones(_radar: &mayara::radar::RadarInfo) {}

#[tokio::test(start_paused = true)]
async fn guard_zones_track_the_emulators_boats() {
    emulator::run(guard_zones, "tests/arpa/emulator-baseline.json").await;
}
