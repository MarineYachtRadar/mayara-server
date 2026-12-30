//! Report stream of the emulated xHD radar (`239.254.2.0:50100`).
//!
//! A real xHD broadcasts its entire state as a stream of single-value reports,
//! and the plotter mirrors what it hears there: a setting the radar never
//! reports back is a setting the plotter shows as unavailable. The same set is
//! sent once a second, and again immediately after the plotter changes
//! something so its own commands are confirmed without a wait.

use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::garmin::capabilities::{GarminCapabilities, cap};
use crate::brand::garmin::protocol::*;
use crate::radar::settings::ControlId;
use crate::radar::{Power, RadarError};

use super::convert::XHD_RANGES_M;
use super::{
    GAIN_MODE_AUTO, GAIN_MODE_MANUAL, Range, SEA_MODE_AUTO, SEA_MODE_MANUAL, SEA_MODE_OFF, Shared,
    packet, packet_u8, packet_u16, packet_u32,
};

/// Interval between full state broadcasts.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// What the emulated radar is, as opposed to what the source radar can do.
///
/// The MFD reduces these bits to a radar class, and draws anything below
/// class 2 with the legacy two-colour ramp however many bits per sample the
/// spokes carry. `COLOR_PALETTE` then picks which of the two remaining
/// palettes it uses. A GMR xHD sets all of them, so the bridge does too:
/// they describe the protocol being spoken, not a control anyone can reach.
/// See `research/garmin/feature-detection.md`.
const CLASS_CAPABILITIES: &[u32] = &[
    cap::RANGE_MODE,
    cap::QUICK_ADJUST_GAIN,
    cap::QUICK_ADJUST_SEA,
    cap::CLASS_6,
    cap::CLASS_7,
    cap::ENHANCED_PROTOCOL,
    cap::HIGH_CLASS,
    cap::COLOR_PALETTE,
];

// Reports a real xHD sends whose meaning is not documented anywhere, and for
// which mayara has no equivalent state. They are replayed with the values seen
// in the capture: leaving them out makes the plotter wait for a radar that
// never finishes starting up.
const MSG_SCAN_TYPE_B: u32 = 0x0912;
const MSG_SCAN_TYPE_C: u32 = 0x0913;
const MSG_ANTENNA_HEIGHT: u32 = 0x0928;
const MSG_ANTENNA_FORWARD: u32 = 0x0929;
const MSG_ANTENNA_STARBOARD: u32 = 0x092a;
const MSG_ANTENNA_POWER: u32 = 0x092b;
const MSG_TUNE_FINE: u32 = 0x0951;
const MSG_TUNE_COARSE: u32 = 0x0952;
const MSG_TUNE_MODE: u32 = 0x0953;
const MSG_TRIGGER_PERIOD: u32 = 0x0994;
const MSG_TRIGGER_DELAY: u32 = 0x0995;
const MSG_TRIGGER_PERIOD_B: u32 = 0x0996;
const MSG_STATUS_A: u32 = 0x099c;
const MSG_STATUS_B: u32 = 0x099d;
const MSG_STATUS_C: u32 = 0x099e;

/// Antenna position, in centimetres. An xHD reports where it is mounted; the
/// Signal K API models that as vessel configuration rather than radar state,
/// so plausible values are sent instead of nothing.
const ANTENNA_HEIGHT_CM: u16 = 350;
const ANTENNA_FORWARD_CM: u16 = 150;
const ANTENNA_STARBOARD_CM: u16 = 0;

// Values of the reports above, as the captured GMR xHD sends them. mayara has
// no equivalent state to derive any of these from, and they describe the
// transmitter rather than anything the source radar could contribute.
const ANTENNA_POWER: u16 = 0x2134;
const TRIGGER_PERIOD: u32 = 0x0000_09b4;
const TRIGGER_DELAY: u32 = 0x0000_1710;
const TRIGGER_PERIOD_B: u32 = 0x0000_16f8;
const TUNE_FINE: u8 = 2;
const TUNE_COARSE: u8 = 0;
const TUNE_MODE: u8 = 0;
const STATUS_A: u8 = 1;
const STATUS_B: u8 = 1;
const STATUS_C: u8 = 0;

