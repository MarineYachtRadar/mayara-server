//! Target tracker manager.
//!
//! Manages target trackers based on merge mode (single shared tracker vs per-radar trackers).

use std::collections::{BTreeSet, HashMap};
use std::f64::consts::TAU;
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, mpsc};

use super::availability::MissingInputs;
use super::blob::CompletedBlob;
use super::tracker::{
    CandidateSource, ProcessResult, TargetCandidate, TargetStatus, TargetTracker,
    calculate_distance,
};
use super::{
    ArpaTargetApi, PositionCovariance, TargetDangerApi, TargetMotionApi, TargetPositionApi,
};
use crate::radar::fixed_echoes::{HeldSpot, HeldSpots};
use crate::radar::{GeoPosition, KN_TO_MS};
use crate::stream::{NotificationMethod, NotificationState, NotificationValue, SignalKDelta};

/// How long the radar driving the merged revolution clock may stay silent
/// before another radar is allowed to take it over. Long enough that a
/// slow antenna between sweeps is never mistaken for a departed radar.
const MERGED_CLOCK_TAKEOVER: Duration = Duration::from_secs(30);

/// How long after its last echo a radar still counts as sweeping when the
/// radars that share a tracker divide the water between them, by the echoes'
/// own clock. Four revolutions of a 24 rpm antenna: a radar that goes to
/// standby hands its water to the others that soon.
const COVERAGE_FRESH_MS: u64 = 10_000;

/// The outer share of a radar's picture that it leaves to a radar that sees
/// farther. An echo at the edge of a picture is cut off there, which moves
/// its mean inward; the other radar sees it whole.
const COVERAGE_EDGE_MARGIN: f64 = 0.05;

/// What a radar that shares a tracker was last seen to cover
/// How long a radar's antenna position holds for telling its clients of
/// targets after it last sent one.
const ANTENNA_FRESH: Duration = Duration::from_secs(10);

struct Coverage {
    /// Where its antenna was
    position: GeoPosition,
    /// How far its picture reaches, in metres
    reach_m: f64,
    /// The time of its last echo
    time: u64,
    /// Whether it acquires by Doppler
    doppler_auto_track: bool,
}

impl Coverage {
    /// Whether `position` lies in the part of the picture this radar keeps
    /// when a radar that sees farther is there to take the rest.
    fn keeps(&self, position: &GeoPosition) -> bool {
        calculate_distance(&self.position, position) < self.reach_m * (1.0 - COVERAGE_EDGE_MARGIN)
    }

    /// Whether `position` lies in the picture at all.
    fn reaches(&self, position: &GeoPosition) -> bool {
        calculate_distance(&self.position, position) < self.reach_m
    }
}

/// Position variance (m²) of a manually acquired target. 1250 m² in each
/// axis is a ~100 m uncertainty, which is about how well a user can place a
/// click on a PPI.
const MARPA_CLICK_VARIANCE: f64 = 1250.0;

/// Guard zones a radar carries, numbered 1..=GUARD_ZONE_COUNT on the wire.
/// Zone 0 is reserved for manual MARPA acquisition and never alarms.
pub(super) const GUARD_ZONE_COUNT: u8 = 2;

/// Index into a per-radar alarm array for a wire zone number, or `None`
/// when the number is outside the guard zones (manual MARPA, or a value
/// a brand backend should never produce).
fn guard_zone_index(zone: u8) -> Option<usize> {
    (1..=GUARD_ZONE_COUNT)
        .contains(&zone)
        .then(|| (zone - 1) as usize)
}

/// Context from the spoke that produced a blob
#[derive(Clone, Debug)]
pub struct SpokeContext {
    /// Timestamp (millis since epoch)
    pub time: u64,
    /// Range in meters
    pub range: u32,
    /// True bearing in spokes (None if no heading available)
    pub bearing: Option<u16>,
    /// Radar latitude
    pub lat: Option<f64>,
    /// Radar longitude
    pub lon: Option<f64>,
    /// Spokes per revolution
    pub spokes_per_revolution: u16,
    /// Spoke data length (pixels)
    pub spoke_len: usize,
    /// Head-relative angle in spokes
    pub angle: u16,
    /// Maximum target speed in m/s (from ArpaDetectMaxSpeed: 0=25kn, 1=40kn, 2=50kn)
    pub max_target_speed_ms: f64,
    /// Whether DopplerAutoTrack is enabled (track approaching and receding
    /// Doppler targets everywhere)
    pub doppler_auto_track: bool,
    /// Whether clients are told of targets still being acquired (the
    /// control "Show acquiring targets")
    pub show_acquiring: bool,
    /// Whether the radar is shore-based, with no own ship around it
    pub stationary: bool,
}

impl SpokeContext {
    /// Get max target speed based on ArpaDetectMaxSpeed setting
    pub fn max_speed_from_mode(mode: i32) -> f64 {
        match mode {
            0 => 25.0 * KN_TO_MS, // Normal
            1 => 40.0 * KN_TO_MS, // Medium
            _ => 50.0 * KN_TO_MS, // Fast
        }
    }
}

/// Message sent from radar to tracker
pub struct BlobMessage {
    pub radar_key: String,
    pub blob: CompletedBlob,
    pub context: SpokeContext,
}

/// What a radar feeds the tracker manager.
pub enum TrackerInput {
    /// A blob the detector completed on this radar.
    Blob(BlobMessage),
    /// The radar's antenna finished a revolution. Drives every
    /// revolution-based timeout, so it is sent from the spoke stream and
    /// arrives whether or not the sweep produced any echoes.
    Revolution {
        radar_key: String,
        radar_position: Option<GeoPosition>,
        /// What the revolution lacked for tracking.
        missing: MissingInputs,
        /// Whether a guard zone or Doppler auto-track asks this radar for
        /// targets.
        tracking_requested: bool,
        /// The radar's "Show acquiring targets" control.
        show_acquiring: bool,
        /// Where to tell the radar which water its targets hold.
        held_spots: HeldSpots,
    },
    /// What a radar that is not sweeping lacks for tracking, rechecked while
    /// no revolution does it. Unlike `Revolution` it leaves the revolution
    /// clock alone: a radar in standby must not age its targets.
    Inputs {
        radar_key: String,
        missing: MissingInputs,
        tracking_requested: bool,
        /// The radar's "Show acquiring targets" control. A radar in
        /// standby sends no echoes to carry it.
        show_acquiring: bool,
    },
}

/// MARPA (Manual Radar Plotting Aid) request from user click
#[derive(Clone, Debug)]
pub struct MarpaRequest {
    /// Radar key
    pub radar_key: String,
    /// Target position
    pub position: GeoPosition,
    /// Radar position (for computing bearing/distance in API)
    pub radar_position: Option<GeoPosition>,
    /// Timestamp (millis since epoch)
    pub time: u64,
    /// Estimated size in meters (default ~30m for ship)
    pub size_meters: f64,
}

/// Command sent to the tracker manager
#[derive(Debug)]
pub enum TrackerCommand {
    /// MARPA request from user click; answered with the new target's id
    Marpa {
        request: MarpaRequest,
        response_tx: tokio::sync::oneshot::Sender<u64>,
    },
    /// Delete a target by ID
    DeleteTarget { radar_key: String, target_id: u64 },
    /// Clear all targets for a radar
    ClearTargets { radar_key: String },
    /// Get all targets for a radar (or all radars if radar_key is None)
    GetTargets {
        radar_key: Option<String>,
        radar_position: Option<GeoPosition>,
        response_tx: tokio::sync::oneshot::Sender<Vec<ArpaTargetApi>>,
    },
}

/// Manages target trackers for all radars
pub struct TrackerManager {
    /// Per-radar trackers (when merge_mode = false)
    per_radar_trackers: HashMap<String, TargetTracker>,
    /// Shared tracker (when merge_mode = true)
    shared_tracker: Option<TargetTracker>,
    /// Whether targets are merged across radars
    merge_mode: bool,
    /// Radar indices for per-radar ID generation
    radar_indices: HashMap<String, usize>,
    /// Next radar index
    next_radar_index: usize,
    /// Broadcast sender for GUI updates
    sk_client_tx: broadcast::Sender<SignalKDelta>,
    /// Command receiver for MARPA requests and control changes
    command_rx: mpsc::Receiver<TrackerCommand>,
    /// Which radar drives the shared tracker's revolution clock in merged
    /// mode, and when it last did. Unused when `merge_mode` is false.
    merged_clock: Option<(String, Instant)>,
    /// Whether `notifications.radar.<key>.guardZone.<n>` currently stands
    /// raised, per (radar_key, [`guard_zone_index`]).
    ///
    /// The alarm means "a target acquired in this zone, or tracked into
    /// it, is still being tracked", not "a target is inside the zone right
    /// now": a target carries the zone it was acquired in or entered for
    /// life, so one that wanders out keeps the alarm up until it is lost or
    /// deleted. That mirrors the GUI's audible alert, which is likewise
    /// driven by acquisition.
    guard_zone_alarm: HashMap<String, [bool; GUARD_ZONE_COUNT as usize]>,
    /// What each radar's last revolution lacked for tracking.
    missing_inputs: HashMap<String, MissingInputs>,
    /// What each radar's "Show acquiring targets" control last said
    show_acquiring: HashMap<String, bool>,
    /// The radars that feed the shared tracker. Its targets belong to all
    /// of them alike, so each target is reported under every one.
    merged_radars: BTreeSet<String>,
    /// What each of those radars covers; see [`Self::leaves_echo_to`].
    coverage: HashMap<String, Coverage>,
    /// Where each radar's antenna last was, and when it said so; see
    /// [`Self::antenna_of`].
    antennas: HashMap<String, (GeoPosition, Instant)>,
}

impl TrackerManager {
    /// Create a new tracker manager, returns (manager, command_tx)
    pub fn new(
        merge_mode: bool,
        sk_client_tx: broadcast::Sender<SignalKDelta>,
    ) -> (Self, mpsc::Sender<TrackerCommand>) {
        let (command_tx, command_rx) = mpsc::channel(32);

        let manager = TrackerManager {
            per_radar_trackers: HashMap::new(),
            shared_tracker: if merge_mode {
                Some(TargetTracker::new_merged())
            } else {
                None
            },
            merge_mode,
            radar_indices: HashMap::new(),
            next_radar_index: 1,
            sk_client_tx,
            command_rx,
            merged_clock: None,
            guard_zone_alarm: HashMap::new(),
            missing_inputs: HashMap::new(),
            show_acquiring: HashMap::new(),
            merged_radars: BTreeSet::new(),
            coverage: HashMap::new(),
            antennas: HashMap::new(),
        };

        (manager, command_tx)
    }

    /// Raise `notifications.radar.<key>.guardZone.<zone>` for a target that
    /// has just been confirmed inside the zone, or a tracked one that has
    /// just entered it. Fired per target rather than only on the first one,
    /// so a second vessel entering an already alarming zone is still
    /// announced.
    fn raise_guard_zone_alarm(&mut self, radar_key: &str, zone: u8, target_id: u64, what: &str) {
        let Some(idx) = guard_zone_index(zone) else {
            return;
        };
        let tracker = if self.merge_mode {
            self.shared_tracker.as_mut()
        } else {
            self.per_radar_trackers.get_mut(radar_key)
        };
        if let Some(target) = tracker.and_then(|t| t.get_target_mut(target_id)) {
            target.zone_radar = Some(radar_key.to_string());
            target.zone_announced = true;
        }
        self.guard_zone_alarm
            .entry(radar_key.to_string())
            .or_insert([false; GUARD_ZONE_COUNT as usize])[idx] = true;
        self.emit_guard_zone_notification(
            radar_key,
            zone,
            NotificationState::Alert,
            format!(
                "Radar {} guard zone {}: target {} {}",
                radar_key, zone, target_id, what
            ),
        );
    }

    /// Clear the alarm for every zone that no longer holds a target.
    /// Occupancy is recomputed from tracker state rather than tallied
    /// from enter/leave events, so the Lost timeout, an explicit target
    /// delete and a radar-wide clear all release the alarm identically.
    fn refresh_guard_zone_alarms(&mut self) {
        let mut occupied: HashMap<&str, [bool; GUARD_ZONE_COUNT as usize]> = HashMap::new();
        let trackers: Vec<&TargetTracker> = if self.merge_mode {
            self.shared_tracker.iter().collect()
        } else {
            self.per_radar_trackers.values().collect()
        };
        for target in trackers.iter().flat_map(|t| t.get_active_targets()) {
            if target.status == TargetStatus::Lost || !target.may_alarm() {
                continue;
            }
            if let Some(idx) = target.source_zone.and_then(guard_zone_index) {
                let radar_key = target.zone_owner();
                occupied
                    .entry(radar_key)
                    .or_insert([false; GUARD_ZONE_COUNT as usize])[idx] = true;
            }
        }

        let mut cleared = Vec::new();
        for (radar_key, alarms) in self.guard_zone_alarm.iter_mut() {
            let occupancy = occupied
                .get(radar_key.as_str())
                .copied()
                .unwrap_or([false; GUARD_ZONE_COUNT as usize]);
            for (idx, alarm) in alarms.iter_mut().enumerate() {
                if *alarm && !occupancy[idx] {
                    *alarm = false;
                    cleared.push((radar_key.clone(), idx as u8 + 1));
                }
            }
        }

        for (radar_key, zone) in cleared {
            self.emit_guard_zone_notification(
                &radar_key,
                zone,
                NotificationState::Normal,
                format!("Radar {} guard zone {}: clear", radar_key, zone),
            );
        }
    }

    fn emit_guard_zone_notification(
        &self,
        radar_key: &str,
        zone: u8,
        state: NotificationState,
        message: String,
    ) {
        let path = format!("notifications.radar.{}.guardZone.{}", radar_key, zone);
        let method = match state {
            NotificationState::Normal => Vec::new(),
            _ => vec![NotificationMethod::Visual, NotificationMethod::Sound],
        };
        self.emit_notification(&path, state, method, message);
    }

    fn handle_input(&mut self, input: TrackerInput) {
        match input {
            TrackerInput::Blob(msg) => self.process_blob(msg),
            TrackerInput::Revolution {
                radar_key,
                radar_position,
                missing,
                tracking_requested,
                show_acquiring,
                held_spots,
            } => {
                self.follow_show_acquiring(&radar_key, show_acquiring);
                self.report_inputs(&radar_key, missing, tracking_requested);
                self.process_revolution(&radar_key, radar_position);
                held_spots.set(self.held_spots(&radar_key, radar_position));
            }
            TrackerInput::Inputs {
                radar_key,
                missing,
                tracking_requested,
                show_acquiring,
            } => {
                self.join_merged_tracker(&radar_key);
                self.follow_show_acquiring(&radar_key, show_acquiring);
                self.report_inputs(&radar_key, missing, tracking_requested);
            }
        }
    }

    /// Report what `radar_key` lacks, but only while tracking is in use: a
    /// guard zone or Doppler auto-track asks for targets, or it holds one.
    fn report_inputs(&mut self, radar_key: &str, missing: MissingInputs, tracking_requested: bool) {
        let in_use = tracking_requested || self.has_targets(radar_key);
        let missing = if in_use {
            missing
        } else {
            MissingInputs::default()
        };
        self.report_missing_inputs(radar_key, missing);
    }

