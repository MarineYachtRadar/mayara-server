use std::f64::consts::PI;
use std::net::{Ipv4Addr, SocketAddrV4};

use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle};

use crate::config::GuardZone;
use crate::locator::LocatorAddress;
use crate::radar::settings::ControlId;
use crate::radar::{
    FRAC_NM_2, FRAC_NM_4, FRAC_NM_8, FRAC_NM_16, FRAC_NM_32, GeoPosition, NM, RadarInfo,
    SharedRadars,
};
use crate::{Brand, Cli};

mod coast_echo;
mod command;
mod land;
mod marks;
mod receiver;
mod report;
mod settings;
pub mod truth;

#[cfg(test)]
pub(crate) use settings::controls_for_every_model;
mod world;

/// The grid the emulator's picture is on, from `--emulator-spokes` and
/// `--emulator-spoke-len`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    spokes: usize,
    spoke_len: usize,
}

impl Geometry {
    fn new(args: &Cli) -> Self {
        Geometry {
            spokes: args.emulator_spokes as usize,
            spoke_len: args.emulator_spoke_len as usize,
        }
    }
}
/// With `--emulator-sparse-spokes`, only every this many spokes is sent.
const EMULATOR_SPARSE_STEP: u16 = 4;

/// How far apart, in spokes, the emulator sends its spokes.
fn spoke_step(args: &Cli) -> u16 {
    if args.emulator_sparse_spokes {
        EMULATOR_SPARSE_STEP
    } else {
        1
    }
}

// Initial position: Sneek, Netherlands
const EMULATOR_INITIAL_LAT: f64 = 53.18433606795611;
const EMULATOR_INITIAL_LON: f64 = 5.273436414539474;
const EMULATOR_HEADING: f64 = 270.0; // West

// Speed in knots (nautical miles per hour)
const EMULATOR_SPEED_KNOTS: f64 = 2.0;

// Supported ranges in meters. The list interleaves metric (50, 75, 100, …)
// and NM-derived (FRAC_NM_8, FRAC_NM_4, …) values so the emulator covers
// both range modes.
pub(crate) const EMULATOR_RANGES: &[i32] = &[
    50,
    FRAC_NM_32,
    75,
    100,
    FRAC_NM_16,
    FRAC_NM_8,
    250,
    FRAC_NM_4,
    500,
    750,
    FRAC_NM_2,
    1000,
    NM * 3 / 4,
    1500,
    NM,
    2000,
    NM * 3 / 2,
    3000,
    NM * 2,
    4000,
    NM * 3,
    6000,
    NM * 4,
    8000,
    NM * 6,
    12000,
    NM * 8,
    16000,
    NM * 12,
    24000,
    NM * 16,
    36000,
    NM * 24,
    48000,
    NM * 32,
    64000,
    NM * 36,
    72000,
    NM * 40,
    NM * 48,
];

/// Get the initial position for the emulator, considering static-position/stationary override
pub(crate) fn get_initial_position(args: &Cli) -> (GeoPosition, f64, f64) {
    if let Some(static_pos) = args.get_static_position() {
        // Use static position with speed = 0
        (
            GeoPosition::new(static_pos.lat, static_pos.lon),
            static_pos.heading,
            0.0, // Speed is 0 when using static position
        )
    } else if args.stationary {
        // Stationary mode: use default position but speed = 0
        (
            GeoPosition::new(EMULATOR_INITIAL_LAT, EMULATOR_INITIAL_LON),
            EMULATOR_HEADING,
            0.0, // Speed is 0 in stationary mode
        )
    } else {
        (
            GeoPosition::new(EMULATOR_INITIAL_LAT, EMULATOR_INITIAL_LON),
            EMULATOR_HEADING,
            EMULATOR_SPEED_KNOTS,
        )
    }
}

/// Register emulator brand listener (not used for actual discovery)
pub(super) fn new(_args: &Cli, _addresses: &mut Vec<LocatorAddress>) {
    // The emulator doesn't use the normal locator discovery mechanism.
    // Instead, create_emulator_radar() is called directly from the locator.
    log::info!("Emulator mode enabled");
}