/// Scan type: one range, as opposed to the dual-range modes.
const SCAN_TYPE_SINGLE: u8 = 1;
const SCAN_TYPE_B: u8 = 0;
const SCAN_TYPE_C: u8 = 0;

/// Automatic frequency control, which the emulated radar leaves on and offers
/// no way to change.
const AFC_MODE_AUTO: u8 = 1;

/// Interference rejection and crosstalk suppression happen on the source
/// radar, if at all, so the emulated one reports both switched off.
const DITHER_OFF: u8 = 0;
const NOISE_BLANKER_OFF: u8 = 0;

/// Spokes per revolution as an xHD counts them for this report, which is not
/// the 1440 it sends (`0x0960` in the capture; see
/// `research/garmin/discovery-handshake.md`).
const SPOKE_TOTAL: u32 = 2400;

/// Supply voltage in decivolts: 12.0 V.
const INPUT_VOLTAGE_DV: u16 = 120;

/// Everything the bridge does not emulate reports as off or centred.
const OFF: u8 = 0;
const NO_BEARING_OFFSET: u32 = 0;
const NO_TIME: u16 = 0;

/// Milliseconds until the scanner state changes again, for a radar that is
/// not warming up: its state is settled.
const NO_STATE_CHANGE_PENDING: u32 = 0;
const MILLISECONDS_PER_SECOND: u32 = 1000;

/// The range B fields still have to carry something in single-range mode;
/// 1/2 NM is what the captured radar reports.
const RANGE_B_M: u32 = 926;

pub(super) async fn run(
    socket: UdpSocket,
    shared: Arc<Shared>,
    mut echo_rx: mpsc::Receiver<Vec<u8>>,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let send = async |report: &[u8]| {
        if let Err(e) = socket.send(report).await {
            log::warn!("Garmin xHD status: send failed: {e}");
        }
    };

    loop {
        for report in reports(&shared) {
            send(&report).await;
        }

        let next_report = tokio::time::Instant::now() + REPORT_INTERVAL;
        loop {
            tokio::select! {
                biased;
                _ = subsys.on_shutdown_requested() => return Ok(()),
                // A command acknowledgement has to go out on this socket, and
                // it has to go out now: the plotter shows nothing until the
                // radar confirms what it was told.
                Some(echo) = echo_rx.recv() => send(&echo).await,
                _ = tokio::time::sleep_until(next_report) => break,
            }
        }
    }
}

