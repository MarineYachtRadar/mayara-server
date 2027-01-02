use std::collections::HashMap;

use super::protocol::{DEFAULT_RESOLUTION, KODEN_ANGLE_SCALE, MAX_LEVEL, RESOLUTIONS, SEA_STATES};
use crate::{
    Cli,
    radar::settings::{
        Category, ControlId, HAS_AUTO_NOT_ADJUSTABLE, SharedControls, new_auto, new_auto_standby,
        new_list, new_numeric, new_sector, new_string,
    },
    radar::units::Units,
    stream::SignalKDelta,
};

pub(crate) fn new(
    radar_id: String,
    sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
    args: &Cli,
) -> SharedControls {
    let mut controls = HashMap::new();

    new_string(ControlId::UserName).build(&mut controls);
    new_string(ControlId::ModelName)
        .read_only(true)
        .build(&mut controls);
    new_string(ControlId::SerialNumber)
        .read_only(true)
        .build(&mut controls);
    new_string(ControlId::FirmwareVersion)
        .read_only(true)
        .build(&mut controls);

    new_numeric(ControlId::WarmupTime, 0., 255.)
        .has_enabled()
        .read_only(true)
        .build(&mut controls);

    new_auto(ControlId::Gain, 0., MAX_LEVEL, HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
    new_auto(ControlId::Sea, 0., MAX_LEVEL, HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
    new_numeric(ControlId::Rain, 0., MAX_LEVEL).build(&mut controls);
    new_list(ControlId::SeaState, SEA_STATES).build(&mut controls);
    new_list(
        ControlId::InterferenceRejection,
        &["Off", "Low", "Medium", "High"],
    )
    .build(&mut controls);
    new_list(ControlId::TargetExpansion, &["Off", "On"]).build(&mut controls);
    new_list(ControlId::ScanSpeed, &["Normal", "Fast"]).build(&mut controls);
    new_auto(ControlId::Tune, 0., 255., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
    new_numeric(ControlId::TuneFine, 0., 15.).build(&mut controls);
    new_list(ControlId::PulseWidth, &["Short", "Long"])
        .category(Category::Advanced)
        .build(&mut controls);

    new_numeric(ControlId::DisplayTiming, 0., 124.).build(&mut controls);
    new_list(ControlId::ImageResolution, RESOLUTIONS)
        .default_value(DEFAULT_RESOLUTION as f64)
        .build(&mut controls);

    // Whether the radar has a setting that turns its picture is not known
    new_numeric(ControlId::BearingAlignment, -180., 180.)
        .default_value(0.)
        .step(0.1)
        .wire_units(Units::Degrees)
        .applied_by_mayara()
        .build(&mut controls);

    // Degrees, as the other brands have them; on the wire 0-1023 a turn.
    new_sector(ControlId::NoTransmitSector1, -180., 180.)
        .wire_scale_factor(KODEN_ANGLE_SCALE, true)
        .wire_offset(-1.)
        .wire_units(Units::Degrees)
        .has_enabled()
        .build(&mut controls);

    new_numeric(ControlId::ParkPosition, -180., 180.)
        .wire_scale_factor(KODEN_ANGLE_SCALE, false)
        .wire_offset(-1.)
        .wire_units(Units::Degrees)
        .build(&mut controls);

    // The report receiver drops the keep-alive while the radar should stand down
    new_auto_standby().build(&mut controls);

    SharedControls::new(radar_id, sk_client_tx, args, controls)
}

/// This brand's controls for every model it knows, for the UI strings catalog
/// in [`crate::radar::ui_strings`].
#[cfg(test)]
pub(crate) fn controls_for_every_model(args: &Cli) -> Vec<SharedControls> {
    vec![new(
        "kod1234".to_string(),
        tokio::sync::broadcast::Sender::new(1),
        args,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::time::Duration;

    /// The receiver drops the keep-alive while standing down, so the control
    /// is offered, enabled at its default.
    #[test]
    fn koden_offers_auto_standby_at_one_minute() {
        let args = Cli::parse_from(["mayara-server"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let controls = new("kod1234".to_string(), tx, &args);
        assert_eq!(controls.auto_standby(), Some(Duration::from_secs(60)));
    }
}
