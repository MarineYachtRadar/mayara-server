use std::collections::HashMap;

use strum::VariantNames;

use super::{HaloMode, Model};
use crate::{
    Cli,
    radar::RadarInfo,
    radar::settings::{
        AutomaticValue, ControlBuilder, ControlId, HAS_AUTO_NOT_ADJUSTABLE, SharedControls,
        WARMUP_TIME_MAX, new_auto, new_auto_standby, new_button, new_list, new_numeric, new_sector,
        new_string,
    },
    radar::units::Units,
    stream::SignalKDelta,
};

/// Sea State on a model with [`Model::has_sea_auto_modes`]: the automatic sea
/// clutter setting, in the order of the radar's sea auto field.
const SEA_AUTO_MODES: &[&str] = &["Harbor", "Offshore"];

pub(crate) fn new(
    radar_id: String,
    sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
    args: &Cli,
    model: Option<&str>,
) -> SharedControls {
    let mut controls = HashMap::new();

    new_string(ControlId::ModelName).build(&mut controls);
    if let Some(model) = model {
        controls
            .get_mut(&ControlId::ModelName)
            .unwrap()
            .set_string(model.to_string());
    }

    new_numeric(ControlId::AntennaForward, -100., 100.)
        .wire_scale_factor(1000., true)
        .wire_units(Units::Meters)
        .build(&mut controls);
    new_numeric(ControlId::AntennaHeight, 0., 60.)
        .wire_scale_factor(1000., false)
        .wire_scale_step(0.1) // Allow control in decimeters
        .wire_units(Units::Meters)
        .build(&mut controls);
    new_numeric(ControlId::AntennaStarboard, -100., 100.)
        .wire_scale_factor(1000., true)
        .wire_units(Units::Meters)
        .build(&mut controls);
    new_numeric(ControlId::BearingAlignment, -180., 180.)
        .wire_scale_factor(10., true)
        .wire_offset(-1.)
        .wire_units(Units::Degrees)
        .build(&mut controls);
    new_auto(ControlId::Gain, 0., 100., HAS_AUTO_NOT_ADJUSTABLE)
        .wire_scale_factor(2.55, false)
        .build(&mut controls);
    new_list(
        ControlId::InterferenceRejection,
        &["Off", "Low", "Medium", "High"],
    )
    .build(&mut controls);
    new_numeric(ControlId::Rain, 0., 100.)
        .wire_scale_factor(2.55, false)
        .build(&mut controls);
    new_numeric(ControlId::TransmitTime, 0., 999999.)
        .read_only(true)
        .wire_units(Units::Hours)
        .build(&mut controls);
    new_numeric(ControlId::WarmupTime, 0., WARMUP_TIME_MAX)
        .has_enabled()
        .read_only(true)
        .build(&mut controls);
    new_string(ControlId::FirmwareVersion).build(&mut controls);
    new_auto(
        ControlId::SideLobeSuppression,
        0.,
        100.,
        HAS_AUTO_NOT_ADJUSTABLE,
    )
    .wire_scale_factor(2.55, false)
    .build(&mut controls);
    new_string(ControlId::SerialNumber).build(&mut controls);

    // Navico supports all three range unit modes
    // 0 = Nautical (default), 1 = Metric, 2 = Mixed
    new_list(ControlId::RangeUnits, &["Nautical", "Metric", "Mixed"]).build(&mut controls);

    // The report receiver drops the stay-alive while the radar should stand down
    new_auto_standby().build(&mut controls);

    SharedControls::new(radar_id, sk_client_tx, args, controls)
}

fn new_target_boost() -> ControlBuilder {
    new_list(ControlId::TargetBoost, &["Off", "Low", "High"])
}

fn new_local_interference_rejection() -> ControlBuilder {
    new_list(
        ControlId::LocalInterferenceRejection,
        &["Off", "Low", "Medium", "High"],
    )
}