/// The full state of the emulated radar, one value per packet.
fn reports(shared: &Shared) -> Vec<Vec<u8>> {
    let power = shared
        .control(ControlId::Power)
        .and_then(|v| Power::from_value(&serde_json::json!(v as i64)).ok())
        .unwrap_or(Power::Standby);
    let transmitting = power == Power::Transmit;
    let scanner_state = match power {
        Power::Transmit => STATE_TRANSMIT,
        Power::Preparing => STATE_WARMING_UP,
        // A radar that is off or faulted cannot be told apart from one in
        // standby over this protocol; the picture stopping says the rest.
        _ => STATE_STANDBY,
    } as u8;
    // A plotter counts down to the end of the warm-up from this.
    let state_change = match power {
        Power::Preparing => {
            let seconds = shared.control(ControlId::WarmupTime).unwrap_or_default();
            (seconds.max(0.) as u32).saturating_mul(MILLISECONDS_PER_SECOND)
        }
        _ => NO_STATE_CHANGE_PENDING,
    };

    let mut reports = vec![
        packet_u8(MSG_SCANNER_STATE, scanner_state),
        packet_u32(MSG_STATE_CHANGE, state_change),
        packet_u8(MSG_TRANSMIT_MODE, u8::from(transmitting)),
        packet_u8(MSG_TRANSMIT_MODE_CURRENT, u8::from(transmitting)),
        packet_u8(MSG_SCAN_TYPE, SCAN_TYPE_SINGLE),
        packet_u8(MSG_SCAN_TYPE_B, SCAN_TYPE_B),
        packet_u8(MSG_SCAN_TYPE_C, SCAN_TYPE_C),
        packet_u8(MSG_RANGE_MODE, u8::from(shared.both_ranges())),
        packet_u8(MSG_DITHER_MODE, DITHER_OFF),
        packet_u8(MSG_NOISE_BLANKER, NOISE_BLANKER_OFF),
        // The source radar applies its own bearing alignment before it hands
        // over a spoke, so the emulated radar is aligned by definition.
        packet_u32(MSG_BEARING_ALIGNMENT, NO_BEARING_OFFSET),
        packet_u8(MSG_NO_TX_ZONE_1_MODE, OFF),
        packet_u8(MSG_SENTRY_MODE, OFF),
        packet_u16(MSG_SENTRY_STANDBY_TIME, NO_TIME),
        packet_u16(MSG_SENTRY_TRANSMIT_TIME, NO_TIME),
        packet_u8(MSG_AFC_MODE, AFC_MODE_AUTO),
        packet_u8(MSG_RPM_MODE, OFF),
        packet_u16(MSG_ANTENNA_HEIGHT, ANTENNA_HEIGHT_CM),
        packet_u16(MSG_ANTENNA_FORWARD, ANTENNA_FORWARD_CM),
        packet_u16(MSG_ANTENNA_STARBOARD, ANTENNA_STARBOARD_CM),
        packet_u16(MSG_ANTENNA_POWER, ANTENNA_POWER),
        packet_u32(MSG_TRIGGER_PERIOD, TRIGGER_PERIOD),
        packet_u32(MSG_TRIGGER_DELAY, TRIGGER_DELAY),
        packet_u32(MSG_TRIGGER_PERIOD_B, TRIGGER_PERIOD_B),
        packet_u8(MSG_TUNE_FINE, TUNE_FINE),
        packet_u8(MSG_TUNE_COARSE, TUNE_COARSE),
        packet_u8(MSG_TUNE_MODE, TUNE_MODE),
        packet_u8(MSG_STATUS_A, STATUS_A),
        packet_u8(MSG_STATUS_B, STATUS_B),
        packet_u8(MSG_STATUS_C, STATUS_C),
        packet_u32(MSG_MAX_RANGE, *XHD_RANGES_M.last().unwrap()),
        packet_u32(MSG_SPOKE_TOTAL, SPOKE_TOTAL),
        packet_u16(MSG_INPUT_VOLTAGE, INPUT_VOLTAGE_DV),
        capability_report(shared),
        range_table(),
    ];
    reports.extend(range_reports(shared.first()));
    match shared.second() {
        Some(second) => reports.extend(range_reports(second)),
        // The field still has to carry something on a radar with one range.
        None => reports.push(packet_u32(MSG_RANGE_B, RANGE_B_M)),
    }
    reports
}

/// The settings of one range.
fn range_reports(range: Range) -> Vec<Vec<u8>> {
    let ids = range.ids;
    let gain_mode = if range.control_auto(ControlId::Gain) {
        GAIN_MODE_AUTO
    } else {
        GAIN_MODE_MANUAL
    };
    let gain = percent_to_wire(range.control(ControlId::Gain));

    let sea = percent_to_wire(range.control(ControlId::Sea));
    let sea_mode = if range.control_auto(ControlId::Sea) {
        SEA_MODE_AUTO
    } else if sea > 0 {
        SEA_MODE_MANUAL
    } else {
        SEA_MODE_OFF
    };

    // Rain filtering is on or off on an xHD, with no automatic mode. A radar
    // without such a switch has it off when it is set to filter nothing.
    let rain = percent_to_wire(range.control(ControlId::Rain));
    let rain_mode = u8::from(range.control_enabled(ControlId::Rain).unwrap_or(rain > 0));

    let mut reports = vec![
        packet_u32(ids.range, range.range_m()),
        packet_u8(ids.gain_mode, gain_mode),
        packet_u16(ids.gain, gain),
        packet_u8(ids.sea_mode, sea_mode),
        packet_u16(ids.sea_gain, sea),
        packet_u8(ids.sea_state, OFF),
        packet_u8(ids.rain_mode, rain_mode),
        packet_u16(ids.rain_gain, rain),
    ];
    // An xHD has no MotionScope and reports none.
    if range.has_doppler() {
        reports.push(packet_u8(ids.doppler_mode, u8::from(range.doppler_on())));
    }
    reports
}

