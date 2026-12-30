//! Target tracking for radar blob detection.
//!
//! This module tracks detected blobs across radar sweeps, maintaining
//! active (confirmed) and acquiring (potential) target lists.

use std::collections::{BTreeMap, VecDeque};
use std::f64::consts::{FRAC_PI_2, TAU};

use nalgebra::{Matrix2, Matrix2x4, Matrix4, Vector2, Vector4};

use super::manager::GUARD_ZONE_COUNT;
use super::motion::{ImmMotionModel, MotionModel};
use super::{METERS_PER_DEGREE_LATITUDE, PositionCovariance, meters_per_degree_longitude};
use crate::radar::GeoPosition;
use crate::radar::fixed_echoes::HeldSpot;

/// Number of revolutions without update before a target is marked as lost
pub(super) const LOST_REVOLUTION_COUNT: u64 = 3;

/// Number of revolutions without update before a stationary target is marked as lost
/// Stationary targets (buoys, anchored vessels) get extended timeout because
/// they may temporarily merge with passing targets and need more time to reappear
const STATIONARY_LOST_REVOLUTION_COUNT: u64 = 10;

/// Number of revolutions after being marked lost before a target is deleted
const DELETE_REVOLUTION_COUNT: u64 = 4;

/// Number of revolutions after being marked lost before a stationary target is deleted.
/// Extended to handle buoys/anchored vessels that may temporarily disappear behind a passing ship.
const STATIONARY_DELETE_REVOLUTION_COUNT: u64 = 10;

/// Speed threshold (m/s) below which a target is considered stationary.
/// 0.5 m/s ≈ 1 kn — covers GPS drift and minor movement on a moored or
/// anchored vessel. Targets caught by this threshold receive the longer
/// stationary lost/delete timeouts. A slowly drifting anchored vessel
/// or a small boat doing < 1 kn under tide will be over-classified as
/// stationary; the cost is a slightly longer wait before garbage-
/// collecting a genuinely gone target, which is preferable to dropping
/// a real low-speed track too early.
const STATIONARY_SPEED_THRESHOLD: f64 = 0.5;

/// Maximum separation (meters) between two targets that are considered duplicates.
/// A large vessel can produce multiple blobs per rotation from different hull sections,
/// each within this distance of the others but all representing the same physical target.
const DUPLICATE_MERGE_DISTANCE_M: f64 = 100.0;

/// Updates a target needs before it is promoted to Tracking: enough for the
/// Kalman filter to settle on a COG and SOG, and for a short-lived echo of
/// wake or sea to have faded, before the target counts as confirmed. On the
/// #722 voyage 6 rather than 4 halves the false tracks and the IDs a vessel
/// goes through, for a start two sweeps later. Younger targets are the ones
/// the duplicate and merge passes may remove.
pub(super) const MIN_UPDATES_FOR_TRACKING: u32 = 6;

/// How far a target's last [`MIN_UPDATES_FOR_TRACKING`] fixes may stray from
/// steady motion before it is confirmed, as their RMS distance from the best
/// straight track in standard deviations of measurement error.
///
/// A vessel strays by measurement error alone, and its fixes, each the mean
/// of an echo's samples, are steadier than that error is taken to be: it
/// mostly strays by less than 1. A track that hops between the echoes of a
/// reef or of moored boats, and so shows 20-50 knots where nothing moves
/// (#849), mostly strays by 2 to 4. Scored on the recordings in
/// `tests/arpa`: a higher limit lets more of those through, a lower one
/// starts to delay real vessels.
const MAX_MISFIT_SIGMAS: f64 = 0.9;

/// The share of a Doppler-acquired target's last
/// [`MIN_UPDATES_FOR_TRACKING`] fixes that the radar must have marked as
/// approaching or receding before the target is confirmed.
///
/// A buoy, a beacon or a moored boat is marked in a sweep now and then, and
/// one such sweep starts a target on it that would then follow its echo for
/// as long as it stands there. A vessel under way is marked in most sweeps.
/// On the Lauwersoog recordings in `tests/arpa` three tracks in four were of
/// the first kind.
///
/// Breaking waves are marked more often than a buoy, in one to four sweeps
/// in ten on those recordings, where the vessels were marked in every sweep
/// while they were acquired. At a half, a target on waves was confirmed as
/// soon as three of six sweeps happened to be marked; this asks for five.
const MIN_DOPPLER_FIX_SHARE: f64 = 0.8;

/// Echoes after which a Doppler-acquired target that is still not confirmed
/// is given up, if the radar marked fewer than
/// [`MIN_DOPPLER_SHARE_TO_GO_ON`] of them all as approaching or receding.
///
/// Such a target is on something that mostly stands still. Left alone it
/// follows that echo for as long as it is there, minutes on the Lauwersoog
/// recordings, waiting for a run of marked sweeps to confirm it. Given up,
/// the next marked echo starts a new target, which a vessel that then gets
/// under way confirms at once.
const UPDATES_TO_JUDGE_DOPPLER: u32 = 8;

/// See [`UPDATES_TO_JUDGE_DOPPLER`].
const MIN_DOPPLER_SHARE_TO_GO_ON: f64 = 0.5;

/// Echoes after which clients are told of a target that is still being
/// acquired.
///
/// A target is confirmed on its sixth echo at the earliest, a quarter of a
/// minute on a radar that turns in 2.5 s, and until then a vessel entering
/// a guard zone showed nothing at all. With the control "Show acquiring
/// targets" on, it is shown from its third echo as
/// acquiring: without course, speed or CPA, and raising no alarm. Earlier
/// is too many: every echo in a guard zone starts a target, most of those
/// get no second echo, and on waves many get a second and no third.
const MIN_UPDATES_TO_SHOW: u32 = 3;

/// Minimum number of updates before a target can be considered stationary.
///
/// One update past [`MIN_UPDATES_FOR_TRACKING`]: a stationary
/// classification needs not just a promoted track but also a converged
/// motion estimate. That prevents the extended stationary timeouts being
/// applied to a track that was only just confirmed and may still have a
/// noisy Kalman SOG.
const MIN_UPDATES_FOR_STATIONARY: u32 = MIN_UPDATES_FOR_TRACKING + 1;

/// Minimum match distance (meters) for matching a blob to an active target
/// Even slow targets need some search radius for position uncertainty
const MIN_MATCH_DISTANCE_M: f64 = 50.0;

/// Multiplier for max speed to calculate match distance
/// If a target can move at max_speed for delta_time, it could be anywhere
/// within max_speed * delta_time. We use 1.5x to account for prediction error.
const MATCH_DISTANCE_SPEED_MULTIPLIER: f64 = 1.5;

/// How much faster than its own estimate a confirmed target may have gone
/// since it was last seen, for sizing its match gate (m/s): about what a fast
/// planing boat gains in a sweep. Sized for ARPA Max Speed instead, the gate
/// of a track settled on a moored boat reaches 77 m a sweep at Medium, and
/// in an anchorage that is the next boat: tracks hopped from boat to boat
/// onto the echo beside own ship (#848). It does not grow with a coast: one
/// that did let tracks hop again after a missed sweep, and a boat that pulls
/// away hard while unseen getting a new track is the lesser failure.
const MAX_SPEED_GAIN_MS: f64 = 5.0;

/// How many standard deviations of measurement error the match gate allows
/// on each axis, on top of how far the target could have travelled.
///
/// Two covers about 95% of the scatter on one axis. Going wider buys very
/// little — the tail is thin — while costing real discrimination between
/// two vessels abeam of each other, which at long range are already close
/// to a beam width apart and hard enough to tell apart.
const GATE_SIGMAS: f64 = 2.0;

/// Upper bound (seconds) on the coasting time that sizes the match gate.
///
/// The gate has to grow while a target coasts, but growing it without
/// limit turns an unseen track into a vacuum cleaner: at 50 kn a track
/// that missed two minutes of sweeps would accept any echo within 4 km
/// and silently jump onto a different vessel. Ten seconds is four
/// revolutions of a typical 24 rpm antenna — past the point where a
/// target is marked lost — and caps the gate at ~386 m at 50 kn.
const MAX_MATCH_COAST_S: f64 = 10.0;

/// [`MAX_MATCH_COAST_S`] in milliseconds, the unit target timestamps use.
const MAX_MATCH_COAST_MS: u64 = (MAX_MATCH_COAST_S * 1000.0) as u64;

/// Two echoes one radar gives a target within this time are of one sweep, and
/// the target takes only the one that fits it best. Under half a turn of the
/// fastest antenna, 60 rpm, and far longer than the antenna takes to sweep a
/// gate.
const SAME_SWEEP_MS: u64 = 500;

/// A confirmed target's turn is judged only over a leg at least this many
/// standard deviations of the echo's position long.
const MIN_TURN_LEG_SIGMAS: f64 = 2.0;

/// How far a target must have come, in meters and in times its own size, to
/// be known for a vessel that was under way. The echo of a moored one wanders
/// by a part of its size.
const MIN_TRAVEL_M: f64 = 100.0;
const MIN_TRAVEL_SIZES: f64 = 2.0;

/// How far beyond its echo a target holds the water, for the echo wanders.
const HOLD_MARGIN_M: f64 = 30.0;

/// The farthest a target holds the water around it: an echo that has merged
/// with a quay's must not hold the quay.
const MAX_HOLD_M: f64 = 150.0;

/// A target is gated by its own speed from this many echoes on. Until then
/// its next echo may lie anywhere ARPA Max Speed could have taken it, which
/// on a reef or a breakwater is the next echo along: a young target allowed
/// that for all six sweeps hops from one to the next and is confirmed as a
/// vessel making 10 or 20 m/s. Three echoes are two steps, enough for the
/// filter to have a speed.
const MIN_UPDATES_FOR_OWN_SPEED: u32 = 3;

/// How far in range (metres) and bearing (degrees) from a confirmed target
/// an echo is taken for that target's own, received through a side lobe of
/// the antenna, and starts no target.
///
/// A strong echo is also received, weaker, when the antenna points a few
/// degrees past the vessel: a second echo at the very same range, to one
/// side. On the Lauwersoog departure recording the ferry had one in three
/// sweeps of four, 3.5-5.4 degrees off and within 20 m of her own echo's
/// range, and it was tracked beside her for ten minutes. The range margin
/// is wider than that because a target's position is the middle of an echo
/// that may be 200 m deep.
///
/// The cost: a second vessel is not acquired for as long as it stays at
/// the range of a confirmed one and this close in bearing. A target that
/// exists is not affected, whatever it passes.
const SIDE_LOBE_RANGE_M: f64 = 60.0;

/// See [`SIDE_LOBE_RANGE_M`].
const SIDE_LOBE_BEARING_DEG: f64 = 7.0;

/// Maximum COG difference (radians) for two close-by candidate targets
/// to be treated as duplicates. Two real vessels close together (a tug
/// and tow within 100 m, a row of moored boats) can sit inside the
/// `DUPLICATE_MERGE_DISTANCE_M` ring of each other; the only way to tell
/// them apart from a single physical target producing multiple blobs is
/// motion: a single large vessel's blobs share the vessel's heading,
/// while two distinct vessels generally don't. 30° matches the typical
/// IMO close-quarters convention for "same/different course."
const DEDUP_MAX_COG_DIFF_RAD: f64 = 30.0 * std::f64::consts::PI / 180.0;

/// Maximum allowed turn angle (degrees) between consecutive sightings of
/// a target moving faster than `TURN_REJECTION_SPEED_MS`. A real planing
/// boat at 5 m/s can hard-over and pivot well under 90° per 3-second
/// radar revolution; turns beyond this are almost certainly a stray blob
/// being mistakenly associated with the wrong target. Applied for the
/// entire lifetime of a target so a mature, trusted track cannot silently
/// accept an implausible jump from a false association.
const MAX_TURN_ANGLE_DEG: f64 = 90.0;

/// Speed threshold (m/s) above which turn rejection is applied
const TURN_REJECTION_SPEED_MS: f64 = 5.0;

/// Minimum number of updates before turn rejection can fire. Needs a
/// previous COG to compare against, so the very first measurement
/// after creation never triggers a rejection.
const MIN_UPDATES_FOR_TURN_REJECTION: u32 = 2;

/// Multiplier for per-radar target IDs.
/// In per-radar mode, radar N gets IDs in range [N * RADAR_ID_MULTIPLIER, (N+1) * RADAR_ID_MULTIPLIER - 1].
/// In merged mode, IDs range from 1 to RADAR_ID_MULTIPLIER - 1.
const RADAR_ID_MULTIPLIER: u64 = 100_000_000;

/// Status of a tracked target
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TargetStatus {
    /// Target is being acquired (first sighting, no confirmed motion yet)
    Acquiring,
    /// Target is actively being tracked (confirmed motion)
    Tracking,
    /// Target has not been seen for timeout period
    Lost,
}

impl TargetStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TargetStatus::Acquiring => "acquiring",
            TargetStatus::Tracking => "tracking",
            TargetStatus::Lost => "lost",
        }
    }
}

/// How a target candidate was detected
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CandidateSource {
    /// Candidate detected in a guard zone (automatic acquisition)
    GuardZone(u8),
    /// Candidate is a Doppler-colored target
    Doppler,
    /// Candidate detected anywhere (only matches existing targets)
    Anywhere,
    /// Candidate so close to the antenna that it may be own ship's echo, or
    /// a boat alongside: it follows a confirmed target that came this close,
    /// but never starts a target or settles one still acquiring
    OwnShip,
}

/// A target candidate from blob detection
#[derive(Clone, Debug)]
pub struct TargetCandidate {
    /// Timestamp when blob was detected (millis since epoch)
    pub time: u64,
    /// Geographic position (center of blob)
    pub position: GeoPosition,
    /// Size of the target in meters
    pub size_meters: f64,
    /// Source radar key
    pub radar_key: String,
    /// Radar position (for bearing/distance calculation)
    pub radar_position: Option<GeoPosition>,
    /// Maximum target speed in m/s (from ArpaDetectMaxSpeed)
    pub max_target_speed_ms: f64,
    /// Uncertainty of `position`, in the local north/east frame
    pub position_covariance: PositionCovariance,
    /// How this candidate was detected
    pub source: CandidateSource,
    /// Whether enough of the echo approaches or recedes for the radar to
    /// have marked it
    pub has_doppler: bool,
}

/// One measured position of a target
#[derive(Clone)]
struct Fix {
    time: u64,
    position: GeoPosition,
    covariance: PositionCovariance,
    has_doppler: bool,
}

impl Fix {
    fn new(candidate: &TargetCandidate) -> Self {
        Fix {
            time: candidate.time,
            position: candidate.position,
            covariance: candidate.position_covariance,
            has_doppler: candidate.has_doppler,
        }
    }
}

/// RMS distance of `fixes` from the straight, constant-speed track that fits
/// them best, in standard deviations of their measurement error. Takes three
/// fixes or more, since two always lie on a line, and is infinite for fixes
/// that no one track fits best because they were all made at once.
fn steady_motion_misfit(fixes: &VecDeque<Fix>) -> f64 {
    let origin = &fixes[0];
    // Each fix as its position in metres from the first, how a track's
    // position and velocity (north, east) give it, and its weight
    let measurements: Vec<(Vector2<f64>, Matrix2x4<f64>, Matrix2<f64>)> = fixes
        .iter()
        .map(|fix| {
            let (north, east) = resolve_offset(&origin.position, &fix.position, 0.0);
            let t = (fix.time as f64 - origin.time as f64) / 1000.0;
            let PositionCovariance { nn, ee, ne } = fix.covariance;
            (
                Vector2::new(north, east),
                Matrix2x4::new(1.0, 0.0, t, 0.0, 0.0, 1.0, 0.0, t),
                // The inverse of the covariance
                Matrix2::new(ee, -ne, -ne, nn) / (nn * ee - ne * ne),
            )
        })
        .collect();

    let mut information = Matrix4::zeros();
    let mut weighted = Vector4::zeros();
    for (position, model, weight) in &measurements {
        information += model.transpose() * weight * model;
        weighted += model.transpose() * weight * position;
    }
    let Some(track) = information.try_inverse().map(|inverse| inverse * weighted) else {
        return f64::INFINITY;
    };

    let chi_squared: f64 = measurements
        .iter()
        .map(|(position, model, weight)| {
            let error = position - model * track;
            error.dot(&(weight * error))
        })
        .sum();
    // Two coordinates per fix, less the position and velocity fitted to them
    let degrees_of_freedom = (2 * fixes.len() - 4) as f64;
    (chi_squared / degrees_of_freedom).sqrt()
}

