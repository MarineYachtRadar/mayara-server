use deku::DekuWrite;

use crate::brand::raymarine::protocol::cyclone_preset_of_mode;
use crate::radar::range::Ranges;
use crate::radar::settings::{ControlId, ControlValue, SharedControls};
use crate::radar::{Power, RadarError};
use crate::util::encode;

use super::Command;

/// Every Quantum command is these eight bytes: a two-byte opcode, the `28 00`
/// that marks the family, and two little-endian values. Which of the two
/// carries the payload depends on whether the command has a channel byte.
#[derive(DekuWrite, Debug, PartialEq)]
#[deku(
    ctx = "endian: deku::ctx::Endian",
    endian = "endian",
    ctx_default = "deku::ctx::Endian::Little"
)]
struct QuantumCommand {
    lead: [u8; 2],
    family: [u8; 2],
    value1: u16,
    value2: u16,
}

impl QuantumCommand {
    fn new(lead: [u8; 2], value1: u16, value2: u16) -> Self {
        QuantumCommand {
            lead,
            family: QUANTUM_COMMAND_FAMILY,
            value1,
            value2,
        }
    }
}

/// The no-transmit sector bounds are the one command with a ninth byte, the
/// sector the bounds belong to.
#[derive(DekuWrite, Debug, PartialEq)]
#[deku(endian = "little")]
struct QuantumSectorCommand {
    command: QuantumCommand,
    sector: u8,
}

const QUANTUM_COMMAND_FAMILY: [u8; 2] = [0x28, 0x00];

/// `ScannerCommand_t` (`04 04 28 00 <n>`): the radar acts on sub-command `n`.
const SCANNER_COMMAND: [u8; 2] = [0x04, 0x04];

/// The `ScannerCommand_t` LightHouse sends for "Reset to factory defaults". The
/// radar stands by, restores every setting (installation ones included) and
/// restarts.
const SCANNER_FACTORY_RESET: u16 = 3;

/// The frame that restores a Quantum's factory defaults.
fn restore_defaults_frame() -> Vec<u8> {
    let mut cmd = Vec::with_capacity(8);
    two_byte_command(&mut cmd, &SCANNER_COMMAND, SCANNER_FACTORY_RESET);
    cmd
}

/// Restore a Quantum's factory defaults.
pub async fn restore_defaults(command: &mut Command) -> Result<(), RadarError> {
    let cmd = restore_defaults_frame();
    log::info!("{}: Send command {:02X?}", command.info.key(), cmd);
    command.send(&cmd).await
}

/// Which of its two ranges a radar is to apply a command to, in the byte
/// behind the message id of every command that sets something a range has of
/// its own; the value follows it. Axiom v4.09.167 libSystemFunctions fills it
/// with `CLNetQuantumRadarSource::ConvertToQuantumChannel`@0x1cc4274. Range A
/// is the only one of a Quantum, which is why every such command has always
/// carried a 0 here, and the long range of a Cyclone in dual range; range B
/// is the short range that dual range adds.
pub(super) const CHANNEL_A: u8 = 0;
pub(super) const CHANNEL_B: u8 = 1;

/// `DualRangeEnable_t` (0x280102), the id and a u32 that switches dual range
/// on or off: Axiom v4.09.167 libSystemFunctions `CLNetQuantumRadarSource::
/// SetDualRange`@0x1cc5694, which sends it to a Cyclone only. It also knows a
/// 2, for a dual range whose two ranges are drawn as one picture; what a
/// radar sends then is unknown, and mayara never asks for it. No capture
/// shows this message sent.
const DUAL_RANGE: [u8; 2] = [0x02, 0x01];

pub(super) fn dual_range_frame(on: bool) -> [u8; 8] {
    let mut frame = [0; 8];
    frame[..2].copy_from_slice(&DUAL_RANGE);
    frame[2..4].copy_from_slice(&QUANTUM_COMMAND_FAMILY);
    frame[4] = on as u8;
    frame
}