/// A control value in percent as the enhanced protocol carries it.
fn percent_to_wire(percent: Option<f64>) -> u16 {
    (percent.unwrap_or(0.0).clamp(0.0, 100.0) * GAIN_SCALE as f64) as u16
}

/// The `0x09B1` capability bitmap of the emulated radar, as five 64-bit words.
fn capability_report(shared: &Shared) -> Vec<u8> {
    packet(MSG_CAPABILITY, &emulated_capabilities(shared).to_body())
}

/// What the emulated radar claims it can do: the class bits, plus one bit per
/// control the bridge really translates onto the source radar.
///
/// A display decides from this which controls to offer, so a bit claimed for a
/// control the source radar does not have is a knob on the plotter that does
/// nothing. The other way round is just as wrong: the MFD tests a control bit
/// together with the group bit of the block it belongs to, so a gain the
/// bridge forwards but never claims `GAIN_GROUP` for is a knob the plotter
/// will not send.
///
/// The Range B block is claimed for a radar that has a second range, and
/// with it the switch between one range and two. The GMR xHD in
/// `radar-recordings/garmin/garmin_xhd.pcap` claims dual range even though
/// it has none — the MFD appears to set that whole word unconditionally —
/// and a display that believes it offers a second range no spoke ever
/// arrives on.
///
/// `QUICK_ADJUST_PANEL` is left clear for a different reason: which control
/// each of its three slots adjusts is not known, and a slot guessed wrong is a
/// slider that moves the wrong setting.
fn emulated_capabilities(shared: &Shared) -> GarminCapabilities {
    let mut bits = CLASS_CAPABILITIES.to_vec();
    let first = shared.first();
    let second = shared.second();

    // What the two ranges share. They are ranges of one radar, so what the
    // first has, the second has.
    let controls = first.controls;
    if controls.contains_key(&ControlId::Power) {
        bits.push(cap::TRANSMIT_MODE);
    }
    if controls.contains_key(&ControlId::Gain) {
        bits.push(cap::GAIN_GROUP);
    }
    if controls.contains_key(&ControlId::Sea) {
        bits.push(cap::SEA_GROUP);
    }
    if controls.contains_key(&ControlId::Rain) {
        bits.push(cap::RAIN_GROUP);
    }
    if first.has_doppler() {
        bits.extend([cap::DOPPLER_GROUP_A, cap::DOPPLER_GROUP_B]);
    }
    if second.is_some() {
        bits.push(cap::RANGE_MODE_TOGGLE);
    }

    for range in [Some(first), second].into_iter().flatten() {
        range_capabilities(range, &mut bits);
    }
    GarminCapabilities::from_bits(&bits)
}