    /// Whether the tracker `radar_key` feeds holds any target, a manually
    /// acquired one included.
    fn has_targets(&self, radar_key: &str) -> bool {
        let tracker = if self.merge_mode {
            self.shared_tracker.as_ref()
        } else {
            self.per_radar_trackers.get(radar_key)
        };
        tracker.is_some_and(|t| t.get_active_targets().next().is_some())
    }

    /// Tell the user whether `radar_key` can track targets, and if not, what
    /// it lacks. The caller passes nothing missing while tracking is not in
    /// use, so a radar used only for its picture never warns. Sent every
    /// revolution while something is missing, so a client that connects or
    /// switches radar later learns of it too; the all-clear is sent once,
    /// when the inputs come back or tracking stops being used.
    fn report_missing_inputs(&mut self, radar_key: &str, missing: MissingInputs) {
        let previous = self
            .missing_inputs
            .insert(radar_key.to_string(), missing)
            .unwrap_or_default();
        let path = format!("notifications.radar.{}.targetTracking", radar_key);
        if let Some((state, method, message)) = missing.notification(radar_key) {
            self.emit_notification(&path, state, method, message);
        } else if !previous.is_empty() {
            self.emit_notification(
                &path,
                NotificationState::Normal,
                Vec::new(),
                format!("Radar {}: target tracking available", radar_key),
            );
        }
    }

    fn emit_notification(
        &self,
        path: &str,
        state: NotificationState,
        method: Vec<NotificationMethod>,
        message: String,
    ) {
        let value = NotificationValue {
            state,
            method,
            message,
        };
        let mut delta = SignalKDelta::new();
        delta.add_notification_update(path, value, "mayara");
        if let Err(e) = self.sk_client_tx.send(delta) {
            log::trace!("Failed to broadcast notification {}: {}", path, e);
        }
    }

    /// Get or create tracker for a radar
    fn get_or_create_tracker(&mut self, radar_key: &str) -> &mut TargetTracker {
        if self.merge_mode {
            if let Some(ref mut tracker) = self.shared_tracker {
                return tracker;
            }
            // Should not happen, but create if missing
            self.shared_tracker = Some(TargetTracker::new_merged());
            self.shared_tracker.as_mut().unwrap()
        } else {
            // Per-radar mode
            if !self.per_radar_trackers.contains_key(radar_key) {
                let index = self.get_radar_index(radar_key);
                let tracker = TargetTracker::new_per_radar(index);
                self.per_radar_trackers
                    .insert(radar_key.to_string(), tracker);
            }
            self.per_radar_trackers.get_mut(radar_key).unwrap()
        }
    }

    /// Get radar index (for per-radar ID generation)
    fn get_radar_index(&mut self, radar_key: &str) -> usize {
        if let Some(&index) = self.radar_indices.get(radar_key) {
            index
        } else {
            let index = self.next_radar_index;
            self.next_radar_index += 1;
            self.radar_indices.insert(radar_key.to_string(), index);
            log::info!("Assigned radar {} index {}", radar_key, index);
            index
        }
    }

    /// Note that `radar_key` feeds the shared tracker, if there is one.
    fn join_merged_tracker(&mut self, radar_key: &str) {
        if self.merge_mode && !self.merged_radars.contains(radar_key) {
            self.merged_radars.insert(radar_key.to_string());
        }
    }

    /// Tell clients of targets: `Some` as each now is, `None` when it is
    /// gone. A radar with its own tracker reports its targets under its own
    /// path. A shared tracker's targets belong to every radar that feeds
    /// it, and a client watches one radar's path: so each is reported, and
    /// taken away again, under all of them.
    /// Remember where `radar_key`'s antenna is.
    fn note_antenna(&mut self, radar_key: &str, position: Option<GeoPosition>) {
        if self.merge_mode
            && let Some(position) = position
        {
            self.antennas
                .insert(radar_key.to_string(), (position, Instant::now()));
        }
    }

    /// Where `radar_key`'s antenna is, if it said so within
    /// [`ANTENNA_FRESH`]. A radar in standby says nothing while the vessel
    /// moves on, and its last position is then farther off than another
    /// antenna on the same vessel.
    fn antenna_of(&self, radar_key: &str) -> Option<&GeoPosition> {
        self.antennas
            .get(radar_key)
            .filter(|(_, at)| at.elapsed() < ANTENNA_FRESH)
            .map(|(position, _)| position)
    }

    fn send_targets(&self, radar_key: &str, targets: Vec<(u64, Option<ArpaTargetApi>)>) {
        if targets.is_empty() {
            return;
        }
        let own = [radar_key];
        let radars: Vec<&str> = if self.merge_mode {
            self.merged_radars
                .iter()
                .map(String::as_str)
                .chain(
                    own.into_iter()
                        .filter(|key| !self.merged_radars.contains(*key)),
                )
                .collect()
        } else {
            own.to_vec()
        };
        let mut delta = SignalKDelta::new();
        for radar in radars.iter().filter(|key| !key.is_empty()) {
            for (id, target) in &targets {
                let target = match target {
                    Some(target) if self.merge_mode => {
                        // Bearing and distance are from each radar's own
                        // antenna; one that is silent gets the reporter's.
                        Some(target.for_radar(radar).seen_from(self.antenna_of(radar)))
                    }
                    other => other.clone(),
                };
                delta.add_target_update(radar, *id, target);
            }
        }
        if let Err(e) = self.sk_client_tx.send(delta) {
            log::trace!("Failed to broadcast targets of {radar_key}: {e}");
        }
    }

    /// Follow a radar's "Show acquiring targets" control. Radars that share
    /// a tracker show acquiring targets when any of them asks for it. When
    /// it is turned off, clients are told to forget the acquiring targets
    /// they had been shown; when it is turned on, they are told at once of
    /// those there are, as a radar in standby has no revolution to do it.
    fn follow_show_acquiring(&mut self, radar_key: &str, show: bool) {
        if self.show_acquiring.get(radar_key) == Some(&show) {
            return;
        }
        self.show_acquiring.insert(radar_key.to_string(), show);
        let show = if self.merge_mode {
            self.show_acquiring.values().any(|show| *show)
        } else {
            show
        };
        let tracker = self.get_or_create_tracker(radar_key);
        if tracker.shows_acquiring() == show {
            return;
        }
        let withdrawn = tracker.set_show_acquiring(show);
        let now_shown: Vec<(u64, Option<ArpaTargetApi>)> = tracker
            .get_active_targets()
            .filter(|target| show && target.is_shown() && !target.may_alarm())
            .map(|target| {
                let api = active_target_to_api(target, target.last_radar_position.as_ref());
                (target.id, Some(api))
            })
            .collect();
        for (target_id, last_radar_key) in withdrawn {
            self.broadcast_deletion(target_id, &last_radar_key);
        }
        self.send_targets(radar_key, now_shown);
    }

    /// The radar that an echo of `radar_key` at `position` is left to, if
    /// any, when radars share a tracker.
    ///
    /// Two radars that see the same water, as the two ranges of one antenna
    /// do, would each give a target an echo per sweep: the target would be
    /// confirmed in half the sweeps, and the rule that a target takes one
    /// echo a sweep, which holds per radar, would let a second echo beside a
    /// vessel through from the other radar. So the water is divided: the
    /// radar with the shorter reach, which has the finer picture, keeps what
    /// it covers but for its outer edge, and a radar that reaches farther
    /// takes the rest. A radar that has sent no echo for
    /// [`COVERAGE_FRESH_MS`] covers nothing.
    ///
    /// An echo is never left to a radar that would not acquire it: one in a
    /// guard zone of its own radar, as zones are each radar's own, or one
    /// marked by Doppler when only its own radar acquires by Doppler. There
    /// both radars still update the target.
    fn leaves_echo_to(
        &self,
        radar_key: &str,
        position: &GeoPosition,
        source: CandidateSource,
    ) -> Option<&str> {
        let own = self.coverage.get(radar_key)?;
        if matches!(
            source,
            CandidateSource::GuardZone(_) | CandidateSource::OwnShip
        ) {
            return None;
        }
        self.coverage
            .iter()
            .filter(|(key, other)| {
                key.as_str() != radar_key && own.time.abs_diff(other.time) < COVERAGE_FRESH_MS
            })
            .filter(|(_, other)| source != CandidateSource::Doppler || other.doppler_auto_track)
            .find(|(key, other)| {
                let finer = (other.reach_m, key.as_str()) < (own.reach_m, radar_key);
                if finer {
                    other.keeps(position)
                } else {
                    !own.keeps(position) && other.reaches(position)
                }
            })
            .map(|(key, _)| key.as_str())
    }

    /// Process a blob message
    pub fn process_blob(&mut self, msg: BlobMessage) {
        self.join_merged_tracker(&msg.radar_key);
        self.follow_show_acquiring(&msg.radar_key, msg.context.show_acquiring);
        let ctx = &msg.context;

        // Convert blob to geo position
        let Some(position) = blob_to_position(&msg.blob, ctx) else {
            log::trace!("Cannot convert blob to position (missing lat/lon/bearing)");
            return;
        };

        // Radar position for API conversion
        let radar_position = match (ctx.lat, ctx.lon) {
            (Some(lat), Some(lon)) => Some(GeoPosition::new(lat, lon)),
            _ => None,
        };
        self.note_antenna(&msg.radar_key, radar_position);

        // Determine candidate source: an echo that may be own ship's takes
        // priority, then guard zone, then Doppler auto-track of anything
        // approaching or receding, then Anywhere (matches existing targets
        // only, no new acquisition).
        let near_own_ship = !ctx.stationary
            && blob_to_polar(&msg.blob, ctx).is_some_and(|(_, d)| d < OWN_SHIP_ECHO_M);
        let source = if near_own_ship {
            CandidateSource::OwnShip
        } else if let Some(&zone_id) = msg.blob.in_guard_zones.first() {
            CandidateSource::GuardZone(zone_id)
        } else if msg.blob.has_doppler && msg.context.doppler_auto_track {
            CandidateSource::Doppler
        } else {
            CandidateSource::Anywhere
        };

        if self.merge_mode
            && let Some(radar_position) = radar_position
        {
            self.coverage.insert(
                msg.radar_key.clone(),
                Coverage {
                    position: radar_position,
                    reach_m: f64::from(ctx.range),
                    time: ctx.time,
                    doppler_auto_track: ctx.doppler_auto_track,
                },
            );
            if let Some(other) = self.leaves_echo_to(&msg.radar_key, &position, source) {
                log::trace!(
                    "{}: echo at ({:.6}, {:.6}) left to {}",
                    msg.radar_key,
                    position.lat(),
                    position.lon(),
                    other
                );
                return;
            }
        }

        // Create target candidate
        let candidate = TargetCandidate {
            time: ctx.time,
            position,
            size_meters: msg.blob.size_meters,
            radar_key: msg.radar_key.clone(),
            radar_position,
            max_target_speed_ms: ctx.max_target_speed_ms,
            position_covariance: blob_to_covariance(&msg.blob, ctx),
            source,
            has_doppler: msg.blob.has_doppler,
        };

        // Get tracker and process
        let tracker = self.get_or_create_tracker(&msg.radar_key);

        let result = tracker.process_candidate(candidate);

        log::debug!(
            "Processing blob: pos=({:.6}, {:.6}), angle={}, source={:?}, size={:.1}m -> {:?}",
            position.lat(),
            position.lon(),
            ctx.angle,
            source,
            msg.blob.size_meters,
            result
        );

        // Only broadcast immediately when a target is first promoted to tracking.
        // All other updates are batched and sent once per revolution to avoid flooding.
        let mut promoted_in_zone = None;
        let mut promoted = None;
        if let ProcessResult::Promoted(target_id) = result
            && let Some(target) = tracker.get_target_mut(target_id)
        {
            // A target acquired in a guard zone only alarms if the echo that
            // confirmed it is still in that zone. A track that drifted out
            // while it was collecting its updates is not an intrusion, and
            // one that promotes elsewhere entirely was never the same
            // object. Dropping `source_zone` rather than only skipping the
            // alarm also keeps the zone from counting as occupied in
            // `refresh_guard_zone_alarms`, which would pin another target's
            // alarm up for the rest of this track's life.
            //
            // A manual target can enter a zone, and alarm, before it has the
            // updates to promote; its promotion is then no second alarm.
            let already_announced = target.zone_announced;
            promoted_in_zone = target
                .source_zone
                .filter(|zone| !already_announced && msg.blob.in_guard_zones.contains(zone))
                .map(|zone| (target_id, zone));
            if promoted_in_zone.is_none()
                && !already_announced
                && let Some(zone) = target.source_zone.take()
            {
                log::info!(
                    "Target {} promoted outside guard zone {}; not alarming",
                    target_id,
                    zone
                );
            }
            // The zone is the confirming radar's own, which the alarm below
            // is raised for; the report must already say so.
            if promoted_in_zone.is_some() {
                target.zone_radar = Some(msg.radar_key.clone());
            }
            promoted = Some((
                target_id,
                active_target_to_api(target, radar_position.as_ref()),
            ));
        }
        if let Some((target_id, target_api)) = promoted {
            self.send_targets(&msg.radar_key, vec![(target_id, Some(target_api))]);
        }

        // Alarm on promotion rather than on first acquisition: a target
        // that never survives long enough to be reported to clients is
        // clutter, not an intrusion.
        if let Some((target_id, zone)) = promoted_in_zone {
            self.raise_guard_zone_alarm(&msg.radar_key, zone, target_id, "acquired");
        }

        if let ProcessResult::Updated(target_id) | ProcessResult::Promoted(target_id) = result {
            self.alarm_on_zone_entry(&msg.radar_key, target_id, &msg.blob.in_guard_zones);
        }
    }

    /// Alarm for a tracked target whose echo now lies in a guard zone it was
    /// not acquired in: one the user acquired by hand, one Doppler picked up
    /// outside the zones, or one that was confirmed outside and drives in
    /// later. Its zone is recorded, so it alarms once and holds the zone
    /// occupied like a target acquired there; a target that already holds a
    /// zone does not alarm another. A target that went Lost, and so let its
    /// zone's alarm clear, alarms again when it is found in that zone.
    ///
    /// A manual target whose first echo lies in a zone was clicked there, so
    /// the user already knows about it: it does not alarm for that zone until
    /// its echo has left it and enters it again. Every radar has its own
    /// zones, so this holds only for the zones of the radar it was clicked
    /// on; another radar of a merged set alarms for its zones as usual.
    fn alarm_on_zone_entry(&mut self, radar_key: &str, target_id: u64, in_zones: &[u8]) {
        let tracker = if self.merge_mode {
            self.shared_tracker.as_mut()
        } else {
            self.per_radar_trackers.get_mut(radar_key)
        };
        let Some(target) = tracker.and_then(|t| t.get_target_mut(target_id)) else {
            return;
        };
        let clicked_here = target.click_radar.as_deref() == Some(radar_key);
        if clicked_here {
            if target.awaiting_click_echo {
                target.awaiting_click_echo = false;
                for idx in in_zones.iter().filter_map(|&z| guard_zone_index(z)) {
                    target.clicked_in_zones[idx] = true;
                }
            } else {
                // A zone the echo has left is no longer one it was clicked in.
                for (idx, clicked) in target.clicked_in_zones.iter_mut().enumerate() {
                    *clicked &= in_zones.iter().any(|&z| guard_zone_index(z) == Some(idx));
                }
            }
        }
        // Overlapping zones report every zone the echo lies in; the one the
        // target already holds decides whether this is a return to it.
        let unclicked = |z: &u8| {
            guard_zone_index(*z).is_some_and(|idx| !(clicked_here && target.clicked_in_zones[idx]))
        };
        let entered = target
            .source_zone
            .filter(|own| in_zones.contains(own) && unclicked(own))
            .or_else(|| in_zones.iter().copied().find(|z| unclicked(z)));
        let Some(zone) = entered else {
            return;
        };
        let entered = match target.source_zone {
            None => true,
            Some(own) => own == zone && !target.zone_announced,
        };
        if !target.may_alarm() || !entered {
            return;
        }
        target.source_zone = Some(zone);
        self.raise_guard_zone_alarm(radar_key, zone, target_id, "entered");
    }