/// Create the emulator radar directly (called from locator when --emulator is set)
pub(crate) fn create_emulator_radar(args: &Cli, radars: &SharedRadars, subsys: &SubsystemHandle) {
    log::info!("create_emulator_radar called");

    // Check if we already have an emulator radar
    if radars.is_radar_active_on_nic(&Brand::Emulator, &Ipv4Addr::LOCALHOST) {
        log::debug!("Emulator radar already exists");
        return;
    }

    let fake_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);

    let geometry = Geometry::new(args);
    let info = RadarInfo::new(
        radars,
        args,
        Brand::Emulator,
        Some("EMU00001"),
        None,
        None,
        16, // 16 pixel values (4 bits like HALO)
        geometry.spokes,
        geometry.spoke_len,
        fake_addr,
        Ipv4Addr::LOCALHOST,
        fake_addr, // spoke_data_addr (unused)
        fake_addr, // report_addr (unused)
        fake_addr, // send_command_addr (unused)
        |id, tx| settings::new(id, tx, args),
        true, // doppler (like HALO)
        args.emulator_sparse_spokes,
    );

    if let Some(mut info) = radars.add(info) {
        log::info!("Emulator radar '{}' created", info.key());

        // Set the ranges
        let ranges = crate::radar::range::Ranges::new_by_distance(EMULATOR_RANGES);
        info.set_ranges(ranges);

        // Set a default guard zone for testing if none was loaded from persistence
        // Covers the rear starboard quadrant: -135° to -45° relative to heading (225° to 315°)
        if info.controls.guard_zone(&ControlId::GuardZone1).is_none() {
            let guard_zone = GuardZone {
                start_angle: 225.0 * PI / 180.0,
                end_angle: 315.0 * PI / 180.0,
                start_distance: 300.0,
                end_distance: 700.0,
                enabled: true,
            };
            info.controls
                .set_guard_zone(&ControlId::GuardZone1, &guard_zone);
            log::info!("Emulator: Set default guard zone 1 for ARPA testing");
        }

        // Set guard zone 2 to catch fast eastbound targets (40 knots, 300m north)
        // Covers northwest quadrant: 270° to 360° (west to north) to catch them as they appear
        if info.controls.guard_zone(&ControlId::GuardZone2).is_none() {
            let guard_zone = GuardZone {
                start_angle: 270.0 * PI / 180.0,
                end_angle: 360.0 * PI / 180.0,
                start_distance: 200.0,
                end_distance: 500.0,
                enabled: true,
            };
            info.controls
                .set_guard_zone(&ControlId::GuardZone2, &guard_zone);
            log::info!("Emulator: Set default guard zone 2 for fast target testing");
        }

        radars.update(&mut info);

        info.start_outputs(radars, subsys);

        // Start the report receiver (spoke generator)
        let report_name = info.key() + " reports";
        let report_receiver = report::EmulatorReportReceiver::new(args, info, radars.clone());

        subsys.start(SubsystemBuilder::new(
            report_name,
            async move |s: &mut SubsystemHandle| report_receiver.run(s).await,
        ));
    }
}

#[cfg(test)]
mod geometry_tests {
    use super::*;
    use clap::Parser as _;

    /// Without the flags the emulator's picture is a HALO's.
    #[test]
    fn the_picture_is_a_halos_unless_asked_otherwise() {
        let args = Cli::parse_from(["mayara", "--emulator"]);
        assert_eq!(
            Geometry::new(&args),
            Geometry {
                spokes: 2048,
                spoke_len: 1024
            }
        );
    }

    #[test]
    fn the_flags_set_the_spokes_a_turn_and_the_samples_a_spoke() {
        let args = Cli::parse_from([
            "mayara",
            "--emulator",
            "--emulator-spokes",
            "250",
            "--emulator-spoke-len",
            "252",
        ]);
        assert_eq!(
            Geometry::new(&args),
            Geometry {
                spokes: 250,
                spoke_len: 252
            }
        );
    }

    /// A picture with no spokes, or more than an angle can count, is refused,
    /// and so are the flags without `--emulator`.
    #[test]
    fn an_impossible_picture_is_refused() {
        for flags in [
            ["--emulator", "--emulator-spokes", "0"],
            ["--emulator", "--emulator-spokes", "9000"],
            ["--emulator", "--emulator-spoke-len", "0"],
            ["--brand", "navico", "--emulator-spokes"],
        ] {
            let flags = ["mayara"].into_iter().chain(flags);
            assert!(Cli::try_parse_from(flags).is_err());
        }
    }
}