/// What an echo changes in a target when it updates it
struct Motion {
    position: GeoPosition,
    prev_position: Option<GeoPosition>,
    fixes: VecDeque<Fix>,
    size_meters: f64,
    sog: Option<f64>,
    cog: Option<f64>,
    motion_model: Box<dyn MotionModel>,
    last_update: u64,
    update_count: u32,
    doppler_updates: u32,
    status: TargetStatus,
    confirmed: bool,
    has_travelled: bool,
    last_radar_key: String,
    last_radar_position: Option<GeoPosition>,
}

impl Clone for Motion {
    fn clone(&self) -> Self {
        Motion {
            fixes: self.fixes.clone(),
            motion_model: self.motion_model.clone_box(),
            last_radar_key: self.last_radar_key.clone(),
            ..*self
        }
    }
}

/// The echo a target was last given
struct TakenEcho {
    /// Where the echo lay in the target's gate; see [`gate_position`]
    fit: f64,
    /// The target as it was before the echo, `None` for the echo that
    /// created it
    before: Option<Motion>,
}

/// A confirmed target being actively tracked
pub struct ActiveTarget {
    /// Unique target ID
    pub id: u64,
    /// Current position
    pub position: GeoPosition,
    /// Where the target was first seen
    first_position: GeoPosition,
    /// Whether it has been tracked well away from there: a vessel, not a
    /// moored one or a buoy whose echo wanders
    has_travelled: bool,
    /// Previous position (for initial COG calculation)
    prev_position: Option<GeoPosition>,
    /// The last [`MIN_UPDATES_FOR_TRACKING`] fixes until the target is
    /// confirmed, to tell a vessel from a track hopping between echoes
    fixes: VecDeque<Fix>,
    /// Current size estimate
    pub size_meters: f64,
    /// Speed over ground (m/s), None until first update
    pub sog: Option<f64>,
    /// Course over ground (radians, 0 = North), None until first update
    pub cog: Option<f64>,
    /// Motion model for estimation (Kalman or IMM)
    motion_model: Box<dyn MotionModel>,
    /// Timestamp when target was first seen (millis since epoch)
    pub first_seen: u64,
    /// Last update timestamp (millis since epoch)
    pub last_update: u64,
    /// Revolution count when target was last updated
    last_update_revolution: u64,
    /// Revolution count when target was marked as lost (u64::MAX if not lost)
    lost_revolution: u64,
    /// Number of updates received
    pub update_count: u32,
    /// Current status (Tracking or Lost)
    pub status: TargetStatus,
    /// Whether target was manually or automatically acquired
    pub is_manual: bool,
    /// Whether clients are told of this target while it is still being
    /// acquired; the tracker keeps it to its own setting
    shown_acquiring: bool,
    /// Guard zone (1 or 2) this target occupies: the zone that acquired it,
    /// or the last zone a tracked target was announced entering
    pub source_zone: Option<u8>,
    /// Guard zones a manual target was clicked in, by zone index, which it
    /// does not alarm for until its echo has left them
    pub clicked_in_zones: [bool; GUARD_ZONE_COUNT as usize],
    /// Radar a manual target was clicked on, whose zones `clicked_in_zones`
    /// refers to: every radar has its own zones
    pub click_radar: Option<String>,
    /// Whether `clicked_in_zones` still waits for the first echo from
    /// `click_radar`, which tells the zones the target was clicked in
    pub awaiting_click_echo: bool,
    /// Radar whose guard zone `source_zone` is: the one that acquired the
    /// target in it, or that last raised the alarm for it. The target holds
    /// that radar's zone even when another radar of a merged set saw it
    /// last, and after it is lost
    pub zone_radar: Option<String>,
    /// Whether the alarm for `source_zone` has announced this target; reset
    /// when it goes Lost, so a target found again in that zone alarms again
    pub zone_announced: bool,
    /// Reached Tracking at least once: confirmed, whatever its status now
    pub confirmed: bool,
    /// Acquired because its echo approached or receded, not by a guard zone
    /// or by hand
    by_doppler: bool,
    /// How many of the `update_count` echoes the radar marked as approaching
    /// or receding
    doppler_updates: u32,
    /// The echo that made `last_update`, which a better one of the same
    /// sweep may still replace
    taken: Option<TakenEcho>,
    /// Key of radar that last updated this target (for Signal K broadcast path)
    pub last_radar_key: String,
    /// Position of radar that last updated this target (for bearing/distance calculation)
    pub last_radar_position: Option<GeoPosition>,
}

impl ActiveTarget {
    fn new(id: u64, candidate: &TargetCandidate) -> Self {
        let mut motion_model: Box<dyn MotionModel> = Box::new(ImmMotionModel::new());
        motion_model.init(
            candidate.position,
            candidate.time,
            candidate.position_covariance,
        );

        // GuardZone(0) indicates manual/MARPA acquisition
        let is_manual = matches!(candidate.source, CandidateSource::GuardZone(0));

        // Extract source zone from candidate (1 or 2 for guard zones, None for manual/doppler)
        let source_zone = match candidate.source {
            CandidateSource::GuardZone(zone) if zone > 0 => Some(zone),
            _ => None,
        };

        ActiveTarget {
            id,
            position: candidate.position,
            first_position: candidate.position,
            has_travelled: false,
            prev_position: Some(candidate.position), // Store for first COG calculation
            fixes: VecDeque::from([Fix::new(candidate)]),
            size_meters: candidate.size_meters,
            sog: None, // No speed until first update
            cog: None, // No course until first update
            motion_model,
            first_seen: candidate.time,
            last_update: candidate.time,
            last_update_revolution: 0, // Will be set by tracker on first update
            lost_revolution: u64::MAX,
            update_count: 1,
            doppler_updates: u32::from(candidate.has_doppler),
            status: TargetStatus::Acquiring,
            is_manual,
            shown_acquiring: false,
            source_zone,
            clicked_in_zones: [false; GUARD_ZONE_COUNT as usize],
            click_radar: is_manual.then(|| candidate.radar_key.clone()),
            awaiting_click_echo: is_manual,
            zone_radar: source_zone.map(|_| candidate.radar_key.clone()),
            zone_announced: false,
            confirmed: false,
            by_doppler: candidate.source == CandidateSource::Doppler,
            // A click is no echo: the echo under it, though it arrive in
            // the same sweep, is the target's first
            taken: (!is_manual).then_some(TakenEcho {
                fit: 0.0,
                before: None,
            }),
            last_radar_key: candidate.radar_key.clone(),
            last_radar_position: candidate.radar_position,
        }
    }

    fn motion(&self) -> Motion {
        Motion {
            position: self.position,
            prev_position: self.prev_position,
            fixes: self.fixes.clone(),
            size_meters: self.size_meters,
            sog: self.sog,
            cog: self.cog,
            motion_model: self.motion_model.clone_box(),
            last_update: self.last_update,
            update_count: self.update_count,
            doppler_updates: self.doppler_updates,
            status: self.status,
            confirmed: self.confirmed,
            has_travelled: self.has_travelled,
            last_radar_key: self.last_radar_key.clone(),
            last_radar_position: self.last_radar_position,
        }
    }

    fn set_motion(&mut self, motion: Motion) {
        self.position = motion.position;
        self.prev_position = motion.prev_position;
        self.fixes = motion.fixes;
        self.size_meters = motion.size_meters;
        self.sog = motion.sog;
        self.cog = motion.cog;
        self.motion_model = motion.motion_model;
        self.last_update = motion.last_update;
        self.update_count = motion.update_count;
        self.doppler_updates = motion.doppler_updates;
        self.status = motion.status;
        self.confirmed = motion.confirmed;
        self.has_travelled = motion.has_travelled;
        self.last_radar_key = motion.last_radar_key;
        self.last_radar_position = motion.last_radar_position;
    }

    /// The echo this target took earlier in the sweep `candidate` belongs
    /// to, if it took one.
    fn taken_in_sweep_of(&self, candidate: &TargetCandidate) -> Option<&TakenEcho> {
        self.taken.as_ref().filter(|_| {
            candidate.radar_key == self.last_radar_key
                && candidate.time.abs_diff(self.last_update) < SAME_SWEEP_MS
        })
    }

    /// Update the target with `candidate`, which lies at `fit` in its gate.
    /// If the target already took an echo of this sweep, `candidate` takes
    /// its place: the caller has found it the better fit. Returns false if
    /// the update is rejected, which leaves the target as it was.
    fn take(&mut self, candidate: &TargetCandidate, fit: f64) -> bool {
        let replaced = self
            .taken_in_sweep_of(candidate)
            .is_some_and(|taken| taken.before.is_some());
        let before = if replaced {
            let taken = self.taken.take().expect("an echo to replace");
            let before = taken.before.expect("the target before that echo");
            let with_first_echo = self.motion();
            let first_echo_confirmed = self.confirmed && !before.confirmed;
            self.set_motion(before.clone());
            if !self.update(candidate) {
                self.set_motion(with_first_echo);
                self.taken = Some(TakenEcho {
                    fit: taken.fit,
                    before: Some(before),
                });
                return false;
            }
            // Clients were told of a target the first echo confirmed
            if first_echo_confirmed && !self.confirmed {
                self.status = TargetStatus::Tracking;
                self.confirmed = true;
                self.fixes.clear();
                self.note_travel();
            }
            before
        } else {
            let before = self.motion();
            if !self.update(candidate) {
                return false;
            }
            before
        };
        self.taken = Some(TakenEcho {
            fit,
            before: Some(before),
        });
        true
    }

    /// Update target with new candidate position.
    /// Returns false if update should be rejected (implausible maneuver).
    fn update(&mut self, candidate: &TargetCandidate) -> bool {
        let delta_time = (candidate.time.saturating_sub(self.last_update)) as f64 / 1000.0;

        // Calculate measured COG for turn rejection check
        let measured_cog = if delta_time > 1.0 {
            Some(calculate_bearing(&self.position, &candidate.position))
        } else {
            None
        };

        // Turn rejection: reject implausible maneuvers for fast targets.
        // Applies for the entire lifetime of a target once a previous
        // COG exists (see `MIN_UPDATES_FOR_TURN_REJECTION`), so a mature
        // track cannot silently accept a "teleport" from a false
        // association — the case a navigator is most likely to be
        // relying on.
        //
        // SOG is read from the Kalman estimate rather than from the raw
        // measured displacement: a stationary target's blob centre wanders
        // by tens of metres per rotation, producing apparent measured
        // speeds of 8-10 m/s with random direction. The Kalman filter
        // correctly converges toward the true low speed and avoids
        // false rejections of stationary buoys.
        if self.update_count >= MIN_UPDATES_FOR_TURN_REJECTION
            && let (Some(current_cog), Some(new_cog), Some(kalman_sog)) =
                (self.cog, measured_cog, self.sog)
            && kalman_sog > TURN_REJECTION_SPEED_MS
        {
            let mut turn = (new_cog - current_cog).to_degrees();
            if turn > 180.0 {
                turn -= 360.0;
            }
            if turn < -180.0 {
                turn += 360.0;
            }
            // The course from the last echo to this one means something only
            // over a leg longer than the echoes can be out. A vessel making
            // 30 m a sweep at 3 km, where an echo's centre wanders by more,
            // would be seen to turn about at random. A target still being
            // acquired gets no such allowance: clutter turns about too.
            let leg = calculate_distance(&self.position, &candidate.position);
            let PositionCovariance { nn, ee, .. } = candidate.position_covariance;
            let judged = !self.confirmed || leg > MIN_TURN_LEG_SIGMAS * nn.max(ee).sqrt();
            if judged && turn.abs() > MAX_TURN_ANGLE_DEG {
                log::debug!(
                    "Target {}: rejecting update - turn {:.1}° at {:.1} m/s (Kalman)",
                    self.id,
                    turn,
                    kalman_sog
                );
                return false;
            }
        }

        // Update motion model and get estimated motion
        let estimate = self.motion_model.update(
            candidate.position,
            candidate.time,
            candidate.position_covariance,
        );

        self.sog = Some(estimate.sog);
        self.cog = Some(estimate.cog);

        // On first update, clear previous position
        if self.update_count == 1 {
            self.prev_position = None;
        }

        self.position = candidate.position;
        self.size_meters = candidate.size_meters;
        self.last_update = candidate.time;
        self.update_count += 1;
        self.doppler_updates += u32::from(candidate.has_doppler);
        self.last_radar_key = candidate.radar_key.clone();
        self.last_radar_position = candidate.radar_position;

        if !self.confirmed {
            self.fixes.push_back(Fix::new(candidate));
            if self.fixes.len() > MIN_UPDATES_FOR_TRACKING as usize {
                self.fixes.pop_front();
            }
        }

        if self.update_count >= MIN_UPDATES_FOR_TRACKING && self.moves_steadily() {
            self.status = TargetStatus::Tracking;
            self.confirmed = true;
            self.fixes.clear();
        } else if self.status == TargetStatus::Lost {
            self.status = TargetStatus::Acquiring;
        }

        self.note_travel();

        true
    }

    fn note_travel(&mut self) {
        self.has_travelled |= self.confirmed
            && calculate_distance(&self.first_position, &self.position)
                > MIN_TRAVEL_M.max(MIN_TRAVEL_SIZES * self.size_meters);
    }

    /// The water this target holds in the map of fixed echoes, seen from
    /// `radar_position`.
    pub(super) fn held_spot(&self, radar_position: &GeoPosition) -> Option<HeldSpot> {
        if self.status == TargetStatus::Lost || !(self.has_travelled || self.is_manual) {
            return None;
        }
        // Until its first echo a manual target lies where the user clicked,
        // which may be well beside the echo that was meant
        let awaits_echo = self.is_manual && self.update_count == 1;
        let radius = if awaits_echo {
            MAX_HOLD_M
        } else {
            (self.size_meters / 2.0 + HOLD_MARGIN_M).min(MAX_HOLD_M)
        };
        Some(HeldSpot {
            bearing: calculate_bearing(radar_position, &self.position),
            distance: calculate_distance(radar_position, &self.position),
            radius,
            unlearned: self.has_travelled,
            visible: self.is_manual,
        })
    }

    /// Whether the target moves like one object. A confirmed target has shown
    /// that it does, and may turn; a manual one is the user's own choice.
    fn moves_steadily(&self) -> bool {
        self.confirmed
            || self.is_manual
            || (steady_motion_misfit(&self.fixes) <= MAX_MISFIT_SIGMAS && self.keeps_its_doppler())
    }

    /// Whether a target that Doppler acquired went on approaching or
    /// receding; see [`MIN_DOPPLER_FIX_SHARE`].
    fn keeps_its_doppler(&self) -> bool {
        let marked = self.fixes.iter().filter(|f| f.has_doppler).count();
        !self.by_doppler || marked as f64 >= MIN_DOPPLER_FIX_SHARE * self.fixes.len() as f64
    }

    /// Whether a target that Doppler acquired has been followed long enough
    /// without being confirmed, on echoes that mostly stood still, to be
    /// given up; see [`UPDATES_TO_JUDGE_DOPPLER`].
    fn has_lost_its_doppler(&self) -> bool {
        self.by_doppler
            && !self.confirmed
            && !self.is_manual
            && self.update_count >= UPDATES_TO_JUDGE_DOPPLER
            && (self.doppler_updates as f64) < MIN_DOPPLER_SHARE_TO_GO_ON * self.update_count as f64
    }

    /// Predict position at given time using motion model
    pub fn predict_position(&self, time: u64) -> GeoPosition {
        self.motion_model.predict(time)
    }

    /// Whether clients are told about this target: one the user acquired,
    /// one that has been confirmed, or, where acquiring targets are shown,
    /// one with enough echoes; see [`MIN_UPDATES_TO_SHOW`].
    ///
    /// A target that loses its echo while still being acquired is shown no
    /// longer: "lost" is for a target that was tracked.
    pub fn is_shown(&self) -> bool {
        self.may_alarm() || (self.is_past_its_first_echo() && self.status != TargetStatus::Lost)
    }

