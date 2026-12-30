//! The emulator's test scenario, run on tokio's paused clock and scored
//! against where its boats truly are; see the scenario files
//! `tests/arpa_emulator*.rs` that run it. It needs no recording.
//!
//! Own ship makes 2 kn west. Around her 50 boats head east at 5 kn in a
//! line 500 m to the south, 30 cross that line southward at 10 kn, 10 pass
//! 300 m to the north at 40 kn, and one circles at 15 kn on a circle of 500 m
//! that comes within 100 m. The echoes are clean: what is scored here is how
//! soon a target is confirmed and how well it follows a fast or a turning
//! boat, not how it copes with clutter.
//!
//! No settings are read or stored, so a scenario file sets every control it
//! depends on: without a guard zone of its own it tracks nothing.
//!
//! One scenario to a test file: the clock the spokes are stamped by is set
//! once for the process, from the runtime of the test that sets it.

// A scenario file uses part of the rig; a recording uses the rest.
#[allow(dead_code)]
#[path = "rig.rs"]
mod rig;

pub(crate) use rig::set;

use mayara::Cli;
use mayara::brand::emulator_truth;
use mayara::radar::RadarInfo;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle, Toplevel};

/// The emulator's one radar.
const RADAR: &str = "emu0001";
/// The time the scenario starts at, milliseconds since the Unix epoch.
const START_MS: u64 = 1_800_000_000_000;
/// How long the scenario is tracked, on the emulator's clock.
const LENGTH: Duration = Duration::from_secs(300);

const SCENARIO: rig::Voyage = rig::Voyage {
    // No recording.
    dir: "",
    pcap: "",
    own_ship: "",
    ais: "",
    late_ais: &[],
    brand: mayara::Brand::Emulator,
    discovery: Duration::ZERO,
    radar_a: RADAR,
    radar_b: RADAR,
    scored: RADAR,
    vessels: &[
        // Turns all the time, 3.5 degrees a sweep, between 100 and 600 m off.
        ("circling", &[emulator_truth::CIRCLING]),
        // The fourth of the 40 kn boats, which starts 1.2 km west of the
        // picture and crosses it in a minute and a half.
        ("fast", &[emulator_truth::FAST + 3]),
        // The first boat heading east, which passes 10 m from a buoy, and the
        // boat that crosses 20 m ahead of her.
        ("eastbound", &[emulator_truth::EASTBOUND]),
        ("crossing", &[emulator_truth::CROSSING]),
    ],
    // Boats of one line are 400 m apart or more.
    association_m: 100.0,
    // The only land is 200 m from the eastbound boats' line.
    land_m: 150.0,
    // The picture reaches half as far again as the range of half a mile.
    in_view_m: 1300.0,
    in_view_deg: None,
    delay_from_under_way: false,
    fixed_heading_deg: None,
    stationary: false,
};

/// Runs the scenario with `configure` applied to the radar before its first
/// spoke is tracked, and holds its scores to `baseline`.
pub(crate) async fn run(configure: fn(&RadarInfo), baseline: &'static str) {
    let _ = env_logger::builder().is_test(true).try_init();
    mayara::radar::use_tokio_spoke_clock(START_MS);
    let mut truth = emulator_truth::subscribe();
    let args = Cli {
        emulator: true,
        no_telemetry: true,
        ..rig::test_args()
    };

    Toplevel::new(async move |s: &mut SubsystemHandle| {
        let (radars, _) = mayara::start_session(s, args).await;
        let mut deltas = radars.new_sk_client_subscription();

        s.start(SubsystemBuilder::new(
            "arpa-emulator",
            async move |subsys: &mut SubsystemHandle| {
                let radar = loop {
                    if let Some(radar) = radars.get_by_key(RADAR) {
                        break radar;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                rig::set(
                    &radar,
                    mayara::radar::settings::ControlId::ArpaShowAcquiring,
                    serde_json::json!({ "value": 1 }),
                );
                configure(&radar);

                let end = tokio::time::Instant::now() + LENGTH;
                let mut samples = Vec::new();
                let mut vessels: BTreeMap<u32, Vec<rig::Fix>> = BTreeMap::new();
                let mut own = Vec::new();
                let mut lagged = 0;
                loop {
                    use tokio::sync::broadcast::error::RecvError::Lagged;
                    tokio::select! {
                        _ = tokio::time::sleep_until(end) => break,
                        rotation = truth.recv() => match rotation {
                            Ok(rotation) => {
                                own.push(rig::OwnFix {
                                    time_ms: rotation.time_ms,
                                    lat: rotation.own.0,
                                    lon: rotation.own.1,
                                });
                                for boat in rotation.boats {
                                    vessels.entry(boat.id).or_default().push(rig::Fix {
                                        t: rotation.time_ms,
                                        lat: boat.lat,
                                        lon: boat.lon,
                                        cog: boat.cog,
                                        sog: boat.sog,
                                    });
                                }
                            }
                            Err(Lagged(n)) => lagged += n,
                            Err(_) => break,
                        },
                        delta = deltas.recv() => match delta {
                            Ok(d) => rig::samples_from(&serde_json::to_value(&d).unwrap(), RADAR, &mut samples),
                            Err(Lagged(n)) => lagged += n,
                            Err(_) => break,
                        },
                    }
                }
                assert_eq!(lagged, 0, "missed {lagged} broadcasts");
                let scores = rig::score_reports(&SCENARIO, samples, &vessels, &own);
                rig::compare_to_baseline(&scores, baseline);
                subsys.request_shutdown();
                Ok::<(), miette::Report>(())
            },
        ));
    })
    .handle_shutdown_requests(Duration::from_secs(30))
    .await
    .expect("toplevel");
}
