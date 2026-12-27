use std::f64::consts::{PI, TAU};
use std::time::Duration;

use num_traits::FromPrimitive;
use tokio::time::{Instant, interval};
use tokio_graceful_shutdown::SubsystemHandle;

use super::coast_echo::{COAST_FRAY, CoastEcho, widen_by_beam};
use super::command::Command;
use super::land::{Coast, LAND_DEPTH};
use super::marks;
use super::receiver::{RangeTable, Receiver};
use super::world::{Echo, EmulatorWorld, TURN_RADIUS, TurnProgress};
use super::{EMULATOR_RANGES, Geometry, get_initial_position, spoke_step};
use crate::Cli;
use crate::radar::settings::{ControlId, ControlUpdate};
use crate::radar::spoke::GenericSpoke;
use crate::radar::{
    CommonRadar, DopplerMode, FRAC_NM_2, GeoPosition, KN_TO_MS, Power, RadarError, RadarInfo,
    SharedRadars,
};

// Rotation speed: ~24 RPM = 2.5 seconds per rotation
const ROTATION_TIME_MS: u64 = 2500;
const SPOKES_PER_BATCH: usize = 32; // Like Navico

/// Doppler speed threshold until a client sets one, in m/s (about 2 kn).
const DEFAULT_DOPPLER_THRESHOLD: f64 = 1.0;
/// Echo strength occupies the low nibble of a pixel; the legend's
/// Doppler colours sit above it.
const INTENSITY_MASK: u8 = 0x0f;
/// The speed threshold control's wire unit is cm/s.
const CM_PER_M: f64 = 100.0;

// Conversion constants
const DEG_TO_RAD: f64 = PI / 180.0;

/// Half the antenna's horizontal beam width, in radians. An echo spreads
/// over that much of the picture to either side, as on a real radar, so a
/// small boat far out shows as an arc rather than a speck or not at all.
const HALF_BEAM_WIDTH: f64 = 1.0 * DEG_TO_RAD;
/// Land's strongest patches return strongly, but less than a ship's steel
const LAND_INTENSITY: u8 = 14;
/// An echo is never shorter than this many pixels along a spoke, as a
/// radar pulse has a length of its own.
const MIN_ECHO_PIXELS: f64 = 2.0;

pub(crate) struct EmulatorReportReceiver {
    common: CommonRadar,
    command_sender: Option<Command>,

    // Emulator state
    world: EmulatorWorld,
    /// Where the test scenario in `world` was built around
    world_origin: GeoPosition,
    coast: CoastView,
    boat_position: GeoPosition,
    boat_heading: f64,  // degrees
    boat_speed: f64,    // knots
    current_range: u32, // meters
    transmitting: bool,

    /// Another navigation source places the boat, so the emulator does not
    /// move it or publish its navigation.
    following: bool,

    // Turn state for course reversal loop
    boat_turn: Option<TurnProgress>,
    initial_lon: f64,

    // Spoke generation state
    geometry: Geometry,
    current_spoke: u16,
    spoke_step: u16,
    doppler_mode: DopplerMode,
    doppler_threshold: f64, // m/s
    receiver: Receiver,
    /// What the receiver's pixels need of their range, kept from batch to
    /// batch for as long as the settings and the range scale stay.
    range_table: Option<RangeTable>,
    last_update: Instant,
    rotation_count: u32,
}

impl EmulatorReportReceiver {
    pub(crate) fn new(args: &Cli, info: RadarInfo, radars: SharedRadars) -> Self {
        let key = info.key();

        log::debug!("{}: Creating EmulatorReportReceiver", key);

        let (initial_pos, heading, speed) = get_initial_position(args);

        // Create command sender
        let command_sender = Some(Command::new(info.clone()));

        // Guard zone is set in create_emulator_radar() before this point,
        // either from persistence or as a default for ARPA testing

        let control_update_rx = info.control_update_subscribe();
        let arpa_tx = radars.get_arpa_tx();
        let common = CommonRadar::new(args, key, info, radars, control_update_rx, false, arpa_tx);

        // Create the world simulation
        let mut world = EmulatorWorld::new(initial_pos);
        if let Some(path) = args.emulator_marks.as_deref() {
            match marks::load(path) {
                Ok(found) => {
                    if let Some(left_out) = found.left_out() {
                        log::warn!("Emulator: {} left out {left_out}", path.display());
                    }
                    world.set_marks(found.marks);
                }
                Err(e) => log::error!("Emulator: no marks: {e}"),
            }
        }
        let coast = args
            .emulator_land
            .as_deref()
            .and_then(|path| match Coast::load(path) {
                Ok(coast) => Some(coast),
                Err(e) => {
                    log::error!("Emulator: no land: {e}");
                    None
                }
            });

        EmulatorReportReceiver {
            common,
            command_sender,
            world,
            world_origin: initial_pos,
            coast: CoastView::new(coast),
            boat_position: initial_pos,
            boat_heading: heading,
            boat_speed: speed,
            current_range: FRAC_NM_2 as u32, // Default 1/2 nm
            transmitting: false,
            following: false,
            boat_turn: None,
            initial_lon: initial_pos.lon(),
            geometry: Geometry::new(args),
            current_spoke: 0,
            spoke_step: spoke_step(args),
            doppler_mode: DopplerMode::None,
            doppler_threshold: DEFAULT_DOPPLER_THRESHOLD,
            receiver: Receiver::default(),
            range_table: None,
            last_update: Instant::now(),
            rotation_count: 0,
        }
    }