    /// Advance a radar's revolution clock and ship the batched target update.
    ///
    /// Driven by the antenna rather than by blob arrivals, so the lost and
    /// delete timeouts, deduplication and the per-revolution broadcast all
    /// keep running through a sweep that produced no echoes at all.
    pub fn process_revolution(&mut self, radar_key: &str, radar_position: Option<GeoPosition>) {
        self.join_merged_tracker(radar_key);
        self.note_antenna(radar_key, radar_position);
        if self.merge_mode && !self.drives_merged_clock(radar_key) {
            return;
        }
        let gone = self.get_or_create_tracker(radar_key).complete_revolution();
        for (target_id, last_radar_key) in gone {
            self.broadcast_deletion(target_id, &last_radar_key);
        }
        // Every timeout counts revolutions, so this is when one can expire.
        self.check_all_timeouts();
        self.broadcast_all_targets(radar_key, radar_position.as_ref());
    }

    /// The water held by the targets `radar_key` tracks, seen from
    /// `radar_position`.
    fn held_spots(&self, radar_key: &str, radar_position: Option<GeoPosition>) -> Vec<HeldSpot> {
        let tracker = if self.merge_mode {
            self.shared_tracker.as_ref()
        } else {
            self.per_radar_trackers.get(radar_key)
        };
        let (Some(tracker), Some(radar_position)) = (tracker, radar_position) else {
            return Vec::new();
        };
        tracker
            .get_active_targets()
            .filter_map(|target| target.held_spot(&radar_position))
            .collect()
    }

    /// Whether `radar_key` may advance the shared tracker's clock.
    ///
    /// In merged mode every radar feeds one tracker, so only one of them
    /// can drive its revolutions — a dual-range antenna reporting twice per
    /// turn would otherwise halve every timeout. The first radar to report
    /// takes the clock and keeps it until it falls silent.
    fn drives_merged_clock(&mut self, radar_key: &str) -> bool {
        let now = Instant::now();
        match self.merged_clock {
            Some((ref owner, ref mut last)) if owner == radar_key => {
                *last = now;
                true
            }
            Some((_, last)) if now.duration_since(last) < MERGED_CLOCK_TAKEOVER => false,
            _ => {
                log::debug!("Radar {} now drives the merged revolution clock", radar_key);
                self.merged_clock = Some((radar_key.to_string(), now));
                true
            }
        }
    }

    /// The active targets of `radar_key` as API objects, or of every radar
    /// when it is `None`. Merged targets belong to every radar alike.
    pub fn get_targets_api(
        &self,
        radar_key: Option<&str>,
        radar_position: Option<GeoPosition>,
    ) -> Vec<ArpaTargetApi> {
        let trackers: Vec<&TargetTracker> = if self.merge_mode {
            self.shared_tracker.iter().collect()
        } else {
            self.per_radar_trackers
                .iter()
                .filter(|(key, _)| radar_key.is_none_or(|wanted| wanted == key.as_str()))
                .map(|(_, tracker)| tracker)
                .collect()
        };
        trackers
            .into_iter()
            .flat_map(|tracker| tracker.get_active_targets())
            .filter(|target| target.is_shown())
            .map(|target| active_target_to_api(target, radar_position.as_ref()))
            .map(|target| match radar_key {
                Some(radar) if self.merge_mode => target.for_radar(radar),
                _ => target,
            })
            .collect()
    }

    /// Process a MARPA request (manual target acquisition from user click)
    /// MARPA targets are immediately added as active (no acquisition phase needed)
    pub fn process_marpa(&mut self, request: MarpaRequest) -> u64 {
        self.join_merged_tracker(&request.radar_key);
        self.note_antenna(&request.radar_key, request.radar_position);
        log::info!(
            "MARPA acquisition at ({:.6}, {:.6}) for radar {}",
            request.position.lat(),
            request.position.lon(),
            request.radar_key
        );

        // Create a candidate with default max speed (fast mode - 50 knots)
        // MARPA uses GuardZone(0) to indicate manual acquisition
        let candidate = TargetCandidate {
            time: request.time,
            position: request.position,
            size_meters: request.size_meters,
            radar_key: request.radar_key.clone(),
            radar_position: request.radar_position,
            max_target_speed_ms: SpokeContext::max_speed_from_mode(2), // Fast mode for MARPA
            // A click is only as accurate as the user's aim, and carries no
            // bearing of its own, so it starts as a circle.
            position_covariance: PositionCovariance::isotropic(MARPA_CLICK_VARIANCE),
            source: CandidateSource::GuardZone(0), // 0 = manual/MARPA
            has_doppler: false,
        };

        let tracker = self.get_or_create_tracker(&request.radar_key);

        // MARPA targets go directly to active - user explicitly clicked on them
        let target_id = tracker.add_active_target(&candidate);

        // Broadcast the new target
        let target_api = tracker
            .get_target(target_id)
            .map(|target| active_target_to_api(target, request.radar_position.as_ref()));
        self.send_targets(&request.radar_key, vec![(target_id, target_api)]);

        target_id
    }

    /// Clear all active targets for a radar, broadcasting deletions to clients
    fn clear_all_targets(&mut self, radar_key: &str) {
        log::info!("Clearing all targets for radar {}", radar_key);

        let ids: Vec<u64> = if self.merge_mode {
            self.shared_tracker
                .as_ref()
                .map(|t| t.get_active_targets().map(|t| t.id).collect())
                .unwrap_or_default()
        } else {
            self.per_radar_trackers
                .get(radar_key)
                .map(|t| t.get_active_targets().map(|t| t.id).collect())
                .unwrap_or_default()
        };

        for id in ids {
            if self.merge_mode {
                if let Some(ref mut tracker) = self.shared_tracker {
                    tracker.remove_target(id);
                }
            } else if let Some(tracker) = self.per_radar_trackers.get_mut(radar_key) {
                tracker.remove_target(id);
            }
            self.broadcast_deletion(id, radar_key);
        }
        self.refresh_guard_zone_alarms();
    }

    /// Delete a target by ID (cancel tracking)
    pub fn delete_target(&mut self, radar_key: &str, target_id: u64) -> bool {
        log::info!("Delete target {} for radar {}", target_id, radar_key);

        let deleted = if self.merge_mode {
            if let Some(ref mut tracker) = self.shared_tracker {
                tracker.remove_target(target_id)
            } else {
                false
            }
        } else if let Some(tracker) = self.per_radar_trackers.get_mut(radar_key) {
            tracker.remove_target(target_id)
        } else {
            false
        };

        if deleted {
            self.broadcast_deletion(target_id, radar_key);
            self.refresh_guard_zone_alarms();
        }

        deleted
    }

    /// Run the tracker manager, receiving radar input and MARPA requests
    pub async fn run(mut self, mut tracker_rx: mpsc::Receiver<TrackerInput>) {
        log::info!(
            "TrackerManager started in {} mode",
            if self.merge_mode {
                "merged"
            } else {
                "per-radar"
            }
        );

        loop {
            tokio::select! {
                Some(input) = tracker_rx.recv() => self.handle_input(input),
                Some(command) = self.command_rx.recv() => {
                    match command {
                        TrackerCommand::Marpa { request, response_tx } => {
                            let _ = response_tx.send(self.process_marpa(request));
                        }
                        TrackerCommand::DeleteTarget { radar_key, target_id } => {
                            self.delete_target(&radar_key, target_id);
                        }
                        TrackerCommand::ClearTargets { radar_key } => {
                            self.clear_all_targets(&radar_key);
                        }
                        TrackerCommand::GetTargets { radar_key, radar_position, response_tx } => {
                            let targets = self.get_targets_api(radar_key.as_deref(), radar_position);
                            let _ = response_tx.send(targets);
                        }
                    }
                }
                else => break,
            }
        }

        log::info!("TrackerManager shutting down");
    }

    /// Check timeouts on all trackers and broadcast deletions and lost status updates
    fn check_all_timeouts(&mut self) {
        use std::time::{SystemTime, UNIX_EPOCH};

        let current_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        // Collect updates to broadcast (to avoid borrow issues)
        // Format: (target_id, radar_key, api)
        let mut lost_updates: Vec<(u64, String, ArpaTargetApi)> = Vec::new();
        let mut deletions: Vec<(u64, String)> = Vec::new(); // (target_id, radar_key)

        if self.merge_mode {
            if let Some(ref mut tracker) = self.shared_tracker {
                let (deleted_ids, lost_ids) = tracker.check_timeouts(current_time);

                // Collect lost status updates
                for id in &lost_ids {
                    let Some(target) = tracker.get_target(*id) else {
                        continue;
                    };
                    let radar_key = target.last_radar_key.clone();
                    if target.is_shown() {
                        let api = active_target_to_api(target, target.last_radar_position.as_ref());
                        lost_updates.push((*id, radar_key, api));
                    } else if target.was_shown_acquiring() {
                        // Lost before it was confirmed: gone, for a client
                        deletions.push((*id, radar_key));
                    }
                }

                // Collect deletions - use last_radar_key for path
                for id in &deleted_ids {
                    if let Some(target) = tracker.get_target(*id) {
                        deletions.push((*id, target.last_radar_key.clone()));
                    } else {
                        // Target already removed, use empty key (shouldn't happen)
                        deletions.push((*id, String::new()));
                    }
                }
            }
        } else {
            let radar_keys: Vec<String> = self.per_radar_trackers.keys().cloned().collect();
            for radar_key in radar_keys {
                if let Some(tracker) = self.per_radar_trackers.get_mut(&radar_key) {
                    let (deleted_ids, lost_ids) = tracker.check_timeouts(current_time);

                    // Collect lost status updates
                    for id in &lost_ids {
                        let Some(target) = tracker.get_target(*id) else {
                            continue;
                        };
                        if target.is_shown() {
                            let api =
                                active_target_to_api(target, target.last_radar_position.as_ref());
                            lost_updates.push((*id, radar_key.clone(), api));
                        } else if target.was_shown_acquiring() {
                            // Lost before it was confirmed: gone, for a client
                            deletions.push((*id, radar_key.clone()));
                        }
                    }

                    // Collect deletions
                    for id in deleted_ids {
                        deletions.push((id, radar_key.clone()));
                    }
                }
            }
        }

        // Now broadcast outside the tracker borrow
        for (target_id, radar_key, api) in lost_updates {
            self.broadcast_lost_update(target_id, &radar_key, api);
        }

        for (target_id, radar_key) in deletions {
            self.broadcast_deletion(target_id, &radar_key);
        }

        self.refresh_guard_zone_alarms();
    }

