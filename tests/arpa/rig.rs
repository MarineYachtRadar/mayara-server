//! The ARPA regression rig: a recorded voyage replayed on the capture's own
//! clock, with every track mayara reports on one radar scored against the
//! AIS positions of the vessels around it. Each voyage module describes its
//! recording in a [`Voyage`]; the scenario files `tests/arpa_*.rs` run them.

use mayara::radar::RadarInfo;
use mayara::radar::settings::{BareControlValue, ControlId, ControlValue};
#[cfg(feature = "pcap-replay")]
use mayara::replay::{self, NavFix};
use mayara::{Cli, TargetMode};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
#[cfg(feature = "pcap-replay")]
use std::path::PathBuf;
use std::time::Duration;
#[cfg(feature = "pcap-replay")]
use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle, Toplevel};

/// A recording and how to score it.
pub(crate) struct Voyage {
    /// Directory in the radar-recordings repository.
    pub dir: &'static str,
    pub pcap: &'static str,
    /// Own ship's fixes: `t_ms,lat,lon,cog_deg,sog_ms`.
    pub own_ship: &'static str,
    /// Every AIS report: `t_ms,mmsi,lat,lon,cog_deg,sog_ms`.
    pub ais: &'static str,
    /// Reports to leave out, as `(mmsi, t_ms)`: ones that arrived so late
    /// that their position is no longer the vessel's.
    pub late_ais: &'static [(u32, u64)],
    pub brand: mayara::Brand,
    /// How much of the capture's start is replayed to discover the radars.
    pub discovery: Duration,
    /// The two ranges `configure` is given.
    pub radar_a: &'static str,
    pub radar_b: &'static str,
    /// The range whose tracks are scored.
    pub scored: &'static str,
    /// The vessels scored by name; the MMSIs of one entry share one echo.
    pub vessels: &'static [(&'static str, &'static [u32])],
    /// How far a track may be from an AIS position and still be that vessel.
    pub association_m: f64,
    /// A false track that never comes this close to an AIS vessel is no
    /// vessel's wake or stray echo, but land.
    pub land_m: f64,
    /// A vessel counts as in view out to this range on the scored radar.
    pub in_view_m: f64,
    /// True bearings between which the radar sees, clockwise; all round when
    /// `None`.
    pub in_view_deg: Option<(f64, f64)>,
    /// Count `delay_s` from when a vessel in view gets under way, rather than
    /// from when it comes into view: for a radar that acquires by Doppler
    /// alone, which cannot pick up a vessel lying still.
    pub delay_from_under_way: bool,
    /// The bow's true bearing on a radar that stands still and sends no
    /// heading with its spokes.
    pub fixed_heading_deg: Option<f64>,
    /// Whether the radar stands on shore (`--stationary`).
    pub stationary: bool,
}

/// How far an AIS track is extrapolated past its last report.
const AIS_COAST_MS: u64 = 120_000;
/// A track's speed and course are judged once it has had this long to settle.
const SETTLED_MS: u64 = 60_000;
/// A vessel slower than this has no course worth scoring.
const UNDER_WAY_MS: f64 = 0.5;
/// Coverage is counted in bins of this length.
const COVERAGE_BIN_MS: u64 = 10_000;
/// A track this close to the antenna is on own ship, or on a boat alongside.
const OWN_SHIP_M: f64 = 50.0;
const EARTH_RADIUS_M: f64 = 6_371_000.0;

#[cfg(feature = "pcap-replay")]
fn recordings(voyage: &Voyage) -> Option<PathBuf> {
    let dir = std::env::var_os("MAYARA_RADAR_RECORDINGS")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../radar-recordings"))
        .join(voyage.dir);
    if dir.join(voyage.pcap).exists() {
        return Some(dir);
    }
    if std::env::var_os("MAYARA_REQUIRE_RECORDINGS").is_some() {
        panic!("{} not found in {}", voyage.pcap, dir.display());
    }
    eprintln!("skipping: {} not found in {}", voyage.pcap, dir.display());
    None
}