pub(crate) fn update_when_model_known(
    controls: &mut SharedControls,
    model: Model,
    radar_info: &RadarInfo,
) {
    controls.set_model_name(model.to_string());

    // Override the wire_units for Range
    controls
        .set_wire_range(&ControlId::Range, 0.0, 10.0)
        .expect("Range is mandatory");

    if let Some(serial_number) = radar_info.serial_no.as_ref() {
        controls
            .set_string(&ControlId::SerialNumber, serial_number.to_string())
            .unwrap();
    }
    // Update the UserName; it had to be present at start so it could be loaded from
    // config. Override it if it is still the 'Navico ... ' name.
    if controls.user_name() == radar_info.key() {
        let mut user_name = model.to_string();
        if radar_info.serial_no.is_some() {
            let mut serial = radar_info.serial_no.clone().unwrap();

            user_name.push(' ');
            user_name.push_str(&serial.split_off(7));
        }
        if let Some(dual) = radar_info.dual.as_ref() {
            user_name.push(' ');
            user_name.push_str(dual);
        }
        controls.set_user_name(user_name);
    }

    // A HALO declares whether it has these in its capability report
    if !model.is_halo() {
        controls.add(new_target_boost());
        controls.add(new_local_interference_rejection());
    }

    if model.is_halo() {
        // Confirmed for HALO in both MFD generations; a BR24/3G/4G is
        // left out until one is seen to take it
        controls.add(new_button(ControlId::RestoreDefaults));
        controls.add(new_list(ControlId::Mode, HaloMode::VARIANTS));
        controls.add(new_list(
            ControlId::AccentLight,
            &["Off", "Low", "Medium", "High"],
        ));

        for (_, sector) in super::BLANKING_SECTORS {
            controls.add(
                new_sector(sector, -180., 180.)
                    .wire_scale_factor(10., true)
                    .wire_offset(-1.)
                    .wire_units(Units::Degrees)
                    .has_enabled(),
            );
        }

        controls.add(new_list(
            ControlId::SeaState,
            &["Calm", "Moderate", "Rough"],
        ));

        controls.add(new_auto(
            ControlId::Sea,
            0.,
            100.,
            AutomaticValue {
                has_auto: true,
                has_auto_adjustable: true,
                auto_adjust_min_value: Some(-50.),
                auto_adjust_max_value: Some(50.),
            },
        ));
    } else {
        controls.add(
            new_auto(ControlId::Sea, 0., 100., HAS_AUTO_NOT_ADJUSTABLE)
                .wire_scale_factor(2.55, false),
        );
        if model.has_sea_auto_modes() {
            // Declared, so a request outside the choices is refused before
            // it is encoded into the sea command's auto field
            let choices = (0..SEA_AUTO_MODES.len() as i32).collect();
            controls.add(new_list(ControlId::SeaState, SEA_AUTO_MODES).set_valid_values(choices));
        }
    }

    controls.add(new_list(
        ControlId::ScanSpeed,
        if model.is_halo() {
            &["Normal", "Medium", "Medium Plus", "Fast"]
        } else {
            &["Normal", "Medium", "Medium-High"]
        },
    ));
    controls.add(new_list(
        ControlId::TargetExpansion,
        if model.is_halo() {
            &["Off", "Low", "Medium", "High"]
        } else {
            &["Off", "On"]
        },
    ));
    controls.add(new_list(
        ControlId::NoiseRejection,
        if model.is_halo() {
            &["Off", "Low", "Medium", "High"]
        } else {
            &["Off", "Low", "High"]
        },
    ));
    if model.is_halo() || model == Model::Gen4 {
        controls.add(new_list(
            ControlId::TargetSeparation,
            &["Off", "Low", "Medium", "High"],
        ));
    }
    if model.is_halo() {
        controls.add(new_list(
            ControlId::Doppler,
            &["Off", "Normal", "Approaching"],
        ));
        controls.add(new_list(ControlId::DopplerAutoTrack, &["Off", "On"]));
        controls.add(
            new_numeric(ControlId::DopplerSpeedThreshold, 0., 15.94)
                .wire_scale_step(0.01)
                .wire_units(Units::MetersPerSecond),
        );
        controls.add(new_list(ControlId::DopplerTrailsOnly, &["Off", "On"]));
    }

    controls.add(new_list(
        ControlId::NoiseRejection,
        if model.is_halo() {
            &["Off", "Low", "Medium", "High"]
        } else {
            &["Off", "Low", "High"]
        },
    ));

    // A HALO's capability report narrows these first; see update_from_capabilities
    if !model.is_halo() {
        controls.announce_controls();
    }

    log::debug!("update_when_model_known: {:?}", controls);
}