/// Whether `frame` switches dual range on or off, if it is that message.
fn dual_range_of_frame(frame: &[u8]) -> Option<bool> {
    [true, false]
        .into_iter()
        .find(|&on| frame == dual_range_frame(on))
}

fn channel_command(cmd: &mut Vec<u8>, lead: &[u8], channel: u8, value: u8) {
    two_byte_command(cmd, lead, channel as u16 | (value as u16) << 8);
}

/// `SetPresetMode_t`, the mode of a Quantum.
const PRESET_MODE: [u8; 2] = [0x14, 0x03];

/// `SetCyclonePresetMode_t` (0x281310), which a Cyclone takes in its place:
/// Axiom v4.09.167 libSystemFunctions `CLNetQuantumRadarSource::SetAutoMode`
/// @0x1cc4940 sends the one or the other. No capture shows one sent.
const CYCLONE_PRESET_MODE: [u8; 2] = [0x10, 0x13];

/// `SetInterferenceRejection_t`, the one interference rejection of a
/// Quantum.
const INTERFERENCE_REJECTION: [u8; 2] = [0x11, 0x03];

/// `SetDualRangeInterferenceRejection_t` (0x281304), the interference
/// rejection of one range of a Cyclone: `SetDualRangeInterferenceRejection`
/// @0x1cc5104. A Cyclone's status report holds one for each range and none
/// for the radar, which is why it is sent this and not the Quantum's. No
/// capture shows one sent.
const CYCLONE_INTERFERENCE_REJECTION: [u8; 2] = [0x04, 0x13];

/// Quantum `SetRadarMode` code for a power state (`10 00 28 00 <code>`),
/// wire-confirmed from issue #160 captures: standby 0, transmit 1, off 3.
/// Preparing/Fault are radar-reported states, not commands — treat them as
/// standby if ever passed in.
fn power_mode_code(power: Power) -> u8 {
    match power {
        Power::Transmit => 1,
        Power::Off => 3,
        _ => 0,
    }
}

fn two_byte_command(cmd: &mut Vec<u8>, lead: &[u8], value: u16) {
    two_value_command(cmd, lead, value, 0);
}

fn two_value_command(cmd: &mut Vec<u8>, lead: &[u8], value1: u16, value2: u16) {
    cmd.extend_from_slice(&encode(&QuantumCommand::new(
        [lead[0], lead[1]],
        value1,
        value2,
    )));
}

pub async fn set_control(
    command: &mut Command,
    cv: &ControlValue,
    value: f64,
    controls: &SharedControls,
) -> Result<(), RadarError> {
    let frames = control_frames(
        &command.info.ranges,
        command.cyclone,
        command.channel,
        cv,
        value,
        controls,
    )?;
    // A sleeping radar ignores the mode command; an Axiom precedes a
    // power-on with a WOL burst, so do the same. Only when actually
    // waking it — never when we are putting it to sleep. Harmless when
    // the radar is already awake.
    if cv.id == ControlId::Power
        && power_request_wakes(
            command.channel,
            Power::from_value(&cv.as_value()?).unwrap_or(Power::Standby),
        )
    {
        super::super::send_wake_burst(
            &command.info.nic_addr,
            &super::super::quantum_wake_packets(),
        )
        .await;
    }
    for cmd in frames {
        log::info!("{}: Send command {:02X?}", command.info.key(), cmd);
        command.send(&cmd).await?;
        if let Some(on) = dual_range_of_frame(&cmd) {
            command.sent_dual_range = Some(on);
        }
    }

    Ok(())
}

/// Whether a power request is one to wake a sleeping radar for. Stopping
/// range B only takes the radar out of dual range, and leaves a radar that
/// sleeps asleep.
fn power_request_wakes(channel: u8, power: Power) -> bool {
    match channel {
        CHANNEL_B => power == Power::Transmit,
        _ => power != Power::Off,
    }
}