/// The arguments of a session that looks for no radar and serves nobody;
/// the caller adds where its spokes come from.
pub(crate) fn test_args() -> Cli {
    Cli {
        verbose: <clap_verbosity_flag::Verbosity<clap_verbosity_flag::InfoLevel>>::default(),
        port: 0,
        tls_cert: None,
        tls_key: None,
        parent: None,
        share: false,
        interface: None,
        brand: None,
        targets: TargetMode::Arpa,
        navigation_address: None,
        nmea0183: false,
        output: false,
        replay: false,
        #[cfg(feature = "pcap-replay")]
        pcap: None,
        #[cfg(feature = "pcap-replay")]
        repeat: false,
        fake_errors: false,
        allow_wifi: false,
        stationary: false,
        static_position: None,
        multiple_radar: false,
        openapi: false,
        transmit: false,
        accept_invalid_certs: false,
        signalk_token: None,
        signalk_token_file: None,
        emulator: false,
        emulator_sparse_spokes: false,
        emulator_spokes: 2048,
        emulator_spoke_len: 1024,
        emulate: None,
        emulate_radar: None,
        emulator_land: None,
        emulator_marks: None,
        merge_targets: false,
        no_websocket_compression: false,
        mdns_hostname: None,
        no_telemetry: false,
        no_mdns: true,
        #[cfg(feature = "pcap-replay")]
        pcap_max_time: None,
    }
}

#[cfg(feature = "pcap-replay")]
fn replay_args(pcap: &Path, voyage: &Voyage, own: &[NavFix]) -> Cli {
    Cli {
        brand: Some(voyage.brand),
        pcap: Some(pcap.display().to_string()),
        static_position: voyage
            .fixed_heading_deg
            .map(|heading| vec![own[0].lat, own[0].lon, heading]),
        stationary: voyage.stationary,
        // Ends the session once the capture has played.
        pcap_max_time: Some(u32::MAX),
        ..test_args()
    }
}

#[cfg(feature = "pcap-replay")]
fn csv_rows(path: &Path) -> Vec<HashMap<String, String>> {
    let text = std::fs::read_to_string(path).expect("read csv");
    let mut lines = text.lines();
    let header: Vec<&str> = lines.next().expect("csv header").split(',').collect();
    lines
        .map(|l| {
            header
                .iter()
                .map(|h| h.to_string())
                .zip(l.split(',').map(str::to_string))
                .collect()
        })
        .collect()
}

#[cfg(feature = "pcap-replay")]
fn num(row: &HashMap<String, String>, key: &str) -> f64 {
    row[key].parse().unwrap_or(f64::NAN)
}

#[cfg(feature = "pcap-replay")]
fn own_ship(dir: &Path, voyage: &Voyage) -> Vec<NavFix> {
    csv_rows(&dir.join(voyage.own_ship))
        .iter()
        .map(|r| NavFix {
            time_ms: num(r, "t_ms") as u64,
            lat: num(r, "lat"),
            lon: num(r, "lon"),
            cog: num(r, "cog_deg").to_radians(),
            sog: num(r, "sog_ms"),
        })
        .collect()
}

/// Where a vessel was at `t`, milliseconds since the Unix epoch, with its
/// course in radians true and its speed in m/s.
#[derive(Clone, Copy)]
pub(crate) struct Fix {
    pub t: u64,
    pub lat: f64,
    pub lon: f64,
    pub cog: f64,
    pub sog: f64,
}

/// Where own ship was at `time_ms`.
#[derive(Clone, Copy)]
pub(crate) struct OwnFix {
    pub time_ms: u64,
    pub lat: f64,
    pub lon: f64,
}

/// Every AIS vessel's reports, in time order.
#[cfg(feature = "pcap-replay")]
fn ais(dir: &Path, voyage: &Voyage) -> BTreeMap<u32, Vec<Fix>> {
    let mut vessels: BTreeMap<u32, Vec<Fix>> = BTreeMap::new();
    for r in csv_rows(&dir.join(voyage.ais)) {
        let mmsi = num(&r, "mmsi") as u32;
        let t = num(&r, "t_ms") as u64;
        if voyage.late_ais.contains(&(mmsi, t)) {
            continue;
        }
        vessels.entry(mmsi).or_default().push(Fix {
            t,
            lat: num(&r, "lat"),
            lon: num(&r, "lon"),
            cog: num(&r, "cog_deg").to_radians(),
            sog: num(&r, "sog_ms"),
        });
    }
    for fixes in vessels.values_mut() {
        fixes.sort_by_key(|f| f.t);
    }
    vessels
}