    pub(super) async fn run(mut self, subsys: &mut SubsystemHandle) -> Result<(), RadarError> {
        // Set initial status to Transmit in emulator mode
        self.common
            .set_value(&ControlId::Power, Power::Transmit as i32 as f64);
        self.transmitting = true;

        // Set initial range value in controls
        self.common
            .set_value(&ControlId::Range, self.current_range as f64);
        self.common
            .set_value(&ControlId::Doppler, self.doppler_mode as i32 as f64);
        self.common.set_value(
            &ControlId::DopplerSpeedThreshold,
            self.doppler_threshold * CM_PER_M,
        );
        self.report_receiver();

        let mut spoke_interval = interval(batch_interval(self.geometry.spokes, self.spoke_step));

        // A source that already reports the boat places it before the
        // emulator publishes a position of its own
        self.follow_own_ship();
        self.refresh_coast();
        self.update_navdata();

        loop {
            tokio::select! {
                _ = subsys.on_shutdown_requested() => {
                    log::debug!("{}: shutdown", self.common.key);
                    return Ok(());
                }

                _ = spoke_interval.tick() => {
                    // The emulator is its own radar, so it is never silent.
                    self.common.info.mark_input();
                    let rotation_ended = self.transmitting && self.generate_spoke_batch();
                    self.update_boat_position();
                    // From where the boat is now, as the next rotation sees it
                    if rotation_ended {
                        self.refresh_coast();
                        super::truth::publish(|| super::truth::Truth {
                            time_ms: crate::radar::spoke_clock_ms(),
                            own: (self.boat_position.lat(), self.boat_position.lon()),
                            boats: self.world.truth(),
                        });
                    }
                    self.update_navdata();
                }

                r = self.common.control_update_rx.recv() => {
                    if let Ok(cu) = r {
                        self.handle_control_update(cu).await;
                    }
                }
            }
        }
    }

    async fn handle_control_update(&mut self, control_update: ControlUpdate) {
        let cv = &control_update.control_value;

        match cv.id {
            ControlId::Power => {
                if let Some(ref value) = cv.value {
                    match Power::from_value(value) {
                        Ok(Power::Transmit) => {
                            log::info!("{}: Starting transmission", self.common.key);
                            self.transmitting = true;
                            // The boat moved on while no rotation refreshed it
                            self.refresh_coast();
                            self.common
                                .set_value(&ControlId::Power, Power::Transmit as i32 as f64);
                        }
                        Ok(Power::Standby) => {
                            log::info!("{}: Stopping transmission (standby)", self.common.key);
                            self.transmitting = false;
                            self.common
                                .set_value(&ControlId::Power, Power::Standby as i32 as f64);
                        }
                        Ok(Power::Off) => {
                            log::info!("{}: Power off", self.common.key);
                            self.transmitting = false;
                            self.common
                                .set_value(&ControlId::Power, Power::Off as i32 as f64);
                        }
                        Ok(Power::Preparing | Power::Fault) | Err(_) => {}
                    }
                }
            }
            ControlId::Range => {
                if let Some(ref value) = cv.value
                    && let Some(range_val) = value.as_f64()
                {
                    let range = clamp_range(range_val);
                    log::debug!("{}: Range changed to {} m", self.common.key, range);
                    self.current_range = range;
                    self.common.set_value(&ControlId::Range, range as f64);
                    self.refresh_coast();
                }
            }
            ControlId::Doppler => {
                if let Some(mode) = cv.value.as_ref().and_then(|v| v.as_f64()) {
                    self.doppler_mode =
                        DopplerMode::from_i32(mode as i32).unwrap_or(DopplerMode::None);
                    self.common
                        .set_value(&ControlId::Doppler, self.doppler_mode as i32 as f64);
                }
            }
            ControlId::DopplerSpeedThreshold => {
                if let Some(threshold) = cv.value.as_ref().and_then(|v| v.as_f64()) {
                    self.doppler_threshold = threshold;
                    self.common
                        .set_value(&ControlId::DopplerSpeedThreshold, threshold * CM_PER_M);
                }
            }
            ControlId::Gain | ControlId::Sea | ControlId::Rain => {
                match Receiver::requested(cv.id, cv.as_f64().ok()) {
                    Ok(value) => {
                        match cv.id {
                            ControlId::Gain => self.receiver.set_gain(value, cv.auto),
                            ControlId::Sea => self.receiver.set_sea(value, cv.auto),
                            _ => self.receiver.set_rain(value, cv.auto),
                        }
                        self.report_receiver();
                    }
                    Err(e) => {
                        let e = RadarError::ControlError(e);
                        if let Err(e) = self
                            .common
                            .info
                            .controls
                            .send_error_to_client(control_update.reply_tx.clone(), cv, &e)
                            .await
                        {
                            log::warn!("{}: {}", self.common.key, e);
                        }
                    }
                }
            }
            _ => {
                // Forward other control updates to command sender
                let _ = self
                    .common
                    .process_control_update(control_update, &mut self.command_sender)
                    .await;
            }
        }
    }

