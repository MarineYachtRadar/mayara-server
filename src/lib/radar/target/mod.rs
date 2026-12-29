//! Target tracking API types and utilities.
//!
//! This module provides the API types for representing tracked targets
//! that are sent to the GUI via Signal K, as well as blob detection for
//! identifying potential targets, and target tracking with IMM filtering.

mod availability;
mod blob;
mod kalman;
mod manager;
mod motion;
mod tracker;

pub use availability::MissingInputs;
pub(crate) use availability::{
    FIRST_UNAVAILABLE, UNAVAILABLE_PREFIX, has_true_heading, target_tracking_descriptions,
};
pub use blob::{BlobDetector, CompletedBlob, MAX_TARGET_SIZE_M, MIN_TARGET_SIZE_M};
pub use manager::{
    BlobMessage, MarpaRequest, SpokeContext, TrackerCommand, TrackerInput, TrackerManager,
};
pub use motion::{ImmMotionModel, MotionModel};
pub use tracker::{
    ActiveTarget, CandidateSource, ProcessResult, TargetCandidate, TargetStatus, TargetTracker,
};

use serde::Serialize;
use utoipa::ToSchema;

use super::{GeoPosition, NM_F64};

// ============================================================================
// Geographic constants and utilities
// ============================================================================

pub const METERS_PER_DEGREE_LATITUDE: f64 = 60. * NM_F64;

/// The length of a degree longitude varies by the latitude,
/// the more north or south you get the shorter it becomes.
/// Since the earth is _nearly_ a sphere, the cosine function
/// is _very_ close.
pub fn meters_per_degree_longitude(lat: &f64) -> f64 {
    METERS_PER_DEGREE_LATITUDE * lat.to_radians().cos()
}

// ============================================================================
// Measurement uncertainty
// ============================================================================

/// Uncertainty of a measured position, as a covariance in the local
/// north/east frame the motion models work in (m²).
///
/// A radar's position error is not a circle. Along the beam the blob centre
/// is known to about a pixel; across it the centre is only known to a
/// fraction of the beam width, which at 5 km is well over a hundred metres.
/// Carrying the two axes separately lets the Kalman filter stop chasing
/// bearing jitter as if it were motion, and lets the tracker gate on the
/// ellipse the radar actually measures.
#[derive(Clone, Copy, Debug)]
pub struct PositionCovariance {
    /// North variance (m²)
    pub nn: f64,
    /// East variance (m²)
    pub ee: f64,
    /// North/east covariance (m²); non-zero off the cardinal bearings
    pub ne: f64,
}

impl PositionCovariance {
    /// Rotate a radial/cross-range variance pair on `bearing_rad` (0 = north)
    /// into the local north/east frame.
    pub fn from_polar(bearing_rad: f64, radial_var: f64, cross_var: f64) -> Self {
        let (sin, cos) = bearing_rad.sin_cos();
        Self {
            nn: radial_var * cos * cos + cross_var * sin * sin,
            ee: radial_var * sin * sin + cross_var * cos * cos,
            ne: (radial_var - cross_var) * sin * cos,
        }
    }

    /// Variance (m²) of this ellipse along `bearing_rad` (0 = north).
    ///
    /// Projecting onto the line of sight and onto its perpendicular
    /// recovers the radial and cross-range errors the radar actually made,
    /// whatever compass direction they ended up pointing.
    pub fn variance_along(&self, bearing_rad: f64) -> f64 {
        let (sin, cos) = bearing_rad.sin_cos();
        self.nn * cos * cos + self.ee * sin * sin + 2.0 * self.ne * sin * cos
    }

    /// Equal uncertainty in every direction, for measurements with no
    /// bearing of their own — a MARPA click, or a test fixture.
    pub const fn isotropic(variance: f64) -> Self {
        Self {
            nn: variance,
            ee: variance,
            ne: 0.0,
        }
    }
}

// ============================================================================
// Signal K API Types for Target Streaming
// ============================================================================

