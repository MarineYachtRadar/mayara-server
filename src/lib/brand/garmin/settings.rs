use std::collections::HashMap;
use std::f64::consts::PI;

use super::GarminRadarType;
use super::capabilities::GarminCapabilities;
use crate::{
    Cli,
    radar::{
        settings::{
            ControlBuilder, ControlId, HAS_AUTO_NOT_ADJUSTABLE, SharedControls, new_auto,
            new_auto_standby, new_button, new_list, new_numeric, new_sector, new_string,
        },
        units::Units,
    },
    stream::SignalKDelta,
};

/// The step a plotter offers for an enhanced-protocol angle. The radar keeps
/// 1/32°, so every tenth of a degree reaches it as asked.
const XHD_ANGLE_STEP_DEGREES: f64 = 0.1;

/// An enhanced-protocol angle: in radians to clients, sent to the radar in
/// degrees, in steps of a tenth of a degree.
fn xhd_angle(control: ControlBuilder) -> ControlBuilder {
    control
        .wire_scale_factor(180. / PI, false)
        .wire_scale_step(XHD_ANGLE_STEP_DEGREES.to_radians())
        .wire_units(Units::Radians)
}

/// Build the control set for a Garmin radar.
///
/// Controls are gated by `capabilities`: only the features the radar
/// reports as supported (via `0x09B1` for enhanced-protocol radars or the synthesized legacy
/// bitmap for HD) are exposed. The `radar_type` is still passed so that
/// HD-only and enhanced-only quirks (e.g. the no-transmit sector layout)
/// can pick the right handler.
/// Build the control set for a Garmin radar.
///
/// `is_range_b`: when true, only per-range controls (gain, sea, rain,
/// range, doppler) are registered — antenna-level controls (bearing
/// alignment, scan speed, interference rejection, no-TX zones, sentry,
/// target expansion, telemetry) are omitted because they live on Range A.
pub(crate) fn new(
    radar_id: String,
    sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
    args: &Cli,
    radar_type: GarminRadarType,
    capabilities: &GarminCapabilities,
    is_range_b: bool,
) -> SharedControls {
    let mut controls = HashMap::new();

    new_string(ControlId::ModelName).build(&mut controls);
    new_string(ControlId::UserName).build(&mut controls);

    // --- Per-range controls (both A and B) ---

    // Gain: mode/level
    if capabilities.has(super::capabilities::cap::RANGE_A_GAIN) {
        new_auto(ControlId::Gain, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
    }

    // Rain clutter
    if capabilities.has(super::capabilities::cap::RANGE_A_RAIN_GAIN) {
        new_numeric(ControlId::Rain, 0., 100.).build(&mut controls);
    }

    // Sea clutter
    if capabilities.has(super::capabilities::cap::RANGE_A_SEA_GAIN) {
        new_auto(ControlId::Sea, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
    }

    // MotionScope / Doppler — Fantom-class radars only.
    if capabilities.has_motionscope() {
        new_list(ControlId::Doppler, &["Off", "On"])
            .set_valid_values(vec![0, 1])
            .build(&mut controls);
        // Mayara's tracker acquires the Doppler echoes itself, so this needs
        // no command on the radar.
        new_list(ControlId::DopplerAutoTrack, &["Off", "On"]).build(&mut controls);
    }

    // MotionScope sensitivity: 0-10000 on the wire (percent x 100).
    if capabilities.has_doppler_sensitivity() {
        new_numeric(ControlId::DopplerSensitivity, 0., 100.)
            .wire_scale_factor(100., false)
            .build(&mut controls);
    }

    // Pulse expansion (xHD2+): expands pulse width for better small-target visibility.
    if capabilities.has_pulse_expansion() {
        new_list(ControlId::TargetExpansion, &["Off", "On"]).build(&mut controls);
    }

    // Target size mode (xHD2/Fantom): controls target rendering size.
    if capabilities.has_target_size_mode() {
        new_list(ControlId::TargetBoost, &["Off", "On"]).build(&mut controls);
    }

    // Scan average (xHD3/Fantom Pro): scan-to-scan averaging for noise reduction.
    // Mode accepts 0–5 on the wire; sensitivity is 0–10000 (percent × 100).
    if capabilities.has_scan_average() {
        new_list(
            ControlId::ScanAverageMode,
            &["Off", "Low", "Medium", "Medium High", "High", "Very High"],
        )
        .build(&mut controls);
        new_numeric(ControlId::ScanAverageSensitivity, 0., 100.)
            .wire_scale_factor(100., false)
            .build(&mut controls);
    }

    // --- Antenna-level / shared controls (Range A only) ---

    if !is_range_b {
        new_numeric(ControlId::WarmupTime, 0., 255.)
            .has_enabled()
            .read_only(true)
            .build(&mut controls);

        if capabilities.has(super::capabilities::cap::FRONT_OF_BOAT) {
            let alignment = new_numeric(ControlId::BearingAlignment, -PI, PI);
            match radar_type {
                // The HD sends half degrees
                GarminRadarType::HD => alignment
                    .wire_scale_factor(2. * 180. / PI, true)
                    .wire_units(Units::Radians),
                _ => xhd_angle(alignment),
            }
            .build(&mut controls);
        }

        // An HD has no capability report, and its plotter always offers it
        if radar_type == GarminRadarType::HD
            || capabilities.has(super::capabilities::cap::RESTORE_DEFAULTS)
        {
            new_button(ControlId::RestoreDefaults).build(&mut controls);
        }

        if capabilities.has(super::capabilities::cap::PARK_POSITION)
            && radar_type == GarminRadarType::XHD
        {
            xhd_angle(new_numeric(ControlId::ParkPosition, -PI, PI)).build(&mut controls);
        }

        // AFC tune: auto/manual mode. The trigger (0x092f) is sent
        // when transitioning from auto to manual.
        if capabilities.has_afc() && radar_type == GarminRadarType::XHD {
            new_auto(ControlId::Tune, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
        }

        if capabilities.has_transmit_channel_select() {
            new_auto(ControlId::TransmitChannel, 1., 4., HAS_AUTO_NOT_ADJUSTABLE)
                .build(&mut controls);
        }

        if capabilities.has(super::capabilities::cap::DITHER_MODE)
            || capabilities.has(super::capabilities::cap::NOISE_BLANKER_MODE)
        {
            match radar_type {
                GarminRadarType::HD => {
                    new_list(ControlId::InterferenceRejection, &["Off", "On"]).build(&mut controls)
                }
                _ => new_numeric(ControlId::InterferenceRejection, 0., 100.).build(&mut controls),
            };
        }

        if capabilities.has(super::capabilities::cap::RPM_MODE) {
            match radar_type {
                GarminRadarType::HD => {
                    new_list(ControlId::ScanSpeed, &["Normal", "Fast"]).build(&mut controls)
                }
                _ => new_numeric(ControlId::ScanSpeed, 0., 10.).build(&mut controls),
            };
        }

        if radar_type == GarminRadarType::HD {
            new_list(ControlId::Ftc, &["Off", "Low", "Medium", "High"]).build(&mut controls);
        }

        if capabilities.has_no_tx_zone_1() && radar_type == GarminRadarType::XHD {
            xhd_angle(new_sector(ControlId::NoTransmitSector1, -PI, PI)).build(&mut controls);
        }

        if capabilities.has_no_tx_zone_2() && radar_type == GarminRadarType::XHD {
            xhd_angle(new_sector(ControlId::NoTransmitSector2, -PI, PI)).build(&mut controls);
        }

        // Read-only telemetry
        if radar_type == GarminRadarType::XHD {
            new_numeric(ControlId::OperatingTime, 0., u32::MAX as f64)
                .read_only(true)
                .wire_units(Units::Seconds)
                .build(&mut controls);
            new_numeric(ControlId::TransmitTime, 0., u32::MAX as f64)
                .read_only(true)
                .wire_units(Units::Seconds)
                .build(&mut controls);
            new_numeric(ControlId::MagnetronCurrent, 0., u16::MAX as f64)
                .read_only(true)
                .wire_scale_factor(1000., false)
                .wire_units(Units::Amps)
                .build(&mut controls);
            new_numeric(ControlId::SupplyVoltage, 0., u16::MAX as f64)
                .read_only(true)
                .wire_scale_factor(10., false)
                .wire_units(Units::Volts)
                .build(&mut controls);
            new_numeric(ControlId::DeviceTemperature, 0., u16::MAX as f64)
                .read_only(true)
                .wire_scale_factor(100., false)
                .wire_units(Units::Celsius)
                .build(&mut controls);
        }

        if capabilities.has_sentry_mode() && radar_type == GarminRadarType::XHD {
            new_list(ControlId::TimedIdle, &["Off", "On"]).build(&mut controls);
            new_numeric(ControlId::TimedRun, 1., 3600.)
                .wire_units(Units::Seconds)
                .build(&mut controls);
        }
    }

    // The report receiver stands a transmit that was asked through mayara down itself
    new_auto_standby().build(&mut controls);

    SharedControls::new(radar_id, sk_client_tx, args, controls)
}

/// This brand's controls for every model it knows, for the UI strings catalog
/// in [`crate::radar::ui_strings`].
#[cfg(test)]
pub(crate) fn controls_for_every_model(args: &Cli) -> Vec<SharedControls> {
    use strum::IntoEnumIterator;

    // Every capability bit set, so every control a capability gates appears
    let every_capability = GarminCapabilities::parse(&[0xff; 48]).expect("a full 0x09B1 body");

    GarminRadarType::iter()
        .flat_map(|radar_type| {
            [false, true].map(|is_range_b| {
                new(
                    "gar1234".to_string(),
                    tokio::sync::broadcast::Sender::new(1),
                    args,
                    radar_type,
                    &every_capability,
                    is_range_b,
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radar::RadarError;
    use crate::radar::settings::{ControlError, ControlValue};
    use clap::Parser;
    use serde_json::json;
    use std::time::Duration;

    /// An HD only offers what mayara can set on it, and its switches as lists
    /// of the values it knows.
    #[test]
    fn hd_offers_the_controls_it_honours() {
        let args = Cli::parse_from(["mayara-server"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let caps = GarminCapabilities::for_legacy_hd();
        let hd = new(
            "gar1234".to_string(),
            tx,
            &args,
            GarminRadarType::HD,
            &caps,
            false,
        );
        for id in [
            ControlId::ParkPosition,
            ControlId::Tune,
            ControlId::TargetExpansion,
        ] {
            assert!(!hd.contains_key(&id), "{id}");
        }
        for (id, highest) in [
            (ControlId::InterferenceRejection, 1),
            (ControlId::ScanSpeed, 1),
            (ControlId::Ftc, 3),
        ] {
            hd.set_value_auto_enabled(&id, highest, None, None).unwrap();
            assert!(
                hd.set_value_auto_enabled(&id, highest + 1, None, None)
                    .is_err(),
                "{id}"
            );
        }
    }

    /// Bearing alignment, park position and the no-transmit zones say they
    /// are radians, so a client can show them in degrees.
    #[test]
    fn angles_carry_their_units() {
        let args = Cli::parse_from(["mayara-server"]);
        let every_capability = GarminCapabilities::parse(&[0xff; 48]).unwrap();
        for (radar_type, ids) in [
            (GarminRadarType::HD, &[ControlId::BearingAlignment][..]),
            (
                GarminRadarType::XHD,
                &[
                    ControlId::BearingAlignment,
                    ControlId::ParkPosition,
                    ControlId::NoTransmitSector1,
                    ControlId::NoTransmitSector2,
                ][..],
            ),
        ] {
            let tx = tokio::sync::broadcast::Sender::new(1);
            let controls = new(
                "gar1234".to_string(),
                tx,
                &args,
                radar_type,
                &every_capability,
                false,
            );
            for id in ids {
                let item = controls.get(id).expect("offered").item().clone();
                assert_eq!(item.units, Some(Units::Radians), "{radar_type} {id}");
                assert_eq!(
                    (item.min_value, item.max_value),
                    (Some(-PI), Some(PI)),
                    "{radar_type} {id}"
                );
            }
        }
    }

    /// An alignment is kept to the step the radar has, not to whole radians.
    #[test]
    fn bearing_alignment_keeps_its_degrees() {
        let args = Cli::parse_from(["mayara-server"]);
        let every_capability = GarminCapabilities::parse(&[0xff; 48]).unwrap();
        for (radar_type, wire, degrees) in [
            (GarminRadarType::HD, 27., 13.5f64),
            (GarminRadarType::XHD, -13., -13.),
        ] {
            let tx = tokio::sync::broadcast::Sender::new(1);
            let controls = new(
                "gar1234".to_string(),
                tx,
                &args,
                radar_type,
                &every_capability,
                false,
            );
            let id = ControlId::BearingAlignment;
            controls
                .set_value_auto_enabled(&id, wire, None, None)
                .unwrap();
            let value = controls.get(&id).unwrap().value.unwrap();
            assert!((value.to_degrees() - degrees).abs() < 1e-6, "{value}");
        }
    }

    /// An angle the radar reports to 1/32° is shown to a tenth of a degree,
    /// as its plotter shows it, and not to a whole one.
    #[test]
    fn xhd_angles_keep_a_tenth_of_a_degree() {
        let args = Cli::parse_from(["mayara-server"]);
        let every_capability = GarminCapabilities::parse(&[0xff; 48]).unwrap();
        let tx = tokio::sync::broadcast::Sender::new(1);
        let controls = new(
            "gar1234".to_string(),
            tx,
            &args,
            GarminRadarType::XHD,
            &every_capability,
            false,
        );
        let degrees = |radians: Option<f64>| (radians.unwrap().to_degrees() * 1e6).round() / 1e6;

        for id in [ControlId::BearingAlignment, ControlId::ParkPosition] {
            controls
                .set_value_auto_enabled(&id, 99.906_25, None, None)
                .unwrap();
            assert_eq!(degrees(controls.get(&id).unwrap().value), 99.9, "{id}");
        }
        for id in [ControlId::NoTransmitSector1, ControlId::NoTransmitSector2] {
            controls
                .set_sector(&id, 99.906_25, -82.093_75, Some(true))
                .unwrap();
            let zone = controls.get(&id).unwrap();
            assert_eq!(
                (degrees(zone.value), degrees(zone.end_value)),
                (99.9, -82.1),
                "{id}"
            );
        }
    }

    /// Restore Defaults is offered on every HD, whose plotter always has it,
    /// and on a newer radar that says it can.
    #[test]
    fn restore_defaults_is_offered_where_the_radar_has_it() {
        let args = Cli::parse_from(["mayara-server"]);
        for (radar_type, caps, offered) in [
            (
                GarminRadarType::HD,
                GarminCapabilities::for_legacy_hd(),
                true,
            ),
            (
                GarminRadarType::XHD,
                GarminCapabilities::parse(&[0xff; 48]).unwrap(),
                true,
            ),
            (GarminRadarType::XHD, GarminCapabilities::empty(), false),
        ] {
            let tx = tokio::sync::broadcast::Sender::new(1);
            let controls = new("gar1234".to_string(), tx, &args, radar_type, &caps, false);
            assert_eq!(
                controls.contains_key(&ControlId::RestoreDefaults),
                offered,
                "{radar_type}"
            );
        }
    }

    /// The receiver sends a Standby for a transmit that was ours while
    /// standing down, so the control is offered on every Garmin, enabled at
    /// its default.
    #[test]
    fn garmin_offers_auto_standby_at_one_minute() {
        let args = Cli::parse_from(["mayara-server"]);
        for (radar_type, caps) in [
            (GarminRadarType::HD, GarminCapabilities::for_legacy_hd()),
            (GarminRadarType::XHD, GarminCapabilities::empty()),
        ] {
            let tx = tokio::sync::broadcast::Sender::new(1);
            let controls = new("gar1234".to_string(), tx, &args, radar_type, &caps, false);
            assert_eq!(controls.auto_standby(), Some(Duration::from_secs(60)));
        }
    }

    /// A radar that shows MotionScope also offers to track its echoes as ARPA
    /// targets, and one without it offers neither.
    #[test]
    fn doppler_auto_track_comes_with_motionscope() {
        let args = Cli::parse_from(["mayara-server"]);
        for (radar_type, caps) in [
            (GarminRadarType::HD, GarminCapabilities::for_legacy_hd()),
            (GarminRadarType::XHD, GarminCapabilities::empty()),
        ] {
            let tx = tokio::sync::broadcast::Sender::new(1);
            let controls = new("gar1234".to_string(), tx, &args, radar_type, &caps, false);
            assert!(!controls.contains_key(&ControlId::DopplerAutoTrack));
        }
        for controls in controls_for_every_model(&args) {
            assert_eq!(
                controls.contains_key(&ControlId::DopplerAutoTrack),
                controls.contains_key(&ControlId::Doppler)
            );
        }
        assert!(
            controls_for_every_model(&args)
                .iter()
                .any(|c| c.contains_key(&ControlId::DopplerAutoTrack))
        );
    }

    /// Sensitivity has its own capability bits, so a radar without them does
    /// not offer it, and it is set separately on each range.
    #[test]
    fn doppler_sensitivity_is_offered_where_the_radar_has_it() {
        use super::super::capabilities::tests::{FANTOM_18X_0X09B1_BODY, SAMPLE_0X09B1_BODY};

        let args = Cli::parse_from(["mayara-server"]);
        for (radar, body, offered) in [
            ("Fantom 18x", FANTOM_18X_0X09B1_BODY, true),
            ("xHD", SAMPLE_0X09B1_BODY, false),
        ] {
            let caps = GarminCapabilities::parse(&body).unwrap();
            for is_range_b in [false, true] {
                let tx = tokio::sync::broadcast::Sender::new(1);
                let controls = new(
                    "gar1234".to_string(),
                    tx,
                    &args,
                    GarminRadarType::XHD,
                    &caps,
                    is_range_b,
                );
                assert_eq!(
                    controls.contains_key(&ControlId::DopplerSensitivity),
                    offered,
                    "{radar}, range B: {is_range_b}"
                );
            }
        }
    }

    /// Garmin radars and plotters know MotionScope only as on or off.
    #[test]
    fn motionscope_offers_off_and_on() {
        let args = Cli::parse_from(["mayara-server"]);
        for controls in controls_for_every_model(&args) {
            let Some(doppler) = controls.get(&ControlId::Doppler) else {
                continue;
            };
            let descriptions = doppler.item().descriptions.clone().unwrap();
            assert_eq!(descriptions.len(), 2);
            assert_eq!(descriptions[&0], "Off");
            assert_eq!(descriptions[&1], "On");

            let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);
            for unoffered in [-1, 2, 3] {
                let request = ControlValue::new(ControlId::Doppler, json!(unoffered));
                let answer = controls.process_client_request(request, reply_tx.clone());
                assert!(
                    matches!(
                        answer,
                        Err(RadarError::ControlError(ControlError::Invalid(..)))
                    ),
                    "{unoffered}: {answer:?}"
                );
            }
        }
    }
}