    fn update_boat_position(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_update);
        self.last_update = now;
        let elapsed_secs = elapsed.as_secs_f64();

        if !self.follow_own_ship() {
            self.move_boat(elapsed_secs);
        }

        // Always update world (moving targets) even when boat is stationary
        self.world.update(elapsed_secs);
    }

    /// Move the emulator's own boat along its course, turning it round at
    /// the ends of its run.
    fn move_boat(&mut self, elapsed_secs: f64) {
        if let Some(mut turn) = self.boat_turn.take() {
            let speed_ms = self.boat_speed * KN_TO_MS;
            let angular_velocity = speed_ms / turn.radius;
            turn.turned += angular_velocity * elapsed_secs;

            if turn.turned >= PI {
                // Turn complete: snap to final position
                let final_bearing = if turn.clockwise {
                    turn.start_bearing + PI
                } else {
                    turn.start_bearing - PI
                };
                self.boat_position = turn
                    .center
                    .position_from_bearing(final_bearing, turn.radius);
                self.boat_heading = (turn.start_heading + 180.0) % 360.0;
                log::info!(
                    "Emulator: turn complete, now heading {:.0}°",
                    self.boat_heading
                );
            } else {
                let current_bearing = if turn.clockwise {
                    turn.start_bearing + turn.turned
                } else {
                    turn.start_bearing - turn.turned
                };
                self.boat_position = turn
                    .center
                    .position_from_bearing(current_bearing, turn.radius);
                let heading_delta_deg = turn.turned.to_degrees();
                self.boat_heading = if turn.clockwise {
                    (turn.start_heading + heading_delta_deg) % 360.0
                } else {
                    (turn.start_heading - heading_delta_deg + 360.0) % 360.0
                };
                self.boat_turn = Some(turn);
            }
        } else if self.boat_speed != 0.0 {
            // Straight-line movement
            let distance = self.boat_speed * KN_TO_MS * elapsed_secs;
            let heading_rad = self.boat_heading * DEG_TO_RAD;
            self.boat_position = self
                .boat_position
                .position_from_bearing(heading_rad, distance);

            self.check_turn_trigger();
        }
    }

    /// Take the boat's position and heading from another navigation source
    /// while one reports them, such as the Signal K server mayara reads its
    /// navigation from. Returns whether it does.
    fn follow_own_ship(&mut self) -> bool {
        let own_ship = crate::navdata::external_own_ship();
        if own_ship.is_some() != self.following {
            self.following = own_ship.is_some();
            self.world.show_test_scenario(!self.following);
            if self.following {
                log::info!("Emulator: following own ship from the navigation source");
                crate::navdata::withdraw_emulator_nav();
            } else {
                log::info!("Emulator: navigation source went quiet, moving the boat itself");
            }
        }
        let Some(own_ship) = own_ship else {
            return false;
        };
        (self.boat_position, self.boat_heading) = place_boat(own_ship, self.boat_heading);
        self.boat_turn = None;
        if out_of_sight(&self.world_origin, &self.boat_position, self.current_range) {
            log::info!("Emulator: moving the test scenario to where the boat now is");
            self.world.rebuild_around(self.boat_position);
            self.world_origin = self.boat_position;
            self.initial_lon = self.boat_position.lon();
        }
        true
    }

    /// Check whether the boat should initiate a half-circle turn to reverse course.
    /// Going west: turn when only 2 targets remain visible within radar range.
    /// Going east: turn when back at the original starting longitude.
    fn check_turn_trigger(&mut self) {
        let heading_west = self.boat_heading > 180.0 && self.boat_heading < 360.0;
        let heading_east = self.boat_heading > 0.0 && self.boat_heading < 180.0;

        if heading_west {
            let visible = self
                .world
                .count_visible_targets(&self.boat_position, self.current_range as f64);
            if visible <= 2 {
                log::info!(
                    "Emulator: only {} targets visible at range {}m, initiating turn",
                    visible,
                    self.current_range
                );
                self.start_boat_turn();
            }
        } else if heading_east && self.boat_position.lon() >= self.initial_lon {
            log::info!("Emulator: back at starting longitude, initiating turn");
            self.start_boat_turn();
        }
    }

    /// Start a starboard (clockwise) half-circle turn for the boat and
    /// port (counterclockwise) turns for all linear targets.
    fn start_boat_turn(&mut self) {
        let heading_rad = self.boat_heading * DEG_TO_RAD;
        // Starboard (right) = heading + π/2
        let center_bearing = heading_rad + PI / 2.0;
        let center = self
            .boat_position
            .position_from_bearing(center_bearing, TURN_RADIUS);
        let start_bearing = center_bearing + PI;

        log::info!(
            "Emulator: starboard turn at ({:.6}, {:.6}), heading {:.0}°",
            self.boat_position.lat(),
            self.boat_position.lon(),
            self.boat_heading
        );

        self.boat_turn = Some(TurnProgress {
            center,
            radius: TURN_RADIUS,
            start_bearing,
            start_heading: self.boat_heading,
            turned: 0.0,
            clockwise: true,
        });

        // All linear targets turn port (counterclockwise)
        self.world.reverse_all_targets(TURN_RADIUS);
    }

    fn update_navdata(&self) {
        if self.following {
            return;
        }
        crate::navdata::set_position(
            Some(self.boat_position.lat()),
            Some(self.boat_position.lon()),
            crate::navdata::EMULATOR_SOURCE,
        );
        crate::navdata::set_heading_true(
            Some(self.boat_heading * DEG_TO_RAD),
            crate::navdata::EMULATOR_SOURCE,
        );
        crate::navdata::set_emulator_course(
            self.boat_heading * DEG_TO_RAD,
            self.boat_speed * KN_TO_MS,
        );
    }

    /// Returns whether the batch finished a rotation.
    fn generate_spoke_batch(&mut self) -> bool {
        self.common.new_spoke_message();

        // Update the world's local coordinate cache once per batch
        self.world.update_cache(
            &self.boat_position,
            self.meters_per_pixel() * MIN_ECHO_PIXELS,
            spoke_range(self.current_range) as f64,
        );
        let legend = self.common.info.get_legend();
        let doppler = DopplerColors::new(
            legend.doppler_approaching,
            legend.doppler_receding,
            self.doppler_mode,
            self.doppler_threshold,
        );

        let coast_echo = CoastEcho::new(
            &self.boat_position,
            self.meters_per_pixel(),
            LAND_DEPTH,
            LAND_INTENSITY,
            HALF_BEAM_WIDTH,
            self.rotation_count,
        );

        let range_table = self
            .range_table
            .take()
            .filter(|table| {
                table.is_for(
                    &self.receiver,
                    self.meters_per_pixel(),
                    self.geometry.spoke_len,
                )
            })
            .unwrap_or_else(|| {
                RangeTable::new(
                    &self.receiver,
                    self.meters_per_pixel(),
                    self.geometry.spoke_len,
                )
            });

        let mut rotation_ended = false;
        for _ in 0..SPOKES_PER_BATCH {
            let spoke_data =
                self.generate_spoke(self.current_spoke, &doppler, &coast_echo, &range_table);

            // Heading counted in spokes, matching the convention every
            // brand's normalized `add_spoke` heading uses now.
            let heading_spoke = ((self.boat_heading / 360.0) * self.geometry.spokes as f64) as u16;

            self.common.add_spoke(
                spoke_range(self.current_range),
                self.current_spoke,
                Some(heading_spoke),
                spoke_data,
            );

            let new_spoke = next_spoke(self.current_spoke, self.spoke_step, self.geometry.spokes);
            if new_spoke < self.current_spoke {
                // Rotation wrapped - broadcast heading to ensure GUI receives it
                self.rotation_count += 1;
                rotation_ended = true;
                self.refresh_ais();
                if !self.following {
                    crate::navdata::broadcast_heading(crate::navdata::EMULATOR_SOURCE);
                }
            }
            self.current_spoke = new_spoke;
        }

        self.range_table = Some(range_table);
        self.common.send_spoke_message();
        rotation_ended
    }

    fn generate_spoke(
        &self,
        spoke_angle: u16,
        doppler: &DopplerColors,
        coast_echo: &CoastEcho,
        range_table: &RangeTable,
    ) -> GenericSpoke {
        // Convert spoke angle to world bearing
        // Spoke 0 = boat heading, increases clockwise
        let spoke_angle_deg = (spoke_angle as f64 / self.geometry.spokes as f64) * 360.0;
        let world_bearing_rad = (self.boat_heading + spoke_angle_deg) * DEG_TO_RAD;

        Sweep {
            world: &self.world,
            coast: &self.coast,
            coast_echo,
            receiver: range_table,
            doppler,
            meters_per_pixel: self.meters_per_pixel(),
            spoke_len: self.geometry.spoke_len,
            rotation: self.rotation_count,
        }
        .spoke(spoke_angle, world_bearing_rad)
    }

    /// Report the gain, sea and rain settings the picture is drawn with
    fn report_receiver(&mut self) {
        let (gain, gain_auto) = self.receiver.gain_on_wire();
        self.common
            .set_value_auto(&ControlId::Gain, gain, gain_auto);
        let (sea, sea_auto) = self.receiver.sea_on_wire();
        self.common.set_value_auto(&ControlId::Sea, sea, sea_auto);
        let (rain, rain_auto) = self.receiver.rain_on_wire();
        self.common
            .set_value_auto(&ControlId::Rain, rain, rain_auto);
    }

    /// Take the AIS vessels the navigation source reported since the last
    /// rotation, so they echo where they now are.
    fn refresh_ais(&mut self) {
        if let Some(store) = crate::navdata::get_ais_store() {
            self.world.set_ais_vessels(&store.get_all_active());
        }
    }

    /// Work out where the spokes cross land from where the boat now is.
    fn refresh_coast(&mut self) {
        self.coast.refresh(
            &self.boat_position,
            self.geometry.spokes,
            spoke_range(self.current_range) as f64,
        );
    }

    fn meters_per_pixel(&self) -> f64 {
        meters_per_pixel(self.current_range, self.geometry.spoke_len)
    }
}

