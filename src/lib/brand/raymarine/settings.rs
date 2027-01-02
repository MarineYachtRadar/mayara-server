use std::collections::HashMap;

use crate::{
    Cli,
    brand::raymarine::RaymarineModel,
    radar::Power,
    radar::RadarInfo,
    radar::settings::{
        ControlId, HAS_AUTO_NOT_ADJUSTABLE, SharedControls, new_auto, new_auto_standby, new_button,
        new_list, new_numeric, new_sector, new_string,
    },
    radar::units::Units,
    stream::SignalKDelta,
};

use super::BaseModel;

pub(crate) fn new(
    radar_id: String,
    sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
    args: &Cli,
    model: BaseModel,
) -> SharedControls {
    build(
        radar_id,
        sk_client_tx,
        args,
        model,
        Modes::OfItsModel,
        false,
        model == BaseModel::Quantum,
    )
}

/// The controls of a Cyclone known as one by its beacon. Its picture is sent
/// as the radar gives it, so it has no image resolution to choose.
pub(crate) fn new_cyclone(
    radar_id: String,
    sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
    args: &Cli,
) -> SharedControls {
    build(
        radar_id,
        sk_client_tx,
        args,
        BaseModel::Quantum,
        Modes::Cyclone,
        false,
        false,
    )
}

/// The controls of the second range of a dual range radar, an HD radar or
/// a Cyclone: only what a range has of its own. What the radar has once, such
/// as its bearing alignment, is set on the first range. `resampled` is
/// whether mayara resamples its picture, as it does the first range's.
pub(crate) fn new_range_b(
    radar_id: String,
    sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
    args: &Cli,
    model: BaseModel,
    resampled: bool,
) -> SharedControls {
    // Of the Quantums only a Cyclone has a second range
    build(
        radar_id,
        sk_client_tx,
        args,
        model,
        Modes::Cyclone,
        true,
        resampled,
    )
}

/// Which preset modes a Quantum is given: its own four, or the three of a
/// Cyclone. An RD has none.
#[derive(Clone, Copy, PartialEq)]
enum Modes {
    OfItsModel,
    Cyclone,
}

