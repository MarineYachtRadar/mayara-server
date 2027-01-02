use deku::DekuWrite;

use crate::radar::range::Ranges;
use crate::radar::settings::{ControlId, ControlValue, SharedControls};
use crate::radar::{Power, RadarError};
use crate::util::encode;

use super::Command;

/// A 24-byte RD command that carries a level, at offset 20.
#[derive(DekuWrite, Debug, Default, PartialEq)]
#[deku(endian = "little")]
struct RdValueCommand {
    lead: [u8; 2],
    _head: [u8; 18],
    value: u8,
    _tail: [u8; 3],
}

/// A 24-byte RD command that carries an on/off flag, which sits four bytes
/// earlier in the frame than a level does.
#[derive(DekuWrite, Debug, Default, PartialEq)]
#[deku(endian = "little")]
struct RdOnOffCommand {
    lead: [u8; 2],
    _head: [u8; 14],
    on_off: u8,
    _tail: [u8; 7],
}

/// The message that sets the gain on an RD radar that is not HD.
const GAIN: [u8; 2] = [0x01, 0x83];

/// The message that sets the gain on an HD radar. It takes [`GAIN`] too, but
/// that sets another gain, one its plotter never offers. The plotter calls
/// this one the threshold: Axiom v4.09.167 libSystemFunctions
/// `CDigitalRadarMsgSetThreshold`@0x1cc56a8 fills in id 0x18309, and
/// `CDigitalRadarMsgSetGain`@0x1cc5678 0x18301.
const HD_GAIN: [u8; 2] = [0x09, 0x83];

/// The message that turns 48 RPM on or off, the id and a u32: Axiom v4.09.167
/// libSystemFunctions `CLNetRadarSource::Set48RPM`@0x1cc3ec0 sends
/// `CDigitalRadarMsg48RPMEnable`, id 0x18406, in eight bytes.
const SCAN_SPEED: [u8; 4] = [0x06, 0x84, 0x01, 0x00];

/// Which of its two ranges an HD radar is to apply a command to, in the u32
/// behind the message id of every command that sets something a range has
/// of its own. Axiom v4.09.167 libSystemFunctions passes it to each of those
/// as a `DIG_RADAR_MESSAGE_FLAGS_T` and takes 0 and 1 only. Range A is the
/// long range and the only one of a radar with a single range, which is why
/// every such command has always carried a 1 here; range B is the short
/// range that dual range adds.
pub(super) const CHANNEL_A: u8 = 1;
pub(super) const CHANNEL_B: u8 = 0;

/// The message that switches dual range on or off, the id and a u32: Axiom
/// v4.09.167 libSystemFunctions `CDigitalRadarMsgDualRangeEnable`, id
/// 0x18103. Taken from the plotter's software; no capture shows one sent.
const DUAL_RANGE: [u8; 4] = [0x03, 0x81, 0x01, 0x00];

pub(super) fn dual_range_frame(on: bool) -> [u8; 8] {
    let mut frame = [0; 8];
    frame[..4].copy_from_slice(&DUAL_RANGE);
    frame[4] = on as u8;
    frame
}

/// Whether `frame` switches dual range on or off, if it is that message.
fn dual_range_of_frame(frame: &[u8]) -> Option<bool> {
    [true, false]
        .into_iter()
        .find(|&on| frame == dual_range_frame(on))
}

fn standard_command(cmd: &mut Vec<u8>, lead: &[u8], channel: u8, value: u8) {
    cmd.extend_from_slice(&encode(&RdValueCommand {
        lead: [lead[0], lead[1]],
        _head: [
            0x01, 0x00, channel, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ],
        value,
        _tail: [0x00; 3],
    }));
}

fn on_off_command(cmd: &mut Vec<u8>, lead: &[u8], channel: u8, on_off: u8) {
    cmd.extend_from_slice(&encode(&RdOnOffCommand {
        lead: [lead[0], lead[1]],
        _head: [
            0x01, 0x00, channel, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ],
        on_off,
        _tail: [0x00; 7],
    }));
}