/// The bits of the controls of one range.
fn range_capabilities(range: Range, bits: &mut Vec<u32>) {
    let ids = range.ids;
    let controls = range.controls;
    if controls.contains_key(&ControlId::Range) {
        bits.push(ids.cap_range);
    }
    if let Some(gain) = controls.get(&ControlId::Gain) {
        bits.push(ids.cap_gain);
        // The gain mode command is the one that switches to automatic; a
        // radar that only knows one mode has no use for it.
        if gain.has_auto() {
            bits.push(ids.cap_gain_mode);
        }
    }
    // Sea clutter mode carries off and manual as well as automatic, so it is
    // claimed whether or not the source radar has an automatic mode.
    if controls.contains_key(&ControlId::Sea) {
        bits.extend([ids.cap_sea_mode, ids.cap_sea_gain]);
    }
    // Without the rain control bit a GPSMAP still shows the rain On/Off
    // button, but sends nothing when it is pressed.
    if controls.contains_key(&ControlId::Rain) {
        bits.extend([ids.cap_rain_control, ids.cap_rain_mode, ids.cap_rain_gain]);
    }
    // MotionScope. Its sensitivity is left unclaimed: no other radar has a
    // setting that means the same.
    if range.has_doppler() {
        bits.push(ids.cap_doppler);
    }
}

