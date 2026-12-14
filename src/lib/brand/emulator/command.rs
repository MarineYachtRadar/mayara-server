use async_trait::async_trait;

use crate::brand::CommandSender;
use crate::radar::settings::{ControlDestination, ControlValue, SharedControls};
use crate::radar::{RadarError, RadarInfo};

/// Command sender for the emulator radar.
///
/// The report loop handles what changes the picture or the power state; every
/// other setting ends up here and is only kept.
pub(crate) struct Command {
    key: String,
}

impl Command {
    pub(crate) fn new(info: RadarInfo) -> Self {
        Command { key: info.key() }
    }
}

#[async_trait]
impl CommandSender for Command {
    async fn set_control(
        &mut self,
        cv: &ControlValue,
        controls: &SharedControls,
    ) -> Result<(), RadarError> {
        log::debug!(
            "{}: Emulator set_control {:?} = {:?}",
            self.key,
            cv.id,
            cv.value
        );
        // Guard zones also come by here, for a radar that keeps a copy of
        // them. They are stored already and hold more than one number.
        if cv.id.get_destination() != ControlDestination::Command {
            return Ok(());
        }
        // Keep the setting, as a radar that reports it back does
        let value = match cv.value {
            Some(_) => Some(cv.as_f64()?),
            None => None,
        };
        controls
            .set_requested(&cv.id, value, cv.auto_as_f64().ok(), cv.auto, cv.enabled)
            .map_err(RadarError::ControlError)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::Cli;
    use crate::radar::settings::ControlId;

    /// A guard zone that comes by keeps its angles and distances.
    #[tokio::test]
    async fn a_guard_zone_is_left_as_stored() {
        let args = Cli::parse_from(["mayara-server", "--emulator"]);
        let controls = super::super::settings::controls_for_every_model(&args).remove(0);
        let id = ControlId::GuardZone1;
        controls
            .set_zone(
                &id,
                Some(0.5),
                Some(2.5),
                Some(100.),
                Some(400.),
                Some(true),
            )
            .unwrap();
        let before = controls.guard_zone(&id).unwrap();
        let mut command = Command {
            key: "emu1234".to_string(),
        };

        command
            .set_control(&ControlValue::new(id, 0.5.into()), &controls)
            .await
            .unwrap();

        let after = controls.guard_zone(&id).unwrap();
        assert_eq!(after.start_angle, before.start_angle);
        assert_eq!(after.end_angle, before.end_angle);
        assert_eq!(after.end_distance, before.end_distance);
    }

    /// Auto switched on before there is a number does not make one up.
    #[tokio::test]
    async fn auto_alone_leaves_an_unset_value_unset() {
        let args = Cli::parse_from(["mayara-server", "--emulator"]);
        let controls = super::super::settings::controls_for_every_model(&args).remove(0);
        let id = ControlId::SideLobeSuppression;
        assert_eq!(controls.get(&id).unwrap().value, None);
        let mut request = ControlValue::new(id, 0.into());
        request.value = None;
        request.auto = Some(true);
        let mut command = Command {
            key: "emu1234".to_string(),
        };

        command.set_control(&request, &controls).await.unwrap();

        let control = controls.get(&id).unwrap();
        assert_eq!(control.auto, Some(true));
        assert_eq!(control.value, None);
    }

    /// What a client sets comes back when it reads the control, across the
    /// conversion to the radar's own units and back.
    #[tokio::test]
    async fn a_setting_reads_back_as_asked() {
        let args = Cli::parse_from(["mayara-server", "--emulator"]);
        let controls = super::super::settings::controls_for_every_model(&args).remove(0);
        let mut updates = controls.control_update_subscribe();
        let mut command = Command {
            key: "emu1234".to_string(),
        };

        // In the units a client uses: angles in radians, lengths in metres
        for (id, asked) in [
            (ControlId::InterferenceRejection, 2.),
            (ControlId::NoiseRejection, 1.),
            (ControlId::TargetBoost, 2.),
            (ControlId::TargetExpansion, 1.),
            (ControlId::TargetSeparation, 3.),
            (ControlId::ScanSpeed, 1.),
            (ControlId::SideLobeSuppression, 40.),
            (ControlId::AntennaHeight, 4.),
            (ControlId::BearingAlignment, -0.1745),
            (ControlId::RangeUnits, 1.),
        ] {
            let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);
            controls
                .process_client_request(ControlValue::new(id, asked.into()), reply_tx)
                .unwrap();
            let update = updates.try_recv().unwrap();

            command
                .set_control(&update.control_value, &controls)
                .await
                .unwrap();

            let kept = controls.get(&id).and_then(|c| c.value).unwrap();
            assert!(
                (kept - asked).abs() < 0.01,
                "{id:?}: asked {asked}, kept {kept}"
            );
        }

        // Auto alone carries no number: the one there stays
        let id = ControlId::SideLobeSuppression;
        let mut request = ControlValue::new(id, 0.into());
        request.value = None;
        request.auto = Some(true);

        command.set_control(&request, &controls).await.unwrap();

        let control = controls.get(&id).unwrap();
        assert_eq!(control.auto, Some(true));
        assert!((control.value.unwrap() - 40.).abs() < 0.01);
    }
}