/// North and east metres from `from` to `to`.
fn offset_m(from: (f64, f64), to: (f64, f64)) -> (f64, f64) {
    let north = (to.0 - from.0).to_radians() * EARTH_RADIUS_M;
    let east = (to.1 - from.1).to_radians() * EARTH_RADIUS_M * from.0.to_radians().cos();
    (north, east)
}

fn moved(from: (f64, f64), north: f64, east: f64) -> (f64, f64) {
    (
        from.0 + (north / EARTH_RADIUS_M).to_degrees(),
        from.1 + (east / (EARTH_RADIUS_M * from.0.to_radians().cos())).to_degrees(),
    )
}

/// A track's position at `t`: interpolated between reports, dead-reckoned
/// past either end for a while.
fn position_at(fixes: &[Fix], t: u64) -> Option<(f64, f64)> {
    let after = fixes.partition_point(|f| f.t <= t);
    let reckon = |f: &Fix, dt_ms: f64| {
        let d = f.sog * dt_ms / 1000.0;
        moved((f.lat, f.lon), d * f.cog.cos(), d * f.cog.sin())
    };
    match (after.checked_sub(1).map(|i| &fixes[i]), fixes.get(after)) {
        (Some(a), Some(b)) => {
            let f = (t - a.t) as f64 / (b.t - a.t) as f64;
            Some((a.lat + (b.lat - a.lat) * f, a.lon + (b.lon - a.lon) * f))
        }
        (Some(a), None) if t - a.t <= AIS_COAST_MS => Some(reckon(a, (t - a.t) as f64)),
        (None, Some(b)) if b.t - t <= AIS_COAST_MS => Some(reckon(b, -((b.t - t) as f64))),
        _ => None,
    }
}

fn last_report(fixes: &[Fix], t: u64) -> Option<&Fix> {
    let i = fixes.partition_point(|f| f.t <= t);
    fixes.get(i.saturating_sub(1))
}

/// Whether a position `north` and `east` metres from the radar is within its
/// range and the sector it sees.
fn is_in_view(voyage: &Voyage, (north, east): (f64, f64)) -> bool {
    let bearing = east.atan2(north).to_degrees();
    north.hypot(east) <= voyage.in_view_m
        && voyage.in_view_deg.is_none_or(|(from, to)| {
            (bearing - from).rem_euclid(360.0) <= (to - from).rem_euclid(360.0)
        })
}

/// The angle between two courses, in degrees.
fn course_error_deg(a: f64, b: f64) -> f64 {
    let d = (a - b).to_degrees().rem_euclid(360.0);
    d.min(360.0 - d)
}

/// One report of one track, as mayara broadcast it.
#[derive(Clone, Debug)]
pub(crate) struct Sample {
    id: u64,
    t: u64,
    tracking: bool,
    lat: f64,
    lon: f64,
    sog: Option<f64>,
    cog: Option<f64>,
}