/// Signal K compatible target representation for API/WebSocket streaming
#[derive(Serialize, Clone, Debug, ToSchema)]
#[serde(rename_all = "camelCase")]
#[schema(as = ArpaTarget)]
pub struct ArpaTargetApi {
    /// Target ID (unique within radar)
    pub id: u64,
    /// Current status: "acquiring", "tracking", or "lost".
    ///
    /// A target acquired by hand is reported from the click. Any other
    /// "acquiring" target is reported only while the control
    /// `arpaShowAcquiring` is on, and is a guess: it has no course, speed or CPA,
    /// raises no alarm, and most are withdrawn (a `null` value on the
    /// stream) within seconds without ever being tracked. A client should
    /// draw it differently and announce a target only when it first reports
    /// "tracking".
    pub status: String,
    /// Target position relative to radar
    pub position: TargetPositionApi,
    /// Target motion (course and speed) - omitted if motion not yet known.
    /// Present with zero values for confirmed stationary targets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub motion: Option<TargetMotionApi>,
    /// Collision danger assessment. Present whenever the two vessels
    /// have non-zero relative motion (TCPA may be negative for a
    /// recently-passed CPA); omitted only when relative motion is
    /// undefined or own-ship / target motion is not yet known.
    #[serde(skip_serializing_if = "TargetDangerApi::is_empty")]
    pub danger: TargetDangerApi,
    /// How target was acquired: "auto" or "manual"
    pub acquisition: String,
    /// Guard zone (1 or 2) this target raised an alarm for: the zone that
    /// acquired it, or the last zone it was announced entering. It keeps the
    /// zone after its echo leaves it. Where radars share their targets, only
    /// the radar whose zone it is gets it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_zone: Option<u8>,
    /// The radar whose guard zone `source_zone` is
    #[serde(skip)]
    pub zone_radar: Option<String>,
    /// ISO 8601 timestamp when target was first seen
    pub first_seen: String,
    /// ISO 8601 timestamp when target was last updated
    pub last_seen: String,
}

impl ArpaTargetApi {
    /// This target as `radar` is told of it: guard zones are each radar's
    /// own, so another radar's zone is left out.
    pub fn for_radar(&self, radar: &str) -> ArpaTargetApi {
        let mut target = self.clone();
        if target.zone_radar.as_deref() != Some(radar) {
            target.source_zone = None;
        }
        target
    }

    /// This target with its bearing and distance as from `antenna`. They
    /// stay as they are when the antenna's position is not known.
    pub fn seen_from(mut self, antenna: Option<&GeoPosition>) -> ArpaTargetApi {
        if let (Some(antenna), Some(lat), Some(lon)) =
            (antenna, self.position.latitude, self.position.longitude)
        {
            (self.position.bearing, self.position.distance) =
                bearing_and_distance(antenna, &GeoPosition::new(lat, lon));
        }
        self
    }
}

/// True bearing in radians [0, 2π) and distance in whole metres from
/// `from` to `to`.
pub(crate) fn bearing_and_distance(from: &GeoPosition, to: &GeoPosition) -> (f64, i32) {
    let north = (to.lat() - from.lat()) * METERS_PER_DEGREE_LATITUDE;
    // The short way round, also across the antimeridian
    let lon_difference = (to.lon() - from.lon() + 180.0).rem_euclid(360.0) - 180.0;
    let east = lon_difference * meters_per_degree_longitude(&from.lat());
    let bearing = east.atan2(north);
    let bearing = if bearing < 0.0 {
        bearing + std::f64::consts::TAU
    } else {
        bearing
    };
    (bearing, north.hypot(east) as i32)
}

/// Target position in the API format
#[derive(Serialize, Clone, Debug, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TargetPositionApi {
    /// Bearing from radar in radians true [0, 2π)
    pub bearing: f64,
    /// Distance from radar in meters (rounded to whole meters)
    pub distance: i32,
    /// Latitude if available
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    /// Longitude if available
    #[serde(skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
}

/// Target motion in the API format
#[derive(Serialize, Clone, Debug, ToSchema)]
pub struct TargetMotionApi {
    /// Course over ground in radians true [0, 2π)
    pub course: f64,
    /// Speed in m/s
    pub speed: f64,
}