/// Everything one sweep of the beam draws with
struct Sweep<'a> {
    world: &'a EmulatorWorld,
    coast: &'a CoastView,
    coast_echo: &'a CoastEcho,
    receiver: &'a RangeTable,
    doppler: &'a DopplerColors,
    meters_per_pixel: f64,
    spoke_len: usize,
    rotation: u32,
}

impl Sweep<'_> {
    /// The pixels of spoke `spoke`, at true bearing `bearing` in radians:
    /// boats, marks, land and the sea as the radar sees them, one byte each.
    fn spoke(&self, spoke: u16, bearing: f64) -> GenericSpoke {
        let (sin_b, cos_b) = bearing.sin_cos();
        let boats = self.world.boats_on_spoke(sin_b, cos_b, HALF_BEAM_WIDTH);
        let land = self.coast.on(bearing);
        (0..self.spoke_len)
            .map(|pixel| {
                let distance = pixel as f64 * self.meters_per_pixel;
                let echo = self.world.echo_fast(sin_b, cos_b, distance, &boats);
                let land_return = self.coast_echo.at(sin_b, cos_b, distance, land);
                let echo = with_land(echo, land_return);
                let shown = self.receiver.pixel(echo, spoke, pixel, self.rotation);
                self.doppler.pixel(shown)
            })
            .collect()
    }
}