    /// Whether clients were told of this target while it was being acquired
    /// and never confirmed, so that they are to be told when it is gone.
    pub fn was_shown_acquiring(&self) -> bool {
        !self.may_alarm() && self.is_past_its_first_echo()
    }

    fn is_past_its_first_echo(&self) -> bool {
        self.shown_acquiring && self.update_count >= MIN_UPDATES_TO_SHOW
    }

    /// The radar whose guard zone `source_zone` is.
    pub fn zone_owner(&self) -> &str {
        self.zone_radar.as_deref().unwrap_or(&self.last_radar_key)
    }

    /// Whether this target may raise an alarm, and has a course, speed and
    /// CPA worth telling: one the user acquired, or one that has been
    /// confirmed. A target still being acquired may be an echo of sea or of
    /// a reef, and its speed anything.
    pub fn may_alarm(&self) -> bool {
        self.is_manual || self.confirmed
    }

    /// Check if target is considered stationary (very low speed, enough updates)
    fn is_stationary(&self) -> bool {
        self.update_count >= MIN_UPDATES_FOR_STATIONARY
            && self
                .sog
                .map(|s| s < STATIONARY_SPEED_THRESHOLD)
                .unwrap_or(false)
    }

    /// Update the revolution count when target was last seen
    fn set_last_update_revolution(&mut self, revolution: u64) {
        self.last_update_revolution = revolution;
    }
}

/// What [`TargetTracker::match_active_target`] found a candidate to be
enum Association {
    /// The echo of this target, at this position in its gate
    Target(u64, f64),
    /// A second echo of a target that already has a better one this sweep
    Covered,
    /// No target's echo
    None,
}

/// The speed a target's gate allows for: its own once it has shown one, and
/// `None`, for any speed up to ARPA Max Speed, before that.
fn gate_speed(sog: Option<f64>, confirmed: bool, update_count: u32) -> Option<f64> {
    sog.filter(|_| confirmed || update_count >= MIN_UPDATES_FOR_OWN_SPEED)
}

/// Where `candidate` lies in the gate of a target last updated at
/// `last_update`: 0 at the position `model` predicts, 1 on the gate. `sog` is
/// the speed the gate allows for; see [`gate_speed`].
fn gate_position(
    candidate: &TargetCandidate,
    sight: Option<f64>,
    model: &dyn MotionModel,
    last_update: u64,
    sog: Option<f64>,
) -> f64 {
    // Stop coasting the association at MAX_MATCH_COAST_S: both the
    // dead-reckoned position the gate is centred on and the gate's
    // own radius. Capping only the radius would leave a mature
    // track predicting kilometres down its old course, where it
    // would happily adopt whatever vessel it landed on.
    let match_time = candidate.time.min(last_update + MAX_MATCH_COAST_MS);
    let predicted_pos = model.predict(match_time);
    let delta_time_s = (match_time.saturating_sub(last_update)) as f64 / 1000.0;

    // How far the target itself could have travelled since it was
    // last seen: one with a speed of its own not much faster than that,
    // a new one at up to ARPA Max Speed. The 1.5
    // multiplier covers prediction error while it manoeuvres. This
    // term is the same in every direction.
    //
    // An echo that may be own ship's must fit the target's own motion
    // as it is: with no speed it might have gained, and without the
    // floor that lets a slow track's echo wander. Either would let it
    // pull a boat moored 40 m off onto own ship, the gain only after
    // a missed sweep. A vessel coming alongside carries its own speed
    // and still fits.
    let own_ship = candidate.source == CandidateSource::OwnShip;
    let speed = if own_ship {
        sog.unwrap_or(0.0).min(candidate.max_target_speed_ms)
    } else {
        match sog {
            Some(sog) => (sog + MAX_SPEED_GAIN_MS).min(candidate.max_target_speed_ms),
            None => candidate.max_target_speed_ms,
        }
    };
    let floor = if own_ship { 0.0 } else { MIN_MATCH_DISTANCE_M };
    let travel = speed * delta_time_s * MATCH_DISTANCE_SPEED_MULTIPLIER;

    match sight {
        Some(bearing) => {
            // ...plus how far the measurement itself could be out,
            // which is a different distance along the beam than
            // across it. Beyond a few hundred metres the cross-range
            // term dominates: at 5 km a beam width is around 450 m,
            // while the range is still good to a few metres. A
            // circle wide enough for the one is far too loose for
            // the other.
            let radial =
                travel + GATE_SIGMAS * candidate.position_covariance.variance_along(bearing).sqrt();
            let cross = travel
                + GATE_SIGMAS
                    * candidate
                        .position_covariance
                        .variance_along(bearing + FRAC_PI_2)
                        .sqrt();
            let (offset_radial, offset_cross) =
                resolve_offset(&predicted_pos, &candidate.position, bearing);

            ellipse_position(
                offset_radial,
                offset_cross,
                radial.max(floor),
                cross.max(floor),
            )
        }
        None => {
            // No radar position, so no line of sight to orient the
            // ellipse on. Fall back to a circle sized by the largest
            // axis of the measurement error.
            let sigma = candidate
                .position_covariance
                .nn
                .max(candidate.position_covariance.ee)
                .sqrt();
            let radius = (travel + GATE_SIGMAS * sigma).max(floor);
            let distance = calculate_distance(&predicted_pos, &candidate.position);
            (distance / radius).powi(2)
        }
    }
}

/// Result of processing a target candidate
#[derive(Debug)]
pub enum ProcessResult {
    /// Target was updated (target_id)
    Updated(u64),
    /// New target was promoted from acquiring to tracking (target_id)
    Promoted(u64),
    /// New target was created in acquiring status (target_id)
    NewAcquiring(u64),
    /// No action taken (e.g., candidate outside guard zone didn't match existing target)
    Ignored,
}

/// Statistics for logging
#[derive(Default)]
struct TrackerStats {
    candidates_processed: u32,
    active_matches: u32,
    new_acquiring: u32,
}

/// Target tracker state
pub struct TargetTracker {
    /// Active targets (including those in Acquiring status)
    /// By id, which grows with age: the passes that pick one of two near
    /// duplicates walk them oldest first, the same way on every run.
    active_targets: BTreeMap<u64, ActiveTarget>,
    /// Next target ID number
    next_id: u64,
    /// ID base for this tracker (0 for merged, 1000000 for radar 1, 2000000 for radar 2, etc.)
    id_base: u64,
    /// Maximum ID offset before wrap (RADAR_ID_MULTIPLIER - 1)
    max_id_offset: u64,
    /// Revolution counter
    revolution_count: u64,
    /// Statistics for current revolution
    stats: TrackerStats,
    /// Whether clients are told of targets still being acquired; the
    /// control "Show acquiring targets"
    show_acquiring: bool,
}

impl TargetTracker {
    /// Create a new tracker for merged mode
    pub fn new_merged() -> Self {
        TargetTracker {
            active_targets: BTreeMap::new(),
            next_id: 1,
            id_base: 0,
            max_id_offset: RADAR_ID_MULTIPLIER - 1,
            revolution_count: 0,
            stats: TrackerStats::default(),
            show_acquiring: false,
        }
    }

    /// Create a new tracker for per-radar mode
    pub fn new_per_radar(radar_index: usize) -> Self {
        TargetTracker {
            active_targets: BTreeMap::new(),
            next_id: 1,
            id_base: (radar_index as u64) * RADAR_ID_MULTIPLIER,
            max_id_offset: RADAR_ID_MULTIPLIER - 1,
            revolution_count: 0,
            stats: TrackerStats::default(),
            show_acquiring: false,
        }
    }

    /// Whether clients are told of targets still being acquired.
    pub fn shows_acquiring(&self) -> bool {
        self.show_acquiring
    }

    /// Start or stop telling clients of targets still being acquired.
    /// Returns the targets clients had been told of and are now to forget,
    /// each with the radar that last saw it.
    pub fn set_show_acquiring(&mut self, show: bool) -> Vec<(u64, String)> {
        self.show_acquiring = show;
        let mut withdrawn = Vec::new();
        for target in self.active_targets.values_mut() {
            if !show && target.was_shown_acquiring() && target.status != TargetStatus::Lost {
                withdrawn.push((target.id, target.last_radar_key.clone()));
            }
            target.shown_acquiring = show;
        }
        withdrawn
    }

    /// Generate next target ID
    fn next_target_id(&mut self) -> u64 {
        let id = self.id_base + self.next_id;

        self.next_id += 1;
        if self.next_id > self.max_id_offset {
            self.next_id = 1;
        }

        id
    }

    /// Advance the revolution clock and perform the per-revolution cleanup.
    ///
    /// Called once per antenna revolution from the spoke stream. The clock
    /// must not be driven by blob arrivals: in open water a whole sweep can
    /// pass without a single echo, and every revolution-based timeout —
    /// lost, delete, deduplication — would stall with it.
    #[cfg(test)]
    pub(super) fn revolution_count(&self) -> u64 {
        self.revolution_count
    }

    ///
    /// Returns the targets it gave up that clients were told of, each with
    /// the radar that last saw it: they are to be told that it is gone.
    pub fn complete_revolution(&mut self) -> Vec<(u64, String)> {
        self.revolution_count += 1;

        // Count targets by status
        let acquiring_count = self
            .active_targets
            .values()
            .filter(|t| t.status == TargetStatus::Acquiring)
            .count();
        let tracking_count = self
            .active_targets
            .values()
            .filter(|t| t.status == TargetStatus::Tracking)
            .count();

        // Merge duplicate targets before logging final counts
        let mut given_up = self.deduplicate_targets();
        given_up.extend(
            self.active_targets
                .values()
                .filter(|target| target.has_lost_its_doppler())
                .map(|target| target.id),
        );
        let gone = given_up
            .into_iter()
            .filter_map(|id| self.active_targets.remove(&id))
            .filter(|target| target.is_shown() || target.was_shown_acquiring())
            .map(|target| (target.id, target.last_radar_key))
            .collect();

        // Log statistics
        log::info!(
            "Revolution {}: {} targets ({} acquiring, {} tracking), {} candidates processed",
            self.revolution_count,
            self.active_targets.len(),
            acquiring_count,
            tracking_count,
            self.stats.candidates_processed,
        );

        // Reset stats
        self.stats = TrackerStats::default();
        gone
    }

    /// Merge duplicate targets that are within DUPLICATE_MERGE_DISTANCE_M
    /// of each other. Only young targets (fewer than
    /// [`MIN_UPDATES_FOR_TRACKING`] updates) are candidates for
    /// removal — established targets are never discarded.
    ///
    /// A large vessel can produce multiple blobs per rotation from
    /// different hull sections, each starting a separate acquiring
    /// track near an already-established one. Those duplicates share
    /// the vessel's heading, so they should be merged.
    ///
    /// Two genuinely distinct vessels (a tug and tow, a row of moored
    /// boats) can sit equally close together. When both candidates
    /// have a COG estimate, the merge is suppressed if their courses
    /// differ by more than `DEDUP_MAX_COG_DIFF_RAD` — that's the
    /// signature of two real tracks rather than blob fragmentation
    /// from one vessel.
    ///
    /// Returns the targets to remove.
    fn deduplicate_targets(&self) -> Vec<u64> {
        let ids: Vec<u64> = self.active_targets.keys().copied().collect();
        let mut to_remove: Vec<u64> = Vec::new();

        for i in 0..ids.len() {
            let a = ids[i];
            if to_remove.contains(&a) {
                continue;
            }
            // Only consider young targets as the candidate to be removed
            if self.active_targets[&a].update_count >= MIN_UPDATES_FOR_TRACKING {
                continue;
            }
            // A manually acquired target looks exactly like the clutter this
            // pass exists to clear up — one update, no course yet — but the
            // user pointed at it deliberately. It is not ours to discard.
            if self.active_targets[&a].is_manual {
                continue;
            }
            for (j, &b) in ids.iter().enumerate() {
                if i == j {
                    continue;
                }
                if to_remove.contains(&b) {
                    continue;
                }
                let pos_a = self.active_targets[&a].position;
                let pos_b = self.active_targets[&b].position;
                let dist = calculate_distance(&pos_a, &pos_b);
                if dist > DUPLICATE_MERGE_DISTANCE_M {
                    continue;
                }

                // Motion-aware exemption: if both targets have a COG
                // and the courses materially differ, treat them as two
                // distinct vessels rather than blob fragmentation.
                if let (Some(cog_a), Some(cog_b)) =
                    (self.active_targets[&a].cog, self.active_targets[&b].cog)
                {
                    let mut diff = (cog_a - cog_b).abs();
                    if diff > std::f64::consts::PI {
                        diff = TAU - diff;
                    }
                    if diff > DEDUP_MAX_COG_DIFF_RAD {
                        log::debug!(
                            "Skipping dedup: target {} (cog {:.0}°) and {} (cog {:.0}°) \
                             differ by {:.0}°, treating as distinct vessels",
                            a,
                            cog_a.to_degrees(),
                            b,
                            cog_b.to_degrees(),
                            diff.to_degrees()
                        );
                        continue;
                    }
                }

                // a is young; keep whichever has more updates (b wins ties since a is young)
                let updates_a = self.active_targets[&a].update_count;
                let updates_b = self.active_targets[&b].update_count;
                let (keep, discard) = if updates_b >= updates_a {
                    (b, a)
                } else {
                    (a, b)
                };
                // discard must be young — skip if the merge would remove an established target
                if self.active_targets[&discard].update_count >= MIN_UPDATES_FOR_TRACKING
                    || self.active_targets[&discard].is_manual
                {
                    continue;
                }
                log::info!(
                    "Merging duplicate target {} ({} updates) into {} ({} updates), distance={:.0}m",
                    discard,
                    self.active_targets[&discard].update_count,
                    keep,
                    self.active_targets[&keep].update_count,
                    dist,
                );
                to_remove.push(discard);
                break; // a is being discarded; no need to check more partners for it
            }
        }

        to_remove
    }

    /// Check for timed out targets.
    /// Returns (deleted_ids, newly_lost_ids) - both as target IDs.
    ///
    /// Marks targets as Lost if not seen for N revolutions:
    /// - Normal targets: 3 revolutions
    /// - Stationary targets: 10 revolutions (extended to handle temporary merging)
    ///
    /// Deletes targets N revolutions after being marked lost:
    /// - Normal targets: 4 revolutions after lost
    /// - Stationary targets: 10 revolutions after lost
    pub fn check_timeouts(&mut self, current_time: u64) -> (Vec<u64>, Vec<u64>) {
        let mut deleted_ids = Vec::new();
        let mut lost_ids = Vec::new();
        let current_revolution = self.revolution_count;

        // Check each active target
        for (id, target) in &mut self.active_targets {
            let revolutions_since_update =
                current_revolution.saturating_sub(target.last_update_revolution);
            let is_stationary = target.is_stationary();

            if target.status == TargetStatus::Lost {
                // Delete after N revolutions since being marked lost
                let delete_revolutions = if is_stationary {
                    STATIONARY_DELETE_REVOLUTION_COUNT
                } else {
                    DELETE_REVOLUTION_COUNT
                };
                let revolutions_since_lost =
                    current_revolution.saturating_sub(target.lost_revolution);
                if revolutions_since_lost >= delete_revolutions {
                    deleted_ids.push(*id);
                    log::info!(
                        "Target {} deleted after {} revolutions lost{}",
                        id,
                        revolutions_since_lost,
                        if is_stationary { " (stationary)" } else { "" }
                    );
                }
            } else {
                // Lost detection is revolution-based
                let lost_revolutions = if is_stationary {
                    STATIONARY_LOST_REVOLUTION_COUNT
                } else {
                    LOST_REVOLUTION_COUNT
                };

                if revolutions_since_update >= lost_revolutions {
                    target.status = TargetStatus::Lost;
                    target.lost_revolution = current_revolution;
                    target.zone_announced = false;
                    lost_ids.push(*id);
                    log::info!(
                        "Target {} marked as lost after {} revolutions without update{}",
                        id,
                        revolutions_since_update,
                        if is_stationary { " (stationary)" } else { "" }
                    );
                }
            }
        }

        // Suppress unused warning - current_time still needed for API compatibility
        let _ = current_time;

        // Remove deleted targets
        for id in &deleted_ids {
            self.active_targets.remove(id);
        }

        (deleted_ids, lost_ids)
    }