/// Refine controls based on 0xC409 TLV capabilities. Called after
/// `update_when_model_known` for HALO models when the capability
/// advertisement arrives from the radar.
pub(crate) fn update_from_capabilities(
    controls: &mut SharedControls,
    caps: &super::capabilities::NavicoCapabilities,
) {
    controls.set_valid_values_bitmask(&ControlId::Mode, caps.offered_modes());
    controls.set_valid_values_bitmask(&ControlId::ScanSpeed, caps.scan_speed_mask);
    controls.set_valid_values_bitmask(&ControlId::NoiseRejection, caps.noise_reject_mask);
    controls.set_valid_values_bitmask(&ControlId::TargetSeparation, caps.beam_sharpening_mask);
    controls.set_valid_values_bitmask(
        &ControlId::InterferenceRejection,
        caps.interference_reject_mask,
    );
    if caps.has_target_boost {
        controls.add(new_target_boost());
    }
    if caps.has_local_interference_rejection {
        controls.add(new_local_interference_rejection());
        controls.set_valid_values_bitmask(
            &ControlId::LocalInterferenceRejection,
            caps.local_interference_mask,
        );
    }

    controls.announce_controls();

    log::debug!("update_from_capabilities: refined controls from TLV");
}

/// This brand's controls for every model it knows, for the UI strings catalog
/// in [`crate::radar::ui_strings`].
#[cfg(test)]
pub(crate) fn controls_for_every_model(args: &Cli) -> Vec<SharedControls> {
    use strum::IntoEnumIterator;

    Model::iter()
        .map(|model| {
            let info =
                crate::radar::ui_strings::radar_info(crate::Brand::Navico, args, |id, tx| {
                    new(id, tx, args, None)
                });
            let mut controls = info.controls.clone();
            update_when_model_known(&mut controls, model, &info);
            controls
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radar::settings::{announced_definitions, assert_announced_as_they_stand};
    use clap::Parser;
    use std::time::Duration;

    /// Navico is a brand whose receiver honours stand-down, so it must offer
    /// the control, enabled at its default.
    #[test]
    fn navico_offers_auto_standby_at_one_minute() {
        let args = Cli::parse_from(["mayara-server"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let controls = new("nav1234".to_string(), tx, &args, None);
        assert_eq!(controls.auto_standby(), Some(Duration::from_secs(60)));
    }

    /// Restore defaults is offered where the plotters are seen to send it:
    /// on every HALO, and not on the older radomes.
    #[test]
    fn restore_defaults_is_offered_on_a_halo() {
        for (model, offered) in [
            (Model::Halo20Plus, true),
            (Model::Halo3000, true),
            (Model::Gen4, false),
            (Model::BR24, false),
        ] {
            assert_eq!(
                controls_for(model, None).contains_key(&ControlId::RestoreDefaults),
                offered,
                "{model}"
            );
        }
    }

    fn controls_for(model: Model, caps: Option<&[u8]>) -> SharedControls {
        let args = Cli::parse_from(["mayara-server"]);
        let info = crate::radar::ui_strings::radar_info(crate::Brand::Navico, &args, |id, tx| {
            new(id, tx, &args, None)
        });
        let mut controls = info.controls.clone();
        update_when_model_known(&mut controls, model, &info);
        if let Some(caps) = caps {
            let caps = super::super::capabilities::NavicoCapabilities::parse(caps);
            update_from_capabilities(&mut controls, &caps);
        }
        controls
    }

    const BOOST_AND_LOCAL_IR: [ControlId; 2] = [
        ControlId::TargetBoost,
        ControlId::LocalInterferenceRejection,
    ];

    #[test]
    fn broadband_radars_offer_boost_and_local_ir() {
        for model in [Model::BR24, Model::Gen3, Model::Gen4] {
            let controls = controls_for(model, None);
            for id in BOOST_AND_LOCAL_IR {
                assert!(controls.contains_key(&id), "{model} has {id}");
            }
        }
    }

    /// TLV types 5 and 12 as a HALO20+ sends them, flagged unavailable.
    #[test]
    fn halo_without_boost_and_local_ir_does_not_offer_them() {
        let caps = [
            0x05, 0x00, 0x05, 0x07, 0x00, 0x00, 0x02, 0x20, // target boost
            0x0c, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x03, 0x20, // local IR
        ];
        let controls = controls_for(Model::Halo20Plus, Some(&caps));
        for id in BOOST_AND_LOCAL_IR {
            assert!(!controls.contains_key(&id), "{id} is offered");
        }
    }

    const HALO_WITH_BOOST_AND_LOCAL_IR: [u8; 16] = [
        0x05, 0x00, 0x05, 0x07, 0x00, 0x00, 0x82, 0x80, // target boost
        0x0c, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x83, 0x80, // local IR
    ];

    #[test]
    fn halo_with_boost_and_local_ir_offers_them() {
        let controls = controls_for(Model::Halo20Plus, Some(&HALO_WITH_BOOST_AND_LOCAL_IR));
        for id in BOOST_AND_LOCAL_IR {
            assert!(controls.contains_key(&id), "{id} is not offered");
        }
    }

    /// A radar with saved ranges is shown before its model is known, so a
    /// client that was connected by then has to be sent the controls that
    /// come with the model, in the form they end up with.
    #[test]
    fn clients_already_connected_get_the_model_controls() {
        let args = Cli::parse_from(["mayara-server"]);
        for (model, caps) in [
            (Model::BR24, None),
            (Model::Gen3, None),
            (Model::Gen4, None),
            (Model::Halo20Plus, Some(HALO_WITH_BOOST_AND_LOCAL_IR)),
        ] {
            let mut sk_rx = None;
            let info =
                crate::radar::ui_strings::radar_info(crate::Brand::Navico, &args, |id, tx| {
                    sk_rx = Some(tx.subscribe());
                    new(id, tx, &args, None)
                });
            let mut sk_rx = sk_rx.unwrap();
            let mut controls = info.controls.clone();

            update_when_model_known(&mut controls, model, &info);
            if let Some(caps) = caps {
                assert!(
                    announced_definitions(&mut sk_rx).is_empty(),
                    "not yet narrowed"
                );
                let caps = super::super::capabilities::NavicoCapabilities::parse(&caps);
                update_from_capabilities(&mut controls, &caps);
            }

            let announced = announced_definitions(&mut sk_rx);
            assert!(announced.contains_key("targetBoost"), "{model}");
            assert_announced_as_they_stand(&controls, &announced);
        }
    }

    fn sea_states(model: Model) -> Option<Vec<String>> {
        let controls = controls_for(model, None);
        let descriptions = controls
            .get(&ControlId::SeaState)?
            .item()
            .descriptions
            .clone()?;
        let mut states: Vec<_> = descriptions.into_iter().collect();
        states.sort();
        Some(states.into_iter().map(|(_, name)| name).collect())
    }

    /// Only a 4G is known to choose between Harbor and Offshore auto sea
    /// clutter; a HALO keeps its own Sea State.
    #[test]
    fn sea_state_picks_the_automatic_sea_setting_on_a_4g_only() {
        assert_eq!(
            sea_states(Model::Gen4).unwrap(),
            ["Harbor", "Offshore"],
            "4G"
        );
        assert_eq!(sea_states(Model::BR24), None, "BR24");
        assert_eq!(sea_states(Model::Gen3), None, "3G");
        assert_eq!(
            sea_states(Model::Halo24).unwrap(),
            ["Calm", "Moderate", "Rough"],
            "HALO24"
        );
    }
}