    /// Broadcast all tracking targets in a single batched delta (once per revolution)
    fn broadcast_all_targets(&self, radar_key: &str, radar_position: Option<&GeoPosition>) {
        let targets: Vec<(u64, ArpaTargetApi)> = if self.merge_mode {
            self.shared_tracker
                .as_ref()
                .map(|t| {
                    t.get_active_targets()
                        .filter(|t| t.is_shown())
                        .map(|t| (t.id, active_target_to_api(t, radar_position)))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            self.per_radar_trackers
                .get(radar_key)
                .map(|t| {
                    t.get_active_targets()
                        .filter(|t| t.is_shown())
                        .map(|t| (t.id, active_target_to_api(t, radar_position)))
                        .collect()
                })
                .unwrap_or_default()
        };

        if targets.is_empty() {
            return;
        }

        log::debug!(
            "Broadcasting {} targets for radar {radar_key} to {} receivers",
            targets.len(),
            self.sk_client_tx.receiver_count()
        );

        let targets = targets
            .into_iter()
            .map(|(id, api)| (id, Some(api)))
            .collect();
        self.send_targets(radar_key, targets);
    }

    /// Broadcast a lost status update to SignalK
    fn broadcast_lost_update(&self, target_id: u64, radar_key: &str, target_api: ArpaTargetApi) {
        self.send_targets(radar_key, vec![(target_id, Some(target_api))]);
    }

    /// Broadcast a target deletion to SignalK
    fn broadcast_deletion(&self, target_id: u64, radar_key: &str) {
        self.send_targets(radar_key, vec![(target_id, None)]);
        log::info!("Broadcast deletion for target {}", target_id);
    }
}

/// An echo whose centre is closer than this to the antenna (meters) may be
/// own ship, or a boat made fast alongside: it starts no target and settles
/// none still acquiring, though it still follows a confirmed target that came
/// this close. On a DRS4D-NXT at anchor such an echo sat 9 to 10 m off in
/// every sweep and drew tracks of moored boats onto it (#848).
const OWN_SHIP_ECHO_M: f64 = 30.0;

/// True bearing (radians, 0 = north) and range (meters) of a blob's centre
/// as seen from the radar. `None` when the spoke carried no heading.
fn blob_to_polar(blob: &CompletedBlob, ctx: &SpokeContext) -> Option<(f64, f64)> {
    // Get true bearing of the current spoke (requires heading info)
    let spoke_true_bearing = ctx.bearing?;

    // blob.center_spoke is head-relative (like ctx.angle)
    // ctx.bearing is true bearing, ctx.angle is head-relative
    // Heading offset = ctx.bearing - ctx.angle (in spokes)
    // True bearing of blob = blob.center_spoke + heading_offset
    let heading_offset = spoke_true_bearing as i32 - ctx.angle as i32;
    let blob_true_bearing =
        (blob.center_spoke + heading_offset as f64).rem_euclid(ctx.spokes_per_revolution as f64);

    // Convert true bearing from spokes to radians
    let bearing_rad = (blob_true_bearing / ctx.spokes_per_revolution as f64) * TAU;

    // Calculate distance from pixel position
    let distance_m = if ctx.spoke_len > 0 {
        (blob.center_pixel / ctx.spoke_len as f64) * ctx.range as f64
    } else {
        0.0
    };

    Some((bearing_rad, distance_m))
}

/// Convert blob center to geographic position
fn blob_to_position(blob: &CompletedBlob, ctx: &SpokeContext) -> Option<GeoPosition> {
    let radar_pos = GeoPosition::new(ctx.lat?, ctx.lon?);
    let (bearing_rad, distance_m) = blob_to_polar(blob, ctx)?;

    Some(radar_pos.position_from_bearing(bearing_rad, distance_m))
}

/// How much of a blob's angular extent to take as the 1-sigma error of its
/// bearing. A beam-smeared point target wanders by a fair fraction of the
/// beam width from sweep to sweep — the reported capture showed 1.5-3
/// degrees against a beam of about 5 — and a physically large target has a
/// correspondingly less certain centre. Half the extent covers both.
const CROSS_SIGMA_FRACTION: f64 = 0.5;

/// How much of a blob's radial depth to take as the 1-sigma error of its
/// range. The depth is mostly the pulse length smearing the echo, and it
/// smears it the same way every sweep, so the centre stays put: vessels
/// at 5 km in the #722 voyage, 250 m deep, held their range to about 5 m.
/// Half the depth, as across the beam, made the tracker distrust every
/// fix and report a target at nearly zero speed when it first confirmed
/// it, however fast it was going.
const RADIAL_SIGMA_FRACTION: f64 = 0.02;

/// Floor on either axis of the measurement error (meters). Keeps a
/// single-pixel blob close in from claiming an implausibly exact position.
const MIN_MEASUREMENT_SIGMA_M: f64 = 5.0;

/// Floor on the bearing error (radians) regardless of how narrow the blob
/// is. The detector thresholds the echo, so a weak target can be reported
/// over fewer spokes than the beam actually illuminates, and its extent
/// would then understate how well its bearing is really known. One degree
/// is below the horizontal beam width of any marine radar — open arrays
/// are around 1-2 degrees and radomes 4-6 — so it errs towards trusting
/// the measurement rather than away from it.
const MIN_BEARING_SIGMA_RAD: f64 = std::f64::consts::PI / 180.0;

/// Measurement covariance of a blob's centre, in the local north/east frame.
///
/// The radial error comes from the blob's depth in pixels; the cross-range
/// error is its angular width times the range, which is what dominates
/// beyond a few hundred meters.
fn blob_to_covariance(blob: &CompletedBlob, ctx: &SpokeContext) -> PositionCovariance {
    let Some((bearing_rad, distance_m)) = blob_to_polar(blob, ctx) else {
        return PositionCovariance::isotropic(MIN_MEASUREMENT_SIGMA_M.powi(2));
    };

    let meters_per_pixel = if ctx.spoke_len > 0 {
        ctx.range as f64 / ctx.spoke_len as f64
    } else {
        0.0
    };
    let radial_sigma = (blob.pixel_extent as f64 * meters_per_pixel * RADIAL_SIGMA_FRACTION)
        .max(MIN_MEASUREMENT_SIGMA_M);

    let angular_extent = blob.spoke_extent as f64 / ctx.spokes_per_revolution as f64 * TAU;
    let bearing_sigma = (angular_extent * CROSS_SIGMA_FRACTION).max(MIN_BEARING_SIGMA_RAD);
    let cross_sigma = (distance_m * bearing_sigma).max(MIN_MEASUREMENT_SIGMA_M);

    PositionCovariance::from_polar(bearing_rad, radial_sigma.powi(2), cross_sigma.powi(2))
}

/// Convert active target to API format
fn active_target_to_api(
    target: &super::tracker::ActiveTarget,
    radar_position: Option<&GeoPosition>,
) -> ArpaTargetApi {
    let (bearing, distance) = radar_position
        .map(|radar| super::bearing_and_distance(radar, &target.position))
        .unwrap_or((0.0, 0));

    // Use the target's actual status
    let status_str = target.status.as_str();

    // A target still being acquired has no course, speed or CPA to tell:
    // its first few fixes may give any speed, and it may yet prove to be an
    // echo of sea. Unknown motion is told apart from lying still (speed 0).
    let settled = target.may_alarm();

    // Calculate CPA/TCPA if we have own-ship motion data
    let danger = if settled {
        calculate_danger(target, radar_position)
    } else {
        TargetDangerApi::unknown()
    };

    let motion = match (target.sog, target.cog) {
        (Some(speed), Some(course)) if settled => Some(TargetMotionApi { course, speed }),
        _ => None,
    };

    ArpaTargetApi {
        id: target.id,
        status: status_str.to_string(),
        position: TargetPositionApi {
            bearing,
            distance,
            latitude: Some(target.position.lat()),
            longitude: Some(target.position.lon()),
        },
        motion,
        danger,
        acquisition: if target.is_manual { "manual" } else { "auto" }.to_string(),
        source_zone: target.source_zone,
        zone_radar: target.source_zone.map(|_| target.zone_owner().to_string()),
        first_seen: millis_to_iso8601(target.first_seen),
        last_seen: millis_to_iso8601(target.last_update),
    }
}

/// Convert milliseconds since epoch to ISO 8601 timestamp string
fn millis_to_iso8601(millis: u64) -> String {
    let timestamp = jiff::Timestamp::from_millisecond(millis as i64).unwrap_or_default();
    format!("{timestamp:.3}")
}

/// Calculate CPA/TCPA danger assessment for a target.
/// Reads own-ship SOG/COG from navdata; delegates the math to
/// `compute_danger` so tests can exercise the pure helper.
fn calculate_danger(
    target: &super::tracker::ActiveTarget,
    radar_position: Option<&GeoPosition>,
) -> TargetDangerApi {
    let Some(own_pos) = radar_position else {
        return TargetDangerApi::unknown();
    };

    // Missing own-ship SOG/COG must NOT be coerced to 0.0 — that would
    // compute CPA/TCPA against a fictitious stationary own-ship and
    // could silently flip is_dangerous. When navdata isn't reporting
    // motion (boot, GPS loss), the right answer is "unknown."
    let Some(own_sog) = crate::navdata::get_sog() else {
        return TargetDangerApi::unknown();
    };
    let Some(own_cog) = crate::navdata::get_cog() else {
        return TargetDangerApi::unknown();
    };
    compute_danger(target, own_pos, own_sog, own_cog)
}

/// Pure CPA/TCPA helper. Uses the Kalman-filtered position from the motion
/// model rather than the raw last measurement — that raw value swings tens
/// of metres revolution-to-revolution, and using it produces equally noisy
/// CPA output that's not what consumers expect.
fn compute_danger(
    target: &super::tracker::ActiveTarget,
    own_pos: &GeoPosition,
    own_sog: f64,
    own_cog: f64,
) -> TargetDangerApi {
    use crate::radar::cpa::calculate_cpa_from_motion;

    let Some(target_sog) = target.sog else {
        return TargetDangerApi::unknown();
    };
    let Some(target_cog) = target.cog else {
        return TargetDangerApi::unknown();
    };

    let target_pos = target.predict_position(target.last_update);

    match calculate_cpa_from_motion(
        *own_pos, own_sog, own_cog, target_pos, target_sog, target_cog,
    ) {
        Some(result) => TargetDangerApi::new(result.cpa, result.tcpa),
        None => TargetDangerApi::unknown(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radar::target::tracker::{LOST_REVOLUTION_COUNT, MIN_UPDATES_FOR_TRACKING};

    /// Clients read these times; they carry milliseconds, always, and `Z`.
    #[test]
    fn a_target_time_is_written_with_milliseconds_in_utc() {
        assert_eq!(millis_to_iso8601(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            millis_to_iso8601(1_797_872_664_500),
            "2026-12-21T17:04:24.500Z"
        );
    }

    /// Isotropic 5 m measurement noise, so these tests exercise tracking
    /// logic rather than the range-dependent noise model.
    const TEST_COV: PositionCovariance = PositionCovariance::isotropic(25.0);

    /// Guard-zone hits that take a fresh track to promotion.
    const PROMOTING_HITS: u64 = MIN_UPDATES_FOR_TRACKING as u64;

    fn make_test_manager(merge_mode: bool) -> TrackerManager {
        let (sk_tx, _rx) = broadcast::channel(16);
        let (manager, _command_tx) = TrackerManager::new(merge_mode, sk_tx);
        manager
    }

    fn make_blob(center_spoke: u16, center_pixel: usize, size_meters: f64) -> CompletedBlob {
        CompletedBlob {
            contour: vec![(center_spoke, center_pixel)],
            all_pixels: vec![(center_spoke, center_pixel)],
            center_spoke: center_spoke as f64,
            center_pixel: center_pixel as f64,
            spoke_extent: 1,
            pixel_extent: 1,
            size_meters,
            in_guard_zones: vec![1], // Default to guard zone 1 for tests
            has_doppler: false,
        }
    }

    fn make_context(time: u64, bearing: u16) -> SpokeContext {
        SpokeContext {
            time,
            range: 1000,
            bearing: Some(bearing),
            lat: Some(52.0),
            lon: Some(4.0),
            spokes_per_revolution: 2048,
            spoke_len: 512,
            angle: bearing,
            max_target_speed_ms: SpokeContext::max_speed_from_mode(0), // Normal mode
            doppler_auto_track: false,
            show_acquiring: false,
            stationary: false,
        }
    }

    /// Feeds a 10 m blob `pixel` pixels out on a spoke of 512 pixels over
    /// `range` metres, due north, in guard zone 1.
    fn feed_blob(manager: &mut TrackerManager, time: u64, pixel: usize, range: u32) {
        manager.process_blob(BlobMessage {
            radar_key: "test".to_string(),
            blob: make_blob(0, pixel, 10.0),
            context: SpokeContext {
                range,
                ..make_context(time, 0)
            },
        });
    }

    /// An echo a few metres from the antenna may be own ship, or a boat made
    /// fast alongside, and is there every sweep: it starts no target, even in
    /// a guard zone (#848). An echo 30 m off is already outside that range.
    #[test]
    fn own_ships_echo_starts_no_target() {
        let mut manager = make_test_manager(false);
        let count = |m: &TrackerManager| {
            m.per_radar_trackers
                .get("test")
                .map_or(0, |t| t.active_count())
        };

        feed_blob(&mut manager, 1_000, 5, 1000); // 9.8 m
        assert_eq!(count(&manager), 0);

        feed_blob(&mut manager, 4_000, 10, 1536); // 30.0 m
        assert_eq!(count(&manager), 1);
    }

    /// A shore-based radar has no own ship around it, so an echo close in is
    /// a target like any other.
    #[test]
    fn a_shore_radar_acquires_close_in() {
        let mut manager = make_test_manager(false);
        manager.process_blob(BlobMessage {
            radar_key: "test".to_string(),
            blob: make_blob(0, 5, 10.0), // 9.8 m
            context: SpokeContext {
                stationary: true,
                ..make_context(1_000, 0)
            },
        });
        assert_eq!(manager.per_radar_trackers["test"].active_count(), 1);
    }

    /// A target still acquiring is not settled by an echo that may be own
    /// ship's: that is how tracks on moored boats ended on it in #848.
    #[test]
    fn own_ships_echo_does_not_settle_an_acquiring_target() {
        let mut manager = make_test_manager(false);
        feed_blob(&mut manager, 1_000, 20, 1000); // 39 m
        let id = first_target_id(&manager, "test");

        feed_blob(&mut manager, 3_500, 12, 1000); // 23 m, inside its gate
        let tracker = &manager.per_radar_trackers["test"];
        assert_eq!(tracker.get_target(id).unwrap().update_count, 1);
        assert_eq!(tracker.active_count(), 1);
    }

    /// A confirmed boat lying still 39 m off is not pulled onto own ship's
    /// echo 6 m off on the same bearing, though that is inside the 50 m a
    /// slow track's gate otherwise allows, nor after a missed sweep, when the
    /// speed it might have gained would otherwise widen its gate.
    #[test]
    fn own_ships_echo_does_not_pull_a_still_target_in() {
        for missed in [0, 1] {
            let mut manager = make_test_manager(false);
            for i in 0..PROMOTING_HITS {
                feed_blob(&mut manager, 1_000 + i * 2_500, 20, 1000); // 39 m
            }
            let id = first_target_id(&manager, "test");

            let time = 1_000 + (PROMOTING_HITS + missed) * 2_500;
            feed_blob(&mut manager, time, 3, 1000); // 5.9 m
            let target = manager.per_radar_trackers["test"].get_target(id).unwrap();
            assert_eq!(
                u64::from(target.update_count),
                PROMOTING_HITS,
                "{missed} missed"
            );
        }
    }

    /// A confirmed vessel coming in towards own ship is still followed inside
    /// 30 m, so it keeps its track and its guard zone alarm.
    #[test]
    fn a_vessel_coming_alongside_is_followed_close_in() {
        let mut manager = make_test_manager(false);
        // 3.9 m/s straight in: 5 pixels of 1.95 m a sweep, from 117 m to 29 m.
        let pixels: Vec<usize> = (15..=60).rev().step_by(5).collect();
        for (i, pixel) in pixels.iter().enumerate() {
            feed_blob(&mut manager, 1_000 + i as u64 * 2_500, *pixel, 1000);
        }
        let id = first_target_id(&manager, "test");
        let target = manager.per_radar_trackers["test"].get_target(id).unwrap();
        assert_eq!(target.update_count as usize, pixels.len());
    }

    /// A track that stops being seen is lost when enough sweeps have passed,
    /// however quickly they passed: its timeout counts revolutions, so it is
    /// checked on each one rather than once a second of wall clock.
    #[test]
    fn a_track_is_lost_on_the_sweep_its_timeout_expires() {
        let mut manager = make_test_manager(false);
        let key = "test";
        manager.process_blob(BlobMessage {
            radar_key: key.to_string(),
            blob: make_blob(0, 100, 20.0),
            context: make_context(1000, 0),
        });
        let tracker = &manager.per_radar_trackers[key];
        let id = tracker.get_active_targets().next().expect("a candidate").id;

        let status =
            |m: &TrackerManager| m.per_radar_trackers[key].get_target(id).map(|t| t.status);
        for _ in 1..LOST_REVOLUTION_COUNT {
            manager.process_revolution(key, None);
        }
        assert_ne!(status(&manager), Some(TargetStatus::Lost), "lost too soon");
        manager.process_revolution(key, None);
        assert_eq!(status(&manager), Some(TargetStatus::Lost));
    }

    /// A target the user acquired is listed from the click on, not only once
    /// it has been confirmed.
    #[test]
    fn a_manual_target_is_listed_at_once() {
        let mut manager = make_test_manager(false);
        manager.process_marpa(MarpaRequest {
            radar_key: "nav1".to_string(),
            position: GeoPosition::new(52.0, 4.0),
            radar_position: Some(GeoPosition::new(52.0, 4.01)),
            time: 1000,
            size_meters: 30.0,
        });
        assert_eq!(manager.get_targets_api(None, None).len(), 1);
    }

    /// A candidate that is lost before it was confirmed was never shown, so
    /// clients are not told it is lost either.
    #[test]
    fn an_unconfirmed_candidate_is_lost_without_a_word() {
        let (mut manager, rx) = make_test_manager_with_rx();
        let key = "nav1";
        manager.process_blob(BlobMessage {
            radar_key: key.to_string(),
            blob: make_blob(0, 100, 20.0),
            context: make_context(1000, 0),
        });
        for _ in 0..LOST_REVOLUTION_COUNT {
            manager.process_revolution(key, None);
        }

        let sent: Vec<String> = drain_sk_deltas(rx)
            .iter()
            .map(|d| serde_json::to_string(d).unwrap())
            .filter(|d| d.contains(".targets."))
            .collect();
        assert!(sent.is_empty(), "{sent:?}");
    }

    #[test]
    fn test_manager_per_radar_mode() {
        let manager = make_test_manager(false);
        assert!(!manager.merge_mode);
        assert!(manager.shared_tracker.is_none());
    }

    #[test]
    fn test_manager_merged_mode() {
        let manager = make_test_manager(true);
        assert!(manager.merge_mode);
        assert!(manager.shared_tracker.is_some());
    }

    #[test]
    fn test_radar_index_assignment() {
        let mut manager = make_test_manager(false);

        let idx1 = manager.get_radar_index("radar1");
        let idx2 = manager.get_radar_index("radar2");
        let idx1_again = manager.get_radar_index("radar1");

        assert_eq!(idx1, 1);
        assert_eq!(idx2, 2);
        assert_eq!(idx1_again, 1);
    }

    #[test]
    fn test_blob_to_position_north() {
        // Blob at center_spoke=0 (North), center_pixel=256
        let blob = make_blob(0, 256, 30.0);
        let ctx = make_context(1000, 0); // bearing must be Some for position calc

        let pos = blob_to_position(&blob, &ctx).unwrap();

        // Distance: 256/512 * 1000 = 500m
        // Bearing: 0 = North (from blob.center_spoke)
        // Should be ~500m north of 52.0, 4.0
        assert!(pos.lat() > 52.0, "Position should be north: {}", pos.lat());
        assert!(
            (pos.lon() - 4.0).abs() < 0.0001,
            "Longitude should be unchanged"
        );
    }

    #[test]
    fn test_blob_to_position_east() {
        // Blob at center_spoke=512 (East = 512/2048 = 0.25 revolution = 90 degrees)
        let blob = make_blob(512, 256, 30.0);
        let ctx = make_context(1000, 512); // bearing must be Some for position calc

        let pos = blob_to_position(&blob, &ctx).unwrap();

        // Should be ~500m east
        assert!(pos.lon() > 4.0, "Position should be east: {}", pos.lon());
        assert!(
            (pos.lat() - 52.0).abs() < 0.001,
            "Latitude should be nearly unchanged"
        );
    }

    #[test]
    fn test_blob_to_position_with_heading_offset() {
        // Test that head-relative blob angle is converted to true bearing correctly
        // Scenario: boat heading is 90 degrees (East), blob is dead ahead (head-relative 0)
        // True bearing should be 90 degrees (East)
        let blob = make_blob(0, 256, 30.0); // head-relative spoke 0 = dead ahead
        let mut ctx = make_context(1000, 0);
        ctx.angle = 0; // head-relative angle of spoke
        ctx.bearing = Some(512); // true bearing = 512/2048 = 90 degrees (East)

        let pos = blob_to_position(&blob, &ctx).unwrap();

        // Should be east of radar (true bearing 90 degrees)
        assert!(
            pos.lon() > 4.0,
            "Position should be east: lon={}",
            pos.lon()
        );
        assert!(
            (pos.lat() - 52.0).abs() < 0.001,
            "Latitude should be nearly unchanged"
        );
    }

    #[test]
    fn blob_covariance_is_elongated_across_the_beam_at_range() {
        // One spoke wide, one pixel deep, at 4 km over 512 pixels.
        let blob = make_blob(0, 500, 30.0);
        let ctx = SpokeContext {
            range: 4000,
            ..make_context(1000, 0)
        };

        let cov = blob_to_covariance(&blob, &ctx);

        // Dead ahead (north), so the cross-range error lands on the east
        // axis and the radial error on the north axis.
        assert!(
            cov.ee > cov.nn * 10.0,
            "cross-range error must dominate at range: nn={:.0} ee={:.0}",
            cov.nn,
            cov.ee
        );

        // A blob as wide as a real beam is less certain still.
        let mut wide = make_blob(0, 500, 30.0);
        wide.spoke_extent = 28; // ~4.9 degrees at 2048 spokes
        assert!(blob_to_covariance(&wide, &ctx).ee > cov.ee);
    }

    /// The pulse smears an echo in range the same way every sweep, so a
    /// deep blob's range is still known to metres, not to half its depth.
    #[test]
    fn a_deep_blob_still_knows_its_range() {
        // 250 m deep at 5 km, on 7.4 km over 512 pixels.
        let ctx = SpokeContext {
            range: 7400,
            ..make_context(1000, 0)
        };
        let mut blob = make_blob(0, 346, 30.0);
        blob.pixel_extent = 17;

        let cov = blob_to_covariance(&blob, &ctx);

        // Dead ahead, so the range error is on the north axis.
        assert!(cov.nn.sqrt() < 10.0, "range sigma {:.0} m", cov.nn.sqrt());
    }

    #[test]
    fn blob_covariance_is_near_circular_close_in() {
        // The same blob at 100 m: one spoke subtends well under a metre, so
        // the floor applies on both axes and the ellipse collapses to a circle.
        let blob = make_blob(0, 13, 30.0);
        let ctx = SpokeContext {
            range: 100,
            ..make_context(1000, 0)
        };

        let cov = blob_to_covariance(&blob, &ctx);

        assert!((cov.nn - cov.ee).abs() < 1.0, "nn={} ee={}", cov.nn, cov.ee);
    }

    #[test]
    fn test_blob_to_position_missing_bearing() {
        let blob = make_blob(1024, 256, 30.0);
        let mut ctx = make_context(1000, 0);
        ctx.bearing = None;

        let pos = blob_to_position(&blob, &ctx);
        assert!(pos.is_none());
    }

    #[test]
    fn test_blob_to_position_missing_lat() {
        let blob = make_blob(1024, 256, 30.0);
        let mut ctx = make_context(1000, 0);
        ctx.lat = None;

        let pos = blob_to_position(&blob, &ctx);
        assert!(pos.is_none());
    }

    #[test]
    fn test_process_blob_creates_tracker() {
        let mut manager = make_test_manager(false);

        let blob = make_blob(1024, 256, 30.0);
        let ctx = make_context(1000, 512);
        let msg = BlobMessage {
            radar_key: "test_radar".to_string(),
            blob,
            context: ctx,
        };

        manager.process_blob(msg);

        // Should have created a tracker for this radar
        assert!(manager.per_radar_trackers.contains_key("test_radar"));
    }

    #[test]
    fn test_process_blob_merged_mode() {
        let mut manager = make_test_manager(true);

        let blob = make_blob(1024, 256, 30.0);
        let ctx = make_context(1000, 512);
        let msg = BlobMessage {
            radar_key: "test_radar".to_string(),
            blob,
            context: ctx,
        };

        manager.process_blob(msg);

        // In merged mode, no per-radar trackers
        assert!(manager.per_radar_trackers.is_empty());
        assert!(manager.shared_tracker.is_some());
    }

    #[test]
    fn test_active_target_to_api() {
        use super::super::tracker::TargetCandidate;

        let max_speed = SpokeContext::max_speed_from_mode(0);

        // Create an active target directly
        let radar_pos = GeoPosition::new(52.0, 4.0);
        let candidate = TargetCandidate {
            time: 1000,
            position: GeoPosition::new(52.001, 4.001),
            size_meters: 30.0,
            radar_key: "test".to_string(),
            radar_position: Some(radar_pos),
            max_target_speed_ms: max_speed,
            position_covariance: TEST_COV,
            source: CandidateSource::GuardZone(1),
            has_doppler: false,
        };

        let mut tracker = super::super::tracker::TargetTracker::new_merged();

        tracker.process_candidate(candidate);
        for i in 1..PROMOTING_HITS {
            let c = TargetCandidate {
                time: 1000 + i * 3000,
                position: GeoPosition::new(52.001 + i as f64 * 0.0001, 4.001),
                size_meters: 30.0,
                radar_key: "test".to_string(),
                radar_position: Some(radar_pos),
                max_target_speed_ms: max_speed,
                position_covariance: TEST_COV,
                source: CandidateSource::GuardZone(1),
                has_doppler: false,
            };
            tracker.process_candidate(c);
        }

        // Get the target
        let target = tracker.get_active_targets().next().unwrap();

        let api = active_target_to_api(target, Some(&radar_pos));

        assert_eq!(api.status, "tracking");
        assert!(api.position.distance > 0);
        assert!(api.position.latitude.is_some());
        assert!(api.position.longitude.is_some());
        assert_eq!(api.acquisition, "auto");
    }

    #[test]
    fn a_target_still_being_acquired_is_told_without_motion_or_cpa() {
        let radar_pos = GeoPosition::new(52.0, 4.0);
        let mut tracker = super::super::tracker::TargetTracker::new_merged();
        tracker.set_show_acquiring(true);
        let mut echo = |i: u64| {
            tracker.process_candidate(super::super::tracker::TargetCandidate {
                time: 1000 + i * 3000,
                position: GeoPosition::new(52.001 + i as f64 * 0.0001, 4.001),
                size_meters: 30.0,
                radar_key: "test".to_string(),
                radar_position: Some(radar_pos),
                max_target_speed_ms: SpokeContext::max_speed_from_mode(0),
                position_covariance: TEST_COV,
                source: CandidateSource::GuardZone(1),
                has_doppler: false,
            });
            let target = tracker.get_active_targets().next().unwrap();
            active_target_to_api(target, Some(&radar_pos))
        };

        echo(0);
        echo(1);
        let acquiring = echo(2);
        assert_eq!(acquiring.status, "acquiring");
        assert!(acquiring.motion.is_none());
        assert!(!acquiring.danger.is_dangerous);

        let confirmed = (3..PROMOTING_HITS).map(&mut echo).last().unwrap();
        assert_eq!(confirmed.status, "tracking");
        assert!(confirmed.motion.is_some());
    }

    #[test]
    fn test_get_targets_api_empty() {
        let manager = make_test_manager(false);
        let targets = manager.get_targets_api(None, None);
        assert!(targets.is_empty());
    }

    #[test]
    fn test_get_targets_api_merged() {
        let manager = make_test_manager(true);
        let radar_pos = GeoPosition::new(52.0, 4.0);
        let targets = manager.get_targets_api(None, Some(radar_pos));
        assert!(targets.is_empty()); // No blobs processed yet
    }

    /// Sink that drains the broadcast channel into a Vec so tests can
    /// assert on the deltas the manager emits.
    fn drain_sk_deltas(
        mut rx: tokio::sync::broadcast::Receiver<SignalKDelta>,
    ) -> Vec<SignalKDelta> {
        let mut out = Vec::new();
        while let Ok(delta) = rx.try_recv() {
            out.push(delta);
        }
        out
    }

    fn make_test_manager_with_rx() -> (
        TrackerManager,
        tokio::sync::broadcast::Receiver<SignalKDelta>,
    ) {
        make_test_manager_with_rx_mode(false)
    }

    fn make_test_manager_with_rx_mode(
        merge_mode: bool,
    ) -> (
        TrackerManager,
        tokio::sync::broadcast::Receiver<SignalKDelta>,
    ) {
        let (sk_tx, sk_rx) = broadcast::channel(64);
        let (manager, _command_tx) = TrackerManager::new(merge_mode, sk_tx);
        (manager, sk_rx)
    }

    /// The id of the first target the tracker holds for `radar_key`,
    /// whichever tracker mode the manager is in.
    fn first_target_id(manager: &TrackerManager, radar_key: &str) -> u64 {
        let tracker = if manager.merge_mode {
            manager.shared_tracker.as_ref().unwrap()
        } else {
            &manager.per_radar_trackers[radar_key]
        };
        tracker.get_active_targets().next().unwrap().id
    }

    /// The id of the most recently created target for `radar_key`.
    fn last_target_id(manager: &TrackerManager, radar_key: &str) -> u64 {
        let tracker = if manager.merge_mode {
            manager.shared_tracker.as_ref().unwrap()
        } else {
            &manager.per_radar_trackers[radar_key]
        };
        tracker.get_active_targets().map(|t| t.id).max().unwrap()
    }

    /// Reduce the emitted deltas to the `notifications.*` (path, state)
    /// pairs a Signal K client would see.
    fn notifications(deltas: &[SignalKDelta]) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for delta in deltas {
            let json = serde_json::to_value(delta).unwrap();
            for update in json["updates"].as_array().into_iter().flatten() {
                for value in update["values"].as_array().into_iter().flatten() {
                    let path = value["path"].as_str().unwrap_or_default();
                    if path.starts_with("notifications.")
                        && let Some(state) = value["value"]["state"].as_str()
                    {
                        out.push((path.to_string(), state.to_string()));
                    }
                }
            }
        }
        out
    }

    /// Feed `count` revolutions' worth of blobs for one slowly closing
    /// target inside guard zone `zone`, at a bearing of `spoke`.
    fn feed_guard_zone_target(
        manager: &mut TrackerManager,
        radar_key: &str,
        spoke: u16,
        zone: u8,
        count: u64,
    ) {
        for i in 0..count {
            let mut blob = make_blob(spoke, 256 - 2 * i as usize, 30.0);
            blob.in_guard_zones = vec![zone];
            manager.process_blob(BlobMessage {
                radar_key: radar_key.to_string(),
                blob,
                context: make_context(1000 + i * 3000, spoke),
            });
        }
    }

    #[test]
    fn guard_zone_alert_fires_when_target_is_promoted() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(
                "notifications.radar.nav1.guardZone.1".to_string(),
                "alert".to_string()
            )]
        );
    }

    /// A radar's "Show acquiring targets" control decides whether clients
    /// hear of a target before it is confirmed, and turning it off takes
    /// the acquiring targets they were shown away again.
    #[test]
    fn acquiring_targets_follow_the_radars_control() {
        let (mut manager, rx) = make_test_manager_with_rx();
        let position = GeoPosition::new(52.0, 4.0);
        let hit = |manager: &mut TrackerManager, i: u64, show_acquiring: bool| {
            let mut blob = make_blob(0, 256 - 2 * i as usize, 30.0);
            blob.in_guard_zones = vec![1];
            manager.process_blob(BlobMessage {
                radar_key: "nav1".to_string(),
                blob,
                context: SpokeContext {
                    show_acquiring,
                    ..make_context(1000 + i * 3000, 0)
                },
            });
            manager
                .get_targets_api(Some("nav1"), Some(position))
                .iter()
                .map(|target| target.status.clone())
                .collect::<Vec<_>>()
        };

        assert!(hit(&mut manager, 0, false).is_empty());
        assert!(hit(&mut manager, 1, false).is_empty(), "control off");
        assert_eq!(hit(&mut manager, 2, true), ["acquiring"], "control on");
        assert!(hit(&mut manager, 3, false).is_empty(), "control off again");

        // A radar in standby sends no echoes, only what it lacks
        assert_eq!(hit(&mut manager, 4, true), ["acquiring"]);
        manager.handle_input(TrackerInput::Inputs {
            radar_key: "nav1".to_string(),
            missing: MissingInputs::default(),
            tracking_requested: true,
            show_acquiring: false,
        });
        let listed = manager.get_targets_api(Some("nav1"), Some(position));
        assert!(listed.is_empty(), "control off in standby");

        // Turned on again in standby, the target is told at once: no
        // revolution will come to do it
        let told_before = rx.len();
        manager.handle_input(TrackerInput::Inputs {
            radar_key: "nav1".to_string(),
            missing: MissingInputs::default(),
            tracking_requested: true,
            show_acquiring: true,
        });
        assert_eq!(rx.len(), told_before + 1, "control on in standby");

        let withdrawn = drain_sk_deltas(rx)
            .iter()
            .map(|delta| serde_json::to_string(delta).unwrap())
            .filter(|delta| delta.contains(".targets.") && delta.contains("null"))
            .count();
        assert_eq!(withdrawn, 2);
    }

    #[test]
    fn guard_zone_stays_silent_for_unconfirmed_blobs() {
        let (mut manager, rx) = make_test_manager_with_rx();
        // One hit short of promotion, so this is still clutter as far as
        // clients are concerned.
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS - 1);
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    #[test]
    fn guard_zone_alerts_for_every_new_target() {
        let (mut manager, rx) = make_test_manager_with_rx();
        // Two targets on opposite bearings, both in zone 1: the second one
        // must be announced even though the zone is already alarming.
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        feed_guard_zone_target(&mut manager, "nav1", 1024, 1, PROMOTING_HITS);
        let alerts = notifications(&drain_sk_deltas(rx));
        assert_eq!(alerts.len(), 2);
        assert!(alerts.iter().all(|(_, state)| state == "alert"));
    }

    #[test]
    fn guard_zone_alerts_are_per_radar_and_per_zone() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        feed_guard_zone_target(&mut manager, "nav1", 1024, 2, PROMOTING_HITS);
        feed_guard_zone_target(&mut manager, "nav2", 0, 1, PROMOTING_HITS);
        let paths: Vec<String> = notifications(&drain_sk_deltas(rx))
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(
            paths,
            vec![
                "notifications.radar.nav1.guardZone.1",
                "notifications.radar.nav1.guardZone.2",
                "notifications.radar.nav2.guardZone.1",
            ]
        );
    }