    /// Process a target candidate, returns what happened
    pub fn process_candidate(&mut self, candidate: TargetCandidate) -> ProcessResult {
        self.stats.candidates_processed += 1;

        // 1. Try to match against active targets (including those in Acquiring status)
        let association = self.match_active_target(&candidate);
        if let Association::Covered = association {
            return ProcessResult::Ignored;
        }
        if let Association::Target(target_id, fit) = association
            && let Some(target) = self.active_targets.get_mut(&target_id)
        {
            let was_confirmed = target.confirmed;

            // Update may return false if the maneuver is rejected as implausible
            if !target.take(&candidate, fit) {
                // Rejected - don't count as match, let it potentially create new target
                log::debug!(
                    "Update rejected for target {} - maneuver implausible",
                    target_id
                );
                // Fall through to create new target if from guard zone
            } else {
                self.stats.active_matches += 1;
                // Update revolution count for lost detection
                target.set_last_update_revolution(self.revolution_count);

                // The first time a target reaches Tracking it is promoted, even
                // if it went Lost while it was still collecting its updates
                if !was_confirmed && target.status == TargetStatus::Tracking {
                    log::info!(
                        "Promoted target {} to tracking at ({:.6}, {:.6}), SOG={:.1}m/s, COG={:.1}°",
                        target_id,
                        target.position.lat(),
                        target.position.lon(),
                        target.sog.unwrap_or(0.0),
                        target.cog.map(|c| c.to_degrees()).unwrap_or(0.0)
                    );
                    return ProcessResult::Promoted(target_id);
                }

                log::debug!(
                    "Updated active target {} at ({:.6}, {:.6}), SOG={:.1}m/s, COG={:.1}°",
                    target_id,
                    target.position.lat(),
                    target.position.lon(),
                    target.sog.unwrap_or(0.0),
                    target.cog.map(|c| c.to_degrees()).unwrap_or(0.0)
                );
                return ProcessResult::Updated(target_id);
            }
        }

        if self.is_side_lobe_echo(&candidate) {
            return ProcessResult::Ignored;
        }

        // 2. Only create new targets from GuardZone and Doppler candidates
        // "Anywhere" candidates are only for updating existing targets
        match candidate.source {
            CandidateSource::GuardZone(_) | CandidateSource::Doppler => {
                let target_id = self.create_acquiring_target(&candidate);
                self.stats.new_acquiring += 1;
                ProcessResult::NewAcquiring(target_id)
            }
            CandidateSource::Anywhere | CandidateSource::OwnShip => {
                // Don't create target - candidate didn't match any existing target
                ProcessResult::Ignored
            }
        }
    }

    /// Whether `candidate` lies beside a confirmed target that its radar is
    /// tracking, at that target's range; see [`SIDE_LOBE_RANGE_M`].
    fn is_side_lobe_echo(&self, candidate: &TargetCandidate) -> bool {
        let Some(radar) = candidate.radar_position else {
            return false;
        };
        let range = calculate_distance(&radar, &candidate.position);
        let bearing = calculate_bearing(&radar, &candidate.position);
        self.active_targets.values().any(|target| {
            let off = (calculate_bearing(&radar, &target.position) - bearing).rem_euclid(TAU);
            target.confirmed
                && target.status == TargetStatus::Tracking
                && target.last_radar_key == candidate.radar_key
                && (calculate_distance(&radar, &target.position) - range).abs() < SIDE_LOBE_RANGE_M
                && off.min(TAU - off).to_degrees() < SIDE_LOBE_BEARING_DEG
        })
    }

    /// Find the target `candidate` is an echo of.
    ///
    /// A target takes one echo per sweep, the one that fits it best. An echo
    /// in the gate of a target that already has a better one is another part
    /// of that vessel, or a reflection beside it: it updates nothing, and
    /// starts no target of its own.
    fn match_active_target(&self, candidate: &TargetCandidate) -> Association {
        let mut best_match: Option<(u64, f64)> = None;
        let mut covered = false;

        // The gate is an ellipse aligned with the radar's line of sight, so
        // resolve every offset along and across that line.
        let sight = candidate
            .radar_position
            .map(|radar| calculate_bearing(&radar, &candidate.position));

        for (id, target) in &self.active_targets {
            if candidate.source == CandidateSource::OwnShip && !target.confirmed {
                continue;
            }
            // A target that took an echo of this sweep is matched as it was
            // before that echo, to see which of the two fits it better.
            let taken = target.taken_in_sweep_of(candidate);
            let fit = match taken.and_then(|taken| taken.before.as_ref()) {
                Some(before) => gate_position(
                    candidate,
                    sight,
                    before.motion_model.as_ref(),
                    before.last_update,
                    gate_speed(before.sog, before.confirmed, before.update_count),
                ),
                None => gate_position(
                    candidate,
                    sight,
                    target.motion_model.as_ref(),
                    target.last_update,
                    gate_speed(target.sog, target.confirmed, target.update_count),
                ),
            };

            log::debug!(
                "Match check: target {}, candidate ({:.6}, {:.6}), gate position={:.2} (1.0 = on the gate)",
                id,
                candidate.position.lat(),
                candidate.position.lon(),
                fit
            );

            if fit >= 1.0 {
                continue;
            }
            if taken.is_some_and(|taken| taken.before.is_none() || fit >= taken.fit) {
                covered = true;
                continue;
            }
            // Keep whichever target the candidate fits best, measured in
            // gate widths rather than metres: an echo one beam width off
            // in bearing is a better fit than one the same distance out
            // in range, where the radar is far more precise.
            if best_match.is_none_or(|(_, best)| fit < best) {
                best_match = Some((*id, fit));
            }
        }

        match best_match {
            Some((id, fit)) => Association::Target(id, fit),
            None if covered => Association::Covered,
            None => Association::None,
        }
    }

    /// Create a new active target in Acquiring status
    fn create_acquiring_target(&mut self, candidate: &TargetCandidate) -> u64 {
        let id = self.next_target_id();
        let mut target = ActiveTarget::new(id, candidate);
        target.set_last_update_revolution(self.revolution_count);
        target.shown_acquiring = self.show_acquiring;

        log::info!(
            "Created acquiring target {} at ({:.6}, {:.6}), size={:.1}m",
            id,
            candidate.position.lat(),
            candidate.position.lon(),
            candidate.size_meters,
        );

        self.active_targets.insert(id, target);
        id
    }

    /// Directly add a target as active (for MARPA - manual acquisition)
    /// Returns the new target ID
    pub fn add_active_target(&mut self, candidate: &TargetCandidate) -> u64 {
        let id = self.next_target_id();
        let mut target = ActiveTarget::new(id, candidate);
        target.set_last_update_revolution(self.revolution_count);

        log::info!(
            "MARPA: Created active target {} at ({:.6}, {:.6}), size={:.1}m",
            id,
            candidate.position.lat(),
            candidate.position.lon(),
            candidate.size_meters,
        );

        self.active_targets.insert(id, target);
        id
    }

    /// Get all active targets
    pub fn get_active_targets(&self) -> impl Iterator<Item = &ActiveTarget> {
        self.active_targets.values()
    }

    /// Get a specific active target by ID
    pub fn get_target(&self, id: u64) -> Option<&ActiveTarget> {
        self.active_targets.get(&id)
    }

    pub(crate) fn get_target_mut(&mut self, id: u64) -> Option<&mut ActiveTarget> {
        self.active_targets.get_mut(&id)
    }

    /// Remove a target by ID (cancel tracking)
    /// Returns true if target was found and removed
    pub fn remove_target(&mut self, id: u64) -> bool {
        if self.active_targets.remove(&id).is_some() {
            log::info!("Target {} removed (tracking cancelled)", id);
            true
        } else {
            log::warn!("Target {} not found for removal", id);
            false
        }
    }

    /// Get number of active targets (including those in Acquiring status)
    pub fn active_count(&self) -> usize {
        self.active_targets.len()
    }
}

/// Calculate distance between two positions in meters
pub(super) fn calculate_distance(p1: &GeoPosition, p2: &GeoPosition) -> f64 {
    let dlat = (p2.lat() - p1.lat()) * METERS_PER_DEGREE_LATITUDE;
    let dlon = (p2.lon() - p1.lon()) * meters_per_degree_longitude(&p1.lat());
    (dlat * dlat + dlon * dlon).sqrt()
}

/// Offset from `from` to `to`, resolved into metres along `bearing_rad`
/// and metres across it (positive to the right of the bearing).
fn resolve_offset(from: &GeoPosition, to: &GeoPosition, bearing_rad: f64) -> (f64, f64) {
    let north = (to.lat() - from.lat()) * METERS_PER_DEGREE_LATITUDE;
    let east = (to.lon() - from.lon()) * meters_per_degree_longitude(&from.lat());
    let (sin, cos) = bearing_rad.sin_cos();
    (north * cos + east * sin, east * cos - north * sin)
}

/// Where a point sits relative to an ellipse with the given semi-axes:
/// below 1.0 is inside, 1.0 is on it.
fn ellipse_position(along: f64, across: f64, semi_along: f64, semi_across: f64) -> f64 {
    (along / semi_along).powi(2) + (across / semi_across).powi(2)
}