pub(crate) fn samples_from(delta: &Value, radar: &str, out: &mut Vec<Sample>) {
    let prefix = format!("radars.{radar}.targets.");
    for update in delta["updates"].as_array().into_iter().flatten() {
        for v in update["values"].as_array().into_iter().flatten() {
            let Some(id) = v["path"].as_str().and_then(|p| p.strip_prefix(&prefix)) else {
                continue;
            };
            let t = &v["value"];
            let (Some(lat), Some(lon), Some(seen)) = (
                t["position"]["latitude"].as_f64(),
                t["position"]["longitude"].as_f64(),
                t["lastSeen"].as_str(),
            ) else {
                continue;
            };
            let status = t["status"].as_str().unwrap_or("");
            if status == "lost" {
                continue;
            }
            out.push(Sample {
                id: id.parse().unwrap(),
                t: seen.parse::<jiff::Timestamp>().unwrap().as_millisecond() as u64,
                tracking: status == "tracking",
                lat,
                lon,
                sog: t["motion"]["speed"].as_f64(),
                cog: t["motion"]["course"].as_f64(),
            });
        }
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// The scores of every report a run collected; see [`score`].
pub(crate) fn score_reports(
    voyage: &Voyage,
    mut samples: Vec<Sample>,
    vessels: &BTreeMap<u32, Vec<Fix>>,
    own: &[OwnFix],
) -> BTreeMap<String, (f64, bool)> {
    // A coasting track is broadcast every sweep with the same fix.
    samples.sort_by_key(|s| (s.id, s.t));
    samples.dedup_by_key(|s| (s.id, s.t));
    assert!(!samples.is_empty(), "no targets were tracked");
    score(voyage, &samples, vessels, own)
}

/// The scores, each with the direction that counts as better.
fn score(
    voyage: &Voyage,
    samples: &[Sample],
    vessels: &BTreeMap<u32, Vec<Fix>>,
    own: &[OwnFix],
) -> BTreeMap<String, (f64, bool)> {
    let own_at = |t: u64| {
        let i = own.partition_point(|f| f.time_ms <= t).saturating_sub(1);
        (own[i].lat, own[i].lon)
    };
    // Each report, matched to the nearest vessel in reach.
    let nearest = |s: &Sample| -> Option<(u32, f64)> {
        vessels
            .iter()
            .filter_map(|(mmsi, fixes)| {
                let p = position_at(fixes, s.t)?;
                let (n, e) = offset_m(p, (s.lat, s.lon));
                Some((*mmsi, n.hypot(e)))
            })
            .filter(|(_, d)| *d <= voyage.association_m)
            .min_by(|a, b| a.1.total_cmp(&b.1))
    };
    let mut first_seen: HashMap<u64, u64> = HashMap::new();
    let mut votes: BTreeMap<u64, BTreeMap<Option<u32>, usize>> = BTreeMap::new();
    let matched: Vec<(&Sample, Option<(u32, f64)>)> =
        samples.iter().map(|s| (s, nearest(s))).collect();
    for (s, m) in &matched {
        if s.tracking {
            // From when it was confirmed: before that it is shown without
            // course or speed
            first_seen.entry(s.id).or_insert(s.t);
            *votes
                .entry(s.id)
                .or_default()
                .entry(m.map(|m| m.0))
                .or_default() += 1;
        }
    }
    // A track is the vessel most of its tracking reports were near; a tie
    // goes to a vessel rather than to none.
    let label: BTreeMap<u64, Option<u32>> = votes
        .iter()
        .map(|(id, v)| {
            (
                *id,
                *v.iter().max_by_key(|(m, n)| (**n, m.is_some())).unwrap().0,
            )
        })
        .collect();

    let mut scores = BTreeMap::new();
    let lower = false;
    let higher = true;
    for &(name, group) in voyage.vessels {
        let ids: BTreeSet<u64> = label
            .iter()
            .filter(|(_, l)| l.is_some_and(|m| group.contains(&m)))
            .map(|(id, _)| *id)
            .collect();
        let ours: Vec<&(&Sample, Option<(u32, f64)>)> = matched
            .iter()
            .filter(|(s, m)| {
                s.tracking && ids.contains(&s.id) && m.is_some_and(|m| group.contains(&m.0))
            })
            .collect();
        let in_view = |t: u64| {
            group.iter().any(|m| {
                position_at(&vessels[m], t)
                    .is_some_and(|p| is_in_view(voyage, offset_m(own_at(t), p)))
            })
        };
        let end = own.last().unwrap().time_ms;
        let bins = |from: u64| (from..end).step_by(COVERAGE_BIN_MS as usize);
        let first_tracked = ours.iter().map(|(s, _)| s.t).min();
        let tracked_bins: Vec<u64> = bins(first_tracked.unwrap_or(end))
            .filter(|t| in_view(*t))
            .collect();
        let covered = tracked_bins
            .iter()
            .filter(|t| {
                ours.iter()
                    .any(|(s, _)| (**t..**t + COVERAGE_BIN_MS).contains(&s.t))
            })
            .count();
        let truth = |s: &Sample| last_report(&vessels[&group[0]], s.t);
        let sog_error = |s: &Sample| Some((s.sog? - truth(s)?.sog).abs());
        let settled = || {
            ours.iter()
                .map(|(s, _)| *s)
                .filter(|s| s.t >= first_seen[&s.id] + SETTLED_MS)
        };
        let settled_sog: Vec<f64> = settled().filter_map(sog_error).collect();
        let settled_cog: Vec<f64> = settled()
            .filter_map(|s| {
                let truth = truth(s).filter(|f| f.sog >= UNDER_WAY_MS)?;
                Some(course_error_deg(s.cog?, truth.cog))
            })
            .collect();
        let promoted_sog: Vec<f64> = ids
            .iter()
            .filter_map(|id| sog_error(ours.iter().find(|(s, _)| s.id == *id)?.0))
            .collect();
        scores.insert(format!("{name}.track_ids"), (ids.len() as f64, lower));
        scores.insert(
            format!("{name}.coverage"),
            (covered as f64 / tracked_bins.len().max(1) as f64, higher),
        );
        if let Some(tracked) = first_tracked {
            let under_way = |t: u64| {
                group
                    .iter()
                    .any(|m| last_report(&vessels[m], t).is_some_and(|f| f.sog >= UNDER_WAY_MS))
            };
            let entered = bins(own[0].time_ms)
                .find(|t| in_view(*t) && (!voyage.delay_from_under_way || under_way(*t)))
                .unwrap_or(tracked);
            let delay = tracked.saturating_sub(entered) as f64 / 1000.0;
            scores.insert(format!("{name}.delay_s"), (delay, lower));
            // Clients see a target before it is confirmed, as acquiring
            let shown = matched
                .iter()
                .filter(|(s, m)| ids.contains(&s.id) && m.is_some_and(|m| group.contains(&m.0)))
                .map(|(s, _)| s.t)
                .min()
                .unwrap_or(tracked);
            let shown = shown.saturating_sub(entered) as f64 / 1000.0;
            scores.insert(format!("{name}.shown_delay_s"), (shown, lower));
        }
        // Only what was measured is a score: a vessel never tracked has no
        // errors, a track that was lost too soon no settled ones, and a
        // vessel lying still no course.
        for (score, errors) in [
            (
                "position_error_m",
                ours.iter().map(|(_, m)| m.unwrap().1).collect(),
            ),
            ("settled_sog_error_ms", settled_sog),
            ("settled_cog_error_deg", settled_cog),
            ("sog_error_at_promotion_ms", promoted_sog),
        ] {
            if !errors.is_empty() {
                scores.insert(format!("{name}.{score}"), (median(errors), lower));
            }
        }
    }
    let false_ids: Vec<u64> = label
        .iter()
        .filter(|(_, l)| l.is_none())
        .map(|(id, _)| *id)
        .collect();
    let tracking = |id: u64| samples.iter().filter(move |s| s.id == id && s.tracking);
    let seconds = |ids: &[u64]| -> f64 {
        ids.iter()
            .map(|id| {
                let ts: Vec<u64> = tracking(*id).map(|s| s.t).collect();
                (ts.iter().max().unwrap() - ts.iter().min().unwrap()) as f64 / 1000.0
            })
            .fold(0.0, |a, b| a + b) // an empty `sum` is -0.0
    };
    let to_nearest_vessel = |s: &Sample| {
        vessels
            .values()
            .filter_map(|fixes| {
                let (n, e) = offset_m(position_at(fixes, s.t)?, (s.lat, s.lon));
                Some(n.hypot(e))
            })
            .filter(|d| d.is_finite())
            .fold(f64::INFINITY, f64::min)
    };
    let land_ids: Vec<u64> = false_ids
        .iter()
        .copied()
        .filter(|id| tracking(*id).all(|s| to_nearest_vessel(s) > voyage.land_m))
        .collect();
    // Land shown as a moving boat is what sets off a collision warning.
    let land_sog = land_ids
        .iter()
        .flat_map(|id| tracking(*id).filter_map(|s| s.sog))
        .fold(0.0, f64::max);
    scores.insert("false.track_ids".into(), (false_ids.len() as f64, lower));
    scores.insert("false.track_seconds".into(), (seconds(&false_ids), lower));
    scores.insert("land.track_ids".into(), (land_ids.len() as f64, lower));
    scores.insert("land.track_seconds".into(), (seconds(&land_ids), lower));
    scores.insert("land.max_sog_ms".into(), (land_sog, lower));
    // A track on own ship reads CPA 0 and sets off a collision alarm (#848).
    let own_ship_ids = label
        .keys()
        .filter(|id| {
            tracking(**id).any(|s| {
                let (n, e) = offset_m(own_at(s.t), (s.lat, s.lon));
                n.hypot(e) < OWN_SHIP_M
            })
        })
        .count();
    scores.insert("own_ship.track_ids".into(), (own_ship_ids as f64, lower));
    let created: BTreeSet<u64> = samples.iter().map(|s| s.id).collect();
    scores.insert("all.ids_broadcast".into(), (created.len() as f64, lower));
    scores
}

/// How much worse than the baseline a score may get before the test fails.
fn tolerance(name: &str) -> f64 {
    match name.rsplit('.').next().unwrap() {
        "coverage" => 0.02,
        "position_error_m" => 10.0,
        "delay_s" => 5.0,
        "settled_cog_error_deg" => 2.0,
        "settled_sog_error_ms" | "sog_error_at_promotion_ms" | "max_sog_ms" => 0.2,
        "track_seconds" => 30.0,
        _ => 0.0,
    }
}

/// How much better than the baseline a score may get before the test asks
/// for a new one. The replay is deterministic, so anything more is a change
/// in tracking rather than noise in the arithmetic.
const IMPROVEMENT_NOISE: f64 = 1e-3;

pub(crate) fn compare_to_baseline(scores: &BTreeMap<String, (f64, bool)>, baseline_file: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(baseline_file);
    let current: BTreeMap<&String, f64> = scores.iter().map(|(k, (v, _))| (k, *v)).collect();
    // A NaN would pass every comparison below and be written as null.
    let invalid: Vec<_> = current.iter().filter(|(_, v)| !v.is_finite()).collect();
    assert!(invalid.is_empty(), "scores without a value: {invalid:?}");
    if std::env::var_os("UPDATE_ARPA_BASELINE").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = serde_json::to_string_pretty(&current).unwrap();
        std::fs::write(&path, text + "\n").unwrap();
        eprintln!("wrote {}", path.display());
        return;
    }
    let baseline: BTreeMap<String, f64> =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("baseline")).unwrap();
    let unrecorded: Vec<_> = scores
        .keys()
        .filter(|k| !baseline.contains_key(*k))
        .collect();
    let dropped: Vec<_> = baseline
        .keys()
        .filter(|k| !scores.contains_key(*k))
        .collect();
    assert!(
        unrecorded.is_empty() && dropped.is_empty(),
        "scores missing from {}: {unrecorded:?}; baseline scores no longer \
         measured: {dropped:?}; run with UPDATE_ARPA_BASELINE=1 and commit it",
        path.display()
    );
    let mut worse = Vec::new();
    let mut better = Vec::new();
    for (name, (value, higher_is_better)) in scores {
        let base = baseline[name];
        let regression = if *higher_is_better {
            base - value
        } else {
            value - base
        };
        let mark = if regression > tolerance(name) {
            worse.push(name.clone());
            "WORSE"
        } else if regression < -IMPROVEMENT_NOISE {
            better.push(name.clone());
            "better"
        } else {
            ""
        };
        eprintln!("{name:32} {value:9.2}  baseline {base:9.2}  {mark}");
    }
    assert!(worse.is_empty(), "ARPA tracking got worse: {worse:?}");
    assert!(
        better.is_empty(),
        "ARPA tracking got better: {better:?}; run with UPDATE_ARPA_BASELINE=1 \
         and commit {baseline_file} to hold it there"
    );
}