    /// Feed one blob that matches the track `feed_guard_zone_target` built
    /// with one hit short of promotion, but lies outside every guard zone,
    /// so taking it to promotion there.
    fn promote_outside_guard_zone(manager: &mut TrackerManager, radar_key: &str, spoke: u16) {
        let i = PROMOTING_HITS - 1;
        let mut blob = make_blob(spoke, 256 - 2 * i as usize, 30.0);
        blob.in_guard_zones = Vec::new();
        manager.process_blob(BlobMessage {
            radar_key: radar_key.to_string(),
            blob,
            context: make_context(1000 + i * 3000, spoke),
        });
    }

    /// The update announcing a target that promoted outside the zone it was
    /// acquired in carries no zone: that zone never alarmed for it.
    #[test]
    fn promotion_outside_the_zone_is_announced_without_a_source_zone() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS - 1);
        promote_outside_guard_zone(&mut manager, "nav1", 0);
        let mut announced = 0;
        for delta in drain_sk_deltas(rx) {
            let json = serde_json::to_value(&delta).unwrap();
            for update in json["updates"].as_array().into_iter().flatten() {
                for value in update["values"].as_array().into_iter().flatten() {
                    if value["path"]
                        .as_str()
                        .unwrap_or_default()
                        .contains(".targets.")
                    {
                        announced += 1;
                        assert!(value["value"].get("sourceZone").is_none(), "{value}");
                    }
                }
            }
        }
        assert_eq!(announced, 1);
    }

    #[test]
    fn guard_zone_stays_silent_when_promotion_happens_outside_the_zone() {
        let (mut manager, rx) = make_test_manager_with_rx();
        // Hits inside zone 1, then the confirming hit outside it: the
        // track was never established as an intrusion.
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS - 1);
        promote_outside_guard_zone(&mut manager, "nav1", 0);

        // The track really was promoted — it is the alarm that is withheld,
        // not the confirmation.
        let target_id = first_target_id(&manager, "nav1");
        assert_eq!(
            manager.per_radar_trackers["nav1"]
                .get_target(target_id)
                .unwrap()
                .status,
            TargetStatus::Tracking
        );
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    #[test]
    fn guard_zone_promoted_outside_does_not_hold_the_alarm_up() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS - 1);
        promote_outside_guard_zone(&mut manager, "nav1", 0);

        // A real intrusion on another bearing raises zone 1; deleting it has
        // to clear the zone again. It cannot while the track promoted
        // outside still counts as occupying it.
        feed_guard_zone_target(&mut manager, "nav1", 1024, 1, PROMOTING_HITS);
        let intruder = last_target_id(&manager, "nav1");
        assert!(manager.delete_target("nav1", intruder));

        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![
                (
                    "notifications.radar.nav1.guardZone.1".to_string(),
                    "alert".to_string()
                ),
                (
                    "notifications.radar.nav1.guardZone.1".to_string(),
                    "normal".to_string()
                ),
            ]
        );
    }

    /// Reproduces the stalled clock of #723. Every echo in that capture sat
    /// on one bearing, so the blob-driven wrap detector never fired: one
    /// tracker counted a single revolution across 470 s, and a target was
    /// still being reported lost "after 3 revolutions" 13 minutes on.
    /// `feed_guard_zone_target` feeds one bearing, which is that case.
    #[test]
    fn revolution_clock_ages_targets_when_no_echo_ever_wraps() {
        let mut manager = make_test_manager(false);
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        let target_id = first_target_id(&manager, "nav1");

        // Time alone must not age the target: the timeouts are counted in
        // antenna revolutions, and no revolution has been reported yet.
        manager.check_all_timeouts();
        assert_eq!(
            manager.per_radar_trackers["nav1"]
                .get_target(target_id)
                .unwrap()
                .status,
            TargetStatus::Tracking
        );

        // Revolutions that produced no echo at all still have to be counted,
        // or a lost target coasts for minutes (LOST_REVOLUTION_COUNT = 3).
        for _ in 0..3 {
            manager.process_revolution("nav1", None);
        }
        manager.check_all_timeouts();

        assert_eq!(
            manager.per_radar_trackers["nav1"]
                .get_target(target_id)
                .unwrap()
                .status,
            TargetStatus::Lost
        );
    }

    #[test]
    fn merged_clock_is_driven_by_one_radar_only() {
        let mut manager = make_test_manager(true);
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        let target_id = first_target_id(&manager, "nav1");
        let status = |m: &TrackerManager| {
            m.shared_tracker
                .as_ref()
                .unwrap()
                .get_target(target_id)
                .unwrap()
                .status
        };

        // A dual-range antenna reports a revolution per range. Counting both
        // would reach LOST_REVOLUTION_COUNT in half the turns it should.
        for _ in 0..2 {
            manager.process_revolution("nav1", None);
            manager.process_revolution("nav2", None);
        }
        manager.check_all_timeouts();
        assert_eq!(status(&manager), TargetStatus::Tracking);

        manager.process_revolution("nav1", None);
        manager.check_all_timeouts();
        assert_eq!(status(&manager), TargetStatus::Lost);
    }

    /// Reproduces ghost target 100000041 of #723: acquired at 1,933 m on
    /// relative bearing 196 degrees, inside a 1,500-2,000 m guard zone, then
    /// "promoted" five minutes later at 75 m on bearing 20 degrees — own-ship
    /// clutter, 1.9 km from where the track was acquired — and alarming the
    /// zone it had long left. Capping the coasting gate keeps the two apart,
    /// so the clutter echo never confirms the track at all.
    #[test]
    fn a_clutter_echo_kilometres_away_cannot_confirm_a_guard_zone_track() {
        let (mut manager, rx) = make_test_manager_with_rx();

        // Range 4000 m over 512 pixels: 1 pixel is 7.8 m.
        let ctx_at = |time: u64, spoke: u16| SpokeContext {
            range: 4000,
            ..make_context(time, spoke)
        };
        // One hit short of promotion, so the clutter echo would confirm it.
        for i in 0..PROMOTING_HITS - 1 {
            let mut blob = make_blob(1115, 247, 71.3); // 1,933 m at 196 degrees
            blob.in_guard_zones = vec![1];
            manager.process_blob(BlobMessage {
                radar_key: "nav1".to_string(),
                blob,
                context: ctx_at(1_000 + i * 3_000, 1115),
            });
        }

        let mut blob = make_blob(114, 10, 30.0); // 75 m at 20 degrees
        blob.in_guard_zones = Vec::new();
        manager.process_blob(BlobMessage {
            radar_key: "nav1".to_string(),
            blob,
            context: ctx_at(301_000, 114),
        });

        let target_id = first_target_id(&manager, "nav1");
        assert_eq!(
            manager.per_radar_trackers["nav1"]
                .get_target(target_id)
                .unwrap()
                .status,
            TargetStatus::Acquiring,
            "clutter 1.9 km away must not confirm the track"
        );
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    #[test]
    fn guard_zone_clears_once_the_zone_is_empty() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);

        let target_id = first_target_id(&manager, "nav1");
        assert!(manager.delete_target("nav1", target_id));

        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![
                (
                    "notifications.radar.nav1.guardZone.1".to_string(),
                    "alert".to_string()
                ),
                (
                    "notifications.radar.nav1.guardZone.1".to_string(),
                    "normal".to_string()
                ),
            ]
        );
    }

    #[test]
    fn guard_zone_stays_raised_while_a_target_remains() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        feed_guard_zone_target(&mut manager, "nav1", 1024, 1, PROMOTING_HITS);

        let target_id = first_target_id(&manager, "nav1");
        manager.delete_target("nav1", target_id);

        // One of two targets gone: both alerts stand and no clear follows.
        let states = notifications(&drain_sk_deltas(rx));
        assert_eq!(
            states.len(),
            2,
            "expected one alert per target: {:?}",
            states
        );
        assert!(
            states.iter().all(|(_, state)| state == "alert"),
            "unexpected clear: {:?}",
            states
        );
    }

    #[test]
    fn guard_zone_clears_after_clear_all_targets() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);

        // Clearing a radar's targets removes them without any Lost
        // transition; the alarm must still be released, without waiting
        // for a sweep that a stopped radar never sends.
        manager.clear_all_targets("nav1");

        let states = notifications(&drain_sk_deltas(rx));
        assert_eq!(
            states.last(),
            Some(&(
                "notifications.radar.nav1.guardZone.1".to_string(),
                "normal".to_string()
            )),
            "clear_all_targets should end with a clear: {:?}",
            states
        );
    }

    /// Radars that share a tracker share its targets, and a client watches
    /// one radar's path. Whichever radar saw a target or counts the
    /// revolutions, each radar's client hears of it and hears when it goes.
    #[test]
    fn a_merged_target_comes_and_goes_under_every_radars_path() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        // nav1 counts the revolutions; nav2 sees the target
        manager.process_revolution("nav1", None);
        feed_guard_zone_target(&mut manager, "nav2", 0, 1, PROMOTING_HITS);
        manager.process_revolution("nav1", None);
        let target_id = first_target_id(&manager, "nav2");
        assert!(manager.delete_target("nav2", target_id));

        let sent: Vec<String> = drain_sk_deltas(rx)
            .iter()
            .map(|delta| serde_json::to_string(delta).unwrap())
            .collect();
        for radar in ["nav1", "nav2"] {
            let path = format!("radars.{radar}.targets.{target_id}");
            let told = |gone: bool| {
                sent.iter()
                    .any(|delta| delta.contains(&path) && delta.contains("\"value\":null") == gone)
            };
            assert!(told(false), "{radar} is not told of the target: {sent:?}");
            assert!(told(true), "{radar} is not told it is gone: {sent:?}");
        }

        // The guard zone is nav2's own: nav1's viewer must not sound for it
        let with_zone = |radar: &str| {
            let path = format!("radars.{radar}.targets.{target_id}");
            sent.iter()
                .flat_map(|delta| delta.split("{\"path\":"))
                .any(|update| update.contains(&path) && update.contains("sourceZone"))
        };
        assert!(with_zone("nav2"), "{sent:?}");
        assert!(!with_zone("nav1"), "{sent:?}");
    }

    /// One radar acquires a target in its zone and another confirms it in
    /// its own: the zone reported and the alarm raised are both the
    /// confirming radar's, from the first report on.
    #[test]
    fn a_merged_target_is_reported_in_the_zone_of_the_radar_that_confirms_it() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS - 1);
        hit_in_zone(&mut manager, "nav2", 0, 1, PROMOTING_HITS - 1);
        let target_id = first_target_id(&manager, "nav1");

        let deltas = drain_sk_deltas(rx);
        assert_eq!(
            notifications(&deltas),
            vec![(
                "notifications.radar.nav2.guardZone.1".to_string(),
                "alert".to_string()
            )]
        );
        let sent: Vec<String> = deltas
            .iter()
            .map(|delta| serde_json::to_string(delta).unwrap())
            .collect();
        let with_zone = |radar: &str| {
            let path = format!("radars.{radar}.targets.{target_id}");
            sent.iter()
                .flat_map(|delta| delta.split("{\"path\":"))
                .any(|update| update.contains(&path) && update.contains("sourceZone"))
        };
        assert!(with_zone("nav2"), "{sent:?}");
        assert!(!with_zone("nav1"), "{sent:?}");
    }

    /// The distances at which the deltas last told each radar's clients
    /// target `target_id` lies.
    fn told_distances(deltas: &[SignalKDelta], target_id: u64) -> HashMap<String, i64> {
        fn walk(value: &serde_json::Value, target_id: u64, told: &mut HashMap<String, i64>) {
            match value {
                serde_json::Value::Object(map) => {
                    let path = map.get("path").and_then(|path| path.as_str());
                    let radar = path.and_then(|path| {
                        path.strip_prefix("radars.")?
                            .strip_suffix(&format!(".targets.{target_id}"))
                    });
                    let distance = map
                        .get("value")
                        .and_then(|target| target.pointer("/position/distance"))
                        .and_then(|distance| distance.as_i64());
                    if let (Some(radar), Some(distance)) = (radar, distance) {
                        told.insert(radar.to_string(), distance);
                    }
                    map.values().for_each(|inner| walk(inner, target_id, told));
                }
                serde_json::Value::Array(items) => {
                    items.iter().for_each(|inner| walk(inner, target_id, told));
                }
                _ => {}
            }
        }
        let mut told = HashMap::new();
        for delta in deltas {
            walk(&serde_json::to_value(delta).unwrap(), target_id, &mut told);
        }
        told
    }

    /// A target 500 m north of radar `south`, which shares its tracker with
    /// radar `north`, whose antenna is 20 m further north.
    fn target_north_of_two_antennas(manager: &mut TrackerManager) -> (u64, GeoPosition) {
        let south = GeoPosition::new(52.0, 4.0);
        let north = GeoPosition::new(
            52.0 + 20.0 / crate::radar::target::METERS_PER_DEGREE_LATITUDE,
            4.0,
        );
        let target_id = manager.process_marpa(MarpaRequest {
            radar_key: "south".to_string(),
            position: GeoPosition::new(
                52.0 + 500.0 / crate::radar::target::METERS_PER_DEGREE_LATITUDE,
                4.0,
            ),
            radar_position: Some(south),
            time: 500,
            size_meters: 30.0,
        });
        (target_id, north)
    }

    /// Radars that share a tracker each tell their clients how far a target
    /// is from their own antenna (#1101).
    #[test]
    fn a_merged_target_is_told_from_each_radars_own_antenna() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        let (target_id, north) = target_north_of_two_antennas(&mut manager);
        manager.process_revolution("north", Some(north));

        let told = told_distances(&drain_sk_deltas(rx), target_id);
        assert!((499..=500).contains(&told["south"]), "{told:?}");
        assert!((479..=480).contains(&told["north"]), "{told:?}");
    }

    /// A radar that has been silent may have moved on with the vessel: its
    /// clients are told the distance from the antenna that reports.
    #[test]
    fn a_silent_merged_radar_is_told_from_the_reporting_antenna() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        let (target_id, north) = target_north_of_two_antennas(&mut manager);
        let long_ago = Instant::now().checked_sub(ANTENNA_FRESH * 2).unwrap();
        manager.antennas.get_mut("south").unwrap().1 = long_ago;
        manager.process_revolution("north", Some(north));

        let told = told_distances(&drain_sk_deltas(rx), target_id);
        assert!((479..=480).contains(&told["south"]), "{told:?}");
        assert!((479..=480).contains(&told["north"]), "{told:?}");
    }

    /// A radar with its own tracker is told from the position it reports.
    #[test]
    fn a_radar_with_its_own_tracker_is_told_from_the_position_it_reports() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(false);
        let (target_id, north) = target_north_of_two_antennas(&mut manager);
        manager.process_revolution("south", Some(north));

        let told = told_distances(&drain_sk_deltas(rx), target_id);
        assert!((479..=480).contains(&told["south"]), "{told:?}");
        assert!(!told.contains_key("north"), "{told:?}");
    }

    /// One Doppler-marked echo `distance` metres north of a radar whose
    /// picture reaches `reach` metres, on sweep `sweep`.
    fn doppler_echo(
        manager: &mut TrackerManager,
        radar_key: &str,
        reach: u32,
        distance: f64,
        sweep: u64,
    ) {
        echo_of(manager, radar_key, reach, distance, sweep, true, &[]);
    }

    fn echo_of(
        manager: &mut TrackerManager,
        radar_key: &str,
        reach: u32,
        distance: f64,
        sweep: u64,
        doppler_auto_track: bool,
        zones: &[u8],
    ) {
        let mut blob = make_blob(0, 0, 30.0);
        blob.center_pixel = distance / f64::from(reach) * 512.0;
        blob.in_guard_zones = zones.to_vec();
        blob.has_doppler = true;
        let mut context = make_context(1000 + sweep * 2500, 0);
        context.range = reach;
        context.doppler_auto_track = doppler_auto_track;
        manager.process_blob(BlobMessage {
            radar_key: radar_key.to_string(),
            blob,
            context,
        });
    }

    /// The radar that last saw each target of the shared tracker.
    fn merged_targets(manager: &TrackerManager) -> Vec<String> {
        manager
            .shared_tracker
            .iter()
            .flat_map(|tracker| tracker.get_active_targets())
            .map(|target| target.last_radar_key.clone())
            .collect()
    }

    /// Two ranges of one antenna both see a vessel 500 m out. She gets one
    /// echo a sweep, from the short range, and is confirmed no sooner than
    /// one radar would confirm her.
    #[test]
    fn a_vessel_two_merged_radars_see_gets_one_echo_a_sweep() {
        let (mut manager, _rx) = make_test_manager_with_rx_mode(true);
        for sweep in 0..3 {
            doppler_echo(&mut manager, "short", 1000, 500.0, sweep);
            doppler_echo(&mut manager, "long", 8000, 500.0, sweep);
        }
        assert_eq!(merged_targets(&manager), ["short"]);
        let tracker = manager.shared_tracker.as_ref().unwrap();
        let target = tracker.get_active_targets().next().unwrap();
        assert_eq!(target.update_count, 3);
        assert_eq!(target.status, TargetStatus::Acquiring);
    }

    /// An echo the long range sees beside a vessel within the short range's
    /// picture starts no target: the short range did not see it.
    #[test]
    fn a_merged_radar_starts_no_target_in_water_a_finer_radar_covers() {
        let (mut manager, _rx) = make_test_manager_with_rx_mode(true);
        doppler_echo(&mut manager, "short", 1000, 500.0, 0);
        doppler_echo(&mut manager, "long", 8000, 700.0, 0);
        assert_eq!(merged_targets(&manager), ["short"]);
    }

    /// Past the short range's picture, and in its outer edge where an echo
    /// is cut off, the long range tracks and the short range does not.
    #[test]
    fn the_radar_that_reaches_farther_has_the_water_beyond_the_finer_one() {
        let (mut manager, _rx) = make_test_manager_with_rx_mode(true);
        doppler_echo(&mut manager, "long", 8000, 3000.0, 0);
        assert_eq!(merged_targets(&manager), ["long"]);

        doppler_echo(&mut manager, "short", 1000, 980.0, 0);
        assert_eq!(merged_targets(&manager), ["long"], "the edge is left");
        doppler_echo(&mut manager, "long", 8000, 980.0, 0);
        assert_eq!(merged_targets(&manager), ["long", "long"]);
    }

    /// A radar that stopped sweeping covers nothing: the other takes over.
    #[test]
    fn a_merged_radar_takes_over_the_water_of_one_that_fell_silent() {
        let (mut manager, _rx) = make_test_manager_with_rx_mode(true);
        doppler_echo(&mut manager, "short", 1000, 500.0, 0);
        doppler_echo(&mut manager, "long", 8000, 700.0, 3);
        assert_eq!(merged_targets(&manager), ["short"], "3 sweeps is 7.5 s");
        doppler_echo(&mut manager, "long", 8000, 700.0, 5);
        assert_eq!(merged_targets(&manager), ["long"], "the target is its");
    }

    /// Guard zones are each radar's own, and so is Doppler acquisition: an
    /// echo is not left to a radar that would not acquire it.
    #[test]
    fn a_merged_radar_keeps_an_echo_the_finer_radar_would_not_acquire() {
        let (mut manager, _rx) = make_test_manager_with_rx_mode(true);
        echo_of(&mut manager, "short", 1000, 300.0, 0, false, &[]);
        assert!(merged_targets(&manager).is_empty());
        // The long range acquires by Doppler, the short range does not
        doppler_echo(&mut manager, "long", 8000, 500.0, 0);
        assert_eq!(merged_targets(&manager), ["long"]);
        // The long range has a guard zone there
        echo_of(&mut manager, "long", 8000, 800.0, 0, false, &[1]);
        assert_eq!(merged_targets(&manager), ["long", "long"]);
    }

    /// Radars that each have their own tracker do not divide the water.
    #[test]
    fn radars_with_their_own_tracker_each_track_what_they_see() {
        let (mut manager, _rx) = make_test_manager_with_rx_mode(false);
        doppler_echo(&mut manager, "short", 1000, 500.0, 0);
        doppler_echo(&mut manager, "long", 8000, 500.0, 0);
        assert_eq!(manager.per_radar_trackers["short"].active_count(), 1);
        assert_eq!(manager.per_radar_trackers["long"].active_count(), 1);
    }

    /// A lost target's alarm state is reset, but its zone stays that of the
    /// radar it was announced on, whichever radar saw it last.
    #[test]
    fn a_lost_merged_target_keeps_its_zone_on_the_radar_that_owns_it() {
        let (mut manager, _rx) = make_test_manager_with_rx_mode(true);
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        // nav1 has been silent for long enough that nav2 has its water
        hit_in_zones(&mut manager, "nav2", 0, &[], PROMOTING_HITS + 3);
        for _ in 0..LOST_REVOLUTION_COUNT {
            manager.process_revolution("nav1", None);
        }
        let target_id = first_target_id(&manager, "nav1");
        let target = manager
            .shared_tracker
            .as_ref()
            .unwrap()
            .get_target(target_id)
            .unwrap();
        assert_eq!(target.status, TargetStatus::Lost);
        assert_eq!(target.last_radar_key, "nav2");
        assert_eq!(target.zone_owner(), "nav1");

        let zone_for = |radar: &str| {
            manager
                .get_targets_api(Some(radar), None)
                .iter()
                .find(|t| t.id == target_id)
                .map(|t| t.source_zone)
        };
        assert_eq!(zone_for("nav1"), Some(Some(1)));
        assert_eq!(zone_for("nav2"), Some(None));
    }

    #[test]
    fn guard_zone_alarms_work_in_merged_mode() {
        // Merged mode routes every radar through one shared tracker, so
        // occupancy is keyed by the radar whose zone the target holds
        // rather than by which tracker it came from.
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);

        let target_id = first_target_id(&manager, "nav1");
        assert!(manager.delete_target("nav1", target_id));

        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![
                (
                    "notifications.radar.nav1.guardZone.1".to_string(),
                    "alert".to_string()
                ),
                (
                    "notifications.radar.nav1.guardZone.1".to_string(),
                    "normal".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_marpa_command_is_answered_with_the_new_target_id() {
        let (sk_tx, _sk_rx) = broadcast::channel(16);
        let (manager, command_tx) = TrackerManager::new(false, sk_tx);
        let (_tracker_tx, tracker_rx) = mpsc::channel(1);
        tokio::spawn(manager.run(tracker_rx));

        let mut ids = Vec::new();
        for _ in 0..2 {
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            command_tx
                .send(TrackerCommand::Marpa {
                    request: MarpaRequest {
                        radar_key: "nav1".to_string(),
                        position: GeoPosition::new(52.001, 4.001),
                        radar_position: Some(GeoPosition::new(52.0, 4.0)),
                        time: 1000,
                        size_meters: 30.0,
                    },
                    response_tx,
                })
                .await
                .unwrap();
            ids.push(response_rx.await.unwrap());
        }

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        command_tx
            .send(TrackerCommand::GetTargets {
                radar_key: Some("nav1".to_string()),
                radar_position: None,
                response_tx,
            })
            .await
            .unwrap();
        let mut listed: Vec<u64> = response_rx.await.unwrap().iter().map(|t| t.id).collect();
        listed.sort_unstable();
        assert_ne!(ids[0], ids[1]);
        assert_eq!(listed, ids);
    }

    #[test]
    fn guard_zone_ignores_manual_marpa_targets() {
        let (mut manager, rx) = make_test_manager_with_rx();
        manager.process_marpa(MarpaRequest {
            radar_key: "nav1".to_string(),
            position: GeoPosition::new(52.001, 4.001),
            radar_position: Some(GeoPosition::new(52.0, 4.0)),
            time: 1000,
            size_meters: 30.0,
        });
        manager.check_all_timeouts();
        // MARPA acquisitions carry no source zone and must not alarm.
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    /// One blob of the track `feed_guard_zone_target` builds, `i` hits in,
    /// lying in guard zone `zone`.
    fn hit_in_zone(manager: &mut TrackerManager, radar_key: &str, spoke: u16, zone: u8, i: u64) {
        hit_in_zones(manager, radar_key, spoke, &[zone], i);
    }

    /// One blob of that track, lying in the guard zones `zones`.
    fn hit_in_zones(
        manager: &mut TrackerManager,
        radar_key: &str,
        spoke: u16,
        zones: &[u8],
        i: u64,
    ) {
        let mut blob = make_blob(spoke, 256 - 2 * i as usize, 30.0);
        blob.in_guard_zones = zones.to_vec();
        manager.process_blob(BlobMessage {
            radar_key: radar_key.to_string(),
            blob,
            context: make_context(1000 + i * 3000, spoke),
        });
    }

    /// Acquire by hand where the first blob of `hit_in_zones` lies, so the
    /// track's echoes update the acquired target rather than start a new one.
    fn click_at_first_hit(manager: &mut TrackerManager, radar_key: &str) {
        let click = blob_to_position(&make_blob(0, 256, 30.0), &make_context(1000, 0)).unwrap();
        manager.process_marpa(MarpaRequest {
            radar_key: radar_key.to_string(),
            position: click,
            radar_position: Some(GeoPosition::new(52.0, 4.0)),
            time: 500,
            size_meters: 30.0,
        });
    }

    #[test]
    fn guard_zone_alerts_when_a_tracked_target_drives_in() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS - 1);
        promote_outside_guard_zone(&mut manager, "nav1", 0);
        hit_in_zone(&mut manager, "nav1", 0, 2, PROMOTING_HITS);
        hit_in_zone(&mut manager, "nav1", 0, 2, PROMOTING_HITS + 1);
        // Once on entry, not on every sweep it stays inside.
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(
                "notifications.radar.nav1.guardZone.2".to_string(),
                "alert".to_string()
            )]
        );
    }

    #[test]
    fn guard_zone_alerts_again_when_a_lost_target_returns_inside() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        for _ in 0..LOST_REVOLUTION_COUNT {
            manager.process_revolution("nav1", None);
        }
        let target_id = first_target_id(&manager, "nav1");
        assert_eq!(
            manager.per_radar_trackers["nav1"]
                .get_target(target_id)
                .unwrap()
                .status,
            TargetStatus::Lost
        );
        hit_in_zone(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        assert_eq!(first_target_id(&manager, "nav1"), target_id);

        let zone1 = "notifications.radar.nav1.guardZone.1".to_string();
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![
                (zone1.clone(), "alert".to_string()),
                (zone1.clone(), "normal".to_string()),
                (zone1, "alert".to_string()),
            ]
        );
    }

    /// In merged mode another radar's echo of the shared target neither
    /// clears the first radar's alarm nor counts as a new entry, and
    /// neither does the first radar seeing it again.
    #[test]
    fn guard_zone_alerts_once_for_a_merged_target_seen_by_two_radars() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        feed_guard_zone_target(&mut manager, "nav1", 0, 1, PROMOTING_HITS);
        hit_in_zone(&mut manager, "nav2", 0, 1, PROMOTING_HITS);
        manager.process_revolution("nav1", None);
        hit_in_zone(&mut manager, "nav1", 0, 1, PROMOTING_HITS + 1);

        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(
                "notifications.radar.nav1.guardZone.1".to_string(),
                "alert".to_string()
            )]
        );
    }

    /// With overlapping zones an echo lies in both; a target that held zone
    /// 2 before it went Lost returns to zone 2, not to the lower-numbered 1.
    #[test]
    fn guard_zone_alerts_again_for_the_held_zone_when_zones_overlap() {
        let (mut manager, rx) = make_test_manager_with_rx();
        feed_guard_zone_target(&mut manager, "nav1", 0, 2, PROMOTING_HITS);
        for _ in 0..LOST_REVOLUTION_COUNT {
            manager.process_revolution("nav1", None);
        }
        hit_in_zones(&mut manager, "nav1", 0, &[1, 2], PROMOTING_HITS);

        let zone2 = "notifications.radar.nav1.guardZone.2".to_string();
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![
                (zone2.clone(), "alert".to_string()),
                (zone2.clone(), "normal".to_string()),
                (zone2, "alert".to_string()),
            ]
        );
    }

    #[test]
    fn guard_zone_alerts_when_a_manual_target_drives_in() {
        let (mut manager, rx) = make_test_manager_with_rx();
        click_at_first_hit(&mut manager, "nav1");
        hit_in_zones(&mut manager, "nav1", 0, &[], 0);
        hit_in_zone(&mut manager, "nav1", 0, 1, 1);

        let target_id = first_target_id(&manager, "nav1");
        assert_eq!(
            manager.per_radar_trackers["nav1"]
                .get_target(target_id)
                .unwrap()
                .source_zone,
            Some(1)
        );
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(
                "notifications.radar.nav1.guardZone.1".to_string(),
                "alert".to_string()
            )]
        );
    }

    /// The user clicked the target where it lies, so the zone it lies in is
    /// no news.
    #[test]
    fn guard_zone_stays_silent_for_a_manual_target_clicked_inside() {
        let (mut manager, rx) = make_test_manager_with_rx();
        click_at_first_hit(&mut manager, "nav1");
        for i in 0..PROMOTING_HITS {
            hit_in_zone(&mut manager, "nav1", 0, 1, i);
        }
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    #[test]
    fn guard_zone_alerts_when_a_manual_target_clicked_inside_comes_back() {
        let (mut manager, rx) = make_test_manager_with_rx();
        click_at_first_hit(&mut manager, "nav1");
        hit_in_zone(&mut manager, "nav1", 0, 1, 0);
        hit_in_zones(&mut manager, "nav1", 0, &[], 1);
        hit_in_zone(&mut manager, "nav1", 0, 1, 2);
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(
                "notifications.radar.nav1.guardZone.1".to_string(),
                "alert".to_string()
            )]
        );
    }

    /// Clicked where two zones overlap, the target was clicked in both, so
    /// leaving one while it stays in the other is no entry.
    #[test]
    fn guard_zone_stays_silent_for_a_manual_target_clicked_in_overlapping_zones() {
        let (mut manager, rx) = make_test_manager_with_rx();
        click_at_first_hit(&mut manager, "nav1");
        hit_in_zones(&mut manager, "nav1", 0, &[1, 2], 0);
        for i in 1..PROMOTING_HITS {
            hit_in_zone(&mut manager, "nav1", 0, 2, i);
        }
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    /// Clicked zones are the clicked radar's: another radar's zone 1 is a
    /// zone of its own, which the target entering it is news for.
    #[test]
    fn guard_zone_alerts_for_a_merged_manual_target_entering_another_radars_zone() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        click_at_first_hit(&mut manager, "nav1");
        hit_in_zone(&mut manager, "nav1", 0, 1, 0);
        hit_in_zones(&mut manager, "nav2", 0, &[], 1);
        for i in 2..PROMOTING_HITS + 2 {
            hit_in_zone(&mut manager, "nav2", 0, 1, i);
        }
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(
                "notifications.radar.nav2.guardZone.1".to_string(),
                "alert".to_string()
            )]
        );
    }

    /// The zones the user clicked in are the clicked radar's, even when
    /// another radar of a merged set saw the target first.
    #[test]
    fn guard_zone_stays_silent_for_a_merged_manual_target_first_seen_by_another_radar() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        click_at_first_hit(&mut manager, "nav1");
        hit_in_zones(&mut manager, "nav2", 0, &[], 0);
        for i in 1..PROMOTING_HITS + 1 {
            hit_in_zone(&mut manager, "nav1", 0, 1, i);
        }
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    /// A manual target that drives into a zone before it has the updates to
    /// promote alarms on entry, and its promotion adds no second alarm.
    #[test]
    fn guard_zone_alerts_once_for_a_manual_target_entering_before_promotion() {
        let (mut manager, rx) = make_test_manager_with_rx();
        click_at_first_hit(&mut manager, "nav1");
        hit_in_zones(&mut manager, "nav1", 0, &[], 0);
        for i in 1..PROMOTING_HITS + 2 {
            hit_in_zone(&mut manager, "nav1", 0, 1, i);
        }
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(
                "notifications.radar.nav1.guardZone.1".to_string(),
                "alert".to_string()
            )]
        );
    }

    /// Clicked in zone 2 only, the target entering zone 1 as well is news,
    /// even though it never left zone 2.
    #[test]
    fn guard_zone_alerts_once_when_a_manual_target_reaches_into_a_second_zone() {
        let (mut manager, rx) = make_test_manager_with_rx();
        click_at_first_hit(&mut manager, "nav1");
        hit_in_zone(&mut manager, "nav1", 0, 2, 0);
        for i in 1..PROMOTING_HITS {
            hit_in_zones(&mut manager, "nav1", 0, &[1, 2], i);
        }
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(
                "notifications.radar.nav1.guardZone.1".to_string(),
                "alert".to_string()
            )]
        );
    }

    /// Clicked in zones 1 and 2, the target stays silent while it is still
    /// in zone 2, but leaving zone 1 and coming back is an entry: exactly
    /// one zone 1 alarm.
    #[test]
    fn guard_zone_alerts_once_when_a_manual_target_returns_to_a_zone_it_left() {
        let (mut manager, rx) = make_test_manager_with_rx();
        click_at_first_hit(&mut manager, "nav1");
        hit_in_zones(&mut manager, "nav1", 0, &[1, 2], 0);
        hit_in_zone(&mut manager, "nav1", 0, 2, 1);
        hit_in_zone(&mut manager, "nav1", 0, 2, 2);
        for i in 3..PROMOTING_HITS + 3 {
            hit_in_zones(&mut manager, "nav1", 0, &[1, 2], i);
        }
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(
                "notifications.radar.nav1.guardZone.1".to_string(),
                "alert".to_string()
            )]
        );
    }

    /// Each radar has its own guard zones, so another radar seeing the
    /// target outside its zones says nothing about the zones it was clicked
    /// in on the first radar.
    #[test]
    fn guard_zone_stays_silent_for_a_merged_manual_target_seen_outside_by_another_radar() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        click_at_first_hit(&mut manager, "nav1");
        hit_in_zones(&mut manager, "nav1", 0, &[1, 2], 0);
        hit_in_zones(&mut manager, "nav2", 0, &[], 1);
        for i in 2..PROMOTING_HITS {
            hit_in_zone(&mut manager, "nav1", 0, 1, i);
        }
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    /// After a noisy measurement the Kalman filter's smoothed position
    /// is significantly closer to the true track than the raw last
    /// measurement. `compute_danger` uses the smoothed position; this
    /// test confirms that feeding the raw `target.position` into the
    /// same CPA math produces a materially different result, so the
    /// noise suppression at the API boundary is real.
    #[test]
    fn compute_danger_uses_filtered_position_not_raw_measurement() {
        use super::super::tracker::{CandidateSource, TargetCandidate, TargetTracker};
        use crate::radar::cpa::calculate_cpa_from_motion;

        let radar_pos = GeoPosition::new(52.0, 4.0);
        let max_speed = SpokeContext::max_speed_from_mode(2);

        // Target starts ~400m north and closes due south at ~10 m/s for
        // 6 clean revolutions (the Kalman filter has fully converged).
        let mut tracker = TargetTracker::new_merged();
        let lat_step = 30.0 / super::super::METERS_PER_DEGREE_LATITUDE;
        let start_lat = 52.0 + 400.0 / super::super::METERS_PER_DEGREE_LATITUDE;
        for i in 0..6u64 {
            tracker.process_candidate(TargetCandidate {
                time: i * 3000,
                position: GeoPosition::new(start_lat - lat_step * i as f64, 4.0),
                size_meters: 30.0,
                radar_key: "test".to_string(),
                radar_position: Some(radar_pos),
                max_target_speed_ms: max_speed,
                position_covariance: TEST_COV,
                source: CandidateSource::GuardZone(1),
                has_doppler: false,
            });
        }

        // One badly noisy measurement: ~65m east of the true track. It stays
        // inside the gate of a confirmed 10 m/s target, which is sized by its
        // own speed: 80 m sideways in one sweep would be a different echo,
        // not noise on this one.
        let lon_noise = 65.0 / super::super::meters_per_degree_longitude(&52.0);
        let noisy_true_lat = start_lat - lat_step * 6.0;
        let noisy_true_lon = 4.0 + lon_noise;
        tracker.process_candidate(TargetCandidate {
            time: 6 * 3000,
            position: GeoPosition::new(noisy_true_lat, noisy_true_lon),
            size_meters: 30.0,
            radar_key: "test".to_string(),
            radar_position: Some(radar_pos),
            max_target_speed_ms: max_speed,
            position_covariance: TEST_COV,
            source: CandidateSource::GuardZone(1),
            has_doppler: false,
        });

        let target = tracker.get_active_targets().next().unwrap();

        // Smoothed CPA: compute_danger uses target.predict_position
        // (the Kalman state).
        let smoothed = compute_danger(target, &radar_pos, 0.0, 0.0);
        assert!(smoothed.tcpa > 0.0, "expected closing geometry");

        // Raw CPA: same math but fed with target.position (the raw
        // 65m-east last measurement) instead of the filtered estimate.
        let raw = calculate_cpa_from_motion(
            radar_pos,
            0.0,
            0.0,
            target.position,
            target.sog.unwrap(),
            target.cog.unwrap(),
        )
        .expect("raw CPA should also be a closing situation");

        // The smoothed Kalman position barely moved (it weights the noisy
        // measurement against many clean priors), while the raw position is
        // exactly the 65m-east noise. So the raw CPA should be materially
        // larger than the smoothed CPA.
        assert!(
            raw.cpa > smoothed.cpa + 30.0,
            "raw CPA ({:.1}m) should be ≥ 30m larger than smoothed CPA ({:.1}m); \
             the Kalman state must filter the noise spike",
            raw.cpa,
            smoothed.cpa
        );
    }

    const TRACKING: &str = "notifications.radar.nav1.targetTracking";

    fn without_heading() -> MissingInputs {
        MissingInputs::of(true, false, true, false)
    }

    #[test]
    fn missing_heading_raises_an_alarm_every_revolution() {
        let (mut manager, rx) = make_test_manager_with_rx();
        manager.report_missing_inputs("nav1", without_heading());
        manager.report_missing_inputs("nav1", without_heading());
        // Repeated, so a client that subscribes later still learns of it.
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![
                (TRACKING.to_string(), "alarm".to_string()),
                (TRACKING.to_string(), "alarm".to_string())
            ]
        );
    }

    #[test]
    fn returning_inputs_clear_the_alarm_once() {
        let (mut manager, rx) = make_test_manager_with_rx();
        manager.report_missing_inputs("nav1", without_heading());
        manager.report_missing_inputs("nav1", MissingInputs::default());
        manager.report_missing_inputs("nav1", MissingInputs::default());
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![
                (TRACKING.to_string(), "alarm".to_string()),
                (TRACKING.to_string(), "normal".to_string())
            ]
        );
    }

    #[test]
    fn a_radar_with_every_input_stays_quiet() {
        let (mut manager, rx) = make_test_manager_with_rx();
        manager.report_missing_inputs("nav1", MissingInputs::default());
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    #[test]
    fn each_radar_reports_its_own_inputs() {
        let (mut manager, rx) = make_test_manager_with_rx_mode(true);
        manager.report_missing_inputs("nav1", without_heading());
        manager.report_missing_inputs("nav2", MissingInputs::default());
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![(TRACKING.to_string(), "alarm".to_string())]
        );
    }

    #[test]
    fn a_radar_used_only_for_its_picture_never_warns() {
        let (mut manager, rx) = make_test_manager_with_rx();
        manager.report_inputs("nav1", without_heading(), false);
        assert!(notifications(&drain_sk_deltas(rx)).is_empty());
    }

    #[test]
    fn a_guard_zone_or_a_target_puts_tracking_in_use() {
        let (mut manager, rx) = make_test_manager_with_rx();
        manager.report_inputs("nav1", without_heading(), true);
        manager.report_inputs("nav1", without_heading(), false);
        manager.process_marpa(MarpaRequest {
            radar_key: "nav1".to_string(),
            position: GeoPosition::new(52.001, 4.001),
            radar_position: None,
            time: 1000,
            size_meters: 30.0,
        });
        manager.report_inputs("nav1", without_heading(), false);
        // Zone on: alarm; zone off: cleared; a target acquired: alarm again
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![
                (TRACKING.to_string(), "alarm".to_string()),
                (TRACKING.to_string(), "normal".to_string()),
                (TRACKING.to_string(), "alarm".to_string())
            ]
        );
    }

    /// A radar in standby reports its inputs without a revolution: the
    /// notification follows, and its targets do not age.
    #[test]
    fn inputs_report_without_counting_a_revolution() {
        let (mut manager, rx) = make_test_manager_with_rx();
        manager.handle_input(TrackerInput::Revolution {
            radar_key: "nav1".to_string(),
            radar_position: None,
            missing: without_heading(),
            tracking_requested: true,
            show_acquiring: false,
            held_spots: HeldSpots::default(),
        });
        manager.handle_input(TrackerInput::Inputs {
            radar_key: "nav1".to_string(),
            missing: MissingInputs::default(),
            tracking_requested: true,
            show_acquiring: false,
        });
        assert_eq!(
            notifications(&drain_sk_deltas(rx)),
            vec![
                (TRACKING.to_string(), "alarm".to_string()),
                (TRACKING.to_string(), "normal".to_string())
            ]
        );
        assert_eq!(manager.per_radar_trackers["nav1"].revolution_count(), 1);
    }

    /// One MARPA target on each of `nav1` and `nav2`, as in #933.
    fn one_target_per_radar(merge_mode: bool) -> (TrackerManager, [u64; 2]) {
        let (mut manager, _rx) = make_test_manager_with_rx_mode(merge_mode);
        let ids = ["nav1", "nav2"].map(|radar_key| {
            manager.process_marpa(MarpaRequest {
                radar_key: radar_key.to_string(),
                position: GeoPosition::new(52.001, 4.001),
                radar_position: Some(GeoPosition::new(52.0, 4.0)),
                time: 1000,
                size_meters: 30.0,
            })
        });
        (manager, ids)
    }

    fn listed(manager: &TrackerManager, radar_key: Option<&str>) -> Vec<u64> {
        let mut ids: Vec<u64> = manager
            .get_targets_api(radar_key, None)
            .iter()
            .map(|t| t.id)
            .collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn a_radar_lists_only_its_own_targets() {
        let (manager, [nav1, nav2]) = one_target_per_radar(false);
        assert_eq!(listed(&manager, Some("nav1")), vec![nav1]);
        assert_eq!(listed(&manager, Some("nav2")), vec![nav2]);
        assert_eq!(listed(&manager, Some("nav3")), Vec::<u64>::new());
        assert_eq!(listed(&manager, None), vec![nav1, nav2]);
    }

    #[test]
    fn merged_targets_are_listed_for_every_radar() {
        let (manager, ids) = one_target_per_radar(true);
        let mut all = ids.to_vec();
        all.sort_unstable();
        assert_eq!(listed(&manager, Some("nav1")), all);
        assert_eq!(listed(&manager, Some("nav2")), all);
    }
}