/// Gain, sea, rain and FTC are sent in the raw range the radar advertises in
/// its fixed report; until that report has arrived, scale onto 0..255.
fn level_byte(controls: &SharedControls, control_id: &ControlId, value: f64) -> u8 {
    controls
        .wire_value(control_id, value)
        .map(|wire| wire.round() as u8)
        .unwrap_or_else(|| Command::scale_100_to_byte(value))
}

/// A sleeping radome ignores the mode command, so a power request has to wake
/// it first. A radar that went silent has decayed to [`Power::Off`]; one that
/// reports any other state is awake, and is spared the delay of the burst.
fn power_request_must_wake(cv: &ControlValue, reported: Option<Power>) -> bool {
    cv.id == ControlId::Power && matches!(reported, None | Some(Power::Off))
}

pub async fn set_control(
    command: &mut Command,
    cv: &ControlValue,
    value: f64,
    controls: &SharedControls,
) -> Result<(), RadarError> {
    let frames = control_frames(
        &command.info.ranges,
        command.hd,
        command.channel,
        cv,
        value,
        controls,
    )?;
    if power_request_must_wake(cv, controls.get_status()) {
        super::super::send_wake_burst(&command.info.nic_addr, &super::super::rd_wake_packets())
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

/// The datagrams that set `cv` on an RD radar, in the order they must be sent.
///
/// The radar has one transmitter for both ranges, so a power request for
/// range B is one for dual range: on, and the radar transmitting, or off,
/// which leaves range A as it is.
fn control_frames(
    ranges: &Ranges,
    hd: bool,
    channel: u8,
    cv: &ControlValue,
    value: f64,
    controls: &SharedControls,
) -> Result<Vec<Vec<u8>>, RadarError> {
    let deci_value = (value * 10.0) as i32;
    let auto: u8 = if cv.auto.unwrap_or(false) { 1 } else { 0 };
    let enabled: u8 = if cv.enabled.unwrap_or(false) { 1 } else { 0 };
    let v = Command::scale_100_to_byte(value); // todo! use transform values

    let mut frames = Vec::with_capacity(2);
    let mut cmd = Vec::with_capacity(24);

    match cv.id {
        ControlId::Power => {
            let transmit = matches!(Power::from_value(&cv.as_value()?), Ok(Power::Transmit));
            if channel == CHANNEL_B {
                frames.push(dual_range_frame(transmit).to_vec());
                if !transmit {
                    return Ok(frames);
                }
            }
            cmd.extend_from_slice(&[0x01, 0x80, 0x01, 0x00, transmit as u8, 0, 0, 0]);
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
            cmd.extend_from_slice(&[
                0x01, 0x81, 0x01, 0x00, channel, 0x00, 0x00, 0x00,
                index, // Range at offset 8 (0 - 1/8, 1 - 1/4, 2 - 1/2, 3 - 3/4, 4 - 1, 5 - 1.5, 6 - 3...)
                0x00, 0x00, 0x00,
            ]);
        }
        ControlId::BearingAlignment => {
            cmd.extend_from_slice(&[0x07, 0x82, 0x01, 0x00]);
            // to be consistent with the local bearing alignment of the pi
            // this bearing alignment works opposite to the one an a Lowrance display
            cmd.extend_from_slice(&(deci_value as u32).to_le_bytes());
        }

        ControlId::Gain => {
            let lead = if hd { HD_GAIN } else { GAIN };
            on_off_command(&mut cmd, &lead, channel, auto);
            if auto == 0 {
                frames.push(std::mem::take(&mut cmd));
                standard_command(
                    &mut cmd,
                    &lead,
                    channel,
                    level_byte(controls, &cv.id, value),
                );
            }
        }
        ControlId::Sea => {
            on_off_command(&mut cmd, &[0x02, 0x83], channel, auto);
            if auto == 0 {
                frames.push(std::mem::take(&mut cmd));
                standard_command(
                    &mut cmd,
                    &[0x02, 0x83],
                    channel,
                    level_byte(controls, &cv.id, value),
                );
            }
        }
        ControlId::Rain => {
            on_off_command(&mut cmd, &[0x03, 0x83], channel, enabled);
            if enabled == 1 {
                frames.push(std::mem::take(&mut cmd));
                standard_command(
                    &mut cmd,
                    &[0x03, 0x83],
                    channel,
                    level_byte(controls, &cv.id, value),
                );
            }
        }
        ControlId::Ftc => {
            on_off_command(&mut cmd, &[0x04, 0x83], channel, enabled);
            if enabled == 1 {
                frames.push(std::mem::take(&mut cmd));
                standard_command(
                    &mut cmd,
                    &[0x04, 0x83],
                    channel,
                    level_byte(controls, &cv.id, value),
                );
            }
        }
        ControlId::MainBangSuppression => {
            on_off_command(&mut cmd, &[0x01, 0x82], channel, value as u8);
        }
        ControlId::TargetExpansion => {
            let level = value as u8;
            cmd.extend_from_slice(&[
                0x06, 0x83, 0x01, 0x00, channel, 0x00, 0x00, 0x00,
                level, // Target expansion at offset 8: 0 - off, 1 - low, 2 - high
                0x00, 0x00, 0x00,
            ]);
        }
        ControlId::DisplayTiming => {
            cmd.extend_from_slice(&[
                0x02, 0x82, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00,
                v, // Display timing value at offset 8
                0x00, 0x00, 0x00,
            ]);
        }
        ControlId::InterferenceRejection => {
            let level = value as u8;
            cmd.extend_from_slice(&[
                0x07, 0x83, 0x01, 0x00,
                level, // Interference rejection level at offset 4, 0 - off
                0x00, 0x00, 0x00,
            ]);
        }

        ControlId::ScanSpeed => {
            cmd.extend_from_slice(&SCAN_SPEED);
            cmd.extend_from_slice(&(value as u32).to_le_bytes());
        }

        // Non-hardware settings
        _ => return Err(RadarError::CannotSetControlId(cv.id)),
    };

    frames.push(cmd);

    Ok(frames)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use serde_json::json;

    use super::{
        CHANNEL_A, CHANNEL_B, RdOnOffCommand, RdValueCommand, control_frames, dual_range_frame,
        level_byte, on_off_command, power_request_must_wake, standard_command,
    };
    use crate::Cli;
    use crate::brand::raymarine::BaseModel;
    use crate::brand::raymarine::settings;
    use crate::radar::Power;
    use crate::radar::range::Ranges;
    use crate::radar::settings::{ControlId, ControlValue, SharedControls};
    use crate::util::encode;

    fn rd_controls() -> SharedControls {
        let args = Cli::parse_from(["mayara-server"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        settings::new("ray1234".to_string(), tx, &args, BaseModel::RD)
    }

    #[test]
    fn only_a_power_request_to_a_silent_radome_wakes_it() {
        let power = ControlValue::new(ControlId::Power, json!(Power::Transmit as i32));
        let gain = ControlValue::new(ControlId::Gain, json!(50));

        assert!(power_request_must_wake(&power, Some(Power::Off)));
        assert!(power_request_must_wake(&power, None));
        assert!(!power_request_must_wake(&gain, Some(Power::Off)));
        for awake in [Power::Standby, Power::Transmit, Power::Preparing] {
            assert!(!power_request_must_wake(&power, Some(awake)));
        }
    }

    /// The level sent for gain, sea, rain and FTC sits in the range the radar
    /// advertised (gain 42..222 on a captured RD), so mid-scale is 132, not
    /// the 128 a plain 0..255 scaling gives. Regression for #729.
    #[test]
    fn level_is_sent_in_the_radar_advertised_range() {
        let controls = rd_controls();
        controls
            .map_wire_range(&ControlId::Gain, 42., 222.)
            .unwrap();

        assert_eq!(level_byte(&controls, &ControlId::Gain, 0.), 42);
        assert_eq!(level_byte(&controls, &ControlId::Gain, 50.), 132);
        assert_eq!(level_byte(&controls, &ControlId::Gain, 100.), 222);
    }

    /// Until the fixed report has advertised a range, levels scale onto 0..255.
    #[test]
    fn level_without_an_advertised_range_scales_onto_a_byte() {
        let controls = rd_controls();

        assert_eq!(level_byte(&controls, &ControlId::Gain, 50.), 128);
    }

    /// Nothing pinned the RD command frames before. Both are 24 bytes and
    /// differ only in where their payload sits, which is exactly the kind of
    /// thing that goes wrong unnoticed -- as it did while writing this.
    #[test]
    fn rd_command_templates_put_their_payload_where_the_radar_reads_it() {
        let mut cmd = Vec::new();
        standard_command(&mut cmd, &[0x01, 0x83], CHANNEL_A, 0x42);
        assert_eq!(cmd.len(), 24);
        assert_eq!(cmd[0..2], [0x01, 0x83]);
        assert_eq!(cmd[20], 0x42, "a level sits at offset 20");
        assert_eq!(cmd[16], 0x00, "and not where an on/off flag goes");

        let mut cmd = Vec::new();
        on_off_command(&mut cmd, &[0x01, 0x83], CHANNEL_A, 1);
        assert_eq!(cmd.len(), 24);
        assert_eq!(cmd[0..2], [0x01, 0x83]);
        assert_eq!(cmd[16], 0x01, "a flag sits at offset 16");
        assert_eq!(cmd[20], 0x00, "and not where a level goes");
    }

    #[test]
    fn rd_command_structs_are_both_24_bytes() {
        assert_eq!(encode(&RdValueCommand::default()).len(), 24);
        assert_eq!(encode(&RdOnOffCommand::default()).len(), 24);
    }

    fn frames(cv: ControlValue) -> Vec<Vec<u8>> {
        let value = cv.as_f64().unwrap_or(0.);
        control_frames(
            &Ranges::empty(),
            false,
            CHANNEL_A,
            &cv,
            value,
            &rd_controls(),
        )
        .expect("the RD has a command for this control")
    }

    fn with_auto(id: ControlId, auto: bool) -> ControlValue {
        let mut cv = ControlValue::new(id, json!(50));
        cv.auto = Some(auto);
        cv
    }

    fn with_enabled(id: ControlId, enabled: bool) -> ControlValue {
        let mut cv = ControlValue::new(id, json!(50));
        cv.enabled = Some(enabled);
        cv
    }

    /// The auto flag sits at offset 16, behind a 1 at offset 8. Auto sends
    /// that frame alone; manual follows it with the level.
    #[test]
    fn gain_auto_sends_only_the_auto_flag() {
        let auto = frames(with_auto(ControlId::Gain, true));
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0][0..2], [0x01, 0x83]);
        assert_eq!(auto[0][8], 0x01);
        assert_eq!(auto[0][16], 0x01);

        let manual = frames(with_auto(ControlId::Gain, false));
        assert_eq!(manual.len(), 2);
        assert_eq!(manual[0][16], 0x00);
        assert_eq!(manual[1][20], 128);
    }

    /// The frames an Axiom sends an HD radar for a gain of 65: its own message,
    /// and the level as it stands on the screen.
    #[test]
    fn an_hd_radar_gets_its_gain_in_its_own_message() {
        let controls = rd_controls();
        controls.map_wire_range(&ControlId::Gain, 0., 100.).unwrap();
        let cv = with_auto(ControlId::Gain, false);

        assert_eq!(
            control_frames(&Ranges::empty(), true, CHANNEL_A, &cv, 65., &controls).unwrap(),
            [
                vec![
                    0x09, 0x83, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
                    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                ],
                vec![
                    0x09, 0x83, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
                    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0x00, 0x00, 0x00,
                ],
            ]
        );
    }

    /// Rain and FTC switch on and off with `enabled`, not `auto`: a GUI
    /// enable never carries auto, so keying on it sent rain "off" and FTC
    /// "on" whatever was asked. Regression for #729.
    #[test]
    fn rain_and_ftc_switch_on_enabled() {
        for (id, lead) in [(ControlId::Rain, 0x03), (ControlId::Ftc, 0x04)] {
            let on = frames(with_enabled(id, true));
            assert_eq!(on.len(), 2, "{id:?} on sends the flag, then the level");
            assert_eq!(on[0][0..2], [lead, 0x83]);
            assert_eq!(on[0][16], 0x01, "{id:?} on");
            assert_eq!(on[1][20], 128);

            let off = frames(with_enabled(id, false));
            assert_eq!(off.len(), 1, "{id:?} off sends only the flag");
            assert_eq!(off[0][16], 0x00, "{id:?} off");
        }
    }

    /// Wire-observed on an RD418D: a frame with the flag at offset 20 was
    /// ignored. RMRadar_pi's layout puts it at 16 behind a 1 at offset 8.
    #[test]
    fn main_bang_suppression_flag_sits_where_the_radar_reads_it() {
        let frames = frames(ControlValue::new(ControlId::MainBangSuppression, json!(0)));
        assert_eq!(
            frames,
            [vec![
                0x01, 0x82, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]]
        );
    }

    #[test]
    fn target_expansion_has_a_command() {
        let frames = frames(ControlValue::new(ControlId::TargetExpansion, json!(1)));
        assert_eq!(
            frames,
            [vec![
                0x06, 0x83, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            ]]
        );
    }

    /// What OpenCPN's radar_pi sent the E120 Classic sharing an RD424 in
    /// MarineYachtRadar/mayara-server#926, byte for byte. The ranges and gain
    /// range are the ones that E120 advertised in its status and fixed
    /// reports.
    #[test]
    fn frames_match_what_radar_pi_sends_an_e120_classic() {
        const E120_RAW_RANGES: [i32; 11] = [
            125, 250, 500, 750, 1500, 3000, 6000, 12000, 24000, 48000, 72000,
        ];
        let distances: Vec<i32> = E120_RAW_RANGES
            .iter()
            .map(|&raw| (raw as f64 * 1.852) as i32)
            .collect();
        let ranges = Ranges::new_by_distance(&distances);
        let controls = rd_controls();
        controls
            .map_wire_range(&ControlId::Gain, 42., 222.)
            .unwrap();
        let frames = |cv: ControlValue, value: f64| {
            control_frames(&ranges, false, CHANNEL_A, &cv, value, &controls)
                .expect("the RD has this command")
        };

        let transmit = ControlValue::new(ControlId::Power, json!(Power::Transmit as i32));
        assert_eq!(
            frames(transmit, Power::Transmit as i32 as f64),
            [vec![0x01, 0x80, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00]]
        );
        let standby = ControlValue::new(ControlId::Power, json!(Power::Standby as i32));
        assert_eq!(
            frames(standby, Power::Standby as i32 as f64),
            [vec![0x01, 0x80, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]]
        );

        let three_quarter_nm = ControlValue::new(ControlId::Range, json!(1389));
        assert_eq!(
            frames(three_quarter_nm, 1389.),
            [vec![
                0x01, 0x81, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00,
            ]]
        );

        assert_eq!(
            frames(with_auto(ControlId::Gain, false), 85.),
            [
                vec![
                    0x01, 0x83, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
                    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                ],
                vec![
                    0x01, 0x83, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
                    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc3, 0x00, 0x00, 0x00,
                ],
            ]
        );
    }

    #[test]
    fn scan_speed_is_sent_as_the_48_rpm_switch() {
        let fast = frames(ControlValue::new(ControlId::ScanSpeed, json!(1)));
        assert_eq!(fast, [vec![0x06, 0x84, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00]]);
        let normal = frames(ControlValue::new(ControlId::ScanSpeed, json!(0)));
        assert_eq!(
            normal,
            [vec![0x06, 0x84, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]]
        );
    }

    /// The level is the list index, not scaled onto 0..255: level 1 used to
    /// go out as 3, and levels above that as values the radar rejects.
    #[test]
    fn interference_rejection_sends_the_level_itself() {
        let frames = frames(ControlValue::new(
            ControlId::InterferenceRejection,
            json!(2),
        ));
        assert_eq!(
            frames,
            [vec![0x07, 0x83, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00]]
        );
    }

    // ----- dual range, as the plotter's software has it: never seen sent -----

    /// The frames an HD radar gets for one of its ranges.
    fn hd_frames(channel: u8, cv: ControlValue) -> Vec<Vec<u8>> {
        let value = cv.as_f64().unwrap_or(0.);
        let ranges = Ranges::new_by_distance(&[231, 463, 926, 1389]);
        let controls = rd_controls();
        controls.map_wire_range(&ControlId::Gain, 0., 100.).unwrap();
        control_frames(&ranges, true, channel, &cv, value, &controls)
            .expect("the RD has a command for this control")
    }

    fn range_b_frames(cv: ControlValue) -> Vec<Vec<u8>> {
        hd_frames(CHANNEL_B, cv)
    }

    #[test]
    fn dual_range_is_switched_with_its_own_message() {
        assert_eq!(
            dual_range_frame(true),
            [0x03, 0x81, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            dual_range_frame(false),
            [0x03, 0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
    }

    /// Range B has no transmitter of its own. Starting it switches dual range
    /// on and has the radar transmit; stopping it only switches dual range
    /// off, so range A goes on as it was.
    #[test]
    fn power_on_range_b_switches_dual_range() {
        let transmit = ControlValue::new(ControlId::Power, json!(Power::Transmit as i32));
        assert_eq!(
            range_b_frames(transmit),
            [
                vec![0x03, 0x81, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00],
                vec![0x01, 0x80, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00],
            ]
        );
        let standby = ControlValue::new(ControlId::Power, json!(Power::Standby as i32));
        assert_eq!(
            range_b_frames(standby),
            [vec![0x03, 0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]]
        );
    }

    /// What a range has of its own is set with the range named in the u32
    /// behind the message id: 1 for range A, as ever, and 0 for range B.
    #[test]
    fn a_command_names_the_range_it_is_for() {
        let per_range = [
            ControlValue::new(ControlId::Range, json!(1389)),
            with_auto(ControlId::Gain, false),
            with_auto(ControlId::Sea, false),
            with_enabled(ControlId::Rain, true),
            with_enabled(ControlId::Ftc, true),
            ControlValue::new(ControlId::MainBangSuppression, json!(1)),
            ControlValue::new(ControlId::TargetExpansion, json!(1)),
        ];
        for cv in per_range {
            let id = cv.id;
            let a = hd_frames(CHANNEL_A, cv.clone());
            let b = range_b_frames(cv);
            assert_eq!(a.len(), b.len(), "{id:?}");
            for (a, b) in a.iter().zip(&b) {
                assert_eq!(a[4..8], [CHANNEL_A, 0, 0, 0], "{id:?} on range A");
                assert_eq!(b[4..8], [CHANNEL_B, 0, 0, 0], "{id:?} on range B");
                assert_eq!(a[8..], b[8..], "{id:?} differs in the range alone");
            }
        }
    }

    #[test]
    fn range_b_gets_its_range_and_gain_in_the_frames_of_range_a() {
        assert_eq!(
            range_b_frames(ControlValue::new(ControlId::Range, json!(1389))),
            [vec![
                0x01, 0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00,
            ]]
        );
        let mut gain = with_auto(ControlId::Gain, false);
        gain.value = Some(json!(65));
        assert_eq!(
            range_b_frames(gain),
            [
                vec![
                    0x09, 0x83, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
                    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                ],
                vec![
                    0x09, 0x83, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
                    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0x00, 0x00, 0x00,
                ],
            ]
        );
    }
}