/// The land's return where it is stronger than `echo`; a ship alongside a
/// quay shows on it.
fn with_land(echo: Echo, land_return: u8) -> Echo {
    if land_return > echo.intensity {
        Echo {
            intensity: land_return,
            closing_speed: 0.0,
        }
    } else {
        echo
    }
}

/// Land from `--emulator-land`, and where each spoke, by true bearing, lies
/// over it as last seen from the boat
struct CoastView {
    coast: Option<Coast>,
    spokes: Vec<Vec<(f64, f64)>>,
}

impl CoastView {
    fn new(coast: Option<Coast>) -> Self {
        CoastView {
            coast,
            spokes: Vec::new(),
        }
    }

    /// Work out where `spokes` spokes a turn, reaching `reach` meters, cross
    /// land from the boat at `boat`.
    fn refresh(&mut self, boat: &GeoPosition, spokes: usize, reach: f64) {
        if let Some(coast) = &self.coast {
            // Land just past the reach can fray inwards into it
            self.spokes = widen_by_beam(
                &coast.spokes(boat, spokes, reach + COAST_FRAY),
                HALF_BEAM_WIDTH,
            );
        }
    }

    /// The land a spoke at this true bearing, in radians, passes over.
    fn on(&self, bearing: f64) -> &[(f64, f64)] {
        if self.spokes.is_empty() {
            return &[];
        }
        let spokes = self.spokes.len();
        let spoke = (bearing.rem_euclid(TAU) / TAU * spokes as f64).round() as usize % spokes;
        &self.spokes[spoke]
    }
}

/// Whether the radar at `boat`, set to `range`, can no longer see anything of
/// a test scenario built around `origin`.
fn out_of_sight(origin: &GeoPosition, boat: &GeoPosition, range: u32) -> bool {
    const METERS_PER_DEGREE: f64 = 111_320.0;
    let reach = spoke_range(range) as f64;
    let north = (boat.lat() - origin.lat()) * METERS_PER_DEGREE;
    let east = (boat.lon() - origin.lon()) * METERS_PER_DEGREE * origin.lat().to_radians().cos();
    north.hypot(east) > reach
}

/// Where a followed source puts the boat: its position, and its heading in
/// degrees, or `heading` when the source gives neither heading nor course.
fn place_boat(
    (position, source_heading): (GeoPosition, Option<f64>),
    heading: f64,
) -> (GeoPosition, f64) {
    (position, source_heading.map_or(heading, f64::to_degrees))
}

/// Spokes paint past the range setting by this ratio, like a HALO.
const SPOKE_COVERAGE_NUMERATOR: u64 = 3;
const SPOKE_COVERAGE_DENOMINATOR: u64 = 2;

/// The distance a spoke covers, in meters. Like a HALO, the emulator paints
/// past the range setting, and it reports the distance its spokes actually
/// reach so that every echo is drawn where it is.
fn spoke_range(range: u32) -> u32 {
    u32::try_from(u64::from(range) * SPOKE_COVERAGE_NUMERATOR / SPOKE_COVERAGE_DENOMINATOR)
        .unwrap_or(u32::MAX)
}

