//! The shore-based HALO 3006 at Lauwersoog harbour, replayed and scored
//! against AIS; see the scenario files `tests/arpa_halo3006_lauwersoog*.rs`
//! that run it. The radar stands still beside the harbour and its buoyed
//! entrance, so a vessel passes moored ships, quays and buoys at close range
//! on every run (#1030).
//!
//! The scored vessels lie moored within range for part of each capture, where
//! Doppler cannot acquire them: `delay_s` counts from when a vessel gets
//! under way, while `coverage` counts her time at the berth too.

#[path = "rig.rs"]
mod rig;

use mayara::radar::RadarInfo;
use mayara::radar::settings::ControlId;
use serde_json::json;
use std::time::Duration;

/// The ferry MONNIK.
const MONNIK: u32 = 244710740;
/// A vessel that makes 22 kn and turns at up to 4° a second.
const FAST: u32 = 244100670;

const fn voyage(
    pcap: &'static str,
    own_ship: &'static str,
    ais: &'static str,
    vessels: &'static [(&'static str, &'static [u32])],
) -> rig::Voyage {
    rig::Voyage {
        dir: "navico/lauwersoog",
        pcap,
        own_ship,
        ais,
        late_ais: &[],
        brand: mayara::Brand::Navico,
        // The radar's first beacon comes 11.6 s into each capture.
        discovery: Duration::from_secs(15),
        radar_a: "nav1033A",
        radar_b: "nav1033B",
        scored: "nav1033A",
        vessels,
        association_m: 150.0,
        land_m: 1000.0,
        // Set to 2 NM, the short range's picture reaches 6,366 m.
        in_view_m: 6300.0,
        // The radar does not transmit from 77° round to 248°.
        in_view_deg: Some((248.0, 77.0)),
        delay_from_under_way: true,
        fixed_heading_deg: None,
        stationary: true,
    }
}

/// MONNIK comes in and berths while the fast vessel leaves.
#[allow(dead_code, reason = "each scenario file plays one capture")]
pub(crate) const ARRIVAL: rig::Voyage = voyage(
    "halo3006-lauwersoog-ais-20261225T131707Z.pcap.gz",
    "halo3006-lauwersoog-ais-20261225T131707Z-own-ship.csv",
    "halo3006-lauwersoog-ais-20261225T131707Z-ais.csv",
    &[("monnik", &[MONNIK]), ("fast", &[FAST])],
);

/// MONNIK leaves her berth and passes the entrance buoys.
#[allow(dead_code, reason = "each scenario file plays one capture")]
pub(crate) const DEPARTURE: rig::Voyage = voyage(
    "halo3006-lauwersoog-ais-20261225T143707Z.pcap.gz",
    "halo3006-lauwersoog-ais-20261225T143707Z-own-ship.csv",
    "halo3006-lauwersoog-ais-20261225T143707Z-ais.csv",
    &[("monnik", &[MONNIK])],
);

/// Acquires by Doppler alone, as the station ran when the recordings were
/// made.
fn doppler(a: &RadarInfo, _b: &RadarInfo) {
    rig::set(a, ControlId::ArpaDetectMaxSpeed, json!({ "value": 0 }));
    rig::set(a, ControlId::DopplerAutoTrack, json!({ "value": 1 }));
}

/// Plays `voyage` and holds the short range's scores to `baseline`.
#[allow(dead_code, reason = "one scenario file tracks merged")]
pub(crate) async fn run(voyage: &'static rig::Voyage, baseline: &'static str) {
    rig::run(voyage, doppler, baseline).await;
}

/// Doppler acquires on both ranges, which track as one.
fn doppler_on_both(a: &RadarInfo, b: &RadarInfo) {
    for radar in [a, b] {
        rig::set(radar, ControlId::ArpaDetectMaxSpeed, json!({ "value": 0 }));
        rig::set(radar, ControlId::DopplerAutoTrack, json!({ "value": 1 }));
    }
}

/// Plays `voyage` with both ranges sharing one tracker
/// (`--merge-targets`), and holds the scores to `baseline`.
#[allow(dead_code, reason = "one scenario file tracks merged")]
pub(crate) async fn run_merged(voyage: &'static rig::Voyage, baseline: &'static str) {
    rig::run_merged(voyage, doppler_on_both, baseline).await;
}