/// The `0x09B2` range table: a version/length header, an entry count, and the
/// ranges the plotter may pick from.
fn range_table() -> Vec<u8> {
    let count = XHD_RANGES_M.len() as u32;
    let body_len = 8 + count * 4;

    let mut body = Vec::with_capacity(body_len as usize);
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&(body_len as u16).to_le_bytes());
    body.extend_from_slice(&count.to_le_bytes());
    for &meters in XHD_RANGES_M {
        body.extend_from_slice(&meters.to_le_bytes());
    }
    packet(MSG_RANGE_TABLE, &body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brand::garmin::range_table;
    use crate::output::garmin_xhd::tests::{controls, controls_with, controls_with_rain_switch};
    use crate::radar::settings::SharedControls;

    /// The payload of one report, by message id.
    fn report_of(reports: &[Vec<u8>], message_id: u32) -> Vec<u8> {
        reports
            .iter()
            .find(|r| u32::from_le_bytes(r[0..4].try_into().unwrap()) == message_id)
            .unwrap_or_else(|| panic!("no report 0x{message_id:04x}"))[GMN_HEADER_LEN..]
            .to_vec()
    }

    #[test]
    fn a_warming_up_radar_is_reported_with_the_time_it_still_needs() {
        use crate::output::garmin_xhd::tests::controls_with;

        let controls = controls_with(&[ControlId::Range, ControlId::WarmupTime], &[]);
        let (shared, _echo_rx) = Shared::new(controls);
        let set = |id, value| shared.controls.set(&id, value, None).unwrap();
        set(ControlId::WarmupTime, 90.);

        set(ControlId::Power, Power::Preparing as u32 as f64);
        let reports = super::reports(&shared);
        assert_eq!(
            report_of(&reports, MSG_SCANNER_STATE),
            [STATE_WARMING_UP as u8]
        );
        assert_eq!(
            report_of(&reports, MSG_STATE_CHANGE),
            90_000u32.to_le_bytes()
        );

        // Left over from the warm-up, the time says nothing once it is over.
        set(ControlId::Power, Power::Standby as u32 as f64);
        let reports = super::reports(&shared);
        assert_eq!(report_of(&reports, MSG_STATE_CHANGE), 0u32.to_le_bytes());
    }

    #[test]
    fn standby_and_transmit_are_reported_as_the_plotter_expects() {
        let (shared, _echo_rx) = Shared::new(controls());

        shared
            .controls
            .set(&ControlId::Power, Power::Standby as u32 as f64, None)
            .unwrap();
        let reports = super::reports(&shared);
        assert_eq!(
            report_of(&reports, MSG_SCANNER_STATE),
            [STATE_STANDBY as u8]
        );
        assert_eq!(report_of(&reports, MSG_TRANSMIT_MODE), [0]);

        shared
            .controls
            .set(&ControlId::Power, Power::Transmit as u32 as f64, None)
            .unwrap();
        let reports = super::reports(&shared);
        assert_eq!(
            report_of(&reports, MSG_SCANNER_STATE),
            [STATE_TRANSMIT as u8]
        );
        assert_eq!(report_of(&reports, MSG_TRANSMIT_MODE), [1]);
        assert_eq!(report_of(&reports, MSG_TRANSMIT_MODE_CURRENT), [1]);
    }

    #[test]
    fn sea_clutter_off_manual_and_auto_map_onto_the_three_modes() {
        let (shared, _echo_rx) = Shared::new(controls());

        shared
            .controls
            .set(&ControlId::Sea, 0., Some(false))
            .unwrap();
        assert_eq!(
            report_of(&super::reports(&shared), MSG_RANGE_A_SEA_MODE),
            [SEA_MODE_OFF]
        );

        shared
            .controls
            .set(&ControlId::Sea, 30., Some(false))
            .unwrap();
        let reports = super::reports(&shared);
        assert_eq!(report_of(&reports, MSG_RANGE_A_SEA_MODE), [SEA_MODE_MANUAL]);
        assert_eq!(
            report_of(&reports, MSG_RANGE_A_SEA_GAIN),
            3000u16.to_le_bytes()
        );

        shared
            .controls
            .set(&ControlId::Sea, 30., Some(true))
            .unwrap();
        assert_eq!(
            report_of(&super::reports(&shared), MSG_RANGE_A_SEA_MODE),
            [SEA_MODE_AUTO]
        );
    }

    #[test]
    fn rain_filtering_is_off_when_the_radar_filters_nothing() {
        let (shared, _echo_rx) = Shared::new(controls());

        shared.controls.set(&ControlId::Rain, 0., None).unwrap();
        assert_eq!(
            report_of(&super::reports(&shared), MSG_RANGE_A_RAIN_MODE),
            [0]
        );

        shared.controls.set(&ControlId::Rain, 40., None).unwrap();
        let reports = super::reports(&shared);
        assert_eq!(report_of(&reports, MSG_RANGE_A_RAIN_MODE), [1]);
        assert_eq!(
            report_of(&reports, MSG_RANGE_A_RAIN_GAIN),
            4000u16.to_le_bytes()
        );
    }

    #[test]
    fn rain_filtering_follows_the_switch_of_a_radar_that_has_one() {
        let (shared, _echo_rx) = Shared::new(controls_with_rain_switch());
        let rain = |enabled: bool| {
            shared
                .controls
                .set_value_auto_enabled(&ControlId::Rain, 40., None, Some(enabled))
                .unwrap();
            super::reports(&shared)
        };

        let off = rain(false);
        assert_eq!(report_of(&off, MSG_RANGE_A_RAIN_MODE), [0]);
        assert_eq!(
            report_of(&off, MSG_RANGE_A_RAIN_GAIN),
            4000u16.to_le_bytes(),
            "the level is still there"
        );
        assert_eq!(report_of(&rain(true), MSG_RANGE_A_RAIN_MODE), [1]);
    }

    #[test]
    fn gain_mode_follows_the_control() {
        let (shared, _echo_rx) = Shared::new(controls());

        shared
            .controls
            .set(&ControlId::Gain, 75., Some(false))
            .unwrap();
        let reports = super::reports(&shared);
        assert_eq!(
            report_of(&reports, MSG_RANGE_A_GAIN_MODE),
            [GAIN_MODE_MANUAL]
        );
        assert_eq!(report_of(&reports, MSG_RANGE_A_GAIN), 7500u16.to_le_bytes());

        shared
            .controls
            .set(&ControlId::Gain, 75., Some(true))
            .unwrap();
        assert_eq!(
            report_of(&super::reports(&shared), MSG_RANGE_A_GAIN_MODE),
            [GAIN_MODE_AUTO]
        );
    }

    /// The capability bitmap a display receives, parsed back out of the
    /// broadcast rather than read off the value that went into it.
    fn claimed(controls: SharedControls) -> GarminCapabilities {
        let (shared, _echo_rx) = Shared::new(controls);
        let broadcast = report_of(&super::reports(&shared), MSG_CAPABILITY);
        GarminCapabilities::parse(&broadcast).expect("valid capabilities")
    }

    #[test]
    fn motionscope_is_claimed_and_reported_for_a_radar_that_marks_moving_targets() {
        use crate::output::garmin_xhd::tests::{controls_with_doppler, shared_with_doppler};

        let (shared, _echo_rx) = shared_with_doppler();
        let reported = super::emulated_capabilities(&shared);

        // A HALO 20 has the Doppler control but no Doppler.
        assert!(!claimed(controls_with_doppler()).has(cap::DOPPLER_GROUP_A));
        for bit in [
            cap::DOPPLER_GROUP_A,
            cap::DOPPLER_GROUP_B,
            cap::DOPPLER_RANGE_A,
        ] {
            assert!(reported.has(bit), "capability 0x{bit:02x} not claimed");
        }
        assert!(!reported.has(cap::DOPPLER_RANGE_B));
        assert!(!reported.has(cap::DOPPLER_SENSITIVITY_A));

        let mode = |shared: &Shared| report_of(&super::reports(shared), MSG_RANGE_A_DOPPLER_MODE);
        assert_eq!(mode(&shared), [0]);
        // On in any mode the radar has it on in.
        shared.controls.set(&ControlId::Doppler, 2., None).unwrap();
        assert_eq!(mode(&shared), [1]);
    }

    #[test]
    fn a_radar_with_two_ranges_reports_and_claims_both() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;
        use std::sync::atomic::Ordering;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        shared.controls.set(&ControlId::Range, 3704., None).unwrap();
        second.set(&ControlId::Range, 926., None).unwrap();
        second.set(&ControlId::Gain, 40., None).unwrap();
        second.set(&ControlId::Doppler, 1., None).unwrap();

        let reports = super::reports(&shared);
        let long = |id| u32::from_le_bytes(report_of(&reports, id).try_into().unwrap());
        assert_eq!(long(MSG_RANGE_A), 3704);
        assert_eq!(long(MSG_RANGE_B), 926);
        assert_eq!(report_of(&reports, MSG_RANGE_B_GAIN), 4000u16.to_le_bytes());
        assert_eq!(report_of(&reports, MSG_RANGE_A_DOPPLER_MODE), [0]);
        assert_eq!(report_of(&reports, MSG_RANGE_B_DOPPLER_MODE), [1]);
        // One range until the plotter asks for both.
        assert_eq!(report_of(&reports, MSG_RANGE_MODE), [0]);
        shared.both_ranges.store(true, Ordering::Relaxed);
        assert_eq!(report_of(&super::reports(&shared), MSG_RANGE_MODE), [1]);

        let claimed = GarminCapabilities::parse(&report_of(&reports, MSG_CAPABILITY))
            .expect("valid capabilities");
        for bit in [
            cap::RANGE_MODE_TOGGLE,
            cap::RANGE_B,
            cap::RANGE_B_GAIN,
            cap::RANGE_B_GAIN_MODE,
            cap::DOPPLER_RANGE_B,
        ] {
            assert!(claimed.has(bit), "capability 0x{bit:02x} not claimed");
        }
        assert!(!claimed.has(cap::RANGE_B_SEA_MODE), "this radar has none");
    }

    #[test]
    fn a_radar_with_one_range_claims_no_second() {
        let reported = claimed(controls());
        for bit in [cap::RANGE_MODE_TOGGLE, cap::RANGE_B, cap::RANGE_B_GAIN] {
            assert!(!reported.has(bit), "capability 0x{bit:02x} claimed");
        }
    }

    #[test]
    fn a_radar_without_doppler_is_a_plain_xhd() {
        let (shared, _echo_rx) = Shared::new(controls());
        let reported = claimed(controls());
        assert!(!reported.has(cap::DOPPLER_RANGE_A));
        assert!(
            super::reports(&shared)
                .iter()
                .all(|report| !report.starts_with(&MSG_RANGE_A_DOPPLER_MODE.to_le_bytes()))
        );
    }

    #[test]
    fn capabilities_claimed_are_the_ones_the_bridge_honours() {
        let reported = claimed(controls());

        for bit in [
            cap::TRANSMIT_MODE,
            cap::RANGE_A,
            cap::GAIN_GROUP,
            cap::RANGE_A_GAIN,
            cap::RANGE_A_GAIN_MODE,
            cap::SEA_GROUP,
            cap::RANGE_A_SEA_MODE,
            cap::RANGE_A_SEA_GAIN,
            cap::RAIN_GROUP,
            cap::RANGE_A_RAIN_CONTROL,
            cap::RANGE_A_RAIN_MODE,
            cap::RANGE_A_RAIN_GAIN,
        ] {
            assert!(reported.has(bit), "capability 0x{bit:02x} was lost");
        }

        // A single-range radar, whatever the source radar can do. Claiming
        // otherwise makes a display offer a range no spoke ever arrives on.
        assert!(!reported.has_dual_range());
        for bit in cap::RANGE_B..=cap::RANGE_B_SEA_GAIN {
            assert!(!reported.has(bit), "Range B bit 0x{bit:02x} claimed");
        }

        // Nor anything else the bridge cannot act on.
        for bit in [
            cap::SENTRY_MODE,
            cap::NO_TX_ZONE_1_MODE,
            cap::RPM_MODE,
            cap::FRONT_OF_BOAT,
            cap::PARK_POSITION,
            cap::DOPPLER_RANGE_A,
            cap::QUICK_ADJUST_PANEL,
        ] {
            assert!(!reported.has(bit), "capability 0x{bit:02x} claimed");
        }
    }

    #[test]
    fn controls_the_source_radar_lacks_are_not_claimed() {
        // A radar with a range and a gain, and nothing else to adjust.
        let reported = claimed(controls_with(&[ControlId::Range, ControlId::Gain], &[]));

        assert!(reported.has(cap::RANGE_A));
        assert!(reported.has(cap::GAIN_GROUP));
        assert!(reported.has(cap::RANGE_A_GAIN));

        // A gain that cannot be switched to automatic has no gain mode.
        assert!(!reported.has(cap::RANGE_A_GAIN_MODE));

        // Sea and rain go entirely, group bit and all: a group bit on its own
        // would leave the plotter a menu with nothing behind it.
        for bit in [
            cap::SEA_GROUP,
            cap::RANGE_A_SEA_MODE,
            cap::RANGE_A_SEA_GAIN,
            cap::RAIN_GROUP,
            cap::RANGE_A_RAIN_MODE,
            cap::RANGE_A_RAIN_GAIN,
        ] {
            assert!(!reported.has(bit), "capability 0x{bit:02x} claimed");
        }
    }

    #[test]
    fn the_radar_class_is_claimed_whatever_the_source_radar_offers() {
        // Below class 2 the plotter draws the picture with the legacy
        // two-colour ramp, however many controls the source radar has.
        let reported = claimed(controls_with(&[], &[]));
        for bit in CLASS_CAPABILITIES {
            assert!(reported.has(*bit), "class bit 0x{bit:02x} was lost");
        }
    }

    #[test]
    fn range_table_parses_back_to_the_ranges_offered() {
        let packet = super::range_table();
        let parsed = range_table::parse(&packet[GMN_HEADER_LEN..]).expect("valid range table");
        let distances: Vec<u32> = parsed.all.iter().map(|r| r.distance() as u32).collect();
        assert_eq!(distances, XHD_RANGES_M);
    }

    #[test]
    fn percent_maps_onto_the_wire_scale() {
        assert_eq!(percent_to_wire(None), 0);
        assert_eq!(percent_to_wire(Some(0.0)), 0);
        assert_eq!(percent_to_wire(Some(50.0)), 5000);
        assert_eq!(percent_to_wire(Some(100.0)), 10000);
        assert_eq!(percent_to_wire(Some(150.0)), 10000);
        assert_eq!(percent_to_wire(Some(-10.0)), 0);
    }
}