/// The distance one pixel of a spoke covers at this range setting, in meters.
fn meters_per_pixel(range: u32, spoke_len: usize) -> f64 {
    spoke_range(range) as f64 / spoke_len as f64
}

/// A requested range in meters, held to the ranges the emulator offers. A
/// request with explicit units reaches the emulator unsnapped.
fn clamp_range(meters: f64) -> u32 {
    let shortest = *EMULATOR_RANGES.first().unwrap_or(&0) as f64;
    let longest = *EMULATOR_RANGES.last().unwrap_or(&0) as f64;
    meters.clamp(shortest, longest).round() as u32
}

fn next_spoke(spoke: u16, step: u16, spokes: usize) -> u16 {
    (spoke + step) % spokes as u16
}

/// How long the emulator waits between batches of spokes, so that a turn of
/// `spokes` spokes, of which every `step`th is sent, takes the rotation time.
fn batch_interval(spokes: usize, step: u16) -> Duration {
    let spokes_sent = (spokes as u64 / step as u64).max(1);
    Duration::from_micros(ROTATION_TIME_MS * 1000 * SPOKES_PER_BATCH as u64 / spokes_sent)
}

/// The legend colours a spoke uses for echoes moving faster than the
/// Doppler speed threshold, as the Doppler mode selects them.
struct DopplerColors {
    approaching: Option<u8>,
    receding: Option<u8>,
    threshold: f64,
}

impl DopplerColors {
    /// `approaching` and `receding` are the legend's `(first_index, count)`.
    fn new(
        approaching: Option<(u8, u8)>,
        receding: Option<(u8, u8)>,
        mode: DopplerMode,
        threshold: f64,
    ) -> Self {
        let first = |range: Option<(u8, u8)>| range.map(|(index, _)| index);
        DopplerColors {
            approaching: match mode {
                DopplerMode::None => None,
                DopplerMode::Both | DopplerMode::Approaching => first(approaching),
            },
            receding: match mode {
                DopplerMode::Both => first(receding),
                DopplerMode::None | DopplerMode::Approaching => None,
            },
            threshold,
        }
    }