pub(crate) fn set(info: &RadarInfo, id: ControlId, value: Value) {
    let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(10);
    let bare: BareControlValue = serde_json::from_value(value).unwrap();
    info.controls
        .process_client_request(ControlValue::from_request(id, bare), reply_tx)
        .expect("control accepted");
}

/// Whether `radar` is as clients first see it: with its model known and with
/// ranges. Before that it may still gain controls.
#[cfg(feature = "pcap-replay")]
fn has_all_controls(radar: &RadarInfo) -> bool {
    radar.controls.model_name().is_some() && !radar.ranges.all.is_empty()
}

/// Plays `voyage` with `configure` applied to ranges A and B once they are
/// found, and holds the scored range's scores to `baseline`.
#[cfg(feature = "pcap-replay")]
pub(crate) async fn run(
    voyage: &'static Voyage,
    configure: fn(&RadarInfo, &RadarInfo),
    baseline: &'static str,
) {
    run_as(voyage, configure, baseline, false).await;
}

/// As [`run`], with the radars tracking as one (`--merge-targets`).
#[cfg(feature = "pcap-replay")]
#[allow(dead_code, reason = "not every scenario tracks merged")]
pub(crate) async fn run_merged(
    voyage: &'static Voyage,
    configure: fn(&RadarInfo, &RadarInfo),
    baseline: &'static str,
) {
    run_as(voyage, configure, baseline, true).await;
}