/// The datagrams that set `cv` on a Quantum or a Cyclone, in the order they
/// must be sent.
///
/// The radar has one transmitter for both ranges, so a power request for
/// range B is one for dual range: on, and the radar transmitting, or off,
/// which leaves range A as it is.
fn control_frames(
    ranges: &Ranges,
    cyclone: bool,
    channel: u8,
    cv: &ControlValue,
    value: f64,
    controls: &SharedControls,
) -> Result<Vec<Vec<u8>>, RadarError> {
    let auto: u8 = if cv.auto.unwrap_or(false) { 1 } else { 0 };
    let enabled: u8 = if cv.enabled.unwrap_or(false) { 1 } else { 0 };
    let v = value as u8; // todo! use transform values

    let mut frames = Vec::with_capacity(2);
    let mut cmd = Vec::with_capacity(9);
    // The switch to manual goes out before the level it is to hold.
    let mut switched = |cmd: &mut Vec<u8>, lead: &[u8], on: u8| {
        channel_command(cmd, lead, channel, on);
        frames.push(std::mem::take(cmd));
    };

    match cv.id {
        ControlId::Power => {
            let power = Power::from_value(&cv.as_value()?).unwrap_or(Power::Standby);
            if channel == CHANNEL_B {
                let transmit = power == Power::Transmit;
                frames.push(dual_range_frame(transmit).to_vec());
                if !transmit {
                    return Ok(frames);
                }
            }
            let code = power_mode_code(power);
            two_byte_command(&mut cmd, &[0x10, 0x00], code as u16);
        }

        ControlId::Range => {
            let value = value as i32;
            let index = if value < ranges.len() as i32 {
                value as u8
            } else {
                let mut i = 0;
                for r in ranges.all.iter() {
                    if r.distance() >= value {
                        break;
                    }
                    i += 1;
                }
                i
            };
            log::trace!("range {value} -> {index}");
            channel_command(&mut cmd, &[0x01, 0x01], channel, index);
        }
        ControlId::Gain => {
            if auto == 0 {
                switched(&mut cmd, &[0x01, 0x03], auto);
                // SetGainValue_t lead is 0x02 0x03 (value in wire byte 5).
                // Axiom v4.09.167 libSystemFunctions SetThresholdValue@0x1cb4bdc
                // sends id 02 03 28 00; radar_pi's 0x02 0x83 is not a valid id.
                channel_command(&mut cmd, &[0x02, 0x03], channel, v);
            } else {
                channel_command(&mut cmd, &[0x01, 0x03], channel, auto);
            }
        }
        ControlId::ColorGain => {
            if auto == 0 {
                switched(&mut cmd, &[0x03, 0x03], auto);
                channel_command(&mut cmd, &[0x04, 0x03], channel, v);
            } else {
                channel_command(&mut cmd, &[0x03, 0x03], channel, auto);
            }
        }
        ControlId::Sea => {
            if auto == 0 {
                switched(&mut cmd, &[0x05, 0x03], auto);
                channel_command(&mut cmd, &[0x06, 0x03], channel, v);
            } else {
                channel_command(&mut cmd, &[0x05, 0x03], channel, auto);
            }
        }
        ControlId::Rain => {
            if enabled > 0 {
                switched(&mut cmd, &[0x0b, 0x03], enabled);
                channel_command(&mut cmd, &[0x0c, 0x03], channel, v);
            } else {
                channel_command(&mut cmd, &[0x0b, 0x03], channel, enabled);
            }
        }
        ControlId::TargetExpansion => {
            channel_command(&mut cmd, &[0x0f, 0x03], channel, v);
        }
        ControlId::InterferenceRejection if cyclone => {
            channel_command(&mut cmd, &CYCLONE_INTERFERENCE_REJECTION, channel, v);
        }
        ControlId::InterferenceRejection => {
            // SetInterferenceRejection_t has no channel byte: the level is wire
            // byte 4. Axiom v4.09.167 libSystemFunctions SetInterferenceRejection
            // @0x1cb50ac stores it at msg+12 (byte 4); IsValid@0x1cbbe10 bounds
            // byte 4 < 6. two_byte_command writes the value LE into byte 4
            // (channel_command would leave byte 4 = 0, i.e. always "off").
            two_byte_command(&mut cmd, &INTERFERENCE_REJECTION, v as u16);
        }
        ControlId::Mode if cyclone => {
            let preset = cyclone_preset_of_mode(v).ok_or(RadarError::CannotSetControlId(cv.id))?;
            channel_command(&mut cmd, &CYCLONE_PRESET_MODE, channel, preset);
        }
        ControlId::Mode => {
            channel_command(&mut cmd, &PRESET_MODE, channel, v);
        }
        ControlId::BearingAlignment => {
            let deci_value = (value * 10.0) as i16;
            two_byte_command(&mut cmd, &[0x01, 0x04], deci_value as u16);
        }
        ControlId::MainBangSuppression => {
            channel_command(&mut cmd, &[0x0a, 0x04], channel, v);
        }
        ControlId::NoTransmitSector1 | ControlId::NoTransmitSector2 => {
            let sector = if cv.id == ControlId::NoTransmitSector1 {
                0
            } else {
                1
            };
            let value_start: i16 = (value * 10.0) as i16;
            let control = controls.get(&cv.id).unwrap();
            let end_value = cv
                .end_as_f64()
                .unwrap_or(control.end_as_f64().unwrap_or(0.));
            let value_end: i16 = (end_value * 10.0) as i16;
            log::info!(
                "no transmit sector {sector}: start={value_start} end={value_end} enabled={enabled}"
            );
            two_byte_command(
                &mut cmd,
                &[0x05, 0x04],
                sector as u16 + ((enabled as u16) << 8),
            );
            frames.push(std::mem::take(&mut cmd));
            cmd = encode(&QuantumSectorCommand {
                command: QuantumCommand::new([0x03, 0x04], value_start as u16, value_end as u16),
                sector,
            });
        }
        ControlId::SeaClutterCurve => {
            channel_command(&mut cmd, &[0x12, 0x03], channel, v - 1);
        }
        ControlId::Doppler => {
            channel_command(&mut cmd, &[0x17, 0x03], CHANNEL_A, v * 3); // 0x00 or 0x03
        }

        // Non-hardware settings
        _ => return Err(RadarError::CannotSetControlId(cv.id)),
    };
    frames.push(cmd);

    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::{
        CHANNEL_A, CHANNEL_B, QuantumCommand, QuantumSectorCommand, channel_command,
        dual_range_frame, power_mode_code, restore_defaults_frame, two_byte_command,
    };
    use clap::Parser;
    use serde_json::json;

    use super::control_frames;
    use crate::Cli;
    use crate::brand::raymarine::{BaseModel, settings};
    use crate::radar::Power;
    use crate::radar::range::Ranges;
    use crate::radar::settings::{ControlId, ControlValue};
    use crate::util::encode;

    /// The sector bounds are the only Quantum command that is not eight
    /// bytes, and the sector byte rides outside the frame the helper builds.
    #[test]
    fn sector_bounds_command_carries_its_sector_in_a_ninth_byte() {
        let bytes = encode(&QuantumSectorCommand {
            command: QuantumCommand::new([0x03, 0x04], -900i16 as u16, 900u16),
            sector: 2,
        });

        assert_eq!(
            bytes,
            vec![0x03, 0x04, 0x28, 0x00, 0x7c, 0xfc, 0x84, 0x03, 0x02]
        );
    }

    /// The factory reset is the frame LightHouse sends: sub-command 3 in
    /// byte 4, which is the only byte after the family the radar reads.
    #[test]
    fn restore_defaults_is_the_lighthouse_factory_reset() {
        assert_eq!(
            restore_defaults_frame(),
            vec![0x04, 0x04, 0x28, 0x00, 0x03, 0x00, 0x00, 0x00]
        );
    }

    // Wire-confirmed Quantum SetRadarMode codes (issue #160): standby 0,
    // transmit 1, off 3. Off must not collapse into standby.
    #[test]
    fn power_mode_codes_match_the_wire() {
        assert_eq!(power_mode_code(Power::Standby), 0);
        assert_eq!(power_mode_code(Power::Transmit), 1);
        assert_eq!(power_mode_code(Power::Off), 3);
    }

    // Channel commands (gain, sea, rain, range, ...) carry channel in wire byte 4
    // and the value in byte 5. `channel_command` must therefore place the value
    // in byte 5 (byte 4 = 0 on the only range of a Quantum).
    #[test]
    fn channel_command_puts_value_in_byte5() {
        let mut cmd = Vec::new();
        channel_command(&mut cmd, &[0x05, 0x03], CHANNEL_A, 0x42);
        assert_eq!(cmd, vec![0x05, 0x03, 0x28, 0x00, 0x00, 0x42, 0x00, 0x00]);
    }

    // SetInterferenceRejection_t has no channel byte: the level is wire byte 4.
    // `two_byte_command` writes the value little-endian so it lands in byte 4.
    #[test]
    fn two_byte_command_puts_value_in_byte4() {
        let mut cmd = Vec::new();
        two_byte_command(&mut cmd, &[0x11, 0x03], 0x05);
        assert_eq!(cmd, vec![0x11, 0x03, 0x28, 0x00, 0x05, 0x00, 0x00, 0x00]);
    }

    fn frames(cyclone: bool, channel: u8, cv: ControlValue) -> Vec<Vec<u8>> {
        let args = Cli::parse_from(["mayara-server"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let controls = settings::new("ray1234".to_string(), tx, &args, BaseModel::Quantum);
        let value = cv.as_f64().unwrap();
        control_frames(&Ranges::empty(), cyclone, channel, &cv, value, &controls).unwrap()
    }

    /// A Cyclone takes its preset mode and its interference rejection in
    /// messages of its own. No capture shows either; the bytes are what an
    /// Axiom would send.
    #[test]
    fn a_cyclone_is_sent_its_own_mode_and_interference_rejection() {
        // Harbor is the first mode of the control and preset 2 to the radar
        let mode = ControlValue::new(ControlId::Mode, json!(0));
        assert_eq!(
            frames(true, CHANNEL_A, mode.clone()),
            [[0x10, 0x13, 0x28, 0x00, 0x00, 0x02, 0x00, 0x00]]
        );
        assert_eq!(
            frames(false, CHANNEL_A, mode),
            [[0x14, 0x03, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00]]
        );

        let level = ControlValue::new(ControlId::InterferenceRejection, json!(4));
        assert_eq!(
            frames(true, CHANNEL_A, level.clone()),
            [[0x04, 0x13, 0x28, 0x00, 0x00, 0x04, 0x00, 0x00]]
        );
        assert_eq!(
            frames(false, CHANNEL_A, level),
            [[0x11, 0x03, 0x28, 0x00, 0x04, 0x00, 0x00, 0x00]]
        );
    }

    /// A level goes out behind the switch to manual, as it always has.
    #[test]
    fn a_manual_level_follows_the_switch_to_manual() {
        let gain = ControlValue::new(ControlId::Gain, json!(66));
        assert_eq!(
            frames(false, CHANNEL_A, gain),
            [
                [0x01, 0x03, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00],
                [0x02, 0x03, 0x28, 0x00, 0x00, 66, 0x00, 0x00]
            ]
        );
        let mut auto = ControlValue::new(ControlId::Sea, json!(10));
        auto.auto = Some(true);
        assert_eq!(
            frames(false, CHANNEL_A, auto),
            [[0x05, 0x03, 0x28, 0x00, 0x00, 0x01, 0x00, 0x00]]
        );
    }

    /// Dual range is switched with a message of its own, which carries no
    /// range. No capture shows one; the bytes are what an Axiom would send.
    #[test]
    fn dual_range_is_switched_with_its_own_message() {
        assert_eq!(
            dual_range_frame(true),
            [0x02, 0x01, 0x28, 0x00, 0x01, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            dual_range_frame(false),
            [0x02, 0x01, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
    }

    /// A radar is woken for a power request that wants it on. Stopping
    /// range B is not one: it only ends dual range.
    #[test]
    fn stopping_range_b_does_not_wake_the_radar() {
        use super::power_request_wakes;

        assert!(power_request_wakes(CHANNEL_A, Power::Transmit));
        assert!(power_request_wakes(CHANNEL_A, Power::Standby));
        assert!(!power_request_wakes(CHANNEL_A, Power::Off));
        assert!(power_request_wakes(CHANNEL_B, Power::Transmit));
        assert!(!power_request_wakes(CHANNEL_B, Power::Standby));
        assert!(!power_request_wakes(CHANNEL_B, Power::Off));
    }

    /// Transmit on range B switches dual range on and makes the radar
    /// transmit; standby or off on it switches dual range off and leaves the
    /// radar, and with it range A, as it is. On range A power is what it
    /// always was.
    #[test]
    fn power_on_range_b_is_dual_range() {
        let power = |power: Power| ControlValue::new(ControlId::Power, json!(power as i32));
        const TRANSMIT: [u8; 8] = [0x10, 0x00, 0x28, 0x00, 0x01, 0x00, 0x00, 0x00];

        assert_eq!(
            frames(true, CHANNEL_B, power(Power::Transmit)),
            [dual_range_frame(true), TRANSMIT]
        );
        for stop in [Power::Standby, Power::Off] {
            assert_eq!(
                frames(true, CHANNEL_B, power(stop)),
                [dual_range_frame(false)]
            );
        }
        assert_eq!(frames(true, CHANNEL_A, power(Power::Transmit)), [TRANSMIT]);
        assert_eq!(
            frames(true, CHANNEL_A, power(Power::Off)),
            [[0x10, 0x00, 0x28, 0x00, 0x03, 0x00, 0x00, 0x00]]
        );
    }

    /// What a range has of its own is sent with the number of the range
    /// behind the message id, and is otherwise the same for both.
    #[test]
    fn each_range_is_commanded_by_its_number() {
        let mut gain = ControlValue::new(ControlId::Gain, json!(40));
        gain.auto = Some(false);
        let mut rain = ControlValue::new(ControlId::Rain, json!(30));
        rain.enabled = Some(true);
        for cv in [
            ControlValue::new(ControlId::Range, json!(0)),
            gain,
            ControlValue::new(ControlId::ColorGain, json!(50)),
            ControlValue::new(ControlId::Sea, json!(20)),
            rain,
            ControlValue::new(ControlId::TargetExpansion, json!(1)),
            ControlValue::new(ControlId::Mode, json!(1)),
            ControlValue::new(ControlId::InterferenceRejection, json!(2)),
            ControlValue::new(ControlId::MainBangSuppression, json!(1)),
            ControlValue::new(ControlId::SeaClutterCurve, json!(2)),
        ] {
            let id = cv.id;
            let a = frames(true, CHANNEL_A, cv.clone());
            let b = frames(true, CHANNEL_B, cv);
            assert_eq!(a.len(), b.len(), "{id:?}");
            for (a, b) in a.iter().zip(&b) {
                assert_eq!((a[4], b[4]), (CHANNEL_A, CHANNEL_B), "{id:?}");
                assert_eq!((&a[..4], &a[5..]), (&b[..4], &b[5..]), "{id:?}");
            }
        }
    }
}