fn build(
    radar_id: String,
    sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
    args: &Cli,
    model: BaseModel,
    modes: Modes,
    is_range_b: bool,
    resampled: bool,
) -> SharedControls {
    let mut controls = HashMap::new();

    new_string(ControlId::UserName).build(&mut controls);
    controls
        .get_mut(&ControlId::UserName)
        .unwrap()
        .set_string(model.to_string());

    new_string(ControlId::ModelName).build(&mut controls);
    controls
        .get_mut(&ControlId::ModelName)
        .unwrap()
        .set_string(model.to_string());

    new_auto(ControlId::Gain, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
    if !is_range_b {
        new_numeric(ControlId::BearingAlignment, -180., 180.)
            .wire_scale_factor(10., true)
            .wire_offset(-1.)
            .wire_units(Units::Degrees)
            .build(&mut controls);
    }
    // An HD radar has one interference rejection; a Cyclone, the only
    // Quantum with a second range, one for each range.
    if !is_range_b || model == BaseModel::Quantum {
        new_list(
            ControlId::InterferenceRejection,
            interference_rejection_levels(model),
        )
        .build(&mut controls);
    }

    new_numeric(ControlId::Rain, 0., 100.)
        .has_enabled()
        .build(&mut controls);

    match model {
        BaseModel::Quantum => {
            if modes == Modes::Cyclone {
                let labels = super::protocol::CYCLONE_PRESETS.map(|(label, _)| label);
                new_list(ControlId::Mode, &labels).build(&mut controls);
            } else {
                new_list(
                    ControlId::Mode,
                    &["Harbor", "Coastal", "Offshore", "Weather"],
                )
                .build(&mut controls);
            }
            new_list(ControlId::TargetExpansion, &["Off", "On"]).build(&mut controls);
            new_auto(ControlId::ColorGain, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
            new_list(ControlId::MainBangSuppression, &["Off", "On"]).build(&mut controls);
            if !is_range_b {
                new_sector(ControlId::NoTransmitSector1, 0., 359.)
                    .wire_scale_step(0.1)
                    .has_enabled()
                    .wire_units(Units::Degrees)
                    .build(&mut controls);
                new_sector(ControlId::NoTransmitSector2, 0., 359.)
                    .wire_scale_step(0.1)
                    .has_enabled()
                    .wire_units(Units::Degrees)
                    .build(&mut controls);
                // An RD has no factory reset; LightHouse offers it on a Quantum only
                new_button(ControlId::RestoreDefaults).build(&mut controls);
            }
            new_numeric(ControlId::SeaClutterCurve, 1., 2.).build(&mut controls);
            if resampled {
                let labels = super::protocol::QUANTUM_RESOLUTIONS.map(|(label, _)| label);
                new_list(ControlId::ImageResolution, &labels)
                    .applied_by_mayara()
                    .build(&mut controls);
            }
        }
        BaseModel::RD => {
            if !is_range_b {
                // The scanner's "Heater hour count": lifetime magnetron heater time,
                // standby and transmit summed, as a u16 in tenths of an hour.
                // Confirmed against an E120 self-test screen showing 2792.3 h for a
                // wire value of 27923.
                new_numeric(ControlId::OperatingTime, 0., 6553.5)
                    .read_only(true)
                    .wire_scale_step(0.1)
                    .wire_units(Units::Hours)
                    .build(&mut controls);
                new_numeric(ControlId::MagnetronCurrent, 0., 65535.)
                    .read_only(true)
                    .build(&mut controls);
                new_numeric(ControlId::DisplayTiming, 0., 255.)
                    .read_only(true)
                    .build(&mut controls);
                new_numeric(ControlId::SignalStrength, 0., 255.)
                    .read_only(true)
                    .build(&mut controls);
                new_numeric(ControlId::WarmupTime, 0., 255.)
                    .has_enabled()
                    .read_only(true)
                    .build(&mut controls);
                new_auto(ControlId::Tune, 0., 255., HAS_AUTO_NOT_ADJUSTABLE)
                    .wire_scale_factor(255., false)
                    .read_only(true)
                    .build(&mut controls);
            }

            let mut builder = new_numeric(ControlId::Ftc, 0., 100.).wire_scale_factor(100., false);
            if model == BaseModel::RD {
                builder = builder.has_enabled();
            }
            builder.build(&mut controls);
            new_list(ControlId::MainBangSuppression, &["Off", "On"]).build(&mut controls);
        }
    }
    new_string(ControlId::SerialNumber).build(&mut controls);

    // The report receiver drops the heartbeat while the radar should stand down
    new_auto_standby().build(&mut controls);

    // Raymarine is nautical-only - no RangeUnits control, default is already 0 (Nautical)
    SharedControls::new(radar_id, sk_client_tx, args, controls)
}

/// Doppler is optional hardware and the capability is unknown when `new()` runs
/// at discovery, so the control cannot be registered up front: a Q24C reports
/// features `0x00001900` with the Doppler bit clear and must not be offered a
/// switch it cannot honour.
///
/// Call this once, at the point where the radar stops being held back for its
/// features report — by then the capability is settled, so the control is only
/// ever added and never has to be taken back. A radar whose ranges were
/// restored from saved settings is already visible then, so clients are sent
/// the new definitions.
///
/// Only a Quantum is ever offered one. No RD has Doppler, and
/// [`super::command::rd`] could not encode the command if one did.
pub(crate) fn offer_doppler_control(
    controls: &mut SharedControls,
    base_model: BaseModel,
    doppler: bool,
) {
    if doppler && base_model == BaseModel::Quantum {
        controls.add_announced(new_list(ControlId::Doppler, &["Off", "On"]));
        // Mayara's tracker acquires the Doppler echoes itself, so this needs
        // no command on the radar.
        controls.add_announced(new_list(ControlId::DopplerAutoTrack, &["Off", "On"]));
    }
}

/// A Cyclone has preset modes of its own. That a radar is one is known only
/// once it says so, in its features report or by the status report it sends,
/// after [`new`] gave it the modes of a Quantum.
pub(crate) fn offer_cyclone_controls(controls: &mut SharedControls) {
    let labels = super::protocol::CYCLONE_PRESETS.map(|(label, _)| label);
    controls.add_announced(new_list(ControlId::Mode, &labels));
}

/// The faster rotation is optional hardware, which the radar tells of in its
/// features report. Only an RD is asked; [`super::command::quantum`] has no
/// such command.
pub(crate) fn offer_scan_speed_control(controls: &mut SharedControls, has_48_rpm: bool) {
    if has_48_rpm {
        controls.add_announced(new_list(ControlId::ScanSpeed, &["Normal", "Fast"]));
    }
}

pub(crate) fn update_when_model_known(
    controls: &mut SharedControls,
    model: &RaymarineModel,
    radar_info: &RadarInfo,
) {
    controls.set_model_name(model.name.to_string());

    if let Some(serial_number) = radar_info.serial_no.as_ref() {
        controls
            .set_string(&ControlId::SerialNumber, serial_number.to_string())
            .expect("SerialNumber");
    }

    // Update the UserName; it had to be present at start so it could be loaded from
    // config. Override it if it is still the 'Raymarine ... ' name.
    if controls.user_name() == radar_info.key() {
        let mut user_name = model.name.to_string();
        if radar_info.serial_no.is_some() {
            let serial = radar_info.serial_no.clone().unwrap();

            user_name.push(' ');
            user_name.push_str(&serial);
        }
        if let Some(dual) = radar_info.dual.as_ref() {
            user_name.push(' ');
            user_name.push_str(dual);
        }
        controls.set_user_name(user_name);
    }

    controls.add(new_auto(ControlId::Sea, 0., 100., HAS_AUTO_NOT_ADJUSTABLE));

    controls.add(new_list(ControlId::TargetExpansion, &["Off", "On"]));

    // Quantum accepts a full power-off (mode 3, wire-confirmed in issue #160)
    // in addition to the generic Standby/Transmit. Widen the Power control so
    // the Radar API exposes and accepts Off for these radars.
    if model.model == BaseModel::Quantum {
        controls.add_valid_value(&ControlId::Power, Power::Off as i32);
    }

    controls.announce_controls();
}

/// A Quantum takes levels 0..5 (its firmware bounds the byte below 6); an
/// RD418D was wire-observed ignoring anything above 3 (#729).
fn interference_rejection_levels(model: BaseModel) -> &'static [&'static str] {
    match model {
        BaseModel::Quantum => &["Off", "Level 1", "Level 2", "Level 3", "Level 4", "Level 5"],
        BaseModel::RD => &["Off", "Level 1", "Level 2", "Level 3"],
    }
}

/// This brand's controls for every model it knows, for the UI strings catalog
/// in [`crate::radar::ui_strings`].
#[cfg(test)]
pub(crate) fn controls_for_every_model(args: &Cli) -> Vec<SharedControls> {
    use strum::IntoEnumIterator;

    BaseModel::iter()
        .map(|base_model| {
            let info =
                crate::radar::ui_strings::radar_info(crate::Brand::Raymarine, args, |id, tx| {
                    new(id, tx, args, base_model)
                });
            let model = RaymarineModel {
                model: base_model,
                hd: false,
                max_spoke_len: 512,
                // The catalog is the union of every string a radar of this
                // brand can show, so claim every optional capability.
                doppler: true,
                name: "Test",
            };
            let mut controls = info.controls.clone();
            update_when_model_known(&mut controls, &model, &info);
            offer_doppler_control(&mut controls, base_model, model.doppler);
            controls
        })
        .chain(std::iter::once_with(|| {
            let mut controls =
                crate::radar::ui_strings::radar_info(crate::Brand::Raymarine, args, |id, tx| {
                    new_cyclone(id, tx, args)
                })
                .controls;
            offer_cyclone_controls(&mut controls);
            controls
        }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radar::settings::{announced_definitions, assert_announced_as_they_stand};
    use clap::Parser;
    use std::time::Duration;
    use strum::IntoEnumIterator;

    fn controls_for(args: &Cli, base_model: BaseModel) -> SharedControls {
        crate::radar::ui_strings::radar_info(crate::Brand::Raymarine, args, |id, tx| {
            new(id, tx, args, base_model)
        })
        .controls
    }

    /// Restore defaults is offered on a Quantum, the only Raymarine radar
    /// LightHouse can reset to factory defaults.
    #[test]
    fn restore_defaults_is_offered_on_a_quantum_only() {
        let args = Cli::parse_from(["mayara-server"]);
        for (base_model, offered) in [(BaseModel::Quantum, true), (BaseModel::RD, false)] {
            assert_eq!(
                controls_for(&args, base_model).contains_key(&ControlId::RestoreDefaults),
                offered,
                "{base_model}"
            );
        }
    }

    /// A control must only exist for hardware that honours it. A Quantum
    /// without Doppler (a Q24C, features 0x00001900) once got a Doppler switch
    /// anyway, and a PUT on it reached the wire. See #705.
    #[test]
    fn doppler_is_offered_only_to_radars_that_have_it() {
        let args = Cli::parse_from(["mayara-server"]);

        for (base_model, doppler, expected) in [
            (BaseModel::Quantum, true, true),
            (BaseModel::Quantum, false, false),
            // No RD has Doppler and rd::set_control could not encode it, so an
            // RD is never offered one however the capability arrives.
            (BaseModel::RD, true, false),
            (BaseModel::RD, false, false),
        ] {
            let mut controls = controls_for(&args, base_model);
            assert!(
                controls.get(&ControlId::Doppler).is_none(),
                "{base_model} must not offer Doppler before its capability is known"
            );

            offer_doppler_control(&mut controls, base_model, doppler);

            assert_eq!(
                controls.get(&ControlId::Doppler).is_some(),
                expected,
                "{base_model} with doppler={doppler} should{} offer Doppler",
                if expected { "" } else { " not" }
            );
            assert_eq!(
                controls.get(&ControlId::DopplerAutoTrack).is_some(),
                expected,
                "{base_model} with doppler={doppler} should{} offer Doppler Auto Track",
                if expected { "" } else { " not" }
            );
        }
    }

    /// A Quantum's sea is 0..100 on the wire both ways, so a report of 50 must
    /// read 50. It was divided by 255, so every sea level read as 0.
    /// A Quantum's picture is resampled by mayara, at the resolution chosen;
    /// an RD sends the resolution it has.
    #[test]
    fn image_resolution_is_offered_on_a_quantum_only() {
        let args = Cli::parse_from(["mayara-server"]);
        for (model, controls) in BaseModel::iter().zip(controls_for_every_model(&args)) {
            let image_resolution = controls.get(&ControlId::ImageResolution);
            assert_eq!(
                image_resolution.is_some(),
                model == BaseModel::Quantum,
                "{model:?}"
            );
            if let Some(control) = image_resolution {
                assert_eq!(control.value, Some(0.), "the native picture first");
            }
        }
    }

    fn controls_of(
        build: impl FnOnce(String, tokio::sync::broadcast::Sender<SignalKDelta>) -> SharedControls,
    ) -> SharedControls {
        let args = Cli::parse_from(["mayara-server"]);
        crate::radar::ui_strings::radar_info(crate::Brand::Raymarine, &args, build).controls
    }

    fn labels(controls: &SharedControls, id: ControlId) -> Vec<String> {
        let control = serde_json::to_value(controls.get(&id).unwrap()).unwrap();
        let descriptions = control["descriptions"].as_object().unwrap();
        (0..descriptions.len())
            .map(|i| descriptions[&i.to_string()].as_str().unwrap().to_string())
            .collect()
    }

    /// A Cyclone known as one by its beacon sends its picture as it is, and
    /// has no image resolution to choose. It has the modes of a Cyclone
    /// before it has said a word.
    #[test]
    fn a_cyclone_has_no_image_resolution() {
        let args = Cli::parse_from(["mayara-server"]);
        let cyclone = controls_of(|id, tx| new_cyclone(id, tx, &args));
        assert!(cyclone.get(&ControlId::ImageResolution).is_none());
        assert!(cyclone.get(&ControlId::BearingAlignment).is_some());
        let modes = super::super::protocol::CYCLONE_PRESETS.map(|(label, _)| label);
        assert_eq!(labels(&cyclone, ControlId::Mode), modes, "from the start");
    }

    /// A Cyclone that was not known as one when it was found has the modes
    /// of a Quantum until it says what it is. It is then given its own.
    #[test]
    fn a_quantum_that_turns_out_a_cyclone_gets_the_modes_of_one() {
        let args = Cli::parse_from(["mayara-server"]);
        let mut sk_rx = None;
        let mut controls = controls_of(|id, tx| {
            sk_rx = Some(tx.subscribe());
            new(id, tx, &args, BaseModel::Quantum)
        });
        let mut sk_rx = sk_rx.unwrap();
        assert_eq!(
            labels(&controls, ControlId::Mode),
            ["Harbor", "Coastal", "Offshore", "Weather"]
        );

        offer_cyclone_controls(&mut controls);

        let modes = super::super::protocol::CYCLONE_PRESETS.map(|(label, _)| label);
        assert_eq!(labels(&controls, ControlId::Mode), modes);
        let announced = announced_definitions(&mut sk_rx);
        let told = announced["mode"]["descriptions"].to_string();
        assert!(told.contains("Bird"), "a client is told: {told}");
        assert!(!told.contains("Coastal"), "{told}");
    }

    /// Range B of a Cyclone has what a range has of its own, with the modes
    /// of a Cyclone, and nothing of what the radar has once.
    #[test]
    fn range_b_of_a_cyclone_has_the_controls_of_a_range() {
        let args = Cli::parse_from(["mayara-server"]);
        for resampled in [false, true] {
            let b = controls_of(|id, tx| new_range_b(id, tx, &args, BaseModel::Quantum, resampled));
            let modes = super::super::protocol::CYCLONE_PRESETS.map(|(label, _)| label);
            assert_eq!(labels(&b, ControlId::Mode), modes);
            for id in [
                ControlId::Gain,
                ControlId::ColorGain,
                ControlId::Rain,
                ControlId::InterferenceRejection,
                ControlId::TargetExpansion,
                ControlId::MainBangSuppression,
            ] {
                assert!(b.get(&id).is_some(), "{id:?}");
            }
            for id in [
                ControlId::RestoreDefaults,
                ControlId::NoTransmitSector1,
                ControlId::NoTransmitSector2,
                ControlId::BearingAlignment,
            ] {
                assert!(b.get(&id).is_none(), "{id:?}");
            }
            assert_eq!(b.get(&ControlId::ImageResolution).is_some(), resampled);
        }
    }

    #[test]
    fn quantum_sea_reads_as_reported() {
        let args = Cli::parse_from(["mayara-server"]);
        let (_, quantum) = BaseModel::iter()
            .zip(controls_for_every_model(&args))
            .find(|(base_model, _)| *base_model == BaseModel::Quantum)
            .unwrap();

        quantum.set_value_auto(&ControlId::Sea, false, 50.).unwrap();

        assert_eq!(quantum.get(&ControlId::Sea).unwrap().value, Some(50.));
    }

    /// Both Raymarine families are held up by the same heartbeat, so both
    /// offer the control, enabled at its default.
    #[test]
    fn raymarine_offers_auto_standby_at_one_minute() {
        let args = Cli::parse_from(["mayara-server"]);
        for model in [BaseModel::Quantum, BaseModel::RD] {
            let tx = tokio::sync::broadcast::Sender::new(1);
            let controls = new("ray1234".to_string(), tx, &args, model);
            assert_eq!(controls.auto_standby(), Some(Duration::from_secs(60)));
        }
    }

    /// An RD418D ignores interference rejection above level 3, so it must
    /// not be offered levels 4 and 5 that silently snap back (#729).
    #[test]
    fn interference_rejection_offers_only_levels_the_radar_accepts() {
        let args = Cli::parse_from(["mayara-server"]);

        for (base_model, max) in [(BaseModel::RD, 3.), (BaseModel::Quantum, 5.)] {
            let controls = controls_for(&args, base_model);
            let ir = controls.get(&ControlId::InterferenceRejection).unwrap();
            assert_eq!(ir.item().max_value, Some(max), "{base_model}");
        }
    }

    /// A radar with saved ranges is shown before its model is known, so a
    /// client that was connected by then has to be sent the controls that
    /// come with the model, and the Power control that can now switch off.
    #[test]
    fn clients_already_connected_get_the_model_controls() {
        let args = Cli::parse_from(["mayara-server"]);
        for base_model in BaseModel::iter() {
            let mut sk_rx = None;
            let info =
                crate::radar::ui_strings::radar_info(crate::Brand::Raymarine, &args, |id, tx| {
                    sk_rx = Some(tx.subscribe());
                    new(id, tx, &args, base_model)
                });
            let mut sk_rx = sk_rx.unwrap();
            let model = RaymarineModel {
                model: base_model,
                hd: false,
                max_spoke_len: 512,
                doppler: false,
                name: "Test",
            };
            let mut controls = info.controls.clone();

            update_when_model_known(&mut controls, &model, &info);

            let announced = announced_definitions(&mut sk_rx);
            assert!(announced.contains_key("targetExpansion"), "{base_model}");
            assert_announced_as_they_stand(&controls, &announced);
        }
    }
}