    fn pixel(&self, echo: Echo) -> u8 {
        let intensity = echo.intensity & INTENSITY_MASK;
        if intensity == 0 {
            return 0;
        }
        match (self.approaching, self.receding) {
            (Some(index), _) if echo.closing_speed > self.threshold => index,
            (_, Some(index)) if echo.closing_speed < -self.threshold => index,
            _ => intensity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The emulator's default picture
    const SPOKES: usize = 2048;
    const SPOKE_LEN: usize = 1024;

    /// A coast view whose spoke `i` lies over land from `i` meters on, so a
    /// lookup shows which spoke it picked.
    fn numbered_spokes() -> CoastView {
        CoastView {
            coast: None,
            spokes: (0..SPOKES)
                .map(|i| vec![(i as f64, i as f64 + 1.0)])
                .collect(),
        }
    }

    fn spoke_picked(view: &CoastView, bearing: f64) -> usize {
        view.on(bearing)[0].0 as usize
    }

    /// Bearings pick the nearest spoke, and a bearing a whole turn on, or
    /// just short of one, is the same as north.
    #[test]
    fn a_bearing_picks_the_nearest_spoke() {
        let view = numbered_spokes();
        let step = TAU / SPOKES as f64;

        assert_eq!(spoke_picked(&view, 0.0), 0);
        assert_eq!(spoke_picked(&view, PI / 2.0), SPOKES / 4);
        assert_eq!(spoke_picked(&view, TAU - step), SPOKES - 1);
        assert_eq!(spoke_picked(&view, TAU - step / 10.0), 0);
        assert_eq!(spoke_picked(&view, TAU + step), 1);
        assert_eq!(spoke_picked(&view, -step), SPOKES - 1);
    }

    /// Without `--emulator-land`, or before the first refresh, no spoke
    /// passes over land, and a refresh leaves it so.
    #[test]
    fn without_land_no_spoke_passes_over_any() {
        let mut view = CoastView::new(None);
        assert!(view.on(0.0).is_empty());

        view.refresh(&GeoPosition::new(53.2, 5.3), SPOKES, 3000.0);
        assert!(view.on(1.0).is_empty());
    }

    /// A refresh works the spokes out from where the boat now is: land
    /// north of the boat shows ahead on the north spoke and behind on the
    /// south one once the boat has sailed past it.
    #[test]
    fn a_refresh_follows_the_boat() {
        let land = serde_json::json!({
            "type": "Polygon",
            "coordinates": [[[5.29, 53.21], [5.31, 53.21], [5.31, 53.22], [5.29, 53.22], [5.29, 53.21]]]
        });
        let path =
            std::env::temp_dir().join(format!("mayara-coast-{}.geojson", std::process::id()));
        std::fs::write(&path, land.to_string()).unwrap();
        let mut view = CoastView::new(Some(Coast::load(&path).unwrap()));
        std::fs::remove_file(&path).unwrap();

        view.refresh(&GeoPosition::new(53.2, 5.3), SPOKES, 3000.0);
        assert!(!view.on(0.0).is_empty(), "land ahead to the north");
        assert!(view.on(PI).is_empty());

        view.refresh(&GeoPosition::new(53.23, 5.3), SPOKES, 3000.0);
        assert!(view.on(0.0).is_empty());
        assert!(!view.on(PI).is_empty(), "land behind to the south");
    }

    /// Spokes reach half as far again as the range, rounded down to whole
    /// meters, and the pixels span exactly that reach.
    #[test]
    fn spoke_range_is_half_as_far_again_as_the_range() {
        assert_eq!(spoke_range(0), 0);
        assert_eq!(spoke_range(75), 112);
        let longest = *EMULATOR_RANGES.last().unwrap() as u32;
        assert_eq!(spoke_range(longest), longest * 3 / 2);
        assert_eq!(spoke_range(u32::MAX), u32::MAX);

        for range in [75, longest] {
            let reach = meters_per_pixel(range, SPOKE_LEN) * SPOKE_LEN as f64;
            assert!((reach - spoke_range(range) as f64).abs() < 1e-6, "{range}");
        }
    }

    #[test]
    fn a_range_request_is_held_to_the_emulators_ranges() {
        let shortest = *EMULATOR_RANGES.first().unwrap() as u32;
        let longest = *EMULATOR_RANGES.last().unwrap() as u32;
        assert_eq!(clamp_range(0.0), shortest);
        assert_eq!(clamp_range(1e12), longest);
        assert_eq!(clamp_range(f64::INFINITY), longest);
        assert_eq!(clamp_range(1500.4), 1500);
    }
    use std::collections::BTreeSet;

    fn one_rotation(step: u16) -> BTreeSet<u16> {
        std::iter::successors(Some(0), |&spoke| {
            Some(next_spoke(spoke, step, SPOKES)).filter(|&s| s != 0)
        })
        .collect()
    }

    /// With `--emulator-spokes`, a turn has that many spokes and still takes
    /// the rotation time, however many of them are sent.
    #[test]
    fn a_turn_takes_the_rotation_time_whatever_its_spokes() {
        let turn = Duration::from_millis(ROTATION_TIME_MS);
        for (spokes, step) in [(250, 1), (720, 1), (2048, 1), (2048, 4), (8192, 1)] {
            let batches = (spokes / step as usize) as f64 / SPOKES_PER_BATCH as f64;
            let taken = batch_interval(spokes, step).as_secs_f64() * batches;
            assert!(
                (taken - turn.as_secs_f64()).abs() < 0.001,
                "{spokes}/{step}"
            );

            let last = spokes as u16 - 1;
            assert_eq!(next_spoke(last, 1, spokes), 0, "{spokes}");
        }
        // Fewer spokes than one batch is still a wait, not a division by zero
        assert!(batch_interval(32, 4) > Duration::ZERO);
    }

    /// With `--emulator-spoke-len`, the samples of a spoke still span its reach.
    #[test]
    fn a_spoke_spans_its_reach_whatever_its_length() {
        for spoke_len in [16, 252, 705, 4096] {
            let reach = meters_per_pixel(1852, spoke_len) * spoke_len as f64;
            assert!(
                (reach - spoke_range(1852) as f64).abs() < 1e-6,
                "{spoke_len}"
            );
        }
    }

    /// A sparse emulator reports 2048 spokes but sends a quarter of them,
    /// spread evenly over the rotation, as a Furuno sends its spokes.
    #[test]
    fn a_sparse_emulator_sends_one_spoke_in_four() {
        let sent = one_rotation(4);

        assert_eq!(sent.len(), SPOKES / 4);
        assert!(sent.iter().all(|spoke| spoke % 4 == 0));
        assert_eq!(one_rotation(1).len(), SPOKES);
    }

    /// The boat goes where the followed source puts it and points where
    /// that source heads (or, without a heading, where its course goes).
    #[test]
    fn a_followed_source_places_and_points_the_boat() {
        let fix = GeoPosition::new(53.19, 5.33);

        let (position, heading) = place_boat((fix, Some(PI / 2.0)), 270.0);
        assert_eq!(position, fix);
        assert!((heading - 90.0).abs() < 1e-9);

        let (_, heading) = place_boat((fix, None), 270.0);
        assert_eq!(
            heading, 270.0,
            "keeps its heading without one from the source"
        );
    }

    /// A fix within what the radar shows at its range keeps the test scenario
    /// where it is; one beyond it moves the scenario to the boat, even when
    /// a longer range would still reach it.
    #[test]
    fn a_fix_beyond_the_displayed_range_is_out_of_sight() {
        let origin = GeoPosition::new(53.0, 5.6);
        let range = FRAC_NM_2 as u32;
        let reach = spoke_range(range) as f64;

        let near = origin.position_from_bearing(PI / 4.0, reach * 0.9);
        assert!(!out_of_sight(&origin, &near, range));
        let far = origin.position_from_bearing(PI / 4.0, reach * 1.1);
        assert!(out_of_sight(&origin, &far, range));
        let longest = *super::super::EMULATOR_RANGES.last().unwrap() as u32;
        assert!(!out_of_sight(&origin, &far, longest));
    }

    fn echo(closing_speed: f64) -> Echo {
        Echo {
            intensity: 14,
            closing_speed,
        }
    }

    const NO_ECHO: Echo = Echo {
        intensity: 0,
        closing_speed: 0.0,
    };

    /// Off land, and on a spoke without any, the echo passes unchanged.
    #[test]
    fn an_echo_off_land_passes_unchanged() {
        assert_eq!(with_land(echo(2.0), 0), echo(2.0));
        assert_eq!(with_land(NO_ECHO, 0), NO_ECHO);
    }

    /// A ship stronger than the land shows on it, Doppler colour and all;
    /// a weaker one disappears into the land's return.
    #[test]
    fn a_ship_stronger_than_the_land_shows_on_it() {
        let both = colors(DopplerMode::Both);

        let ship = |closing_speed| Echo {
            intensity: LAND_INTENSITY + 1,
            closing_speed,
        };

        assert_eq!(both.pixel(with_land(ship(2.0), LAND_INTENSITY)), 40);
        assert_eq!(
            both.pixel(with_land(ship(0.0), LAND_INTENSITY)),
            LAND_INTENSITY + 1
        );
        let weak = Echo {
            intensity: LAND_INTENSITY - 1,
            closing_speed: 2.0,
        };
        assert_eq!(both.pixel(with_land(weak, LAND_INTENSITY)), LAND_INTENSITY);
    }

    /// A generated spoke towards land shows the land's return from about
    /// where the chart has the shore, and a spoke away from it shows none.
    #[test]
    fn a_spoke_towards_land_paints_it() {
        let boat = GeoPosition::new(53.2, 5.3);
        let land = serde_json::json!({
            "type": "Polygon",
            "coordinates": [[[5.29, 53.209], [5.31, 53.209], [5.31, 53.22], [5.29, 53.22], [5.29, 53.209]]]
        });
        let path =
            std::env::temp_dir().join(format!("mayara-spoke-{}.geojson", std::process::id()));
        std::fs::write(&path, land.to_string()).unwrap();
        let mut view = CoastView::new(Some(Coast::load(&path).unwrap()));
        std::fs::remove_file(&path).unwrap();
        let range = 2000;
        view.refresh(&boat, SPOKES, spoke_range(range) as f64);
        let mut world = EmulatorWorld::new(boat);
        world.show_test_scenario(false);
        world.update_cache(&boat, 1.0, f64::INFINITY);
        let mpp = meters_per_pixel(range, SPOKE_LEN);
        let echo = CoastEcho::new(&boat, mpp, LAND_DEPTH, LAND_INTENSITY, HALF_BEAM_WIDTH, 0);
        let receiver = Receiver::calm();
        let doppler = colors(DopplerMode::None);
        let sweep = Sweep {
            world: &world,
            coast: &view,
            coast_echo: &echo,
            receiver: &RangeTable::new(&receiver, mpp, SPOKE_LEN),
            doppler: &doppler,
            meters_per_pixel: mpp,
            spoke_len: SPOKE_LEN,
            rotation: 0,
        };
        let spoke = |bearing: f64| {
            let spoke = (bearing / TAU * SPOKES as f64) as u16;
            sweep.spoke(spoke, bearing)
        };

        let north = spoke(0.0);
        let shore = (1002.0 / mpp) as usize;
        let lit = |pixels: &[u8]| pixels.iter().filter(|&&v| v > 0).count();
        assert_eq!(lit(&north[..shore - (COAST_FRAY / mpp) as usize - 1]), 0);
        assert!(lit(&north[shore..]) > 10, "{north:?}");
        assert!(north.iter().all(|&v| v <= LAND_INTENSITY));
        assert_eq!(lit(&spoke(PI)), 0);
    }

    fn colors(mode: DopplerMode) -> DopplerColors {
        DopplerColors::new(Some((40, 1)), Some((41, 1)), mode, 1.0)
    }

    /// An echo moving faster than the threshold takes the Doppler colour
    /// the mode asks for; slower ones, and every echo with Doppler off,
    /// keep their intensity.
    #[test]
    fn an_echo_faster_than_the_threshold_takes_its_doppler_colour() {
        let both = colors(DopplerMode::Both);
        assert_eq!(both.pixel(echo(2.0)), 40, "approaching");
        assert_eq!(both.pixel(echo(-2.0)), 41, "receding");
        assert_eq!(both.pixel(echo(0.5)), 14, "below the threshold");

        let approaching = colors(DopplerMode::Approaching);
        assert_eq!(approaching.pixel(echo(2.0)), 40);
        assert_eq!(approaching.pixel(echo(-2.0)), 14, "receding not shown");

        let off = colors(DopplerMode::None);
        assert_eq!(off.pixel(echo(2.0)), 14);
        assert_eq!(
            off.pixel(Echo {
                intensity: 0,
                closing_speed: 5.0
            }),
            0,
            "no echo"
        );
    }
}