#[cfg(feature = "pcap-replay")]
async fn run_as(
    voyage: &'static Voyage,
    configure: fn(&RadarInfo, &RadarInfo),
    baseline: &'static str,
    merge_targets: bool,
) {
    let Some(dir) = recordings(voyage) else {
        return;
    };
    let _ = env_logger::builder().is_test(true).try_init();
    let own = own_ship(&dir, voyage);
    let vessels = ais(&dir, voyage);
    replay::init(&dir.join(voyage.pcap)).expect("init replay");
    replay::set_instant_timing();
    replay::use_capture_clock(own.clone(), voyage.discovery);
    let mut args = replay_args(&dir.join(voyage.pcap), voyage, &own);
    args.merge_targets = merge_targets;

    Toplevel::new(async move |s: &mut SubsystemHandle| {
        let (radars, _) = mayara::start_session(s, args).await;
        let mut deltas = radars.new_sk_client_subscription();

        s.start(SubsystemBuilder::new(
            "arpa-rig",
            async move |subsys: &mut SubsystemHandle| {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
                let (a, b) = loop {
                    // `configure` sets controls on both ranges, and which one
                    // is found first differs from run to run.
                    if let (Some(a), Some(b)) = (
                        radars.get_by_key(voyage.radar_a),
                        radars.get_by_key(voyage.radar_b),
                    ) && has_all_controls(&a)
                        && has_all_controls(&b)
                    {
                        break (a, b);
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "no radars found: {:?}",
                        radars.get_keys()
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                // Every scenario scores how soon a vessel is shown
                set(&a, ControlId::ArpaShowAcquiring, serde_json::json!({ "value": 1 }));
                set(&b, ControlId::ArpaShowAcquiring, serde_json::json!({ "value": 1 }));
                configure(&a, &b);
                replay::release_replay();

                let mut samples = Vec::new();
                let mut lagged = 0;
                loop {
                    tokio::select! {
                        _ = subsys.on_shutdown_requested() => break,
                        delta = deltas.recv() => match delta {
                            Ok(d) => samples_from(&serde_json::to_value(&d).unwrap(), voyage.scored, &mut samples),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => lagged += n,
                            Err(_) => break,
                        },
                    }
                }
                assert_eq!(lagged, 0, "missed {lagged} target broadcasts");
                let own: Vec<OwnFix> = own
                    .iter()
                    .map(|f| OwnFix {
                        time_ms: f.time_ms,
                        lat: f.lat,
                        lon: f.lon,
                    })
                    .collect();
                let scores = score_reports(voyage, samples, &vessels, &own);
                compare_to_baseline(&scores, baseline);
                Ok::<(), miette::Report>(())
            },
        ));
    })
    .handle_shutdown_requests(Duration::from_secs(30))
    .await
    .expect("toplevel");
}