/// Collision danger assessment in the API format.
///
/// Emitted whenever the two vessels have non-zero relative velocity, so
/// consumers can show the historical CPA of a vessel that has just passed
/// us (negative TCPA) as well as the upcoming CPA of a converging one.
/// Omitted only when relative motion is undefined (both stationary, or
/// motion data not yet available).
#[derive(Serialize, Clone, Debug, ToSchema)]
pub struct TargetDangerApi {
    /// Closest Point of Approach in meters
    pub cpa: f64,
    /// Time to CPA in seconds. Positive = future (closing); negative =
    /// past (already passed). Magnitude is the time interval to/from
    /// the closest point.
    pub tcpa: f64,
    /// True when the target is a close-quarters situation by IMO defaults:
    /// CPA < 0.5 nm (≈926 m) AND TCPA in [0, 6 min]. Historical CPAs
    /// (negative TCPA) never trigger this flag.
    pub is_dangerous: bool,
}

impl TargetDangerApi {
    /// CPA threshold for the danger flag (0.5 nautical miles in metres).
    pub const DANGER_CPA_M: f64 = 0.5 * super::NM_F64;
    /// TCPA threshold for the danger flag (6 minutes in seconds).
    pub const DANGER_TCPA_S: f64 = 6.0 * 60.0;

    pub fn new(cpa: f64, tcpa: f64) -> Self {
        let is_dangerous = cpa < Self::DANGER_CPA_M && (0.0..=Self::DANGER_TCPA_S).contains(&tcpa);
        TargetDangerApi {
            cpa,
            tcpa,
            is_dangerous,
        }
    }

    /// Placeholder for targets whose CPA can't be computed yet — either
    /// the radar has no own-ship position, the target's Kalman filter
    /// hasn't produced a motion estimate, or the relative velocity is
    /// zero. Distinct from `new(0.0, 0.0)` which would otherwise
    /// satisfy the danger thresholds (CPA < 926 m AND 0 ≤ TCPA ≤ 360 s)
    /// and incorrectly flag every motion-less target as dangerous.
    pub fn unknown() -> Self {
        TargetDangerApi {
            cpa: 0.0,
            tcpa: 0.0,
            is_dangerous: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.cpa == 0.0 && self.tcpa == 0.0 && !self.is_dangerous
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two positions either side of the antimeridian are close together.
    #[test]
    fn bearing_and_distance_take_the_short_way_across_the_antimeridian() {
        let west_of_it = GeoPosition::new(0.0, 179.999);
        let east_of_it = GeoPosition::new(0.0, -179.999);

        let (bearing, distance) = bearing_and_distance(&west_of_it, &east_of_it);
        assert!((bearing - std::f64::consts::FRAC_PI_2).abs() < 1e-6);
        assert!((221..=223).contains(&distance), "{distance}");

        let (bearing, distance) = bearing_and_distance(&east_of_it, &west_of_it);
        assert!((bearing - 3.0 * std::f64::consts::FRAC_PI_2).abs() < 1e-6);
        assert!((221..=223).contains(&distance), "{distance}");
    }

    #[test]
    fn target_danger_api_flags_imminent_close_pass() {
        // 200m CPA in 3 minutes is a close-quarters IMO situation.
        let d = TargetDangerApi::new(200.0, 180.0);
        assert!(d.is_dangerous);
    }

    #[test]
    fn target_danger_api_does_not_flag_distant_cpa() {
        // 2000m at 3 min is well outside the 0.5 nm threshold.
        let d = TargetDangerApi::new(2000.0, 180.0);
        assert!(!d.is_dangerous);
    }

    #[test]
    fn target_danger_api_does_not_flag_far_future() {
        // 200m CPA but 10 min away — outside the 6 min IMO window.
        let d = TargetDangerApi::new(200.0, 600.0);
        assert!(!d.is_dangerous);
    }

    #[test]
    fn target_danger_api_does_not_flag_historical_cpa() {
        // Close CPA but TCPA is in the past — already passed, not a
        // future close-quarters situation.
        let d = TargetDangerApi::new(50.0, -30.0);
        assert!(!d.is_dangerous);
    }

    #[test]
    fn target_danger_api_unknown_is_not_dangerous() {
        // Targets without motion data must NOT be flagged as dangerous.
        // new(0.0, 0.0) would otherwise satisfy both threshold checks
        // (cpa < 926m AND tcpa in [0, 360s]) and incorrectly fire.
        let d = TargetDangerApi::unknown();
        assert!(!d.is_dangerous);
        assert!(d.is_empty());
    }
}
