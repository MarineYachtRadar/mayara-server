//! Harbour traffic past a stationary Raymarine Quantum Q24D with Doppler on,
//! replayed and scored against AIS; see the scenario file
//! `tests/arpa_raymarine_quantum_doppler.rs` that runs it.
//!
//! Twenty-five minutes on 2026-12-15, at 1.5 NM. The radar sees about half
//! the circle: open water with ships coming in and going out. The harbour,
//! with nearly all the moored vessels, is in its no-transmit sector.
//!
//! The vessels scored are the seven that the recording's README finds under
//! the radar's approaching and receding marks. Three more sailed through the
//! sector with marks in two sweeps at most (244296000, 244710037 and
//! 246017000), so Doppler cannot acquire them.

#[path = "rig.rs"]
mod rig;

use mayara::radar::RadarInfo;
use std::time::Duration;

pub(crate) use rig::set;

const VOYAGE: rig::Voyage = rig::Voyage {
    dir: "raymarine/Quantum2/E704980862751-mayara-lab",
    pcap: "q24d-doppler-passage.pcap.gz",
    own_ship: "q24d-doppler-passage-own-ship.csv",
    ais: "q24d-doppler-passage-ais.csv",
    // Two minutes old on arrival: 570 m behind the next report, 30 s later,
    // from a ship doing 4.8 m/s.
    late_ais: &[(244770838, 1_797_350_459_992)],
    brand: mayara::Brand::Raymarine,
    // The radar starts transmitting 1.2 s into the capture, and by then has
    // reported its features and its ranges.
    discovery: Duration::from_secs(1),
    // Mayara shows a Quantum as one radar.
    radar_a: "raybf86",
    radar_b: "raybf86",
    scored: "raybf86",
    vessels: &[
        // Comes in from 2.6 km in the south-west.
        ("mmsi_244191144", &[244191144]),
        // Goes out from 500 m.
        ("mmsi_244476000", &[244476000]),
        // Comes in fast in the north-west; marked in four sweeps only.
        ("mmsi_244615779", &[244615779]),
        // Goes out from 1 km, round to the south-west.
        ("mmsi_244710206", &[244710206]),
        // Goes out from 2 km in the first minutes.
        ("mmsi_244770838", &[244770838]),
        // Comes in to 1.1 km and goes out again to the south-west.
        ("mmsi_245567000", &[245567000]),
        // Comes in from 2.6 km in the last minutes.
        ("mmsi_246378000", &[246378000]),
    ],
    // To the south-west echoes lie within a few degrees of AIS. To the
    // north-west they lie up to 15 degrees anticlockwise of it, at the right
    // range: 200 m at 800 m.
    association_m: 200.0,
    // Open water: a track this far from every vessel is a boat without AIS
    // or clutter.
    land_m: 500.0,
    in_view_m: 2778.0,
    in_view_deg: Some((160.0, 326.0)),
    delay_from_under_way: false,
    fixed_heading_deg: Some(245.0),
    stationary: false,
};

/// Plays the recording with `configure` applied to the radar once it is
/// found, and holds its scores to `baseline`.
pub(crate) async fn run(configure: fn(&RadarInfo, &RadarInfo), baseline: &'static str) {
    rig::run(&VOYAGE, configure, baseline).await;
}