/// Calculate bearing from p1 to p2 in radians (0 = North)
fn calculate_bearing(p1: &GeoPosition, p2: &GeoPosition) -> f64 {
    let dlat = (p2.lat() - p1.lat()) * METERS_PER_DEGREE_LATITUDE;
    let dlon = (p2.lon() - p1.lon()) * meters_per_degree_longitude(&p1.lat());

    let bearing = dlon.atan2(dlat);
    if bearing < 0.0 {
        bearing + TAU
    } else {
        bearing
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::PI;

    use super::*;

    /// Isotropic 5 m measurement noise, so these tests exercise tracking
    /// logic rather than the range-dependent noise model.
    const TEST_COV: PositionCovariance = PositionCovariance::isotropic(25.0);
    use crate::radar::KN_TO_MS;

    /// Default max speed for tests (50 knots)
    const TEST_MAX_SPEED_MS: f64 = 50.0 * KN_TO_MS;

    fn make_candidate(lat: f64, lon: f64, time: u64) -> TargetCandidate {
        make_candidate_with_source(lat, lon, time, CandidateSource::GuardZone(1))
    }

    fn make_candidate_with_source(
        lat: f64,
        lon: f64,
        time: u64,
        source: CandidateSource,
    ) -> TargetCandidate {
        TargetCandidate {
            time,
            position: GeoPosition::new(lat, lon),
            size_meters: 30.0,
            radar_key: "test".to_string(),
            radar_position: Some(GeoPosition::new(52.0, 4.0)),
            max_target_speed_ms: TEST_MAX_SPEED_MS,
            position_covariance: TEST_COV,
            source,
            has_doppler: source == CandidateSource::Doppler,
        }
    }

    /// A click is no echo. The echo under it counts as the target's first,
    /// also when the beam passes there a moment after the click.
    #[test]
    fn the_echo_under_a_click_counts_though_it_comes_in_the_same_sweep() {
        let mut tracker = TargetTracker::new_merged();
        let click = make_candidate_with_source(52.01, 4.0, 1000, CandidateSource::GuardZone(0));
        let id = tracker.add_active_target(&click);
        assert_eq!(tracker.get_target(id).unwrap().update_count, 1);

        let echo = make_candidate_with_source(52.01, 4.0, 1200, CandidateSource::Anywhere);
        tracker.process_candidate(echo);
        assert_eq!(tracker.get_target(id).unwrap().update_count, 2);
    }

    #[test]
    fn test_target_id_generation_merged() {
        let mut tracker = TargetTracker::new_merged();
        // Merged mode: id_base=0, so IDs are 1, 2, ...
        assert_eq!(tracker.next_target_id(), 1);
        assert_eq!(tracker.next_target_id(), 2);
    }

    #[test]
    fn test_target_id_generation_per_radar() {
        let mut tracker = TargetTracker::new_per_radar(1);
        // Per-radar mode: radar index 1 has id_base=RADAR_ID_MULTIPLIER
        assert_eq!(tracker.next_target_id(), RADAR_ID_MULTIPLIER + 1);
        assert_eq!(tracker.next_target_id(), RADAR_ID_MULTIPLIER + 2);
    }

    #[test]
    fn test_target_id_wrap() {
        let mut tracker = TargetTracker::new_merged();
        tracker.next_id = RADAR_ID_MULTIPLIER - 1;
        // Merged mode: max_id_offset=RADAR_ID_MULTIPLIER-1, wraps to 1
        assert_eq!(tracker.next_target_id(), RADAR_ID_MULTIPLIER - 1);
        assert_eq!(tracker.next_target_id(), 1); // Wraps to 1, not 0
        assert_eq!(tracker.next_target_id(), 2);
    }

    #[test]
    fn test_calculate_distance() {
        let p1 = GeoPosition::new(52.0, 4.0);
        let p2 = GeoPosition::new(52.001, 4.0); // ~111m north

        let dist = calculate_distance(&p1, &p2);
        assert!(dist > 100.0 && dist < 120.0, "Distance was {}", dist);
    }

    #[test]
    fn test_calculate_bearing_north() {
        let p1 = GeoPosition::new(52.0, 4.0);
        let p2 = GeoPosition::new(52.001, 4.0); // North

        let bearing = calculate_bearing(&p1, &p2);
        assert!(bearing.abs() < 0.01, "Bearing north was {}", bearing);
    }

    #[test]
    fn test_calculate_bearing_east() {
        let p1 = GeoPosition::new(52.0, 4.0);
        let p2 = GeoPosition::new(52.0, 4.001); // East

        let bearing = calculate_bearing(&p1, &p2);
        let expected = PI / 2.0; // 90 degrees
        assert!(
            (bearing - expected).abs() < 0.01,
            "Bearing east was {} (expected {})",
            bearing.to_degrees(),
            expected.to_degrees()
        );
    }

    const SWEEP_MS: u64 = 2500;

    /// Feeds one echo per sweep, at these metres north and east of a point
    /// 1.1 km north of the radar, and returns each result.
    fn feed_sweeps(
        tracker: &mut TargetTracker,
        first_sweep: u64,
        echoes: &[(f64, f64)],
    ) -> Vec<ProcessResult> {
        let (lat, lon) = (52.01, 4.0);
        (first_sweep..)
            .zip(echoes)
            .map(|(sweep, (north, east))| {
                let result = tracker.process_candidate(make_candidate(
                    lat + north / METERS_PER_DEGREE_LATITUDE,
                    lon + east / meters_per_degree_longitude(&lat),
                    1000 + sweep * SWEEP_MS,
                ));
                tracker.complete_revolution();
                result
            })
            .collect()
    }

    /// A reef seen from a boat at anchor: the track takes another echo every
    /// sweep, always further along the reef but never in step (#849).
    const REEF: [(f64, f64); 8] = [
        (0.0, 0.0),
        (25.0, 60.0),
        (-20.0, 85.0),
        (30.0, 150.0),
        (-25.0, 175.0),
        (20.0, 240.0),
        (-30.0, 265.0),
        (25.0, 330.0),
    ];

    #[test]
    fn a_track_hopping_along_a_reef_is_not_confirmed() {
        let mut tracker = TargetTracker::new_merged();
        let results = feed_sweeps(&mut tracker, 0, &REEF);
        assert!(
            results[1..]
                .iter()
                .all(|r| matches!(r, ProcessResult::Updated(1))),
            "one track takes every echo, unconfirmed: {results:?}"
        );
        assert!(!tracker.get_target(1).unwrap().may_alarm());
    }

    #[test]
    fn a_target_is_shown_from_its_third_echo_and_may_alarm_once_confirmed() {
        let mut tracker = TargetTracker::new_merged();
        tracker.set_show_acquiring(true);
        let north = |sweep: u64| (sweep as f64 * 25.0, 0.0);
        let shown_and_alarming = |tracker: &TargetTracker| {
            let target = tracker.get_target(1).unwrap();
            (target.is_shown(), target.may_alarm())
        };

        feed_sweeps(&mut tracker, 0, &[north(0)]);
        assert_eq!(shown_and_alarming(&tracker), (false, false), "one echo");

        feed_sweeps(&mut tracker, 1, &[north(1)]);
        assert_eq!(shown_and_alarming(&tracker), (false, false), "two echoes");

        feed_sweeps(&mut tracker, 2, &[north(2)]);
        assert_eq!(shown_and_alarming(&tracker), (true, false), "three echoes");

        tracker.active_targets.get_mut(&1).unwrap().status = TargetStatus::Lost;
        assert_eq!(shown_and_alarming(&tracker), (false, false), "echo lost");
        tracker.active_targets.get_mut(&1).unwrap().status = TargetStatus::Acquiring;

        let rest: Vec<(f64, f64)> = (3..u64::from(MIN_UPDATES_FOR_TRACKING))
            .map(north)
            .collect();
        feed_sweeps(&mut tracker, 3, &rest);
        assert_eq!(shown_and_alarming(&tracker), (true, true), "confirmed");
    }

    /// Unless asked to show acquiring targets, a tracker tells clients of
    /// a target only once it is confirmed; and when it is asked to stop,
    /// it names the acquiring targets clients are to forget.
    #[test]
    fn acquiring_targets_are_shown_only_when_asked() {
        let mut tracker = TargetTracker::new_merged();
        let north = |sweep: u64| (sweep as f64 * 25.0, 0.0);
        let shown = |tracker: &TargetTracker| tracker.get_target(1).unwrap().is_shown();

        feed_sweeps(&mut tracker, 0, &[north(0), north(1), north(2)]);
        assert!(!shown(&tracker), "not asked");

        assert!(tracker.set_show_acquiring(true).is_empty());
        assert!(shown(&tracker), "asked");

        let withdrawn = tracker.set_show_acquiring(false);
        assert_eq!(withdrawn.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [1]);
        assert!(!shown(&tracker), "asked to stop");

        let rest: Vec<(f64, f64)> = (3..u64::from(MIN_UPDATES_FOR_TRACKING))
            .map(north)
            .collect();
        feed_sweeps(&mut tracker, 3, &rest);
        assert!(shown(&tracker), "confirmed");
    }

    #[test]
    fn a_shown_target_that_is_given_up_is_reported_gone() {
        let mut tracker = TargetTracker::new_merged();
        tracker.set_show_acquiring(true);
        let mut gone = Vec::new();
        for i in 0..u64::from(UPDATES_TO_JUDGE_DOPPLER) {
            assert!(gone.is_empty(), "given up too soon, after {i} echoes");
            let source = if i == 0 {
                CandidateSource::Doppler
            } else {
                CandidateSource::Anywhere
            };
            let mut candidate = make_candidate_with_source(52.01, 4.0, i * 2500, source);
            candidate.has_doppler = i == 0;
            tracker.process_candidate(candidate);
            gone = tracker.complete_revolution();
        }
        assert_eq!(gone, vec![(1, "test".to_string())]);
    }

    #[test]
    fn a_track_that_settles_on_one_echo_is_confirmed() {
        let mut tracker = TargetTracker::new_merged();
        feed_sweeps(&mut tracker, 0, &REEF);
        let results = feed_sweeps(&mut tracker, REEF.len() as u64, &[(25.0, 330.0); 6]);
        assert!(
            results
                .iter()
                .any(|r| matches!(r, ProcessResult::Promoted(1))),
            "{results:?}"
        );
    }

    #[test]
    fn a_fast_vessel_is_confirmed_on_its_sixth_update() {
        let mut tracker = TargetTracker::new_merged();
        // 40 knots, its fixes 4 m to either side of its track
        let echoes: Vec<(f64, f64)> = (0..6)
            .map(|i| (if i % 2 == 0 { 4.0 } else { -4.0 }, f64::from(i) * 51.4))
            .collect();
        let results = feed_sweeps(&mut tracker, 0, &echoes);
        assert!(
            matches!(results.last(), Some(ProcessResult::Promoted(1))),
            "{results:?}"
        );
    }

    #[test]
    fn a_poor_fix_counts_for_less_in_the_track() {
        let sigma = |metres: f64| PositionCovariance::isotropic(metres * metres);
        let fixes = |last: PositionCovariance| -> VecDeque<Fix> {
            (0..6)
                .map(|i| Fix {
                    time: i * SWEEP_MS,
                    position: GeoPosition::new(
                        52.01 + if i == 5 { 60.0 } else { 0.0 } / METERS_PER_DEGREE_LATITUDE,
                        4.0,
                    ),
                    covariance: if i == 5 { last } else { sigma(5.0) },
                    has_doppler: false,
                })
                .collect()
        };
        assert!(steady_motion_misfit(&fixes(sigma(100.0))) < 1.0);
        assert!(steady_motion_misfit(&fixes(sigma(5.0))) > MAX_MISFIT_SIGMAS);
    }

    /// Feeds a tracker one Doppler-acquired echo standing still, marked by
    /// the radar in the sweeps `marked` names, and returns its target.
    fn doppler_target_marked_in(marked: &[u64]) -> ActiveTarget {
        let mut tracker = TargetTracker::new_merged();
        for i in 0..MIN_UPDATES_FOR_TRACKING as u64 + 2 {
            let mut candidate = make_candidate_with_source(
                52.01,
                4.0,
                i * 2500,
                if i == 0 {
                    CandidateSource::Doppler
                } else {
                    CandidateSource::Anywhere
                },
            );
            candidate.has_doppler = marked.contains(&i);
            tracker.process_candidate(candidate);
        }
        tracker.active_targets.into_values().next().unwrap()
    }

    #[test]
    fn a_buoy_marked_by_doppler_once_is_not_confirmed() {
        assert!(!doppler_target_marked_in(&[0]).confirmed);
    }

    #[test]
    fn a_target_marked_by_doppler_in_most_sweeps_is_confirmed() {
        assert!(doppler_target_marked_in(&[0, 1, 3, 4, 5, 7]).confirmed);
    }

    #[test]
    fn a_target_marked_by_doppler_in_half_its_sweeps_is_not_confirmed() {
        assert!(!doppler_target_marked_in(&[0, 2, 4, 6]).confirmed);
    }

    /// Feeds a tracker a Doppler-acquired echo standing still for `sweeps`
    /// sweeps, marked by the radar in the first only, and returns how many
    /// targets it then holds.
    fn targets_after_unmarked_sweeps(sweeps: u64) -> usize {
        let mut tracker = TargetTracker::new_merged();
        for i in 0..sweeps {
            let mut candidate = make_candidate_with_source(
                52.01,
                4.0,
                i * 2500,
                if i == 0 {
                    CandidateSource::Doppler
                } else {
                    CandidateSource::Anywhere
                },
            );
            candidate.has_doppler = i == 0;
            tracker.process_candidate(candidate);
            tracker.complete_revolution();
        }
        tracker.active_targets.len()
    }

    #[test]
    fn a_target_doppler_marked_once_is_given_up_after_eight_echoes() {
        assert_eq!(
            targets_after_unmarked_sweeps(UPDATES_TO_JUDGE_DOPPLER as u64 - 1),
            1
        );
        assert_eq!(
            targets_after_unmarked_sweeps(UPDATES_TO_JUDGE_DOPPLER as u64),
            0
        );
    }

    #[test]
    fn a_manual_target_is_confirmed_however_it_moves() {
        let mut tracker = TargetTracker::new_merged();
        tracker.add_active_target(&make_candidate_with_source(
            52.01,
            4.0,
            0,
            CandidateSource::GuardZone(0),
        ));
        feed_sweeps(&mut tracker, 0, &REEF);
        assert_eq!(
            tracker.get_target(1).unwrap().status,
            TargetStatus::Tracking
        );
    }

    /// Feeds a tracker five sweeps of a vessel making 10 m/s north, then a
    /// sixth sweep with two echoes: hers, and a stray 60 m east of her. The
    /// stray comes `stray_first` or last. Returns the tracker and what it
    /// made of the sixth sweep's two echoes.
    fn vessel_with_a_stray_echo(stray_first: bool) -> (TargetTracker, [ProcessResult; 2]) {
        let lat_at = |sweep: u64| 52.0 + sweep as f64 * 25.0 / METERS_PER_DEGREE_LATITUDE;
        let mut tracker = TargetTracker::new_merged();
        for sweep in 0..5 {
            tracker.process_candidate(make_candidate(lat_at(sweep), 4.0, sweep * 2500));
        }
        let stray_lon = 4.0 + 60.0 / meters_per_degree_longitude(&52.0);
        let mut echoes = [(4.0, 12_500), (stray_lon, 12_540)];
        if stray_first {
            echoes = [(stray_lon, 12_500), (4.0, 12_540)];
        }
        let results = echoes
            .map(|(lon, time)| tracker.process_candidate(make_candidate(lat_at(5), lon, time)));
        (tracker, results)
    }

    #[test]
    fn a_target_takes_the_echo_of_a_sweep_that_fits_it_best() {
        for stray_first in [true, false] {
            let (tracker, _) = vessel_with_a_stray_echo(stray_first);
            let target = tracker.get_target(1).unwrap();
            assert!(
                (target.position.lon() - 4.0).abs() < 1e-9,
                "the target is on the stray echo when it comes {}",
                if stray_first { "first" } else { "last" }
            );
            assert_eq!(target.update_count, 6, "one update for each sweep");
        }
    }

    #[test]
    fn a_second_echo_in_a_targets_gate_starts_no_target() {
        for stray_first in [true, false] {
            let (tracker, results) = vessel_with_a_stray_echo(stray_first);
            assert_eq!(tracker.active_count(), 1);
            // The stray updates the target until the better echo arrives
            let stray = &results[if stray_first { 0 } else { 1 }];
            assert_eq!(matches!(stray, ProcessResult::Ignored), !stray_first);
        }
    }

    /// The target of a guard zone, or of a click, that made `step_m` a sweep
    /// northwards, 2 km north of the radar.
    fn target_moving(step_m: f64, zone: u8) -> ActiveTarget {
        let candidate = |i: u64| {
            let mut c = make_candidate_at(2000.0 + step_m * i as f64, 0.0, 1000 + i * 3000);
            c.source = CandidateSource::GuardZone(zone);
            c
        };
        let mut target = ActiveTarget::new(1, &candidate(0));
        for i in 1..20 {
            target.update(&candidate(i));
        }
        target
    }

    #[test]
    fn a_target_that_came_from_elsewhere_holds_the_water_it_lies_in() {
        let radar = GeoPosition::new(52.0, 4.0);
        let target = target_moving(15.0, 1);
        let spot = target.held_spot(&radar).expect("it travelled");
        assert!(spot.unlearned && !spot.visible);
        assert!((spot.distance - (2000.0 + 19.0 * 15.0)).abs() < 5.0);

        let acquired_by_hand = target_moving(15.0, 0).held_spot(&radar).unwrap();
        assert!(acquired_by_hand.unlearned && acquired_by_hand.visible);
    }

    #[test]
    fn a_target_lying_still_holds_no_water_unless_the_user_acquired_it() {
        let radar = GeoPosition::new(52.0, 4.0);
        assert_eq!(target_moving(0.0, 1).held_spot(&radar), None);
        let spot = target_moving(0.0, 0).held_spot(&radar).unwrap();
        assert!(spot.visible && !spot.unlearned);
    }

    #[test]
    fn a_click_holds_more_water_until_its_first_echo() {
        let radar = GeoPosition::new(52.0, 4.0);
        let mut click = make_candidate_at(2000.0, 0.0, 1000);
        click.source = CandidateSource::GuardZone(0);
        let mut target = ActiveTarget::new(1, &click);
        assert_eq!(target.held_spot(&radar).unwrap().radius, MAX_HOLD_M);

        assert!(target.take(&make_candidate_at(2060.0, 0.0, 3500), 0.5));
        let spot = target.held_spot(&radar).unwrap();
        assert_eq!(spot.radius, target.size_meters / 2.0 + HOLD_MARGIN_M);
    }

    #[test]
    fn a_target_has_not_travelled_by_an_echo_that_a_better_one_replaced() {
        let mut target = target_moving(0.0, 1);
        assert!(target.confirmed);
        assert!(target.take(&make_candidate_at(2110.0, 0.0, 61_000), 0.9));
        assert!(target.has_travelled);
        assert!(target.take(&make_candidate_at(2090.0, 0.0, 61_040), 0.5));
        assert!(!target.has_travelled);
    }

    #[test]
    fn a_target_has_travelled_by_the_echo_that_replaced_its_confirming_one() {
        let echo = |range: f64, time: u64| make_candidate_at(range, 0.0, time);
        let sweeps = u64::from(MIN_UPDATES_FOR_TRACKING) - 1;
        let mut target = ActiveTarget::new(1, &echo(2000.0, 1000));
        for i in 1..sweeps {
            assert!(target.take(&echo(2000.0 + 15.0 * i as f64, 1000 + i * 3000), 0.0));
        }
        let time = 1000 + sweeps * 3000;
        assert!(target.take(&echo(2000.0 + 15.0 * sweeps as f64, time), 0.9));
        assert!(target.confirmed && !target.has_travelled);

        // Too far ahead to confirm the target by itself
        assert!(target.take(&echo(2160.0, time + 40), 0.5));
        assert!(target.confirmed && target.has_travelled);
    }

    #[test]
    fn a_lost_target_holds_no_water() {
        let mut target = target_moving(15.0, 1);
        target.status = TargetStatus::Lost;
        assert_eq!(target.held_spot(&GeoPosition::new(52.0, 4.0)), None);
    }

    #[test]
    fn an_echo_outside_a_targets_gate_still_starts_its_own() {
        let (mut tracker, _) = vessel_with_a_stray_echo(false);
        let far_lon = 4.0 + 400.0 / meters_per_degree_longitude(&52.0);
        let result = tracker.process_candidate(make_candidate(52.0, far_lon, 12_580));
        assert!(matches!(result, ProcessResult::NewAcquiring(_)));
    }

    /// A tracker with a confirmed target standing 3 km north of the radar,
    /// and what it makes of an echo `range` metres from the radar at
    /// `bearing_deg`, one sweep later.
    fn echo_beside_a_confirmed_target(range: f64, bearing_deg: f64) -> ProcessResult {
        let mut tracker = TargetTracker::new_merged();
        let lat_of = |range: f64, bearing: f64| {
            52.0 + range * bearing.to_radians().cos() / METERS_PER_DEGREE_LATITUDE
        };
        let lon_of = |range: f64, bearing: f64| {
            4.0 + range * bearing.to_radians().sin() / meters_per_degree_longitude(&52.0)
        };
        let sweeps = u64::from(MIN_UPDATES_FOR_TRACKING);
        for i in 0..sweeps {
            tracker.process_candidate(make_candidate(lat_of(3000.0, 0.0), 4.0, i * 2500));
        }
        assert!(tracker.get_active_targets().next().unwrap().confirmed);
        tracker.process_candidate(make_candidate(
            lat_of(range, bearing_deg),
            lon_of(range, bearing_deg),
            sweeps * 2500,
        ))
    }

    #[test]
    fn an_echo_at_a_targets_range_a_few_degrees_aside_starts_no_target() {
        assert!(matches!(
            echo_beside_a_confirmed_target(3000.0, 4.0),
            ProcessResult::Ignored
        ));
        assert!(matches!(
            echo_beside_a_confirmed_target(3000.0, -4.0),
            ProcessResult::Ignored
        ));
    }

    #[test]
    fn an_echo_well_aside_of_a_target_or_at_another_range_starts_its_own() {
        assert!(matches!(
            echo_beside_a_confirmed_target(3000.0, 10.0),
            ProcessResult::NewAcquiring(_)
        ));
        assert!(matches!(
            echo_beside_a_confirmed_target(3150.0, 4.0),
            ProcessResult::NewAcquiring(_)
        ));
    }

    #[test]
    fn test_new_acquiring_target() {
        let mut tracker = TargetTracker::new_merged();

        let candidate = make_candidate(52.0, 4.0, 1000);
        let result = tracker.process_candidate(candidate);

        // First candidate creates an active target in Acquiring status
        assert!(matches!(result, ProcessResult::NewAcquiring(_)));
        assert_eq!(tracker.active_count(), 1);

        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Acquiring);
    }

    #[test]
    fn test_promote_to_tracking() {
        let mut tracker = TargetTracker::new_merged();

        // All but the last of the updates promotion needs build up the
        // track but leave it Acquiring
        let last = u64::from(MIN_UPDATES_FOR_TRACKING) - 1;
        for i in 0..last {
            let lat = 52.0 + (i as f64 * 0.0001);
            tracker.process_candidate(make_candidate(lat, 4.0, 1000 + i * 3000));
        }
        assert_eq!(tracker.active_count(), 1);
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Acquiring);

        // The last one promotes to tracking, with a COG established
        let lat = 52.0 + (last as f64 * 0.0001);
        let result = tracker.process_candidate(make_candidate(lat, 4.0, 1000 + last * 3000));

        assert!(matches!(result, ProcessResult::Promoted(_)));
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);
        assert!(target.cog.is_some());
    }

    #[test]
    fn test_active_target_matching() {
        let mut tracker = TargetTracker::new_merged();

        // Create an active target via promotion
        let candidate1 = make_candidate(52.0, 4.0, 1000);
        tracker.process_candidate(candidate1);

        let candidate2 = make_candidate(52.0001, 4.0, 4000);
        tracker.process_candidate(candidate2);

        assert_eq!(tracker.active_count(), 1);

        // Third candidate should match the active target
        let candidate3 = make_candidate(52.0002, 4.0, 7000);
        tracker.process_candidate(candidate3);

        // Still just one active target (it was updated, not duplicated)
        assert_eq!(tracker.active_count(), 1);
    }

    #[test]
    fn test_acquiring_timeout() {
        let mut tracker = TargetTracker::new_merged();

        // Add a candidate - now creates an active target in Acquiring status
        let candidate = make_candidate(52.0, 4.0, 1000);
        tracker.process_candidate(candidate);
        assert_eq!(tracker.active_count(), 1);

        // Simulate 3 revolutions passing without updates (LOST_REVOLUTION_COUNT = 3)
        for _ in 0..3 {
            tracker.complete_revolution();
        }

        // Check - acquiring targets should become lost after 3 revolutions
        let (deleted, lost) = tracker.check_timeouts(11_000);
        assert!(deleted.is_empty());
        assert_eq!(lost.len(), 1);

        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Lost);
    }

    #[test]
    fn test_no_match_too_far_apart() {
        let mut tracker = TargetTracker::new_merged();

        // First candidate - creates active target
        let candidate1 = make_candidate(52.0, 4.0, 1000);
        tracker.process_candidate(candidate1);

        // Second candidate very far away - should not match, creates new target
        let candidate2 = make_candidate(53.0, 5.0, 4000); // ~100km away
        tracker.process_candidate(candidate2);

        // Should have two separate active targets (both in Acquiring status)
        assert_eq!(tracker.active_count(), 2);
    }

    /// A confirmed target that has stood still cannot have gone far by the
    /// next sweep. Its gate used to be sized for ARPA Max Speed whatever its
    /// own speed, 96 m a sweep at 50 kn, so the next boat in an anchorage,
    /// 80 m on, became the same target (#848).
    #[test]
    fn a_still_target_does_not_take_the_next_boat() {
        let mut tracker = TargetTracker::new_merged();
        for i in 0..8u64 {
            tracker.process_candidate(make_candidate_at(400.0, 300.0, i * 2_500));
        }
        let id = tracker.get_active_targets().next().unwrap().id;
        assert_eq!(
            tracker.get_target(id).unwrap().status,
            TargetStatus::Tracking
        );

        tracker.process_candidate(make_candidate_at(320.0, 300.0, 8 * 2_500));

        assert_eq!(
            tracker.active_count(),
            2,
            "the next boat is a target of its own"
        );
        assert_eq!(tracker.get_target(id).unwrap().update_count, 8);
    }

    /// A candidate `range_m` away on true bearing `bearing_deg`, measured
    /// from the radar at 52.0N 4.0E that `make_candidate` assumes.
    fn make_candidate_at(range_m: f64, bearing_deg: f64, time: u64) -> TargetCandidate {
        let bearing = bearing_deg.to_radians();
        let lat = 52.0 + range_m * bearing.cos() / METERS_PER_DEGREE_LATITUDE;
        let lon = 4.0 + range_m * bearing.sin() / meters_per_degree_longitude(&52.0);
        make_candidate(lat, lon, time)
    }

    /// A candidate at `range_m` on `bearing_deg`, carrying the measurement
    /// covariance a blob lit by a `beam_deg` beam really has: a few metres
    /// along the beam, a fraction of the beam width across it.
    fn make_beam_limited_candidate(
        range_m: f64,
        bearing_deg: f64,
        time: u64,
        beam_deg: f64,
    ) -> TargetCandidate {
        let cross = range_m * (beam_deg / 2.0).to_radians();
        let mut candidate = make_candidate_at(range_m, bearing_deg, time);
        candidate.position_covariance =
            PositionCovariance::from_polar(bearing_deg.to_radians(), 10.0 * 10.0, cross * cross);
        candidate
    }

    /// A target the user acquired by hand starts with a single update and
    /// no course, which is exactly what deduplication is built to clear up.
    /// Landing it near an existing track used to delete it on the next
    /// revolution, without telling anyone.
    #[test]
    fn test_manually_acquired_target_is_not_merged_away() {
        let mut tracker = TargetTracker::new_merged();

        // An established automatic track 500 m north of the radar.
        let north = 500.0 / METERS_PER_DEGREE_LATITUDE;
        for i in 0..6u64 {
            tracker.process_candidate(make_candidate(52.0 + north, 4.0, i * 2_500));
        }

        // The user clicks 80 m beyond it, inside the merge ring.
        let click = make_candidate_with_source(
            52.0 + north + 80.0 / METERS_PER_DEGREE_LATITUDE,
            4.0,
            15_000,
            CandidateSource::GuardZone(0),
        );
        let id = tracker.add_active_target(&click);
        assert_eq!(tracker.active_count(), 2);

        tracker.complete_revolution();

        assert!(
            tracker.get_target(id).is_some(),
            "a target the user acquired must survive deduplication"
        );
    }

    /// Reproduces the split in #722: vessel 1 sat 5 km off on a steady
    /// course, but its blob centre wandered a degree or three in bearing
    /// from sweep to sweep — 130 to 330 m — while the range barely moved.
    /// A gate 96 m wide could not hold it, so the vessel acquired a new ID
    /// nearly every sweep: eight in three and a half minutes.
    #[test]
    fn test_bearing_scatter_at_range_does_not_split_one_contact() {
        let mut tracker = TargetTracker::new_merged();

        for (i, offset) in [0.0, -1.5, 1.2, -0.9, 1.4].iter().enumerate() {
            tracker.process_candidate(make_beam_limited_candidate(
                5_000.0,
                222.0 + offset,
                i as u64 * 2_500,
                5.0,
            ));
        }

        assert_eq!(
            tracker.active_count(),
            1,
            "one vessel must stay one track through normal bearing scatter"
        );
    }

    /// The gate has to be an ellipse, not merely a wider circle. A radar
    /// knows range far better than bearing, so an echo displaced along the
    /// beam is a different object, while the same displacement across it is
    /// the same object seen through a fat beam.
    #[test]
    fn test_gate_is_tight_along_the_beam_and_wide_across_it() {
        // 2.9 degrees at 5 km is ~253 m of cross-range offset.
        let mut across = TargetTracker::new_merged();
        across.process_candidate(make_beam_limited_candidate(5_000.0, 222.0, 0, 5.0));
        across.process_candidate(make_beam_limited_candidate(5_000.0, 224.9, 2_500, 5.0));
        assert_eq!(across.active_count(), 1, "scatter across the beam matches");

        // The same 253 m, but in range.
        let mut along = TargetTracker::new_merged();
        along.process_candidate(make_beam_limited_candidate(5_000.0, 222.0, 0, 5.0));
        along.process_candidate(make_beam_limited_candidate(5_253.0, 222.0, 2_500, 5.0));
        assert_eq!(along.active_count(), 2, "the same offset in range does not");
    }

    /// Reproduces the track that swapped vessels in #722: target 200000074
    /// was last fixed on vessel 1 at 5,248 m / 221.3 degrees, then
    /// reappeared on vessel 2 at 9,789 m / 228.5 degrees — 4.6 km away, at
    /// an implied 38 m/s. The coasting time is taken from #723, where the
    /// stalled revolution clock let single "revolutions" span 144 to 470 s.
    #[test]
    fn test_stale_track_does_not_swap_onto_a_distant_vessel() {
        let mut tracker = TargetTracker::new_merged();
        tracker.process_candidate(make_candidate_at(5_248.0, 221.3, 1_000));

        // Sized on elapsed time alone the gate would be 25.7 m/s x 150 s x
        // 1.5 = 5.8 km, wide enough to swallow the other vessel whole.
        tracker.process_candidate(make_candidate_at(9_789.0, 228.5, 151_000));

        assert_eq!(tracker.active_count(), 2);
    }

    /// A mature track coasting for minutes must not adopt a vessel sitting
    /// exactly where its dead reckoning says it should be. Capping only the
    /// gate radius is not enough: the prediction itself runs down the old
    /// course, and the gate travels with it.
    #[test]
    fn test_stale_track_does_not_adopt_a_vessel_on_its_dead_reckoning() {
        let mut tracker = TargetTracker::new_merged();

        // Six revolutions heading due north at 10 m/s, so the filter has a
        // converged course and speed to extrapolate from.
        let step = 30.0 / METERS_PER_DEGREE_LATITUDE;
        for i in 0..6u64 {
            tracker.process_candidate(make_candidate(52.0 + i as f64 * step, 4.0, i * 3_000));
        }
        assert_eq!(tracker.active_count(), 1);

        // 150 s later, another vessel 1.5 km further north — where the
        // uncapped prediction would place the coasting track almost exactly.
        let last_lat = 52.0 + 5.0 * step;
        tracker.process_candidate(make_candidate(
            last_lat + 1_500.0 / METERS_PER_DEGREE_LATITUDE,
            4.0,
            165_000,
        ));

        assert_eq!(tracker.active_count(), 2);
    }

    #[test]
    fn test_active_target_update() {
        let mut tracker = TargetTracker::new_merged();

        // Create active target via promotion
        tracker.process_candidate(make_candidate(52.0, 4.0, 0));
        tracker.process_candidate(make_candidate(52.0001, 4.0, 3000));

        assert_eq!(tracker.active_count(), 1);

        // Update with moving target
        tracker.process_candidate(make_candidate(52.0002, 4.0, 6000));
        tracker.process_candidate(make_candidate(52.0003, 4.0, 9000));

        // Get the active target and check SOG
        let target = tracker.get_active_targets().next().unwrap();
        assert!(target.sog.is_some(), "SOG should be set");
        assert!(
            target.sog.unwrap() > 0.0,
            "SOG should be positive: {:?}",
            target.sog
        );
        assert!(target.cog.is_some(), "COG should be set");
        assert!(
            target.update_count >= 3,
            "Update count: {}",
            target.update_count
        );
    }

    /// A candidate that goes Lost while still collecting its updates, then
    /// is seen again, is promoted when it is confirmed: its guard-zone
    /// alarm hangs on that.
    #[test]
    fn a_target_lost_before_it_was_confirmed_is_promoted_later() {
        let mut tracker = TargetTracker::new_merged();
        let last = u64::from(MIN_UPDATES_FOR_TRACKING) - 1;
        for i in 0..last {
            let lat = 52.0 + (i as f64 * 0.0001);
            tracker.process_candidate(make_candidate(lat, 4.0, i * 3000));
        }
        for _ in 0..LOST_REVOLUTION_COUNT {
            tracker.complete_revolution();
        }
        let (_, lost) = tracker.check_timeouts(0);
        assert_eq!(lost.len(), 1);

        let time = 1000 + last * 3000;
        let predicted = tracker
            .get_active_targets()
            .next()
            .unwrap()
            .predict_position(time);
        let result =
            tracker.process_candidate(make_candidate(predicted.lat(), predicted.lon(), time));

        assert!(matches!(result, ProcessResult::Promoted(_)), "{result:?}");
    }

    #[test]
    fn test_target_lost_timeout() {
        let mut tracker = TargetTracker::new_merged();

        for i in 0..u64::from(MIN_UPDATES_FOR_TRACKING) {
            let lat = 52.0 + (i as f64 * 0.0001);
            tracker.process_candidate(make_candidate(lat, 4.0, i * 3000));
        }
        assert_eq!(tracker.active_count(), 1);
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);

        // Simulate 2 revolutions without update - should still be Tracking
        for _ in 0..2 {
            tracker.complete_revolution();
        }
        let (deleted, lost) = tracker.check_timeouts(16_000);
        assert!(deleted.is_empty());
        assert!(lost.is_empty());

        // One more revolution (total 3) - should become Lost
        tracker.complete_revolution();
        let (deleted, lost) = tracker.check_timeouts(18_000);
        assert!(deleted.is_empty());
        assert_eq!(lost.len(), 1);
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Lost);

        // Check again - should not re-report as lost
        let (deleted, lost) = tracker.check_timeouts(21_000);
        assert!(deleted.is_empty());
        assert!(lost.is_empty());
    }

    #[test]
    fn test_target_deleted_timeout() {
        let mut tracker = TargetTracker::new_merged();

        for i in 0..u64::from(MIN_UPDATES_FOR_TRACKING) {
            let lat = 52.0 + (i as f64 * 0.0001);
            tracker.process_candidate(make_candidate(lat, 4.0, i * 3000));
        }
        assert_eq!(tracker.active_count(), 1);

        // 3 revolutions → lost
        for _ in 0..3 {
            tracker.complete_revolution();
        }
        let (deleted, lost) = tracker.check_timeouts(19_000);
        assert!(deleted.is_empty());
        assert_eq!(lost.len(), 1);

        // 4 more revolutions after lost → deleted (DELETE_REVOLUTION_COUNT = 4)
        for _ in 0..4 {
            tracker.complete_revolution();
        }
        let (deleted, _) = tracker.check_timeouts(31_000);
        assert_eq!(deleted.len(), 1);
        assert_eq!(tracker.active_count(), 0);
    }

    #[test]
    fn test_target_recovers_from_lost() {
        let mut tracker = TargetTracker::new_merged();

        // The MARPA target counts as update 1; the rest take it to Tracking
        let candidate = make_candidate_with_source(52.0, 4.0, 0, CandidateSource::GuardZone(0));
        tracker.add_active_target(&candidate);
        for i in 1..u64::from(MIN_UPDATES_FOR_TRACKING) {
            let lat = 52.0 + (i as f64 * 0.0001);
            tracker.process_candidate(make_candidate(lat, 4.0, i * 3000));
        }
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);

        // Get predicted position for recovery
        let predicted = target.predict_position(21_000);

        // 3 revolutions without update → lost
        for _ in 0..3 {
            tracker.complete_revolution();
        }
        let (_, lost) = tracker.check_timeouts(19_000);
        assert_eq!(lost.len(), 1);
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Lost);

        // Target is seen again at predicted position - should recover to Tracking
        let candidate3 = make_candidate(predicted.lat(), predicted.lon(), 21_000);
        tracker.process_candidate(candidate3);

        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);
    }

    #[test]
    fn test_stationary_target_extended_timeout() {
        let mut tracker = TargetTracker::new_merged();

        // Create a stationary target (buoy) - same position for multiple updates
        let pos = (52.0, 4.0);
        for i in 0..u64::from(MIN_UPDATES_FOR_STATIONARY) {
            let candidate = make_candidate(pos.0, pos.1, i * 3000);
            tracker.process_candidate(candidate);
        }

        assert_eq!(tracker.active_count(), 1);
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);
        assert!(
            target.sog.unwrap() < 0.5,
            "SOG should be near zero: {:?}",
            target.sog
        );
        assert!(target.update_count >= MIN_UPDATES_FOR_STATIONARY);

        // Simulate 5 revolutions - normal target would be lost after 3
        // But stationary target has 10 revolution timeout, so should still be tracking
        for _ in 0..5 {
            tracker.complete_revolution();
        }
        let (deleted, lost) = tracker.check_timeouts(35_000);
        assert!(deleted.is_empty());
        assert!(lost.is_empty());
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);

        // Simulate 5 more revolutions (total 10) - should be lost
        for _ in 0..5 {
            tracker.complete_revolution();
        }
        let (deleted, lost) = tracker.check_timeouts(50_000);
        assert!(deleted.is_empty());
        assert_eq!(lost.len(), 1);
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Lost);

        // 10 more revolutions after lost → deleted (STATIONARY_DELETE_REVOLUTION_COUNT = 10)
        for _ in 0..10 {
            tracker.complete_revolution();
        }
        let (deleted, _lost) = tracker.check_timeouts(78_000);
        assert_eq!(deleted.len(), 1);
        assert_eq!(tracker.active_count(), 0);
    }

    #[test]
    fn test_circling_target_tracks_continuously() {
        // Simulates a boat circling at 15 knots in a 250m radius circle
        // for 2 full revolutions of the circle (not radar revolutions).
        // With forced position override, the tracker should maintain track
        // through continuous turns by blending measured velocities.

        let mut tracker = TargetTracker::new_merged();

        // Circle parameters (matching emulator world.rs)
        let radius_m = 250.0;
        let speed_knots = 15.0;
        let speed_ms = speed_knots * KN_TO_MS; // ~7.72 m/s
        let angular_velocity = speed_ms / radius_m; // ~0.031 rad/s

        // Time for one full circle = 2π / angular_velocity ≈ 203 seconds
        // Time for 2 full circles ≈ 406 seconds
        let circle_time_s = TAU / angular_velocity;

        // Center of circle is 350m north of radar (at 52.0, 4.0)
        let radar_lat = 52.0;
        let radar_lon = 4.0;
        let center_lat = radar_lat + 350.0 / METERS_PER_DEGREE_LATITUDE;
        let center_lon = radar_lon;

        // Helper to calculate position on circle at given angle
        // angle=0 is south of center (closest to radar), increasing clockwise
        let position_at_angle = |angle: f64| -> (f64, f64) {
            // bearing from center: south + angle
            let bearing = PI + angle;
            let lat = center_lat + radius_m * bearing.cos() / METERS_PER_DEGREE_LATITUDE;
            let lon =
                center_lon + radius_m * bearing.sin() / meters_per_degree_longitude(&center_lat);
            (lat, lon)
        };

        // Radar revolution time ~3 seconds (typical radar)
        let revolution_ms = 3000u64;

        // Number of radar revolutions needed for 2 full circles
        let num_revolutions = (2.0 * circle_time_s / 3.0).ceil() as u64 + 2;

        // Start tracking: first detection at angle=0 (south of center)
        let (lat0, lon0) = position_at_angle(0.0);
        let result0 = tracker.process_candidate(make_candidate(lat0, lon0, 0));
        let target_id = match result0 {
            ProcessResult::NewAcquiring(id) => id,
            _ => panic!("Expected NewAcquiring"),
        };

        let promoted_at = u64::from(MIN_UPDATES_FOR_TRACKING);
        for i in 1..promoted_at {
            let angle = angular_velocity * (i as f64 * 3.0);
            let (lat, lon) = position_at_angle(angle);
            tracker.process_candidate(make_candidate(lat, lon, i * revolution_ms));
        }
        let target = tracker.get_target(target_id).unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);

        // Continue tracking through 2 full circles
        let mut successful_updates = 0;
        let mut lost_count = 0;

        for rev in promoted_at..num_revolutions {
            let time = rev * revolution_ms;
            let angle = angular_velocity * (time as f64 / 1000.0);
            let (lat, lon) = position_at_angle(angle);

            let candidate = make_candidate(lat, lon, time);
            let result = tracker.process_candidate(candidate);

            match result {
                ProcessResult::Updated(id) if id == target_id => {
                    successful_updates += 1;
                }
                ProcessResult::NewAcquiring(_) => {
                    lost_count += 1;
                }
                _ => {}
            }
        }

        // With forced position override for fast targets, we should maintain tracking
        // through the entire test
        let total_circles = (angular_velocity * num_revolutions as f64 * 3.0) / TAU;
        println!(
            "Circling target: {} successful updates, {} lost, {:.1} full circles completed ({}s circle time, {} radar revs)",
            successful_updates, lost_count, total_circles, circle_time_s as i32, num_revolutions
        );

        // Should have maintained tracking for at least 90% of updates
        let expected_updates = (num_revolutions - promoted_at) as usize;
        let min_successful = (expected_updates as f64 * 0.9) as usize;
        assert!(
            successful_updates >= min_successful,
            "Expected at least {} successful updates (90% of {}), got {}",
            min_successful,
            expected_updates,
            successful_updates
        );

        // Should have only one active target (no fragmentation)
        assert_eq!(
            tracker.active_count(),
            1,
            "Expected exactly 1 target for circling boat, got {}",
            tracker.active_count()
        );

        // Verify target has reasonable speed estimate (should be close to 15 knots = 7.72 m/s)
        let target = tracker.get_target(target_id).unwrap();
        let tracked_speed = target.sog.unwrap_or(0.0);
        assert!(
            (tracked_speed - speed_ms).abs() < 2.0,
            "Target speed {:.1} m/s should be close to actual {:.1} m/s",
            tracked_speed,
            speed_ms
        );
    }

    #[test]
    fn test_circling_target_imm_strategy() {
        // Same test as test_circling_target_tracks_continuously but using IMM strategy
        // for 2 full revolutions of the circle (not radar revolutions).
        // IMM should handle the constant turning better due to multiple motion models

        let mut tracker = TargetTracker::new_merged();

        // Circle parameters (matching emulator world.rs)
        let radius_m = 250.0;
        let speed_knots = 15.0;
        let speed_ms = speed_knots * KN_TO_MS; // ~7.72 m/s
        let angular_velocity = speed_ms / radius_m; // ~0.031 rad/s

        // Time for one full circle = 2π / angular_velocity ≈ 203 seconds
        // Time for 2 full circles ≈ 406 seconds
        let circle_time_s = TAU / angular_velocity;

        // Center of circle is 350m north of radar (at 52.0, 4.0)
        let radar_lat = 52.0;
        let radar_lon = 4.0;
        let center_lat = radar_lat + 350.0 / METERS_PER_DEGREE_LATITUDE;
        let center_lon = radar_lon;

        // Helper to calculate position on circle at given angle
        let position_at_angle = |angle: f64| -> (f64, f64) {
            let bearing = PI + angle;
            let lat = center_lat + radius_m * bearing.cos() / METERS_PER_DEGREE_LATITUDE;
            let lon =
                center_lon + radius_m * bearing.sin() / meters_per_degree_longitude(&center_lat);
            (lat, lon)
        };

        let revolution_ms = 3000u64;

        // Number of radar revolutions needed for 2 full circles
        let num_revolutions = (2.0 * circle_time_s / 3.0).ceil() as u64 + 2;

        // Start tracking
        let (lat0, lon0) = position_at_angle(0.0);
        let result0 = tracker.process_candidate(make_candidate(lat0, lon0, 0));
        let target_id = match result0 {
            ProcessResult::NewAcquiring(id) => id,
            _ => panic!("Expected NewAcquiring"),
        };

        let promoted_at = u64::from(MIN_UPDATES_FOR_TRACKING);
        for i in 1..promoted_at {
            let angle = angular_velocity * (i as f64 * 3.0);
            let (lat, lon) = position_at_angle(angle);
            tracker.process_candidate(make_candidate(lat, lon, i * revolution_ms));
        }
        let target = tracker.get_target(target_id).unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);

        let mut successful_updates = 0;
        let mut lost_count = 0;

        for rev in promoted_at..num_revolutions {
            let time = rev * revolution_ms;
            let angle = angular_velocity * (time as f64 / 1000.0);
            let (lat, lon) = position_at_angle(angle);

            let candidate = make_candidate(lat, lon, time);
            let result = tracker.process_candidate(candidate);

            match result {
                ProcessResult::Updated(id) if id == target_id => {
                    successful_updates += 1;
                }
                ProcessResult::NewAcquiring(_) => {
                    lost_count += 1;
                }
                _ => {}
            }
        }

        let total_circles = (angular_velocity * num_revolutions as f64 * 3.0) / TAU;
        println!(
            "IMM circling target: {} successful updates, {} lost, {:.1} full circles completed ({}s circle time, {} radar revs)",
            successful_updates, lost_count, total_circles, circle_time_s as i32, num_revolutions
        );

        // IMM should maintain tracking through continuous turns
        let expected_updates = (num_revolutions - promoted_at) as usize;
        let min_successful = (expected_updates as f64 * 0.9) as usize;
        assert!(
            successful_updates >= min_successful,
            "IMM: Expected at least {} successful updates (90% of {}), got {}",
            min_successful,
            expected_updates,
            successful_updates
        );

        // Should have only one active target (no fragmentation)
        assert_eq!(
            tracker.active_count(),
            1,
            "IMM: Expected exactly 1 target for circling boat, got {}",
            tracker.active_count()
        );

        // Verify target has reasonable speed estimate
        let target = tracker.get_target(target_id).unwrap();
        let tracked_speed = target.sog.unwrap_or(0.0);
        assert!(
            (tracked_speed - speed_ms).abs() < 3.0, // IMM may have slightly different estimates
            "IMM: Target speed {:.1} m/s should be close to actual {:.1} m/s",
            tracked_speed,
            speed_ms
        );
    }

    #[test]
    fn test_circling_target_leaves_guard_zone() {
        // Simulates a circling target that is acquired in a guard zone, then
        // leaves the zone but continues to be tracked via CandidateSource::Anywhere.
        // This mimics real emulator behavior where guard zones may only cover
        // part of the circle.

        let mut tracker = TargetTracker::new_merged();

        // Circle parameters (matching emulator world.rs)
        let radius_m = 250.0;
        let speed_knots = 15.0;
        let speed_ms = speed_knots * KN_TO_MS; // ~7.72 m/s
        let angular_velocity = speed_ms / radius_m; // ~0.031 rad/s

        let circle_time_s = TAU / angular_velocity;

        let radar_lat = 52.0;
        let radar_lon = 4.0;
        let center_lat = radar_lat + 350.0 / METERS_PER_DEGREE_LATITUDE;
        let center_lon = radar_lon;

        let position_at_angle = |angle: f64| -> (f64, f64) {
            let bearing = PI + angle;
            let lat = center_lat + radius_m * bearing.cos() / METERS_PER_DEGREE_LATITUDE;
            let lon =
                center_lon + radius_m * bearing.sin() / meters_per_degree_longitude(&center_lat);
            (lat, lon)
        };

        let revolution_ms = 3000u64;
        let num_revolutions = (2.0 * circle_time_s / 3.0).ceil() as u64 + 2;

        // The detections up to promotion are in the guard zone
        let (lat0, lon0) = position_at_angle(0.0);
        let result0 = tracker.process_candidate(make_candidate_with_source(
            lat0,
            lon0,
            0,
            CandidateSource::GuardZone(1),
        ));
        let target_id = match result0 {
            ProcessResult::NewAcquiring(id) => id,
            _ => panic!("Expected NewAcquiring"),
        };

        let promoted_at = u64::from(MIN_UPDATES_FOR_TRACKING);
        for i in 1..promoted_at {
            let angle = angular_velocity * (i as f64 * 3.0);
            let (lat, lon) = position_at_angle(angle);
            tracker.process_candidate(make_candidate_with_source(
                lat,
                lon,
                i * revolution_ms,
                CandidateSource::GuardZone(1),
            ));
        }
        let target = tracker.get_target(target_id).unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);

        // Remaining detections are OUTSIDE guard zone (CandidateSource::Anywhere)
        // These should still match the existing active target
        let mut successful_updates = 0;
        let mut lost_count = 0;

        for rev in promoted_at..num_revolutions {
            let time = rev * revolution_ms;
            let angle = angular_velocity * (time as f64 / 1000.0);
            let (lat, lon) = position_at_angle(angle);

            // After initial acquisition, target is outside guard zone
            let candidate = make_candidate_with_source(lat, lon, time, CandidateSource::Anywhere);
            let result = tracker.process_candidate(candidate);

            match result {
                ProcessResult::Updated(id) if id == target_id => {
                    successful_updates += 1;
                }
                ProcessResult::NewAcquiring(_) => {
                    lost_count += 1;
                }
                ProcessResult::Ignored => {
                    // This is the problem case - candidate didn't match existing target
                    lost_count += 1;
                }
                _ => {}
            }
        }

        let total_circles = (angular_velocity * num_revolutions as f64 * 3.0) / TAU;
        println!(
            "Circling outside guard zone: {} successful, {} lost, {:.1} circles ({}s circle, {} radar revs)",
            successful_updates, lost_count, total_circles, circle_time_s as i32, num_revolutions
        );

        // Should maintain tracking even when leaving guard zone
        let expected_updates = (num_revolutions - promoted_at) as usize;
        let min_successful = (expected_updates as f64 * 0.9) as usize;
        assert!(
            successful_updates >= min_successful,
            "Expected at least {} successful updates (90% of {}), got {} (lost {})",
            min_successful,
            expected_updates,
            successful_updates,
            lost_count
        );

        // Should have only one active target
        assert_eq!(
            tracker.active_count(),
            1,
            "Expected 1 target, got {}",
            tracker.active_count()
        );
    }

    #[test]
    fn test_circling_target_marpa_acquisition() {
        // Simulates a circling target that is manually acquired via MARPA (user click).
        // MARPA targets go directly to active status and should be tracked
        // through continuous turns for 2 full circles.

        let mut tracker = TargetTracker::new_merged();

        // Circle parameters (matching emulator world.rs)
        let radius_m = 250.0;
        let speed_knots = 15.0;
        let speed_ms = speed_knots * KN_TO_MS; // ~7.72 m/s
        let angular_velocity = speed_ms / radius_m; // ~0.031 rad/s

        let circle_time_s = TAU / angular_velocity;

        let radar_lat = 52.0;
        let radar_lon = 4.0;
        let center_lat = radar_lat + 350.0 / METERS_PER_DEGREE_LATITUDE;
        let center_lon = radar_lon;

        let position_at_angle = |angle: f64| -> (f64, f64) {
            let bearing = PI + angle;
            let lat = center_lat + radius_m * bearing.cos() / METERS_PER_DEGREE_LATITUDE;
            let lon =
                center_lon + radius_m * bearing.sin() / meters_per_degree_longitude(&center_lat);
            (lat, lon)
        };

        let revolution_ms = 3000u64;
        let num_revolutions = (2.0 * circle_time_s / 3.0).ceil() as u64 + 2;

        // MARPA acquisition - user clicks on the target (GuardZone(0) = manual)
        let (lat0, lon0) = position_at_angle(0.0);
        let candidate0 = make_candidate_with_source(lat0, lon0, 0, CandidateSource::GuardZone(0));

        // Use add_active_target for MARPA (bypasses acquiring phase)
        let target_id = tracker.add_active_target(&candidate0);

        let target = tracker.get_target(target_id).unwrap();
        assert!(target.is_manual, "MARPA target should be marked as manual");
        assert_eq!(
            target.status,
            TargetStatus::Acquiring,
            "MARPA target starts in Acquiring"
        );

        // Second detection updates the target
        let angle1 = angular_velocity * 3.0;
        let (lat1, lon1) = position_at_angle(angle1);
        let candidate1 =
            make_candidate_with_source(lat1, lon1, revolution_ms, CandidateSource::Anywhere);
        let result1 = tracker.process_candidate(candidate1);
        assert!(
            matches!(
                result1,
                ProcessResult::Promoted(_) | ProcessResult::Updated(_)
            ),
            "Should update/promote MARPA target: {:?}",
            result1
        );

        // Continue tracking through 2 full circles (all detections outside guard zone)
        let mut successful_updates = 0;
        let mut lost_count = 0;

        for rev in 2..num_revolutions {
            let time = rev * revolution_ms;
            let angle = angular_velocity * (time as f64 / 1000.0);
            let (lat, lon) = position_at_angle(angle);

            let candidate = make_candidate_with_source(lat, lon, time, CandidateSource::Anywhere);
            let result = tracker.process_candidate(candidate);

            match result {
                ProcessResult::Updated(id) if id == target_id => {
                    successful_updates += 1;
                }
                ProcessResult::NewAcquiring(_) => {
                    lost_count += 1;
                }
                ProcessResult::Ignored => {
                    lost_count += 1;
                }
                _ => {}
            }
        }

        let total_circles = (angular_velocity * num_revolutions as f64 * 3.0) / TAU;
        println!(
            "MARPA circling target: {} successful, {} lost, {:.1} circles ({}s circle, {} radar revs)",
            successful_updates, lost_count, total_circles, circle_time_s as i32, num_revolutions
        );

        // Should maintain tracking through continuous turns
        let expected_updates = (num_revolutions - 2) as usize;
        let min_successful = (expected_updates as f64 * 0.9) as usize;
        assert!(
            successful_updates >= min_successful,
            "MARPA: Expected at least {} successful updates (90% of {}), got {} (lost {})",
            min_successful,
            expected_updates,
            successful_updates,
            lost_count
        );

        // Should have only one active target
        assert_eq!(
            tracker.active_count(),
            1,
            "MARPA: Expected 1 target, got {}",
            tracker.active_count()
        );

        // Verify it's still marked as manual
        let target = tracker.get_target(target_id).unwrap();
        assert!(target.is_manual, "Target should still be marked as manual");
    }

    /// Helper to make a candidate with specific max_target_speed_ms
    fn make_candidate_with_speed(
        lat: f64,
        lon: f64,
        time: u64,
        max_speed_ms: f64,
    ) -> TargetCandidate {
        TargetCandidate {
            time,
            position: GeoPosition::new(lat, lon),
            size_meters: 30.0,
            radar_key: "test".to_string(),
            radar_position: Some(GeoPosition::new(52.0, 4.0)),
            max_target_speed_ms: max_speed_ms,
            position_covariance: TEST_COV,
            source: CandidateSource::GuardZone(1),
            has_doppler: false,
        }
    }

    #[test]
    fn test_fast_target_missed_with_normal_speed() {
        // Test that 50-knot targets are eventually lost when using normal speed setting (25 knots)
        // but successfully tracked when using medium (40 knots) or fast (50 knots) settings.
        //
        // A 50 kn target crossing at 300 m, with a 3-second revolution. The
        // gate on each axis is how far the target could have travelled plus
        // GATE_SIGMAS of measurement error; this close in the bearing error
        // is at its floor, so the measurement term is only ~10 m.
        // - 50 kn target moves: 50 * 0.5144 * 3 = ~77m per revolution
        // - Normal (25 kn): 25 * 0.5144 * 3 * 1.5 + 10 = ~68m (misses 77m)
        // - Medium (40 kn): 40 * 0.5144 * 3 * 1.5 + 10 = ~103m (catches 77m)
        // - Fast (50 kn):   50 * 0.5144 * 3 * 1.5 + 10 = ~126m (catches 77m)
        //
        // The first sighting always starts a track, whatever the setting,
        // because there is nothing yet to match it against. Only from the
        // second sweep on does the Normal gate start failing to reach.

        const NORMAL_SPEED_MS: f64 = 25.0 * KN_TO_MS; // ~12.9 m/s
        const MEDIUM_SPEED_MS: f64 = 40.0 * KN_TO_MS; // ~20.6 m/s
        const FAST_SPEED_MS: f64 = 50.0 * KN_TO_MS; // ~25.7 m/s
        const TARGET_SPEED_MS: f64 = 50.0 * KN_TO_MS; // Faster than the Normal gate

        let revolution_ms = 3000u64;
        let num_revolutions = 15; // Need more revolutions to see misses after established tracking

        // Starting position (300m north of radar)
        let radar_lat = 52.0;
        let start_lat = radar_lat + 300.0 / METERS_PER_DEGREE_LATITUDE;
        let start_lon = 4.0;

        // Distance traveled per revolution (eastward)
        let distance_per_rev = TARGET_SPEED_MS * (revolution_ms as f64 / 1000.0);
        let lon_per_rev = distance_per_rev / meters_per_degree_longitude(&start_lat);

        // Test 1: Normal speed setting - should eventually MISS fast targets
        // Its ~68m gate cannot reach the target's 77m of travel per revolution,
        // so each sweep starts a fresh track instead of continuing the old one.
        {
            let mut tracker = TargetTracker::new_merged();

            let mut new_target_count = 0;
            let mut miss_after_established = 0;

            for rev in 0..num_revolutions {
                let time = rev * revolution_ms;
                let lon = start_lon + lon_per_rev * rev as f64;

                let candidate = make_candidate_with_speed(start_lat, lon, time, NORMAL_SPEED_MS);
                let result = tracker.process_candidate(candidate);

                if matches!(result, ProcessResult::NewAcquiring(_)) {
                    new_target_count += 1;
                    // One sweep past promotion the first target is
                    // established; any new targets after that are misses
                    if rev > u64::from(MIN_UPDATES_FOR_TRACKING) {
                        miss_after_established += 1;
                    }
                }
            }

            // With normal speed setting (25 kn), 50-knot targets should be missed
            // after they become established (update_count > 2). We expect misses to start
            // around revolution 3-4.
            assert!(
                miss_after_established >= 3,
                "Normal speed: Expected at least 3 misses after established tracking, got {} (total new targets: {}, active: {})",
                miss_after_established,
                new_target_count,
                tracker.active_count()
            );
            println!(
                "Normal speed: {} new targets, {} misses after established, {} active total",
                new_target_count,
                miss_after_established,
                tracker.active_count()
            );
        }

        // Test 2: Medium speed setting - should TRACK fast targets continuously
        // Its ~103m gate comfortably reaches the target's 77m per revolution.
        {
            let mut tracker = TargetTracker::new_merged();

            let mut update_count = 0;
            let mut promoted_id: Option<u64> = None;

            for rev in 0..num_revolutions {
                let time = rev * revolution_ms;
                let lon = start_lon + lon_per_rev * rev as f64;

                let candidate = make_candidate_with_speed(start_lat, lon, time, MEDIUM_SPEED_MS);
                let result = tracker.process_candidate(candidate);

                match result {
                    ProcessResult::Promoted(id) => {
                        promoted_id = Some(id);
                    }
                    ProcessResult::Updated(id) if promoted_id == Some(id) => {
                        update_count += 1;
                    }
                    _ => {}
                }
            }

            // With medium speed setting (40 kn), 50-knot targets should be tracked.
            assert!(
                promoted_id.is_some(),
                "Medium speed: Expected target to be promoted to tracking"
            );

            // Every revolution after the promoting one should update the track
            let expected_updates = num_revolutions - u64::from(MIN_UPDATES_FOR_TRACKING);
            assert!(
                update_count >= expected_updates - 1,
                "Medium speed: Expected at least {} updates after promotion, got {}",
                expected_updates - 1,
                update_count
            );
            assert_eq!(
                tracker.active_count(),
                1,
                "Medium speed: Should have exactly 1 target, got {}",
                tracker.active_count()
            );
            println!(
                "Medium speed: {} updates after promotion, {} active total",
                update_count,
                tracker.active_count()
            );
        }

        // Test 3: Fast speed setting - should definitely TRACK fast targets continuously
        // Its ~126m gate leaves plenty of room over the target's 77m per revolution.
        {
            let mut tracker = TargetTracker::new_merged();

            let mut update_count = 0;
            let mut promoted_id: Option<u64> = None;

            for rev in 0..num_revolutions {
                let time = rev * revolution_ms;
                let lon = start_lon + lon_per_rev * rev as f64;

                let candidate = make_candidate_with_speed(start_lat, lon, time, FAST_SPEED_MS);
                let result = tracker.process_candidate(candidate);

                match result {
                    ProcessResult::Promoted(id) => {
                        promoted_id = Some(id);
                    }
                    ProcessResult::Updated(id) if promoted_id == Some(id) => {
                        update_count += 1;
                    }
                    _ => {}
                }
            }

            // With fast speed setting (50 kn), 50-knot targets should definitely be tracked
            assert!(
                promoted_id.is_some(),
                "Fast speed: Expected target to be promoted to tracking"
            );

            let expected_updates = num_revolutions - u64::from(MIN_UPDATES_FOR_TRACKING);
            assert_eq!(
                update_count, expected_updates,
                "Fast speed: Expected all {} updates after promotion, got {}",
                expected_updates, update_count
            );
            assert_eq!(
                tracker.active_count(),
                1,
                "Fast speed: Should have exactly 1 target"
            );
            println!(
                "Fast speed: {} updates after promotion, {} active total",
                update_count,
                tracker.active_count()
            );
        }
    }

    #[test]
    fn dedup_keeps_distinct_close_vessels_with_different_courses() {
        // Two vessels that must remain within DUPLICATE_MERGE_DISTANCE_M
        // (100m) of each other AT DEDUP TIME but moving on perpendicular
        // courses. Picked geometry:
        //
        // - 8m step per 3-second revolution (~2.7 m/s SOG) so neither
        //   target drifts out of the 100m merge ring.
        // - 70m initial east offset so B's first blob doesn't match A
        //   on candidate association (with max_target_speed_ms = 5 m/s
        //   the per-candidate gate is max(50m, 5·3·1.5) = 50m).
        // - max_target_speed_ms intentionally low for the same reason:
        //   with TEST_MAX_SPEED_MS (≈25.7 m/s) A's match window would
        //   reach 115m and absorb B before dedup is even consulted.
        //
        // At dedup time: A at ~24m north, B at ~86m east of (52, 4) →
        // separation `sqrt(24² + 86²)` ≈ 89m, inside the merge ring.
        // Only the new motion-aware COG exemption keeps them distinct.
        // Removing the exemption causes this test to fail.
        let mut tracker = TargetTracker::new_merged();
        let max_speed_ms = 5.0;
        let radar = Some(GeoPosition::new(52.0, 4.0));

        let lat_step = 8.0 / METERS_PER_DEGREE_LATITUDE; // ~2.7 m/s northbound
        let lon_step = 8.0 / meters_per_degree_longitude(&52.0); // ~2.7 m/s eastbound

        // Target A: heading north, enough updates to reach Tracking
        // and get a converged COG estimate.
        for i in 0..u64::from(MIN_UPDATES_FOR_TRACKING) {
            tracker.process_candidate(TargetCandidate {
                time: i * 3000,
                position: GeoPosition::new(52.0 + lat_step * i as f64, 4.0),
                size_meters: 30.0,
                radar_key: "test".to_string(),
                radar_position: radar,
                max_target_speed_ms: max_speed_ms,
                position_covariance: TEST_COV,
                source: CandidateSource::GuardZone(1),
                has_doppler: false,
            });
        }

        // Target B: heading east, 70m east of A's start. 3 updates so
        // it stays a young dedup candidate.
        let b_start_lon = 4.0 + 70.0 / meters_per_degree_longitude(&52.0);
        for i in 0..3u64 {
            tracker.process_candidate(TargetCandidate {
                time: i * 3000,
                position: GeoPosition::new(52.0, b_start_lon + lon_step * i as f64),
                size_meters: 30.0,
                radar_key: "test".to_string(),
                radar_position: radar,
                max_target_speed_ms: max_speed_ms,
                position_covariance: TEST_COV,
                source: CandidateSource::GuardZone(1),
                has_doppler: false,
            });
        }

        // Sanity: the two physical separations must straddle the merge
        // distance correctly — close enough at dedup time that the
        // distance gate alone wouldn't separate them, but each target's
        // own match window mustn't reach the other. Compute the max
        // pairwise separation across however many targets the tracker
        // ended up with, so the test doesn't depend on the internal ID
        // numbering or on which candidate became which id.
        let positions: Vec<_> = tracker.get_active_targets().map(|t| t.position).collect();
        assert_eq!(positions.len(), 2, "expected 2 candidate targets pre-dedup");
        let separation = calculate_distance(&positions[0], &positions[1]);
        assert!(
            separation < DUPLICATE_MERGE_DISTANCE_M,
            "test geometry must keep the targets inside the merge ring; \
             separation was {:.1}m, threshold is {:.1}m",
            separation,
            DUPLICATE_MERGE_DISTANCE_M
        );

        // Force a revolution-complete event to trigger the dedup pass.
        tracker.complete_revolution();

        // Both vessels must still be present.
        assert_eq!(
            tracker.active_count(),
            2,
            "two close-by vessels with different COGs must NOT be merged, \
             but {} target(s) remain",
            tracker.active_count()
        );
    }

    /// Feeds a tracker `echoes` sweeps of an echo standing still, then one
    /// 70 m north of it, and returns what it made of that.
    fn hop_after(echoes: u64) -> ProcessResult {
        let mut tracker = TargetTracker::new_merged();
        for sweep in 0..echoes {
            tracker.process_candidate(make_candidate(52.0, 4.0, sweep * 2500));
        }
        let north = 52.0 + 70.0 / METERS_PER_DEGREE_LATITUDE;
        tracker.process_candidate(make_candidate(north, 4.0, echoes * 2500))
    }

    #[test]
    fn a_new_target_may_be_as_fast_as_arpa_max_speed() {
        assert!(matches!(hop_after(2), ProcessResult::Updated(1)));
    }

    #[test]
    fn a_young_target_that_stood_still_does_not_hop_to_the_next_echo() {
        assert!(matches!(hop_after(3), ProcessResult::NewAcquiring(2)));
    }

    #[test]
    fn a_step_back_within_the_echoes_uncertainty_is_no_turn() {
        // A confirmed target making 30 m a sweep east, whose next echo lies
        // 30 m west of the last: a reversal by the course between the two,
        // but each is only good to 25 m.
        let lon_step = 30.0 / meters_per_degree_longitude(&52.0);
        let echo = |i: f64, time: u64, sigma: f64| {
            let mut candidate = make_candidate(52.0, 4.0 + lon_step * i, time);
            candidate.position_covariance = PositionCovariance::isotropic(sigma * sigma);
            candidate
        };
        let mut tracker = TargetTracker::new_merged();
        for i in 0..10u64 {
            tracker.process_candidate(echo(i as f64, i * 3000, 5.0));
        }
        assert!(tracker.get_target(1).unwrap().confirmed);

        let result = tracker.process_candidate(echo(8.0, 30_000, 25.0));
        assert!(matches!(result, ProcessResult::Updated(1)));
    }

    #[test]
    fn turn_rejection_applies_to_mature_tracks() {
        // A long-tracked fast target receives an "update" 180° off its
        // heading. Mature tracks are the ones a navigator is most
        // likely to rely on, so the lifetime turn-rejection guarantee
        // is what protects them from a false association.
        let mut tracker = TargetTracker::new_merged();
        let max_speed_ms = TEST_MAX_SPEED_MS;

        // 10 clean revolutions heading east at ~10 m/s — well past the
        // Tracking promotion threshold.
        let lat = 52.0;
        let start_lon = 4.0;
        let lon_step = 30.0 / meters_per_degree_longitude(&lat);
        for i in 0..10u64 {
            tracker.process_candidate(TargetCandidate {
                time: i * 3000,
                position: GeoPosition::new(lat, start_lon + lon_step * i as f64),
                size_meters: 30.0,
                radar_key: "test".to_string(),
                radar_position: Some(GeoPosition::new(52.0, 4.0)),
                max_target_speed_ms: max_speed_ms,
                position_covariance: TEST_COV,
                source: CandidateSource::GuardZone(1),
                has_doppler: false,
            });
        }
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.status, TargetStatus::Tracking);
        assert!(
            target.update_count >= 9,
            "target must be a mature Tracking track: update_count={}",
            target.update_count
        );

        // Feed a candidate representing a 180° course reversal at the
        // same speed (jumping 30m west of the prior position rather
        // than 30m east). Without the lifetime turn check, the mature
        // track would silently accept this and corrupt itself.
        let last_lon = start_lon + lon_step * 9.0;
        let bogus = TargetCandidate {
            time: 10 * 3000,
            position: GeoPosition::new(lat, last_lon - lon_step),
            size_meters: 30.0,
            radar_key: "test".to_string(),
            radar_position: Some(GeoPosition::new(52.0, 4.0)),
            max_target_speed_ms: max_speed_ms,
            position_covariance: TEST_COV,
            source: CandidateSource::GuardZone(1),
            has_doppler: false,
        };
        // The mature track rejects the bogus update; because the candidate
        // comes from a guard zone, a fresh acquiring target is created
        // instead. Either way the original mature track must NOT have
        // been updated to the reversed position.
        let _ = tracker.process_candidate(bogus);

        // Find the mature track (the one with high update count) and
        // confirm its position is still where the eastbound run left it,
        // not pulled west by the bogus 180° measurement.
        let mature = tracker
            .get_active_targets()
            .max_by_key(|t| t.update_count)
            .unwrap();
        assert!(
            (mature.position.lon() - last_lon).abs() < 1e-9,
            "mature track position must not have been pulled west by the bogus update: \
             got lon={}, expected {}",
            mature.position.lon(),
            last_lon
        );
    }
}
