#![cfg(feature = "pcap-replay")]

//! ARPA regression rig: ships passing a Raymarine Quantum Q24D, acquired by
//! Doppler alone.
//!
//! Doppler Auto Track is on with no guard zones, so only an echo the radar
//! marks as approaching or receding may become a target. The scores must
//! match the checked-in baseline: worse fails, and so does better, until
//! `UPDATE_ARPA_BASELINE=1` rewrites it.
//!
//! The recording lives in the radar-recordings repository, next to this one
//! or wherever `MAYARA_RADAR_RECORDINGS` points; without it the test is
//! skipped, unless `MAYARA_REQUIRE_RECORDINGS` asks for it.

#[path = "arpa/quantum_doppler.rs"]
mod quantum_doppler;

use mayara::radar::RadarInfo;
use mayara::radar::settings::ControlId;
use quantum_doppler::set;
use serde_json::json;

fn configure(radar: &RadarInfo, _: &RadarInfo) {
    set(radar, ControlId::DopplerAutoTrack, json!({ "value": 1 }));
}

#[tokio::test]
async fn doppler_alone_tracks_ships_passing_a_quantum() {
    quantum_doppler::run(
        configure,
        "tests/arpa/raymarine-quantum-doppler-baseline.json",
    )
    .await;
}
