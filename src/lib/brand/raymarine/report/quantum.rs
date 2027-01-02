use deku::DekuRead;

use crate::brand::raymarine::command::Command;
use crate::brand::raymarine::protocol::{
    DOPPLER_MODE_APPROACHING, DOPPLER_MODE_BOTH, DOPPLER_MODE_RECEDING,
    QUANTUM_SPOKES_PER_REVOLUTION, mode_of_cyclone_preset,
};
use crate::brand::raymarine::report::{LookupDoppler, WireToLegendTable, wire_to_legend};
use crate::brand::raymarine::{RaymarineModel, hd_to_pixel_values, settings};
use crate::radar::range::{Range, Ranges};
use crate::radar::settings::ControlId;
use crate::radar::spoke::GenericSpoke;
use crate::radar::{CommonRadar, Power, SpokeBearing};
use crate::util::{decode_exact, decode_head};

use super::{RangeBSettings, RaymarineReportReceiver, ReceiverState};

const QUANTUM_RADAR_RANGES: usize = 20;

#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct FrameHeader {
    _type: u32, // 0x00280003
    _seq_num: u16,
    _something_1: u16,      // 0x0101
    scan_len: u16,          // 0x002b
    num_spokes: u16,        // 0x00fa
    _sample_bits: u8,       // 0x08
    channel: u8,            // which range the spoke is of, see `frame_is_of_range_b`
    returns_per_range: u16, // number of radar returns per range from the status
    azimuth: u16,
    data_len: u16, // length of the rest of the data
}

// Stated rather than derived: once the layout is the declaration, `size_of`
// is no longer the wire size. A test pins it against the struct.
const FRAME_HEADER_LENGTH: usize = 20;

pub(crate) fn process_frame(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    if receiver.state != ReceiverState::StatusRequestReceived {
        log::trace!("{}: Skip scan: not all reports seen", receiver.common.key);
        return;
    }

    if data.len() < FRAME_HEADER_LENGTH {
        log::warn!(
            "UDP data frame with even less than header, len {} dropped",
            data.len()
        );
        return;
    }
    let header = &data[..FRAME_HEADER_LENGTH];
    let header: FrameHeader = match decode_head(header) {
        Ok(h) => h,
        Err(e) => {
            log::error!(
                "{}: Failed to deserialize header: {}",
                receiver.common.key,
                e
            );
            return;
        }
    };
    log::trace!("{}: FrameHeader {:?}", receiver.common.key, header);
    let returns_per_range = header.returns_per_range as u32;
    let returns_per_line = header.scan_len as u32;
    let Some(azimuth) = frame_azimuth(
        receiver.common.info.spokes_per_revolution,
        header.num_spokes,
        header.azimuth,
    ) else {
        log::warn!(
            "{}: Invalid spokes per revolution {} or azimuth {}",
            receiver.common.key,
            header.num_spokes,
            header.azimuth
        );
        return;
    };
    // A Quantum's spokes are taken at the length they say, as they were
    // before a Cyclone's were bounded.
    let bounded = receiver.common.info.spokes_per_revolution != QUANTUM_SPOKES_PER_REVOLUTION;
    if bounded && header.scan_len > receiver.common.info.max_spoke_len {
        log::warn!(
            "{}: Invalid spoke length {}",
            receiver.common.key,
            header.scan_len
        );
        return;
    }
    // The range the spoke is of, and how far that is set to reach. Neither
    // range has one until a status report has told it, and a spoke from
    // before that would go out with no distance.
    let (common, range_meters) = if frame_is_of_range_b(header.channel) {
        match &mut receiver.range_b {
            Some(range_b) if range_b.range_meters > 0 => {
                (&mut range_b.common, range_b.range_meters)
            }
            _ => {
                log::trace!(
                    "{}: spoke of a second range there is none of; dropped",
                    receiver.common.key
                );
                return;
            }
        }
    } else if receiver.range_meters > 0 {
        (&mut receiver.common, receiver.range_meters)
    } else {
        log::trace!(
            "{}: spoke before the range is known; dropped",
            receiver.common.key
        );
        return;
    };
    let Some(range) = spoke_range(range_meters, returns_per_line, returns_per_range) else {
        log::warn!(
            "{}: Quantum frame without a range scale",
            receiver.common.key
        );
        return;
    };

    let next_offset = FRAME_HEADER_LENGTH;

    let data_len = header.data_len as usize;

    // Defend the slice against truncated/malformed UDP payloads — both
    // `data_len` and the packet length are wire-supplied. A short packet
    // (or a packet with a wire-inflated `data_len`) would otherwise panic
    // the receiver task.
    let payload_remaining = data.len().saturating_sub(next_offset);
    if data_len > payload_remaining {
        log::warn!(
            "{}: Quantum frame data_len {} exceeds remaining payload {}; dropped",
            receiver.common.key,
            data_len,
            payload_remaining
        );
        return;
    }
    let spoke = &data[next_offset..next_offset + data_len];

    let doppler_row = if receiver.doppler {
        LookupDoppler::Doppler
    } else {
        LookupDoppler::Normal
    } as usize;
    let spoke = process_spoke(
        returns_per_line as usize,
        spoke,
        doppler_row,
        &receiver.wire_to_legend,
    );
    // The range above is that of a spoke of the length the frame gives. A
    // shorter one would be drawn stretched over that range.
    if bounded && spoke.len() != returns_per_line as usize {
        log::warn!(
            "{}: spoke of {} samples where its frame gives {}; dropped",
            common.key,
            spoke.len(),
            returns_per_line
        );
        return;
    }

    common.new_spoke_message();
    common.add_spoke(range, azimuth, None, spoke);
    common.send_spoke_message();
}

/// The angle in a picture of `picture_spokes` angles of the spoke at
/// `azimuth` of a turn the frame says has `frame_spokes`, `None` for a frame
/// that cannot be placed.
///
/// A Quantum's turn has 250 spokes, in every capture, and so has its
/// picture: a frame that says otherwise is not a Quantum's. A Cyclone's
/// picture is as fine as its turn may get. How many spokes the turn has is
/// taken from each frame, as the plotter takes it
/// (`CRadarSpokes::AddQuantumSpoke`@0x1e55e84 in Axiom v4.09.167
/// libSystemFunctions hands the number on with the spoke, and
/// `PPIRenderer::OnReceivedSpokes` takes none to mean 2048), and the spoke
/// is put at the angle of the picture it points to.
///
/// The picture is turned half round, to have the bow at the top.
fn frame_azimuth(picture_spokes: u16, frame_spokes: u16, azimuth: u16) -> Option<SpokeBearing> {
    if picture_spokes == QUANTUM_SPOKES_PER_REVOLUTION {
        if frame_spokes != picture_spokes {
            return None;
        }
        let angle =
            (u32::from(azimuth) + u32::from(picture_spokes) / 2) % u32::from(picture_spokes);
        return Some(angle as SpokeBearing);
    }
    let frame_spokes = match frame_spokes {
        0 => picture_spokes,
        n => n,
    };
    if frame_spokes > picture_spokes || azimuth >= frame_spokes {
        return None;
    }
    let angle = u32::from(azimuth) * u32::from(picture_spokes) / u32::from(frame_spokes);
    Some(((angle + u32::from(picture_spokes) / 2) % u32::from(picture_spokes)) as SpokeBearing)
}

/// Whether a spoke is of range B, the short range of a Cyclone in dual
/// range, from the channel in its frame header.
///
/// A radar in dual range sends the spokes of both ranges in one stream. Zero
/// is what a Quantum sends, in every capture there is. The rest is from
/// Axiom v4.09.167 and no capture shows it: `CRadarSpokes::AddQuantumSpoke`
/// @0x1e55e84 in libSystemFunctions reads the byte and, in dual range, flags
/// a spoke with a zero as 2 and any other as 1, which its radar application
/// draws in the long and the short range picture as it does the spokes of an
/// HD radar (`PPIRenderer::_updateExpectedRangeIndex`). It is the number the
/// commands give the range (`ConvertToQuantumChannel`@0x1cc4274).
fn frame_is_of_range_b(channel: u8) -> bool {
    channel != 0
}

/// The distance the spoke's last sample stands for, `None` for a frame that
/// gives no scale.
fn spoke_range(range_meters: u32, returns_per_line: u32, returns_per_range: u32) -> Option<u32> {
    let range = (u64::from(range_meters) * u64::from(returns_per_line))
        .checked_div(u64::from(returns_per_range))?;
    Some(u32::try_from(range).unwrap_or(u32::MAX))
}

fn process_spoke(
    returns_per_line: usize,
    spoke: &[u8],
    doppler: usize,
    wire_to_legend: &WireToLegendTable,
) -> GenericSpoke {
    let mut unpacked_data: Vec<u8> = Vec::with_capacity(1024);
    let mut src_offset: usize = 0;
    // What is past the length the frame gives is cut off below, so it is not
    // unpacked either.
    while src_offset < spoke.len() && unpacked_data.len() < returns_per_line {
        if spoke[src_offset] != 0x5c {
            let pixel = spoke[src_offset] as usize;
            unpacked_data.push(wire_to_legend[doppler][pixel]);
            src_offset += 1;
        } else {
            // RLE marker is a 3-byte tuple `(0x5c, count, pixel)`. Bail
            // out cleanly on a truncated marker instead of panicking —
            // the spoke buffer comes straight from a UDP payload.
            if src_offset + 3 > spoke.len() {
                log::warn!(
                    "truncated Quantum RLE marker at offset {} (spoke len {}); spoke dropped",
                    src_offset,
                    spoke.len()
                );
                break;
            }
            let count = spoke[src_offset + 1] as usize; // number to be filled
            let pixel = spoke[src_offset + 2] as usize; // data to be filled
            let value = wire_to_legend[doppler][pixel];
            for _ in 0..count {
                unpacked_data.push(value);
            }
            src_offset += 3; // Marker byte, count, value
        }
    }
    unpacked_data.truncate(returns_per_line);

    unpacked_data
}

#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(
    ctx = "endian: deku::ctx::Endian",
    endian = "endian",
    ctx_default = "deku::ctx::Endian::Little"
)]
struct ControlsPerMode {
    gain_auto: u8,       // @ 0
    gain: u8,            // @ 1
    color_gain_auto: u8, // @ 2
    color_gain: u8,      // @ 3
    sea_auto: u8,        // @ 4
    sea: u8,             // @ 5
    rain_enabled: u8,    // @ 6
    rain: u8,            // @ 7
}

/// What a status report says of one range: the only one of a Quantum, and
/// each of the two a Cyclone reports.
#[derive(Debug, Copy, Clone)]
pub(super) struct RangeSettings {
    range_index: u8,
    /// The mode as the radar numbers it.
    wire_mode: u8,
    /// The value of the Mode control, and the controls of that mode. `None`
    /// for a mode the radar should not be in.
    mode: Option<(u8, ControlsPerMode)>,
    target_expansion: u8,
    sea_clutter_curve: u8,
    mbs_enabled: u8,
    /// A Cyclone has an interference rejection for each range.
    interference_rejection: Option<u8>,
}

/// A no-transmit sector: start, end and whether it is in use.
type Sector = (u16, u16, u8);

/// What a status report says, whichever of the two layouts it came in.
#[derive(Debug, Clone)]
struct Status {
    status: u8,
    bearing_offset: i16,
    /// The one interference rejection of a Quantum.
    interference_rejection: Option<u8>,
    sectors: [Sector; 2],
    ranges: [u32; QUANTUM_RADAR_RANGES],
    range_a: RangeSettings,
    /// The second range of a Cyclone, which holds values in single range
    /// too.
    range_b: Option<RangeSettings>,
    /// Not zero while the radar runs two ranges.
    dual_range: u8,
}

/// The dual range an Axiom calls "combine short/long range", as a Cyclone
/// reports it: `CRadarProxy::_setCycloneDualRangeMode`@0x1e501f4. What a
/// radar sends in it is unknown. Mayara never asks for it and treats one a
/// plotter asked for as dual range.
const DUAL_RANGE_COMBINED: u8 = 2;

#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(endian = "little")]
struct StatusReport {
    _id: u32,                            // @0 0x280002
    status: u8,                          // @4 0 - standby ; 1 - transmitting
    _something_1: [u8; 9],               // @5
    bearing_offset: i16,                 // @14
    _something_2: u8,                    // @16
    interference_rejection: u8,          // @17
    _something_3: [u8; 2],               // @18
    range_index: u8,                     // @20
    mode: u8,                            // @21 harbor - 0, coastal - 1, offshore - 2, weather - 3
    controls: [ControlsPerMode; 4],      // @22 controls indexed by mode
    target_expansion: u8,                // @54
    sea_clutter_curve: u8,               // @55
    _something_10: [u8; 3],              // @56
    mbs_enabled: u8,                     // @59
    _something_11: [u32; 18],            // @60
    blank_start_1: u16,                  // @132
    blank_end_1: u16,                    // @134
    blank_enabled_1: u8,                 // @136
    _pad_1: [u8; 3],                     // @137
    blank_start_2: u16,                  // @140
    blank_end_2: u16,                    // @142
    blank_enabled_2: u8,                 // @144
    _pad_2: [u8; 3],                     // @145
    ranges: [u32; QUANTUM_RADAR_RANGES], // @148
    _something_12: [u8; 32],             // @228
}

const STATUS_REPORT_LENGTH: usize = 260;

impl From<&StatusReport> for Status {
    fn from(r: &StatusReport) -> Self {
        Status {
            status: r.status,
            bearing_offset: r.bearing_offset,
            interference_rejection: Some(r.interference_rejection),
            sectors: [
                (r.blank_start_1, r.blank_end_1, r.blank_enabled_1),
                (r.blank_start_2, r.blank_end_2, r.blank_enabled_2),
            ],
            ranges: r.ranges,
            range_a: RangeSettings {
                range_index: r.range_index,
                wire_mode: r.mode,
                mode: r
                    .controls
                    .get(r.mode as usize)
                    .map(|controls| (r.mode, *controls)),
                target_expansion: r.target_expansion,
                sea_clutter_curve: r.sea_clutter_curve,
                mbs_enabled: r.mbs_enabled,
                interference_rejection: None,
            },
            range_b: None,
            dual_range: 0,
        }
    }
}

/// One of the four controls a Cyclone keeps for each preset mode.
#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(
    ctx = "endian: deku::ctx::Endian",
    endian = "endian",
    ctx_default = "deku::ctx::Endian::Little"
)]
struct CycloneControl {
    mode: u8,         // @0 auto for gain, colour gain and sea; enabled for rain
    value: u8,        // @1
    _auto_adjust: u8, // @2 the offset applied while in auto
}

#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(
    ctx = "endian: deku::ctx::Endian",
    endian = "endian",
    ctx_default = "deku::ctx::Endian::Little"
)]
struct CyclonePreset {
    gain: CycloneControl,       // @0
    color_gain: CycloneControl, // @3
    sea: CycloneControl,        // @6
    rain: CycloneControl,       // @9
}

impl From<&CyclonePreset> for ControlsPerMode {
    fn from(p: &CyclonePreset) -> Self {
        ControlsPerMode {
            gain_auto: p.gain.mode,
            gain: p.gain.value,
            color_gain_auto: p.color_gain.mode,
            color_gain: p.color_gain.value,
            sea_auto: p.sea.mode,
            sea: p.sea.value,
            rain_enabled: p.rain.mode,
            rain: p.rain.value,
        }
    }
}

/// What a Cyclone reports of one of its two ranges.
#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(
    ctx = "endian: deku::ctx::Endian",
    endian = "endian",
    ctx_default = "deku::ctx::Endian::Little"
)]
struct CycloneRange {
    range_index: u8,                                // @0
    preset: u8,                                     // @1 see `CYCLONE_PRESETS`
    presets: [CyclonePreset; CYCLONE_PRESET_COUNT], // @2 controls indexed by preset
    interference_rejection: u8,                     // @38
    target_expansion: u8,                           // @39
    _something_1: [u8; 2],                          // @40
    sea_clutter_curve: u8,                          // @42
    mbs_enabled: u8,                                // @43
    _display_timing: u16,                           // @44
    _something_2: [u8; 6],                          // @46
}

impl From<&CycloneRange> for RangeSettings {
    fn from(r: &CycloneRange) -> Self {
        RangeSettings {
            range_index: r.range_index,
            wire_mode: r.preset,
            mode: r
                .presets
                .get(r.preset as usize)
                .zip(mode_of_cyclone_preset(r.preset))
                .map(|(preset, mode)| (mode, preset.into())),
            target_expansion: r.target_expansion,
            sea_clutter_curve: r.sea_clutter_curve,
            mbs_enabled: r.mbs_enabled,
            interference_rejection: Some(r.interference_rejection),
        }
    }
}

/// The status report of a Cyclone, which sends this in place of a Quantum's
/// 0x280002.
///
/// No capture of a Cyclone exists: the layout is what Axiom v4.09.167
/// libSystemFunctions reads. `CLNetQuantumRadarSource::
/// ProcessCycloneStatusMessage`@0x1cc8ec4 takes the 284 bytes,
/// `CycloneStatusMsg_t::ValidateCycloneStatus`@0x1ccafe0 bounds the fields
/// and `CRadarProxy::SetCycloneStatus`@0x1e50248 stores them, in the places
/// `SetQuantumStatus`@0x1e4fa18 stores the fields of a Quantum that mayara
/// reads from captures. Only what that pairing names is decoded.
#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(endian = "little")]
struct CycloneStatusReport {
    _id: u32,                            // @0 0x281002
    status: u8,                          // @4 as a Quantum's
    _something_1: [u8; 8], // @5 transmit frequency @9, parking offset @10, antenna size @12
    dual_range: u8,        // @13 see `DUAL_RANGE_COMBINED`
    bearing_offset: i16,   // @14
    _something_2: [u8; 4], // @16 rotation speed, guard zone and bird sensitivity
    range_a: CycloneRange, // @20
    range_b: CycloneRange, // @72
    _guard_zones: [u8; 32], // @124
    blank_start_1: u16,    // @156
    blank_end_1: u16,      // @158
    blank_enabled_1: u8,   // @160
    _pad_1: [u8; 3],       // @161
    blank_start_2: u16,    // @164
    blank_end_2: u16,      // @166
    blank_enabled_2: u8,   // @168
    _pad_2: [u8; 3],       // @169
    ranges: [u32; QUANTUM_RADAR_RANGES], // @172
    _something_3: [u8; 32], // @252
}

const CYCLONE_STATUS_REPORT_LENGTH: usize = 284;
const CYCLONE_PRESET_COUNT: usize = 3;

impl From<&CycloneStatusReport> for Status {
    fn from(r: &CycloneStatusReport) -> Self {
        Status {
            status: r.status,
            bearing_offset: r.bearing_offset,
            interference_rejection: None,
            sectors: [
                (r.blank_start_1, r.blank_end_1, r.blank_enabled_1),
                (r.blank_start_2, r.blank_end_2, r.blank_enabled_2),
            ],
            ranges: r.ranges,
            range_a: (&r.range_a).into(),
            range_b: Some((&r.range_b).into()),
            dual_range: r.dual_range,
        }
    }
}

/// Decode the head of a status report as `T`, which is `length` bytes long.
fn decode_status<'a, T: deku::DekuContainerRead<'a>>(
    key: &str,
    data: &'a [u8],
    length: usize,
) -> Option<T> {
    if data.len() < length {
        log::warn!(
            "{}: Invalid data length for status report: {}",
            key,
            data.len()
        );
        return None;
    }
    match decode_head(&data[..length]) {
        Ok(report) => Some(report),
        Err(e) => {
            log::warn!("{}: Failed to deserialize status report: {}", key, e);
            None
        }
    }
}

// Status byte values in the Quantum 0x280002 status report.
const STATUS_STANDBY: u8 = 0x00;
const STATUS_TRANSMIT: u8 = 0x01;
const STATUS_PREPARING: u8 = 0x02;
const STATUS_OFF: u8 = 0x03;
// 0x04 = "transmitting but no display consuming the image" — observed on
// healthy Quantum 2 captures when the operator is on a non-radar MFD page.
// The antenna parks itself after a ~30 s grace, but mayara has no display
// concept, so we treat it as a normal Transmit state.
// See research/raymarine/radar-error-reporting.md (Pelagia capture analysis).
const STATUS_TRANSMIT_DISPLAY_INACTIVE: u8 = 0x04;
const STATUS_FAULT_SELF_TEST: u8 = 0x0a;

/// Map a Quantum status-report byte to a `Power` state. The self-test fault
/// (observed on a faulty unit asked to transmit) maps to `Power::Fault` so
/// the GUI and Signal K consumers can distinguish it from a routine standby;
/// other out-of-range values fall back to Standby with a warning.
/// `key` is only used for the log line on unknown values.
fn status_to_power(status: u8, key: &str) -> Power {
    match status {
        STATUS_STANDBY => Power::Standby,
        STATUS_TRANSMIT | STATUS_TRANSMIT_DISPLAY_INACTIVE => Power::Transmit,
        STATUS_PREPARING => Power::Preparing,
        STATUS_OFF => Power::Off,
        STATUS_FAULT_SELF_TEST => Power::Fault,
        other => {
            log::warn!("{key}: unknown status 0x{other:02x}");
            Power::Standby
        }
    }
}

/// The mode a Quantum reports in `0x280005`, once a second, while it sleeps.
/// It then sends no status report, so this is all that tells it is off.
/// Seen on a Q24C and two Quantum 2 radars, and only while they slept.
const MODE_SLEEPING: u32 = 5;

/// Whether a radar mode report (`0x280005`) says the radar is asleep.
fn mode_report_says_asleep(data: &[u8]) -> bool {
    data.get(4..8) == Some(MODE_SLEEPING.to_le_bytes().as_slice())
}

pub(super) fn process_mode_report(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    log::trace!("{}: Quantum radar mode report", receiver.common.key);
    if mode_report_says_asleep(data) {
        receiver
            .common
            .set_value(&ControlId::Power, Power::Off as i32 as f64);
    }
}

pub(super) fn process_status_report(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    if receiver.model.is_none() {
        return;
    }
    let Some(report) =
        decode_status::<StatusReport>(&receiver.common.key, data, STATUS_REPORT_LENGTH)
    else {
        return;
    };
    log::debug!("{}: Quantum report {:?}", receiver.common.key, report);
    apply_status(receiver, &(&report).into());
}

pub(super) fn process_cyclone_status_report(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    if receiver.model.is_none() {
        return;
    }
    let Some(report) = decode_status::<CycloneStatusReport>(
        &receiver.common.key,
        data,
        CYCLONE_STATUS_REPORT_LENGTH,
    ) else {
        return;
    };
    log::debug!("{}: Cyclone report {:?}", receiver.common.key, report);
    // Only a Cyclone sends this report, whatever its features report said
    // or has yet to say.
    receiver.note_cyclone();
    if receiver.found_anew {
        return;
    }
    apply_status(receiver, &(&report).into());
}

/// Set the controls of one range from its part of a status report. Returns
/// the range in meters.
/// `pending_curve` is a sea clutter curve that was asked for and is still to
/// be sent; it is shown instead of the one the radar reports.
pub(super) fn apply_range_settings(
    common: &mut CommonRadar,
    settings: &RangeSettings,
    pending_curve: Option<f64>,
) -> u32 {
    let range_meters = common
        .info
        .ranges
        .get_distance(settings.range_index as usize);
    common.set_value(&ControlId::Range, range_meters as f64);

    if let Some((mode, controls)) = &settings.mode {
        common.set_value(&ControlId::Mode, *mode as f64);
        common.set_value_auto(&ControlId::Gain, controls.gain as f64, controls.gain_auto);
        common.set_value_auto(
            &ControlId::ColorGain,
            controls.color_gain as f64,
            controls.color_gain_auto,
        );
        common.set_value_auto(&ControlId::Sea, controls.sea as f64, controls.sea_auto);
        common.set_value_enabled(
            &ControlId::Rain,
            controls.rain as f64,
            controls.rain_enabled,
        );
    } else {
        log::warn!("{}: Unknown mode {}", common.key, settings.wire_mode);
    }
    let reported_curve = (settings.sea_clutter_curve as f64) + 1.;
    common.set_value(
        &ControlId::SeaClutterCurve,
        pending_curve.unwrap_or(reported_curve),
    );
    common.set_value(
        &ControlId::TargetExpansion,
        settings.target_expansion as f64,
    );
    common.set_value(&ControlId::MainBangSuppression, settings.mbs_enabled as f64);
    if let Some(interference_rejection) = settings.interference_rejection {
        common.set_value(
            &ControlId::InterferenceRejection,
            interference_rejection as f64,
        );
    }
    range_meters as u32
}

fn apply_status(receiver: &mut RaymarineReportReceiver, report: &Status) {
    // Update controls based on the report
    let status = status_to_power(report.status, &receiver.common.key);
    let in_fault = status == Power::Fault;
    if in_fault != receiver.self_test_fault {
        if in_fault {
            log::warn!(
                "{}: radar reported FAULT status {:#x} (self-test failure); no image will appear until it clears",
                receiver.common.key,
                STATUS_FAULT_SELF_TEST
            );
        } else {
            log::info!("{}: self-test fault cleared", receiver.common.key);
        }
        receiver.common.info.controls.send_radar_error_notification(
            STATUS_FAULT_SELF_TEST as u32,
            Some("Self-test failure"),
            in_fault,
        );
        receiver.self_test_fault = in_fault;
    }
    receiver
        .common
        .set_value(&ControlId::Power, status as i32 as f64);

    // A radar is visible to clients as soon as it has ranges, and this is the
    // report they come from, so stop here until the radar has said what it can
    // do — no client should see a control set that is about to change.
    //
    // Everything above this line still happens: power state and a self-test
    // fault must not be swallowed by the wait, and only a report that parsed
    // may count towards giving up on the features report. Everything below it
    // resolves the range index against the range list, which yields zero
    // distance while that list is empty — and that zero is what add_spoke
    // would store as a spoke's physical range.
    //
    // A radar whose ranges were restored from saved settings is visible
    // already, so its reports go on being processed while it waits; only its
    // control set waits (#775).
    if !receiver.capabilities_settled {
        if receiver.hold_for_features(true) {
            if receiver.common.info.ranges.is_empty() {
                return;
            }
        } else {
            settle_capabilities(receiver);
            // A Cyclone that has a second range is forgotten here and found
            // again by its next beacon, as range A: that decides the key it
            // is known by. So is one that was found as a Quantum, for the
            // picture of a Cyclone. One already found so has nothing to do.
            if receiver.find_anew_if_needed() {
                return;
            }
        }
    }

    if receiver.common.info.ranges.is_empty() {
        let mut ranges = Ranges::empty();

        for (i, &range) in report.ranges.iter().enumerate() {
            let meters = (range as f64 * 1.852f64) as i32; // Convert to nautical miles

            ranges.push(Range::new(meters, i));
        }
        receiver.set_ranges(Ranges::new(ranges.all));
        log::info!(
            "{}: Ranges initialized: {}",
            receiver.common.key,
            receiver.common.info.ranges
        );
    }
    receiver.range_meters = apply_range_settings(
        &mut receiver.common,
        &report.range_a,
        receiver.pending_sea_clutter_curve,
    );
    super::settle(&mut receiver.asked_range_meters, receiver.range_meters);
    receiver.state = ReceiverState::StatusRequestReceived;

    if let Some(interference_rejection) = report.interference_rejection {
        receiver.common.set_value(
            &ControlId::InterferenceRejection,
            interference_rejection as f64,
        );
    }
    receiver
        .common
        .set_value(&ControlId::BearingAlignment, report.bearing_offset as f64);

    if report.dual_range == DUAL_RANGE_COMBINED && !receiver.dual_range {
        log::info!(
            "{}: a plotter combines the two ranges of the radar in one picture",
            receiver.common.key
        );
    }
    receiver.note_dual_range(report.dual_range != 0);
    // What mayara asked for a moment ago, if this report is from before
    let dual_range = receiver.dual_range;
    // Kept for a range B that this very report lets be added
    receiver.range_b_report = report
        .range_b
        .map(|settings_b| (RangeBSettings::Quantum(settings_b), status));
    if let Some(range_b) = &mut receiver.range_b
        && let Some((settings_b, status)) = &receiver.range_b_report
    {
        super::apply_range_b_report(range_b, settings_b, *status, dual_range);
    }

    for (id, (start, end, enabled)) in [ControlId::NoTransmitSector1, ControlId::NoTransmitSector2]
        .iter()
        .zip(report.sectors)
    {
        receiver
            .common
            .set_sector(id, start as f64, end as f64, Some(enabled > 0));
    }
}

/// Which source decides whether this radar has Doppler.
///
/// The radar's own 0x280007 features report wins — `process_features` has
/// already applied it to `RadarInfo::doppler` by the time we get here. The
/// part-number table only fills in when no features report has arrived, which
/// is also the only reason the table is consulted at all. Before #709 the table
/// was applied unconditionally and silently discarded the radar's own word.
fn effective_doppler(features_seen: bool, reported: bool, from_table: bool) -> bool {
    if features_seen { reported } else { from_table }
}

/// Decide the control set from the radar's capabilities, once the wait for its
/// features report is over: the one moment at which it can be decided outright
/// rather than corrected later (#709). Controls are only ever added here.
fn settle_capabilities(receiver: &mut RaymarineReportReceiver) {
    receiver.capabilities_settled = true;
    let base_model = receiver.base_model;
    let doppler = receiver.common.info.doppler;
    settings::offer_doppler_control(&mut receiver.common.info.controls, base_model, doppler);
    if receiver.cyclone {
        settings::offer_cyclone_controls(&mut receiver.common.info.controls);
    }

    // A 0x280030 Doppler status report can have arrived during the wait, when
    // there was no control for it to land on. Seed the control from what it
    // said, so the radar does not show Doppler Off until the next one turns up.
    if doppler {
        let state = receiver.doppler;
        receiver
            .common
            .set_value(&ControlId::Doppler, state as i32 as f64);
    }
}

pub(super) fn process_info_report(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    if receiver.model.is_some() {
        return;
    }

    if data.len() < 17 {
        log::warn!(
            "{}: Invalid data length for quantum info report: {}",
            receiver.common.key,
            data.len()
        );
        return;
    }
    let serial_nr = &data[10..17];
    let serial_nr = String::from_utf8_lossy(serial_nr)
        .trim_end_matches('\0')
        .to_string();

    let model_serial = &data[4..10];
    let model_serial = String::from_utf8_lossy(model_serial)
        .trim_end_matches('\0')
        .to_string();

    match RaymarineModel::try_into(&model_serial) {
        Some(model) => {
            log::debug!(
                "{}: Detected model: {} with serial {}",
                receiver.common.key,
                model.name,
                serial_nr
            );
            receiver.common.info.serial_no = Some(serial_nr);
            let info2 = receiver.common.info.clone();
            settings::update_when_model_known(&mut receiver.common.info.controls, &model, &info2);
            receiver
                .common
                .info
                .set_pixel_values(hd_to_pixel_values(model.hd));
            let doppler = effective_doppler(
                receiver.features_seen,
                receiver.common.info.doppler,
                model.doppler,
            );
            receiver.common.info.set_doppler(doppler);
            receiver.wire_to_legend = wire_to_legend(&receiver.common.info.get_legend());
            receiver.common.update();

            // The command_sender was primed at construction with the
            // BaseModel known from discovery so the heartbeat loop could
            // start immediately (issue #228). The model-specific BaseModel
            // (Quantum vs RD) doesn't change between then and now, so we
            // keep the existing sender rather than recreating it.
            if receiver.command_sender.is_none() && !receiver.common.replay {
                log::debug!("{}: Starting command sender", receiver.common.key);
                receiver.command_sender = Some(Command::new(
                    receiver.common.info.clone(),
                    model.model,
                    receiver.unicast_mode,
                ));
            }
            receiver.model = Some(model);
            receiver.state = ReceiverState::InfoRequestReceived;
        }
        None => {
            log::error!(
                "{}: Unknown model serial: {}",
                receiver.common.key,
                model_serial
            );
        }
    }
}

pub(super) fn process_doppler_report(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    // The doppler status byte is at offset 4, so we need at least 5 bytes.
    if data.len() < 5 {
        log::warn!(
            "{}: Invalid data length for quantum doppler report: {}",
            receiver.common.key,
            data.len()
        );
        return;
    }

    // A bit per direction the radar marks. An MFD can ask for one of the two,
    // and then Doppler is on as much as when it asks for both.
    let doppler = match data[4] {
        0x00 => 0,
        DOPPLER_MODE_APPROACHING | DOPPLER_MODE_RECEDING | DOPPLER_MODE_BOTH => 1,
        _ => {
            log::warn!("{}: Unknown doppler status {:?}", receiver.common.key, data);
            0
        }
    };

    log::trace!("{}: Doppler {} -> {doppler}", receiver.common.key, data[4]);
    receiver.doppler = doppler != 0;
    // Before the control set is settled there is no control yet; the state is
    // kept and seeds it (`settle_capabilities`). A radar that turned out to
    // have no Doppler has no control to set at all.
    if receiver
        .common
        .info
        .controls
        .contains_key(&ControlId::Doppler)
    {
        receiver
            .common
            .set_value(&ControlId::Doppler, doppler as f64);
    }
}

/// A target the radar itself tracks, or an empty slot.
///
/// The captures show the slot numbers and how an empty slot looks, but none
/// holds a target. The rest of the layout is from Axiom LightHouse v5.0.20
/// (arm64) libSystemFunctions
/// CLNetQuantumRadarSource::ProcessMarpaTargetStatusMessage@0x2e52fd4, and the
/// meanings from CMarpaData::CMarpaData@0x3aa200c, which takes its result.
/// Bearings and courses are in tenths of a degree.
#[derive(DekuRead, Debug, Clone, Copy, PartialEq)]
#[deku(endian = "little")]
struct TargetStatus {
    _id: u32,                 // @0 0x288942
    number: i32,              // @4 slot number, 0..=24
    state: u32,               // @8 0 acquiring, 1 tracking, 2 dangerous, probably 3 lost
    automatic: u32,           // @12 acquired by the radar rather than by hand
    in_use: u32,              // @16
    distance_mm: u32,         // @20
    relative_bearing: u32,    // @24
    true_bearing: u32,        // @28
    relative_speed_mm_s: u32, // @32
    relative_course: u32,     // @36
    true_speed_mm_s: u32,     // @40
    true_course: u32,         // @44
    cpa_mm: u32,              // @48
    tcpa_s: u32,              // @52
    own_heading: u32,         // @56
    cpa_valid: u32,           // @60
    motion_valid: u32,        // @64
    unknown: u32,             // @68
}

/// The target in a slot, or `None` when the slot is empty.
fn decode_target(data: &[u8]) -> Result<Option<TargetStatus>, anyhow::Error> {
    let target: TargetStatus = decode_exact(data)?;
    Ok((target.in_use != 0).then_some(target))
}

/// mayara tracks targets itself, so the radar's own are only logged, whole, for
/// checking the layout against a radar that is tracking.
pub(super) fn process_target_status(receiver: &RaymarineReportReceiver, data: &[u8]) {
    match decode_target(data) {
        Ok(Some(target)) => log::debug!("{}: radar tracks {:?}", receiver.common.key, target),
        Ok(None) => {}
        Err(e) => log::debug!(
            "{}: target status of {} bytes not decoded: {}",
            receiver.common.key,
            data.len(),
            e
        ),
    }
}

// ---------------------------------------------------------------------------
// SelfTestResults — wire id `0a 08 28 00` (LE u32 `0x0028080a`).
//
// The radar pushes this unsolicited on the report multicast channel; no
// request is needed. Payload is `SELF_TEST_ITEM_COUNT` bytes after the
// 4-byte id. Item layout was confirmed by cross-referencing the Pelagia
// Quantum 2 capture against the Axiom MFD's Radar diagnostics → Self-test
// results screen (recording IMG_1045.MOV):
//
// * Bytes  0..12 — 13 enum items shown by the MFD (Pass / Fail / Not Tested
//   / Did not run). Wire encoding: `0x01` = Pass; `0xff` = Did not run (or
//   still pending — flips to `0x01` as warm-up completes); any other value
//   is treated conservatively as a failure (the exact Fail wire byte is
//   unconfirmed without a faulting-unit capture).
// * Bytes 13..15 — 3 internal items the Axiom MFD does not display. Byte 13
//   was observed transitioning `0xff`→`0x01` during warm-up on the healthy
//   Pelagia unit, so these are enum-style results, just hidden from the
//   user. Logged but never alarmed.
// * Bytes 16..23 — 8 boolean items shown by the MFD. Wire encoding: `0x00`
//   = False; non-zero = True. Item index 22 ("Main enable initial state")
//   is steady False on the healthy Pelagia unit, so it's treated as
//   informational (no alarm) — the other 7 should be True and raise an
//   alarm if False.
//
// See research/raymarine/radar-error-reporting.md for the full table.
// ---------------------------------------------------------------------------

pub(crate) const SELF_TEST_RESULTS_ID: u32 = 0x0028080a;
pub(crate) const SELF_TEST_ITEM_COUNT: usize = 24;

const SELF_TEST_PASS: u8 = 0x01;
const SELF_TEST_PENDING: u8 = 0xff;

/// High-byte tag for per-item self-test SK notifications. The full code is
/// `SELF_TEST_ERROR_CODE_BASE | item_index`, which yields a distinct path
/// per item (`notifications.radar.<id>.error.0xa00`..`0xa17`) and stays
/// out of the way of the Layer-1 self-test fault code (`0x0a`) raised from
/// the status byte.
const SELF_TEST_ERROR_CODE_BASE: u32 = 0x0a00;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SelfTestKind {
    /// Pass / Fail / Did not run enum. Alarm if value is not Pass or
    /// Did-not-run/Pending.
    Enum,
    /// Boolean (True/False) that should be True on a healthy radar; alarm
    /// if False.
    Bool,
    /// Boolean that is expected to vary even on a healthy radar
    /// (informational, never alarmed).
    BoolInfo,
    /// Wire byte present in the message but not surfaced by the Axiom MFD.
    /// Logged on change but never alarmed.
    Reserved,
}

const SELF_TEST_LAYOUT: [(SelfTestKind, &str); SELF_TEST_ITEM_COUNT] = [
    // Bytes 0..12 — 13 enum items shown by the Axiom MFD, in display order.
    (SelfTestKind::Enum, "Power-up self Test Gpio"),
    (SelfTestKind::Enum, "Power-up self Test AD9963"),
    (SelfTestKind::Enum, "Power-up self Test ADF4159"),
    (SelfTestKind::Enum, "Power-up self Test DspBlock"),
    (SelfTestKind::Enum, "Power-up self Test Fpga"),
    (SelfTestKind::Enum, "Power-up self Test I2C"),
    (SelfTestKind::Enum, "Power-up self Test Uart"),
    (SelfTestKind::Enum, "Power-up self Test WiFi"),
    (SelfTestKind::Enum, "Runtime self Test WiFi Spi"),
    (SelfTestKind::Enum, "Runtime self Test AD9963 Data Lines"),
    (SelfTestKind::Enum, "Runtime self Test Psu Comms"),
    (SelfTestKind::Enum, "Runtime self Test Limiter Detect"),
    (SelfTestKind::Enum, "Runtime self Test Power Detect"),
    // Bytes 13..15 — internal results not shown by the MFD.
    (SelfTestKind::Reserved, "(internal self-test 13)"),
    (SelfTestKind::Reserved, "(internal self-test 14)"),
    (SelfTestKind::Reserved, "(internal self-test 15)"),
    // Bytes 16..23 — 8 boolean items shown by the Axiom MFD, in display order.
    (SelfTestKind::Bool, "Power in good"),
    (SelfTestKind::Bool, "Standby current good"),
    (SelfTestKind::Bool, "Main board connected"),
    (SelfTestKind::Bool, "Main EEPROM connection good"),
    (SelfTestKind::Bool, "Main supply on voltages good"),
    (SelfTestKind::Bool, "Main supply on current good"),
    // Steady False on the healthy Pelagia unit — treat as informational.
    (SelfTestKind::BoolInfo, "Main enable initial state"),
    (SelfTestKind::Bool, "POST run"),
];

fn item_is_failing(kind: SelfTestKind, value: u8) -> bool {
    match kind {
        SelfTestKind::Enum => !matches!(value, SELF_TEST_PASS | SELF_TEST_PENDING),
        SelfTestKind::Bool => value == 0,
        SelfTestKind::BoolInfo | SelfTestKind::Reserved => false,
    }
}

fn format_value(kind: SelfTestKind, value: u8) -> String {
    match (kind, value) {
        (SelfTestKind::Enum, SELF_TEST_PASS) => "Pass".to_string(),
        (SelfTestKind::Enum, SELF_TEST_PENDING) => "Did not run".to_string(),
        (SelfTestKind::Enum, v) => format!("Fail(0x{v:02x})"),
        (SelfTestKind::Bool | SelfTestKind::BoolInfo, 0) => "False".to_string(),
        (SelfTestKind::Bool | SelfTestKind::BoolInfo, _) => "True".to_string(),
        (SelfTestKind::Reserved, v) => format!("0x{v:02x}"),
    }
}

pub(super) fn process_self_test_results(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    let body = match data.get(4..4 + SELF_TEST_ITEM_COUNT) {
        Some(b) => b,
        None => {
            log::warn!(
                "{}: SelfTestResults too short: len={}",
                receiver.common.key,
                data.len()
            );
            return;
        }
    };
    let mut items = [0u8; SELF_TEST_ITEM_COUNT];
    items.copy_from_slice(body);

    let prev = receiver.self_test_results;
    let key = receiver.common.key.clone();
    for (i, &(kind, label)) in SELF_TEST_LAYOUT.iter().enumerate() {
        let curr = items[i];
        let prev_val = prev.map(|p| p[i]);

        if prev_val != Some(curr) {
            match prev_val {
                Some(p) => log::info!(
                    "{}: SelfTest [{}] {}: {} (was {})",
                    key,
                    i,
                    label,
                    format_value(kind, curr),
                    format_value(kind, p)
                ),
                None => log::info!(
                    "{}: SelfTest [{}] {}: {}",
                    key,
                    i,
                    label,
                    format_value(kind, curr)
                ),
            }
        }

        let was_failing = prev_val.is_some_and(|v| item_is_failing(kind, v));
        let now_failing = item_is_failing(kind, curr);
        if was_failing != now_failing {
            receiver.common.info.controls.send_radar_error_notification(
                SELF_TEST_ERROR_CODE_BASE | (i as u32),
                Some(label),
                now_failing,
            );
        }
    }

    receiver.self_test_results = Some(items);
}

#[cfg(test)]
mod tests {
    use super::{
        CYCLONE_STATUS_REPORT_LENGTH, CycloneRange, CycloneStatusReport, FRAME_HEADER_LENGTH,
        FrameHeader, SELF_TEST_ITEM_COUNT, SELF_TEST_LAYOUT, STATUS_REPORT_LENGTH, SelfTestKind,
        Status, StatusReport, TargetStatus, decode_target, frame_azimuth, frame_is_of_range_b,
        item_is_failing, process_cyclone_status_report, process_frame, process_info_report,
        process_spoke, spoke_range, status_to_power,
    };
    use crate::brand::raymarine::BaseModel;
    use crate::brand::raymarine::protocol::{
        CYCLONE_MAX_SPOKE_LEN, CYCLONE_PRESETS, CYCLONE_SPOKES_PER_REVOLUTION, FEATURE_CYCLONE,
        FEATURE_DUAL_RANGE_SCANNER, FEATURE_NO_DUAL_RANGE_RESTRICTIONS, FEATURE_QUANTUM,
        MSG_CYCLONE_STATUS, MSG_QUANTUM_TARGET_STATUS, QUANTUM_TARGET_STATUS_LENGTH,
        cyclone_preset_of_mode, mode_of_cyclone_preset,
    };
    use crate::brand::raymarine::report::tests::{
        STANDBY_POWER, TRANSMIT_POWER, ask_range as ask, commanded, commands_sent, info_report,
        range_a_index, test_receiver_of,
    };
    use crate::brand::raymarine::report::{RaymarineReportReceiver, add_range_b};
    use crate::protos::RadarMessage::RadarMessage;
    use crate::radar::settings::ControlId;
    use crate::radar::{BYTE_LOOKUP_LENGTH, CommonRadar, Power};
    use crate::util::{decode_exact, decode_head};
    use protobuf::Message;

    /// Both structs are read at a length stated as a constant, so the
    /// declaration and the constant are two statements of the same fact and
    /// nothing else keeps them together. `decode_exact` fails both when a
    /// struct wants more bytes than the constant and when it leaves some
    /// unread, which also pins the nested per-mode control block inside the
    /// status report.
    ///
    /// This matters more here than on the RD side: no capture in the test
    /// suite carries a Quantum spoke, so no replay would notice the frame
    /// header drifting.
    #[test]
    fn quantum_structs_are_as_long_as_the_code_reads_them() {
        assert!(decode_exact::<FrameHeader>(&[0u8; FRAME_HEADER_LENGTH]).is_ok());
        assert!(decode_head::<FrameHeader>(&[0u8; FRAME_HEADER_LENGTH - 1]).is_err());

        assert!(decode_exact::<TargetStatus>(&[0u8; QUANTUM_TARGET_STATUS_LENGTH]).is_ok());

        assert!(decode_exact::<StatusReport>(&[0u8; STATUS_REPORT_LENGTH]).is_ok());
        assert!(decode_head::<StatusReport>(&[0u8; STATUS_REPORT_LENGTH - 1]).is_err());

        assert!(decode_exact::<CycloneRange>(&[0u8; 52]).is_ok());
        assert!(decode_exact::<CycloneStatusReport>(&[0u8; CYCLONE_STATUS_REPORT_LENGTH]).is_ok());
        assert!(
            decode_head::<CycloneStatusReport>(&[0u8; CYCLONE_STATUS_REPORT_LENGTH - 1]).is_err()
        );
    }

    // ----- Cyclone -----
    //
    // No capture of a Cyclone exists. The reports below are made up from the
    // layout an Axiom reads, so these tests hold the code to that reading and
    // say nothing of what a Cyclone sends.

    /// The feature word of a Cyclone with a single range, and of one with a
    /// second range that it keeps within the first.
    const CYCLONE_FEATURES: u32 = FEATURE_QUANTUM | FEATURE_CYCLONE;
    const DUAL_RANGE_CYCLONE_FEATURES: u32 = CYCLONE_FEATURES | FEATURE_DUAL_RANGE_SCANNER;

    fn features_report(features: u32) -> Vec<u8> {
        [0x0028_0007u32.to_le_bytes(), features.to_le_bytes()].concat()
    }

    /// The range table a Q24C sends, in the unit the status report has it.
    const RANGES: [u32; 20] = [
        31, 63, 125, 250, 375, 500, 750, 1000, 1500, 2000, 3000, 4000, 6000, 8000, 12000, 16000,
        24000, 32000, 48000, 64000,
    ];

    /// One range of a Cyclone status report: its range, its preset mode and
    /// the gain, colour gain, sea and rain of that mode as (mode, value), and
    /// its interference rejection, target expansion, sea clutter curve and
    /// main bang suppression.
    fn cyclone_range(
        range_index: u8,
        preset: u8,
        controls: [(u8, u8); 4],
        rest: [u8; 4],
    ) -> [u8; 52] {
        let mut range = [0u8; 52];
        range[0] = range_index;
        range[1] = preset;
        for (i, (mode, value)) in controls.iter().enumerate() {
            let at = 2 + preset as usize * 12 + i * 3;
            range[at] = *mode;
            range[at + 1] = *value;
        }
        range[38] = rest[0];
        range[39] = rest[1];
        range[42] = rest[2];
        range[43] = rest[3];
        range
    }

    /// A status report of a transmitting Cyclone. Range A is at 6 nm in
    /// Harbor mode, range B at 1/8 nm in Offshore mode.
    fn cyclone_status_report(dual_range: u8) -> [u8; CYCLONE_STATUS_REPORT_LENGTH] {
        let mut report = [0u8; CYCLONE_STATUS_REPORT_LENGTH];
        report[0..4].copy_from_slice(&MSG_CYCLONE_STATUS.to_le_bytes());
        report[4] = 1;
        report[13] = dual_range;
        report[14..16].copy_from_slice(&25i16.to_le_bytes());
        report[20..72].copy_from_slice(&cyclone_range(
            12,
            2,
            [(0, 65), (1, 40), (0, 30), (1, 20)],
            [3, 1, 1, 1],
        ));
        report[72..124].copy_from_slice(&cyclone_range(
            2,
            0,
            [(1, 50), (0, 45), (1, 10), (0, 0)],
            [1, 0, 0, 0],
        ));
        report[156..158].copy_from_slice(&100u16.to_le_bytes());
        report[158..160].copy_from_slice(&200u16.to_le_bytes());
        report[160] = 1;
        for (i, range) in RANGES.iter().enumerate() {
            report[172 + i * 4..176 + i * 4].copy_from_slice(&range.to_le_bytes());
        }
        report
    }

    fn value(common: &CommonRadar, id: ControlId) -> Option<f64> {
        common.info.controls.get(&id).and_then(|c| c.value)
    }

    /// The labels of the Mode control, in the order of their values.
    fn modes(common: &CommonRadar) -> Vec<String> {
        let control = common.info.controls.get(&ControlId::Mode).unwrap();
        let control = serde_json::to_value(&control).unwrap();
        let descriptions = control["descriptions"].as_object().unwrap();
        (0..descriptions.len())
            .map(|i| descriptions[&i.to_string()].as_str().unwrap().to_string())
            .collect()
    }

    /// A Cyclone with these features, located as the one radar it is or as
    /// range A of two, that has told what it is and sent a status report.
    fn located_cyclone(
        dual: Option<&str>,
        features: u32,
        dual_range: u8,
    ) -> RaymarineReportReceiver {
        let mut receiver = test_receiver_of(BaseModel::Quantum, false);
        receiver.common.info.dual = dual.map(String::from);
        receiver.common.info.hardware_id = Some("d6800002".to_string());
        receiver.process_features(&features_report(features));
        process_info_report(&mut receiver, &info_report("E70620"));
        process_cyclone_status_report(&mut receiver, &cyclone_status_report(dual_range));
        receiver
    }

    /// A Cyclone with a single range.
    fn cyclone(dual_range: u8) -> RaymarineReportReceiver {
        located_cyclone(None, CYCLONE_FEATURES, dual_range)
    }

    /// A Cyclone with these features and both its ranges.
    fn dual_range_cyclone(features: u32, dual_range: u8) -> RaymarineReportReceiver {
        let mut receiver = located_cyclone(Some("A"), features, dual_range);
        assert!(add_range_b(&mut receiver));
        receiver
    }

    /// A frame with one spoke at this azimuth, of the range this channel
    /// numbers.
    fn frame(spokes_per_revolution: u16, azimuth: u16, channel: u8) -> Vec<u8> {
        const SAMPLES: [u8; 16] = [0x40; 16];
        let mut frame = 0x0028_0003u32.to_le_bytes().to_vec();
        for word in [
            0,
            0x0101,
            SAMPLES.len() as u16,
            spokes_per_revolution,
            8 | (channel as u16) << 8,
            SAMPLES.len() as u16,
            azimuth,
            SAMPLES.len() as u16,
        ] {
            frame.extend(word.to_le_bytes());
        }
        frame.extend(SAMPLES);
        frame
    }

    /// The (angle, range) of every spoke a radar has broadcast.
    fn broadcast(rx: &mut tokio::sync::broadcast::Receiver<bytes::Bytes>) -> Vec<(u32, u32)> {
        let mut spokes = Vec::new();
        while let Ok(bytes) = rx.try_recv() {
            let message = RadarMessage::parse_from_bytes(&bytes).unwrap();
            spokes.extend(message.spokes.iter().map(|s| (s.angle, s.range)));
        }
        spokes
    }

    #[test]
    fn a_cyclone_preset_is_the_mode_the_control_lists_it_as() {
        for (mode, (_, preset)) in CYCLONE_PRESETS.iter().enumerate() {
            assert_eq!(cyclone_preset_of_mode(mode as u8), Some(*preset));
            assert_eq!(mode_of_cyclone_preset(*preset), Some(mode as u8));
        }
        assert_eq!(cyclone_preset_of_mode(3), None);
        assert_eq!(mode_of_cyclone_preset(3), None);
    }

    /// Each range of a Cyclone status report is read with the controls of
    /// the preset mode it is in, and no others.
    #[test]
    fn the_status_report_of_a_cyclone_is_read() {
        let report: CycloneStatusReport = decode_exact(&cyclone_status_report(1)).unwrap();
        assert_eq!(report.status, 1);

        let status = Status::from(&report);
        assert_eq!(status.bearing_offset, 25);
        assert_eq!(status.interference_rejection, None);
        assert_eq!(status.sectors, [(100, 200, 1), (0, 0, 0)]);
        assert_eq!(status.ranges, RANGES);
        assert_eq!(status.dual_range, 1);

        let a = status.range_a;
        let (mode, controls) = a.mode.unwrap();
        assert_eq!((a.range_index, mode), (12, 0));
        assert_eq!(
            (
                controls.gain_auto,
                controls.gain,
                controls.color_gain_auto,
                controls.color_gain
            ),
            (0, 65, 1, 40)
        );
        assert_eq!(
            (
                controls.sea_auto,
                controls.sea,
                controls.rain_enabled,
                controls.rain
            ),
            (0, 30, 1, 20)
        );
        assert_eq!(
            (
                a.interference_rejection,
                a.target_expansion,
                a.sea_clutter_curve,
                a.mbs_enabled
            ),
            (Some(3), 1, 1, 1)
        );

        let b = status.range_b.unwrap();
        let (mode, controls) = b.mode.unwrap();
        assert_eq!((b.range_index, mode), (2, 1));
        assert_eq!((controls.gain_auto, controls.gain), (1, 50));
        assert_eq!(b.interference_rejection, Some(1));
    }

    /// A preset mode no Cyclone has leaves the controls of the mode alone.
    #[test]
    fn a_cyclone_in_an_unknown_preset_mode_has_no_mode_controls() {
        let mut report = cyclone_status_report(0);
        report[21] = 3;
        let report: CycloneStatusReport = decode_exact(&report).unwrap();
        let a = Status::from(&report).range_a;
        assert!(a.mode.is_none());
        assert_eq!(a.wire_mode, 3);
    }

    /// The status report of a Cyclone reaches its controls, which without it
    /// stayed empty and left the radar without ranges, never shown.
    #[test]
    fn a_cyclone_is_shown_with_what_its_status_report_says() {
        let receiver = cyclone(0);
        let common = &receiver.common;

        assert!(receiver.cyclone);
        assert_eq!(common.info.ranges.len(), RANGES.len());
        assert_eq!(modes(common), ["Harbor", "Offshore", "Bird"]);
        assert_eq!(
            value(common, ControlId::Power),
            Some(Power::Transmit as i32 as f64)
        );
        assert_eq!(
            value(common, ControlId::Range),
            Some(common.info.ranges.get_distance(12) as f64)
        );
        assert_eq!(receiver.range_meters, (6000. * 1.852) as u32);
        assert_eq!(value(common, ControlId::Mode), Some(0.));
        assert_eq!(value(common, ControlId::Gain), Some(65.));
        assert_eq!(value(common, ControlId::ColorGain), Some(40.));
        assert_eq!(value(common, ControlId::Sea), Some(30.));
        assert_eq!(value(common, ControlId::Rain), Some(20.));
        assert_eq!(value(common, ControlId::InterferenceRejection), Some(3.));
        assert_eq!(value(common, ControlId::TargetExpansion), Some(1.));
        assert_eq!(value(common, ControlId::SeaClutterCurve), Some(2.));
        assert_eq!(value(common, ControlId::MainBangSuppression), Some(1.));
        let gain = common.info.controls.get(&ControlId::Gain).unwrap();
        let color_gain = common.info.controls.get(&ControlId::ColorGain).unwrap();
        assert_eq!((gain.auto, color_gain.auto), (Some(false), Some(true)));
    }

    /// A Cyclone whose features report never arrives is still known for one
    /// by the status report only a Cyclone sends.
    #[test]
    fn a_cyclone_is_known_by_its_status_report_alone() {
        let mut receiver = test_receiver_of(BaseModel::Quantum, false);
        process_info_report(&mut receiver, &info_report("E70620"));
        for _ in 0..5 {
            process_cyclone_status_report(&mut receiver, &cyclone_status_report(0));
        }

        assert!(receiver.cyclone);
        assert!(!receiver.common.info.ranges.is_empty());
        assert_eq!(modes(&receiver.common), ["Harbor", "Offshore", "Bird"]);
    }

    // ----- Cyclone dual range -----

    /// Only a Cyclone that says so has a second range. Neither Quantum there
    /// is a capture of does, and a Quantum that is no Cyclone is not taken
    /// at its word: a plotter would send it nothing for it.
    #[test]
    fn only_a_cyclone_has_a_second_range() {
        for (features, two_ranges) in [
            (DUAL_RANGE_CYCLONE_FEATURES, true),
            (CYCLONE_FEATURES, false),
            (0x004a_7900, false), // Q24D
            (0x0000_1900, false), // Q24C
            (FEATURE_QUANTUM | FEATURE_DUAL_RANGE_SCANNER, false),
        ] {
            let mut receiver = test_receiver_of(BaseModel::Quantum, false);
            assert!(!receiver.has_two_ranges(), "before it said anything");
            receiver.process_features(&features_report(features));
            assert_eq!(receiver.has_two_ranges(), two_ranges, "{features:#010x}");
        }

        // A Cyclone by its beacon or its status report is one whatever its
        // features say of that
        let mut receiver = test_receiver_of(BaseModel::Quantum, false);
        receiver.note_cyclone();
        assert!(!receiver.has_two_ranges(), "before it said anything");
        receiver.process_features(&features_report(
            FEATURE_QUANTUM | FEATURE_DUAL_RANGE_SCANNER,
        ));
        assert!(receiver.has_two_ranges());
    }

    /// A Cyclone with a second range is not shown as found: it is forgotten
    /// and left for its next beacon to find as range A.
    #[tokio::test]
    async fn a_cyclone_with_two_ranges_is_held_back_and_found_anew() {
        let receiver = located_cyclone(None, DUAL_RANGE_CYCLONE_FEATURES, 0);

        assert!(receiver.found_anew);
        assert!(receiver.common.info.ranges.is_empty(), "never shown");
        assert!(receiver.dual_range_radars.contains("d6800002"));

        let mut receiver = located_cyclone(None, DUAL_RANGE_CYCLONE_FEATURES, 0);
        assert!(!add_range_b(&mut receiver));
    }

    /// One with a single range is shown as the one radar it is, and so are
    /// the Quantums.
    #[tokio::test]
    async fn a_cyclone_with_a_single_range_gets_no_range_b() {
        let mut receiver = cyclone(0);

        assert!(!receiver.found_anew);
        assert!(!receiver.common.info.ranges.is_empty());
        assert!(!add_range_b(&mut receiver));
        assert!(receiver.range_b.is_none());
    }

    /// Range A of a Cyclone gets a range B once it has its ranges, with the
    /// controls a range has of its own.
    #[tokio::test]
    async fn range_a_of_a_dual_range_cyclone_gets_a_range_b() {
        let mut receiver = located_cyclone(Some("A"), DUAL_RANGE_CYCLONE_FEATURES, 0);
        assert!(!receiver.found_anew);
        assert!(add_range_b(&mut receiver));
        assert!(!add_range_b(&mut receiver), "and only once");

        let a = &receiver.common.info;
        let b = &receiver.range_b.as_ref().unwrap().common;
        assert_eq!(
            (a.dual.as_deref(), b.info.dual.as_deref()),
            (Some("A"), Some("B"))
        );
        assert!(a.dual_range && b.info.dual_range);
        assert!(b.info.key().ends_with('B'), "{}", b.info.key());
        assert_eq!(b.info.ranges.len(), a.ranges.len());
        assert_eq!(modes(b), ["Harbor", "Offshore", "Bird"]);
        for id in [
            ControlId::Range,
            ControlId::Gain,
            ControlId::ColorGain,
            ControlId::Sea,
            ControlId::Rain,
            ControlId::InterferenceRejection,
            ControlId::TargetExpansion,
            ControlId::SeaClutterCurve,
            ControlId::MainBangSuppression,
        ] {
            assert!(b.info.controls.contains_key(&id), "{id:?} is per range");
        }
        for id in [
            ControlId::BearingAlignment,
            ControlId::NoTransmitSector1,
            ControlId::NoTransmitSector2,
            ControlId::RestoreDefaults,
            ControlId::Doppler,
        ] {
            assert!(!b.info.controls.contains_key(&id), "{id:?} is the radar's");
        }
    }

    /// Each range reads its own block of the status report. Range B
    /// transmits only while the radar does so with two ranges, whether a
    /// plotter draws them apart or as one.
    #[tokio::test]
    async fn each_range_of_a_cyclone_reads_its_own_block_of_the_status_report() {
        for (dual_range, power_b) in [
            (0, Power::Standby),
            (1, Power::Transmit),
            (2, Power::Transmit),
        ] {
            let receiver = dual_range_cyclone(DUAL_RANGE_CYCLONE_FEATURES, dual_range);
            let a = &receiver.common;
            let range_b = receiver.range_b.as_ref().unwrap();
            let b = &range_b.common;

            assert_eq!(receiver.dual_range, dual_range != 0);
            assert_eq!(
                value(a, ControlId::Power),
                Some(Power::Transmit as i32 as f64)
            );
            assert_eq!(value(b, ControlId::Power), Some(power_b as i32 as f64));

            assert_eq!(receiver.range_meters, (6000. * 1.852) as u32);
            assert_eq!(range_b.range_meters, (125. * 1.852) as u32);
            assert_eq!(value(b, ControlId::Range), Some(231.));
            assert_eq!(
                (value(a, ControlId::Mode), value(b, ControlId::Mode)),
                (Some(0.), Some(1.))
            );
            assert_eq!(
                (value(a, ControlId::Gain), value(b, ControlId::Gain)),
                (Some(65.), Some(50.))
            );
            assert_eq!(
                (value(a, ControlId::Sea), value(b, ControlId::Sea)),
                (Some(30.), Some(10.))
            );
            assert_eq!(
                (
                    value(a, ControlId::InterferenceRejection),
                    value(b, ControlId::InterferenceRejection)
                ),
                (Some(3.), Some(1.))
            );
            assert_eq!(
                (
                    value(a, ControlId::TargetExpansion),
                    value(b, ControlId::TargetExpansion)
                ),
                (Some(1.), Some(0.))
            );
        }
    }

    /// In dual range the spokes of both ranges come in one stream, here one
    /// of each in turn. Each goes to its own range, at that range's distance.
    #[tokio::test]
    async fn spokes_of_a_cyclone_go_to_the_range_their_channel_numbers() {
        assert!(!frame_is_of_range_b(0));
        assert!(frame_is_of_range_b(1));

        let mut receiver = dual_range_cyclone(DUAL_RANGE_CYCLONE_FEATURES, 1);
        let spokes = receiver.common.info.spokes_per_revolution;
        let mut rx_a = receiver.common.info.message_tx.subscribe();
        let range_b = receiver.range_b.as_ref().unwrap();
        let mut rx_b = range_b.common.info.message_tx.subscribe();

        for azimuth in 0..spokes {
            process_frame(&mut receiver, &frame(spokes, azimuth, (azimuth % 2) as u8));
        }

        let (a, b) = (broadcast(&mut rx_a), broadcast(&mut rx_b));
        assert!(
            a.len() > 100 && b.len() > 100,
            "{} and {}",
            a.len(),
            b.len()
        );
        assert!(a.iter().all(|&(_, range)| range == 11112), "long range");
        assert!(b.iter().all(|&(_, range)| range == 231), "short range");
    }

    /// A radar with a single range numbers every spoke 0, and gets them all.
    /// A spoke of a second range it is not known to have is not drawn in the
    /// picture of the first.
    #[tokio::test]
    async fn a_single_range_takes_the_spokes_numbered_for_it_alone() {
        let mut receiver = cyclone(0);
        let spokes = receiver.common.info.spokes_per_revolution;
        let mut rx = receiver.common.info.message_tx.subscribe();

        for azimuth in 0..spokes {
            process_frame(
                &mut receiver,
                &frame(spokes, azimuth, (azimuth % 4 == 3) as u8),
            );
        }

        let a = broadcast(&mut rx);
        assert!(a.len() > 100, "{}", a.len());
        assert!(a.iter().all(|(angle, _)| angle % 4 != 3));
    }

    /// A spoke of a Cyclone as Axiom v4.09.167 has it for its simulator, in
    /// `RADAR_SIM_DATA::CycloneRadarSimData1` of libSystemFunctions: spoke
    /// 601 of a turn of 1024, with 926 samples, all of them zero. The 7168
    /// spokes there all have these numbers.
    const CYCLONE_SIMULATOR_FRAME: [u8; 32] = [
        0x03, 0x00, 0x28, 0x00, 0x85, 0x81, 0x01, 0x01, 0x9e, 0x03, 0x00, 0x04, 0x08, 0x00, 0xcf,
        0x01, 0x59, 0x02, 0x0c, 0x00, 0x5c, 0xff, 0x00, 0x5c, 0xff, 0x00, 0x5c, 0xff, 0x00, 0x5c,
        0xa1, 0x00,
    ];

    /// A frame of a Cyclone with one spoke of `samples` samples at this
    /// azimuth of a turn the frame says has `spokes`, scaled as the
    /// simulator's are: two samples to each return of the range.
    fn cyclone_frame(spokes: u16, azimuth: u16, samples: u16) -> Vec<u8> {
        let mut frame = CYCLONE_SIMULATOR_FRAME[..20].to_vec();
        frame[8..10].copy_from_slice(&samples.to_le_bytes());
        frame[10..12].copy_from_slice(&spokes.to_le_bytes());
        frame[14..16].copy_from_slice(&(samples / 2).to_le_bytes());
        frame[16..18].copy_from_slice(&azimuth.to_le_bytes());
        let mut left = samples;
        while left > 0 {
            let run = left.min(255);
            frame.extend([0x5c, run as u8, 0x40]);
            left -= run;
        }
        let data_len = (frame.len() - FRAME_HEADER_LENGTH) as u16;
        frame[18..20].copy_from_slice(&data_len.to_le_bytes());
        frame
    }

    /// The (angle, samples) of every spoke a radar has broadcast.
    fn broadcast_lengths(
        rx: &mut tokio::sync::broadcast::Receiver<bytes::Bytes>,
    ) -> Vec<(u32, usize)> {
        let mut spokes = Vec::new();
        while let Ok(bytes) = rx.try_recv() {
            let message = RadarMessage::parse_from_bytes(&bytes).unwrap();
            spokes.extend(message.spokes.iter().map(|s| (s.angle, s.data.len())));
        }
        spokes
    }

    /// A Cyclone located as one, with the picture the locator gives it.
    fn located_cyclone_picture() -> RaymarineReportReceiver {
        let receiver = cyclone(0);
        assert_eq!(
            receiver.common.info.spokes_per_revolution,
            CYCLONE_SPOKES_PER_REVOLUTION
        );
        assert_eq!(
            receiver.common.info.max_spoke_len as usize,
            CYCLONE_MAX_SPOKE_LEN
        );
        receiver
    }

    /// A Quantum's turn has 250 spokes and a frame that says otherwise is
    /// dropped, as it was. A Cyclone's frame says how many its turn has, and
    /// its spoke is put at the angle of the 2048 it points to.
    #[test]
    fn a_spoke_is_placed_by_the_spokes_its_frame_says_the_turn_has() {
        // Quantum
        assert_eq!(frame_azimuth(250, 250, 0), Some(125));
        assert_eq!(frame_azimuth(250, 250, 125), Some(0));
        assert_eq!(frame_azimuth(250, 250, 249), Some(124));
        assert_eq!(frame_azimuth(250, 250, 300), Some(175), "as before");
        assert_eq!(frame_azimuth(250, 250, u16::MAX), Some(160), "no overflow");
        assert_eq!(frame_azimuth(250, 249, 0), None);
        assert_eq!(frame_azimuth(250, 0, 0), None);
        assert_eq!(frame_azimuth(250, 1024, 0), None);

        // Cyclone
        let picture = CYCLONE_SPOKES_PER_REVOLUTION;
        assert_eq!(frame_azimuth(picture, 1024, 0), Some(1024));
        assert_eq!(frame_azimuth(picture, 1024, 512), Some(0));
        assert_eq!(frame_azimuth(picture, 1024, 601), Some(178));
        assert_eq!(frame_azimuth(picture, 1024, 1023), Some(1022));
        assert_eq!(frame_azimuth(picture, 2048, 5), Some(1029));
        assert_eq!(frame_azimuth(picture, 2048, 2047), Some(1023));
        assert_eq!(frame_azimuth(picture, 0, 5), Some(1029), "none is 2048");
        assert_eq!(frame_azimuth(picture, 250, 249), Some(1015));
        assert_eq!(frame_azimuth(picture, 1, 0), Some(1024));
        assert_eq!(frame_azimuth(picture, 1024, 1024), None, "past the turn");
        assert_eq!(
            frame_azimuth(picture, 2049, 0),
            None,
            "finer than the picture"
        );
        assert_eq!(frame_azimuth(picture, 4096, 0), None);
        assert_eq!(frame_azimuth(picture, u16::MAX, u16::MAX - 1), None);
    }

    /// The spokes of the plotter's simulator make a picture: each of the 1024
    /// of a turn is sent, at every other angle, with its 926 samples.
    #[tokio::test]
    async fn a_turn_of_a_cyclone_is_sent_as_the_radar_gives_it() {
        let mut receiver = located_cyclone_picture();
        let mut rx = receiver.common.info.message_tx.subscribe();

        // Twice round, for the last batch of the first turn to be sent
        let mut spokes = Vec::new();
        for azimuth in (0..1024u16).chain(0..1024) {
            let mut frame = CYCLONE_SIMULATOR_FRAME;
            frame[16..18].copy_from_slice(&azimuth.to_le_bytes());
            process_frame(&mut receiver, &frame);
            spokes.extend(broadcast_lengths(&mut rx));
        }
        assert!(spokes.len() >= 1024, "{}", spokes.len());
        assert!(spokes.iter().all(|&(angle, _)| angle % 2 == 0));
        assert!(spokes.iter().all(|&(_, samples)| samples == 926));
        let angles: std::collections::HashSet<u32> = spokes.iter().map(|s| s.0).collect();
        assert_eq!(angles.len(), 1024);
        // Spoke 601 of the simulator, half a turn on
        assert!(angles.contains(&178));
    }

    /// A Cyclone's spoke may be as long as the plotter has room for, 1024
    /// samples, and its turn may have as many spokes as the picture has
    /// angles. A frame that says more of either is dropped.
    #[tokio::test]
    async fn a_cyclone_frame_is_held_to_what_the_picture_has_room_for() {
        let mut receiver = located_cyclone_picture();
        let mut rx = receiver.common.info.message_tx.subscribe();
        let mut sent = |receiver: &mut RaymarineReportReceiver, frame: Vec<u8>, past: u16| {
            // Twice over the start of a turn: the second time round sends
            // what the first left
            for azimuth in (0..64u16).chain(0..64) {
                let mut frame = frame.clone();
                frame[16..18].copy_from_slice(&(azimuth + past).to_le_bytes());
                process_frame(receiver, &frame);
            }
            broadcast_lengths(&mut rx)
        };

        for (spokes, samples) in [(1024, 253), (1024, 1024), (2048, 1024), (512, 64), (0, 926)] {
            // With them comes what the frames before left unsent
            let spokes_sent = sent(&mut receiver, cyclone_frame(spokes, 0, samples), 0);
            assert!(
                spokes_sent.iter().any(|&(_, len)| len == samples as usize),
                "{spokes} spokes of {samples}: {spokes_sent:?}"
            );
        }
        for (spokes, samples) in [(1024, 1025), (1024, 2000), (2049, 926), (u16::MAX, 926)] {
            let spokes_sent = sent(&mut receiver, cyclone_frame(spokes, 0, samples), 0);
            assert!(spokes_sent.is_empty(), "{spokes} spokes of {samples}");
        }
        // Azimuths past the turn the frame says they are of
        let spokes_sent = sent(&mut receiver, cyclone_frame(1024, 0, 926), 1024);
        assert!(spokes_sent.is_empty());
    }

    /// The second range of a Cyclone has the picture of the first.
    #[tokio::test]
    async fn range_b_of_a_cyclone_has_the_picture_of_range_a() {
        let mut receiver = located_cyclone(Some("A"), DUAL_RANGE_CYCLONE_FEATURES, 1);
        receiver.common.info.sparse_spokes = true;
        assert!(add_range_b(&mut receiver));
        process_cyclone_status_report(&mut receiver, &cyclone_status_report(1));

        let info = &receiver.range_b.as_ref().unwrap().common.info;
        assert_eq!(info.spokes_per_revolution, CYCLONE_SPOKES_PER_REVOLUTION);
        assert_eq!(info.max_spoke_len as usize, CYCLONE_MAX_SPOKE_LEN);
        assert!(info.sparse_spokes);
        assert!(!info.has_picture());
        assert!(info.controls.get(&ControlId::ImageResolution).is_none());

        let range_b = receiver.range_b.as_ref().unwrap();
        let mut rx_b = range_b.common.info.message_tx.subscribe();
        let mut spokes = Vec::new();
        for azimuth in (0..1024u16).chain(0..1024) {
            let mut frame = CYCLONE_SIMULATOR_FRAME;
            frame[13] = 1;
            frame[16..18].copy_from_slice(&azimuth.to_le_bytes());
            process_frame(&mut receiver, &frame);
            spokes.extend(broadcast_lengths(&mut rx_b));
        }
        assert!(spokes.len() >= 1024, "{}", spokes.len());
        assert!(spokes.iter().all(|&(_, samples)| samples == 926));
    }

    async fn range_b_request_is_refused(receiver: &RaymarineReportReceiver, index: usize) -> bool {
        use crate::radar::settings::{ControlUpdate, ControlValue};

        let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel(1);
        let request = ControlUpdate {
            reply_tx,
            control_value: ControlValue::new(ControlId::Range, serde_json::json!(index)),
        };
        let refused = receiver.refuse_range_request(true, &request).await;
        assert_eq!(
            reply_rx.try_recv().is_ok(),
            refused,
            "the client is told of a refusal"
        );
        refused
    }

    /// A Cyclone that does not say its ranges are unrestricted keeps range B
    /// within range A while it runs both: range B may reach range A, which
    /// is at the thirteenth range here, and not pass it.
    #[tokio::test]
    async fn only_a_cyclone_with_range_restrictions_keeps_range_b_within_range_a() {
        let single = dual_range_cyclone(DUAL_RANGE_CYCLONE_FEATURES, 0);
        assert!(
            !range_b_request_is_refused(&single, 19).await,
            "single range: range B is not running"
        );

        let restricted = dual_range_cyclone(DUAL_RANGE_CYCLONE_FEATURES, 1);
        assert!(range_b_request_is_refused(&restricted, 19).await);
        assert!(range_b_request_is_refused(&restricted, 13).await);
        assert!(!range_b_request_is_refused(&restricted, 12).await);
        assert!(!range_b_request_is_refused(&restricted, 3).await);

        let unrestricted = dual_range_cyclone(
            DUAL_RANGE_CYCLONE_FEATURES | FEATURE_NO_DUAL_RANGE_RESTRICTIONS,
            1,
        );
        assert!(!range_b_request_is_refused(&unrestricted, 19).await);
    }

    // ----- Dual range of a Cyclone, as mayara commands it -----
    //
    // A Cyclone's two ranges are run by the same receiver as an HD radar's,
    // with the Cyclone's own status report and commands, and are held to
    // the same rules. These mirror the tests of the HD radars.

    const DUAL_RANGE_ON: [u8; 8] = [0x02, 0x01, 0x28, 0x00, 1, 0, 0, 0];
    const DUAL_RANGE_OFF: [u8; 8] = [0x02, 0x01, 0x28, 0x00, 0, 0, 0, 0];
    const TRANSMIT: [u8; 8] = [0x10, 0x00, 0x28, 0x00, 1, 0, 0, 0];
    const STANDBY: [u8; 8] = [0x10, 0x00, 0x28, 0x00, 0, 0, 0, 0];

    /// Where the status report has the index of range B's range.
    const RANGE_B_AT: usize = 72;

    /// The command that sets range B to the range with this index.
    fn range_b_command(index: usize) -> Vec<u8> {
        vec![0x01, 0x01, 0x28, 0x00, 1, index as u8, 0, 0]
    }

    /// A Cyclone with both ranges, with or without restrictions on them, in
    /// a single range and commanded over a socket the test can read.
    async fn commanded_cyclone(restricted: bool) -> (RaymarineReportReceiver, std::net::UdpSocket) {
        let unrestricted = if restricted {
            0
        } else {
            FEATURE_NO_DUAL_RANGE_RESTRICTIONS
        };
        let mut receiver = dual_range_cyclone(DUAL_RANGE_CYCLONE_FEATURES | unrestricted, 0);
        let radar = commanded(&mut receiver).await;
        (receiver, radar)
    }

    async fn report(receiver: &mut RaymarineReportReceiver, dual_range: u8) {
        receiver
            .process_report(&cyclone_status_report(dual_range))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_cyclone_range_b_start_that_failed_halfway_is_still_ours_to_end() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        let range_b = receiver.range_b.as_mut().unwrap();
        range_b.command_sender.as_mut().unwrap().fails_after = Some(1);

        assert!(ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        assert_eq!(commands_sent(&radar), [DUAL_RANGE_ON.to_vec()]);

        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert_eq!(
            commands_sent(&radar),
            [STANDBY.to_vec(), DUAL_RANGE_OFF.to_vec()]
        );
    }

    #[tokio::test]
    async fn a_cyclone_range_b_started_again_at_once_is_ours_to_end() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        report(&mut receiver, 1).await;
        commands_sent(&radar);

        assert!(!ask(&mut receiver, true, ControlId::Power, STANDBY_POWER).await);
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);

        assert_eq!(
            commands_sent(&radar),
            [
                DUAL_RANGE_OFF.to_vec(),
                DUAL_RANGE_ON.to_vec(),
                TRANSMIT.to_vec(),
                STANDBY.to_vec(),
                DUAL_RANGE_OFF.to_vec()
            ]
        );
    }

    /// A report from before the radar took the command says a single range
    /// still. Range B is shown transmitting and stays ours to end; a radar
    /// that keeps saying a single range is believed in the end.
    #[tokio::test]
    async fn an_old_report_does_not_undo_what_a_cyclone_was_asked() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        report(&mut receiver, 0).await;
        assert!(receiver.dual_range, "asked for dual range just now");
        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(
            range_b.common.info.controls.get_status(),
            Some(Power::Transmit)
        );
        commands_sent(&radar);
        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert_eq!(
            commands_sent(&radar),
            [STANDBY.to_vec(), DUAL_RANGE_OFF.to_vec()]
        );

        let (mut receiver, radar) = commanded_cyclone(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        for _ in 0..4 {
            report(&mut receiver, 0).await;
        }
        assert!(!receiver.dual_range);
        commands_sent(&radar);
        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert_eq!(commands_sent(&radar), [STANDBY.to_vec()]);
    }

    /// The order of the two ranges is checked against what the Cyclone was
    /// asked, not only against what it last reported, and a report from
    /// before the command does not undo that.
    #[tokio::test]
    async fn a_second_range_request_of_a_cyclone_is_checked_against_the_first() {
        let (mut receiver, radar) = commanded_cyclone(true).await;
        report(&mut receiver, 1).await;
        let a = range_a_index(&receiver);
        assert_eq!(a, 12);

        assert!(!ask(&mut receiver, true, ControlId::Range, a - 1).await);
        assert_eq!(commands_sent(&radar), [range_b_command(a - 1)]);
        assert!(
            ask(&mut receiver, false, ControlId::Range, a - 2).await,
            "below the range that range B was just asked for"
        );
        assert!(commands_sent(&radar).is_empty());

        report(&mut receiver, 1).await;
        assert!(ask(&mut receiver, false, ControlId::Range, a - 2).await);

        let mut taken = cyclone_status_report(1);
        taken[RANGE_B_AT] = (a - 1) as u8;
        for _ in 0..4 {
            receiver.process_report(&taken).await.unwrap();
        }
        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(range_b.asked_range_meters, None, "the radar's word now");
        assert!(ask(&mut receiver, false, ControlId::Range, a - 2).await);
    }

    /// A command can be lost. A Cyclone that keeps reporting the range it
    /// had has the last word, for either range.
    #[tokio::test]
    async fn a_range_a_cyclone_never_took_is_given_up() {
        let (mut receiver, radar) = commanded_cyclone(true).await;
        report(&mut receiver, 1).await;
        let a = range_a_index(&receiver);
        assert!(!ask(&mut receiver, true, ControlId::Range, a - 1).await);
        assert!(!ask(&mut receiver, false, ControlId::Range, a).await);
        assert!(receiver.asked_range_meters.is_some());
        commands_sent(&radar);

        for _ in 0..4 {
            report(&mut receiver, 1).await;
        }
        assert_eq!(receiver.asked_range_meters, None);
        assert_eq!(receiver.range_b.as_ref().unwrap().asked_range_meters, None);
        assert!(!ask(&mut receiver, false, ControlId::Range, a - 2).await);
    }

    /// The two ranges are kept in order from the moment dual range is asked
    /// for; also when the transmit command that follows did not go out.
    #[tokio::test]
    async fn the_ranges_of_a_cyclone_are_kept_in_order_as_soon_as_range_b_is_started() {
        for transmit_fails in [false, true] {
            let (mut receiver, radar) = commanded_cyclone(true).await;
            let longest = receiver.common.info.ranges.len() - 1;
            let range_b = receiver.range_b.as_mut().unwrap();
            range_b.command_sender.as_mut().unwrap().fails_after = transmit_fails.then_some(1);
            assert_eq!(
                ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await,
                transmit_fails
            );
            commands_sent(&radar);

            assert!(ask(&mut receiver, true, ControlId::Range, longest).await);
            assert!(commands_sent(&radar).is_empty());
        }
    }

    /// Range B is brought within range A when it starts, also when its
    /// longer range was asked for a moment ago; and is not started when
    /// that cannot be done.
    #[tokio::test]
    async fn starting_range_b_of_a_cyclone_brings_it_within_range_a() {
        let (mut receiver, radar) = commanded_cyclone(true).await;
        let a = range_a_index(&receiver);
        let longest = receiver.common.info.ranges.len() - 1;
        assert!(!ask(&mut receiver, true, ControlId::Range, longest).await);
        commands_sent(&radar);
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        assert_eq!(
            commands_sent(&radar),
            [
                range_b_command(a),
                DUAL_RANGE_ON.to_vec(),
                TRANSMIT.to_vec()
            ]
        );

        let (mut receiver, radar) = commanded_cyclone(true).await;
        assert!(!ask(&mut receiver, true, ControlId::Range, longest).await);
        commands_sent(&radar);
        let range_b = receiver.range_b.as_mut().unwrap();
        range_b.command_sender.as_mut().unwrap().fails_after = Some(0);
        assert!(ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        assert!(commands_sent(&radar).is_empty());
        assert!(!receiver.dual_range);
    }

    /// The command that ends our dual range when range A stops can fail to
    /// go out. It is sent on a later status report, once; not when a client
    /// has started range B again in between.
    #[tokio::test]
    async fn a_dual_range_of_a_cyclone_that_could_not_be_ended_is_ended_later() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        report(&mut receiver, 1).await;
        commands_sent(&radar);

        receiver.command_sender.as_mut().unwrap().fails_after = Some(1);
        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert_eq!(commands_sent(&radar), [STANDBY.to_vec()]);
        report(&mut receiver, 1).await;
        assert!(commands_sent(&radar).is_empty(), "still failing");

        receiver.command_sender.as_mut().unwrap().fails_after = None;
        report(&mut receiver, 1).await;
        assert_eq!(commands_sent(&radar), [DUAL_RANGE_OFF.to_vec()]);
        report(&mut receiver, 1).await;
        assert!(commands_sent(&radar).is_empty(), "sent once");

        let (mut receiver, radar) = commanded_cyclone(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        report(&mut receiver, 1).await;
        receiver.command_sender.as_mut().unwrap().fails_after = Some(1);
        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        receiver.command_sender.as_mut().unwrap().fails_after = None;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        commands_sent(&radar);
        report(&mut receiver, 1).await;
        assert!(commands_sent(&radar).is_empty());
    }

    /// The ranges saved for a Cyclone are known before it has said a word.
    /// Range B waits for the status report, and has its range and state
    /// from that very report.
    #[tokio::test]
    async fn range_b_of_a_cyclone_waits_for_a_status_report_and_reads_it() {
        let saved = cyclone(0).common.info.ranges.clone();
        let mut receiver = test_receiver_of(BaseModel::Quantum, false);
        receiver.common.info.dual = Some("A".to_string());
        receiver.common.info.hardware_id = Some("d6800002".to_string());
        receiver.set_ranges(saved);
        receiver.process_features(&features_report(DUAL_RANGE_CYCLONE_FEATURES));
        process_info_report(&mut receiver, &info_report("E70620"));
        assert!(!add_range_b(&mut receiver));

        process_cyclone_status_report(&mut receiver, &cyclone_status_report(1));
        assert!(add_range_b(&mut receiver));
        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(range_b.range_meters, (125. * 1.852) as u32);
        assert_eq!(
            range_b.common.info.controls.get_status(),
            Some(Power::Transmit)
        );
    }

    /// A range whose distance is not known takes no spokes: they would be
    /// drawn at none.
    #[tokio::test]
    async fn a_range_of_a_cyclone_takes_no_spokes_until_its_range_is_known() {
        let mut receiver = dual_range_cyclone(DUAL_RANGE_CYCLONE_FEATURES, 1);
        let spokes = receiver.common.info.spokes_per_revolution;
        let mut rx_a = receiver.common.info.message_tx.subscribe();
        let range_b = receiver.range_b.as_mut().unwrap();
        let mut rx_b = range_b.common.info.message_tx.subscribe();
        range_b.range_meters = 0;
        receiver.range_meters = 0;

        for azimuth in 0..spokes {
            for channel in [0, 1] {
                process_frame(&mut receiver, &frame(spokes, azimuth, channel));
            }
        }
        assert!(broadcast(&mut rx_a).is_empty());
        assert!(broadcast(&mut rx_b).is_empty());

        process_cyclone_status_report(&mut receiver, &cyclone_status_report(1));
        for azimuth in 0..spokes {
            for channel in [0, 1] {
                process_frame(&mut receiver, &frame(spokes, azimuth, channel));
            }
        }
        assert!(!broadcast(&mut rx_a).is_empty());
        assert!(!broadcast(&mut rx_b).is_empty());
    }

    /// A spoke with fewer samples than its frame gives is dropped: its range
    /// is that of a whole one, over which it would be drawn stretched.
    #[tokio::test]
    async fn a_spoke_of_a_cyclone_that_is_cut_short_is_dropped() {
        let mut receiver = cyclone(0);
        process_cyclone_status_report(&mut receiver, &cyclone_status_report(0));
        assert!(receiver.range_meters > 0);
        let spokes = receiver.common.info.spokes_per_revolution;
        let mut rx = receiver.common.info.message_tx.subscribe();

        // Twice round, for the last batch of the first turn to be sent
        let mut sent = 0;
        for azimuth in (0..spokes).chain(0..spokes) {
            let mut short = frame(spokes, azimuth, 0);
            short[18..20].copy_from_slice(&1u16.to_le_bytes());
            short.truncate(FRAME_HEADER_LENGTH + 1);
            process_frame(&mut receiver, &short);
            sent += broadcast(&mut rx).len();
        }
        assert_eq!(sent, 0);

        for azimuth in (0..spokes).chain(0..spokes) {
            process_frame(&mut receiver, &frame(spokes, azimuth, 0));
            sent += broadcast(&mut rx).len();
        }
        assert!(sent >= usize::from(spokes), "{sent}");
    }

    /// `--transmit` has every radar in standby asked to transmit. Range B
    /// stands by whenever the Cyclone runs a single range, and asking it to
    /// transmit would switch the radar to dual range, which nobody asked.
    #[tokio::test]
    async fn range_b_of_a_cyclone_is_not_started_by_the_transmit_option() {
        let mut receiver = dual_range_cyclone(DUAL_RANGE_CYCLONE_FEATURES, 0);
        let radars = receiver.radars.clone();
        radars.add(receiver.common.info.clone()).unwrap();
        let range_b = receiver.range_b.as_mut().unwrap();
        assert!(range_b.common.info.shares_transmitter);
        assert_eq!(
            range_b.common.info.controls.get_status(),
            Some(Power::Standby)
        );

        radars.request_transmit_all();
        assert!(range_b.common.control_update_rx.try_recv().is_err());
    }

    /// A report with the id of a Cyclone's status report and another length
    /// is not one: it does not end the wait for the features report.
    #[tokio::test]
    async fn a_malformed_cyclone_status_report_does_not_end_the_wait_for_features() {
        let mut receiver = test_receiver_of(BaseModel::Quantum, false);
        receiver.common.info.hardware_id = Some("d6800002".to_string());
        process_info_report(&mut receiver, &info_report("E70620"));
        let malformed = &cyclone_status_report(0)[..CYCLONE_STATUS_REPORT_LENGTH - 4];
        for _ in 0..6 {
            receiver.process_report(malformed).await.unwrap();
        }
        assert!(!receiver.capabilities_settled);

        receiver.process_features(&features_report(DUAL_RANGE_CYCLONE_FEATURES));
        report(&mut receiver, 0).await;
        assert!(receiver.found_anew);
    }

    /// A sea clutter curve asked of a Cyclone in standby is held, like a
    /// Quantum's, and sent once the Cyclone reports that it transmits.
    #[tokio::test]
    async fn a_sea_clutter_curve_held_for_a_cyclone_is_sent_when_it_transmits() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver.pending_sea_clutter_curve = Some(2.);
        report(&mut receiver, 0).await;
        assert_eq!(receiver.pending_sea_clutter_curve, None);
        assert_eq!(
            commands_sent(&radar),
            [vec![0x12, 0x03, 0x28, 0x00, 0, 1, 0, 0]]
        );
    }

    /// A status report of a Cyclone in standby.
    fn standby_report() -> [u8; CYCLONE_STATUS_REPORT_LENGTH] {
        let mut report = cyclone_status_report(0);
        report[4] = 0;
        report
    }

    /// Range B's sea clutter curve is held like range A's when the Cyclone
    /// does not transmit: shown as asked, whatever the radar reports, and
    /// sent again over range B's own channel once the radar transmits.
    #[tokio::test]
    async fn a_sea_clutter_curve_of_range_b_asked_in_standby_is_held() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver.process_report(&standby_report()).await.unwrap();
        const CURVE_B: [u8; 8] = [0x12, 0x03, 0x28, 0x00, 1, 1, 0, 0];

        assert!(!ask(&mut receiver, true, ControlId::SeaClutterCurve, 2).await);
        assert_eq!(commands_sent(&radar), [CURVE_B.to_vec()]);
        receiver.process_report(&standby_report()).await.unwrap();
        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(range_b.pending_sea_clutter_curve, Some(2.));
        assert_eq!(value(&range_b.common, ControlId::SeaClutterCurve), Some(2.));
        assert!(commands_sent(&radar).is_empty());

        report(&mut receiver, 0).await;
        assert_eq!(commands_sent(&radar), [CURVE_B.to_vec()]);
        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(range_b.pending_sea_clutter_curve, None);
    }

    /// One asked while the Cyclone transmits is not held, and one that
    /// could not be sent is not sent later.
    #[tokio::test]
    async fn a_sea_clutter_curve_of_range_b_is_held_in_standby_only() {
        let (mut receiver, _radar) = commanded_cyclone(false).await;
        assert!(!ask(&mut receiver, true, ControlId::SeaClutterCurve, 2).await);
        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(range_b.pending_sea_clutter_curve, None);

        receiver.process_report(&standby_report()).await.unwrap();
        let range_b = receiver.range_b.as_mut().unwrap();
        range_b.command_sender.as_mut().unwrap().fails_after = Some(0);
        assert!(ask(&mut receiver, true, ControlId::SeaClutterCurve, 2).await);
        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(range_b.pending_sea_clutter_curve, None);
    }

    /// A Cyclone that is waking ignores the transmit command. One that
    /// starts range B is sent again once the radar stands by, as one for
    /// range A is.
    #[tokio::test]
    async fn a_range_b_started_while_the_cyclone_wakes_is_sent_transmit_again() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver
            .common
            .set_value(&ControlId::Power, Power::Off as i32 as f64);

        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        assert_eq!(
            commands_sent(&radar),
            [DUAL_RANGE_ON.to_vec(), TRANSMIT.to_vec()]
        );
        assert!(receiver.pending_transmit);

        receiver.process_report(&standby_report()).await.unwrap();
        assert_eq!(commands_sent(&radar), [TRANSMIT.to_vec()]);
        assert!(!receiver.pending_transmit);
    }

    /// A start of range B that the client was told failed is not made good
    /// later, when the radar has woken.
    #[tokio::test]
    async fn a_failed_start_of_range_b_is_not_sent_again() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver
            .common
            .set_value(&ControlId::Power, Power::Off as i32 as f64);
        let range_b = receiver.range_b.as_mut().unwrap();
        range_b.command_sender.as_mut().unwrap().fails_after = Some(0);

        assert!(ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        assert!(!receiver.pending_transmit);
        receiver.process_report(&standby_report()).await.unwrap();
        assert!(commands_sent(&radar).is_empty());
    }

    /// A client that stops range B again before the radar has woken takes
    /// the start back. A transmit asked of range A is not range B's to take
    /// back.
    #[tokio::test]
    async fn stopping_range_b_takes_back_its_start_and_not_that_of_range_a() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver
            .common
            .set_value(&ControlId::Power, Power::Off as i32 as f64);
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        assert!(receiver.pending_transmit);
        assert!(!ask(&mut receiver, true, ControlId::Power, STANDBY_POWER).await);
        assert!(!receiver.pending_transmit);
        commands_sent(&radar);
        receiver.process_report(&standby_report()).await.unwrap();
        assert!(commands_sent(&radar).is_empty());

        // Range A asked first, range B started and stopped after it
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver
            .common
            .set_value(&ControlId::Power, Power::Off as i32 as f64);
        assert!(!ask(&mut receiver, false, ControlId::Power, TRANSMIT_POWER).await);
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        assert!(!ask(&mut receiver, true, ControlId::Power, STANDBY_POWER).await);
        assert!(receiver.pending_transmit, "range A was asked to transmit");
        commands_sent(&radar);
        receiver.process_report(&standby_report()).await.unwrap();
        assert_eq!(commands_sent(&radar), [TRANSMIT.to_vec()]);
    }

    /// A stop of range B that could not be sent takes nothing back: the
    /// client was told it failed, and the start it accepted still stands.
    #[tokio::test]
    async fn a_failed_stop_of_range_b_leaves_its_start_to_be_sent_again() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver
            .common
            .set_value(&ControlId::Power, Power::Off as i32 as f64);
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        let range_b = receiver.range_b.as_mut().unwrap();
        range_b.command_sender.as_mut().unwrap().fails_after = Some(0);
        assert!(ask(&mut receiver, true, ControlId::Power, STANDBY_POWER).await);
        assert!(receiver.pending_transmit);
        commands_sent(&radar);
        receiver.process_report(&standby_report()).await.unwrap();
        assert_eq!(commands_sent(&radar), [TRANSMIT.to_vec()]);
    }

    /// A transmit of range A that could not be sent changes nothing in what
    /// is still to be sent: the start of range B stays its own, to take back.
    #[tokio::test]
    async fn a_refused_transmit_of_range_a_leaves_the_start_of_range_b_its_own() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver
            .common
            .set_value(&ControlId::Power, Power::Off as i32 as f64);
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);

        receiver.command_sender.as_mut().unwrap().fails_after = Some(0);
        assert!(ask(&mut receiver, false, ControlId::Power, TRANSMIT_POWER).await);
        assert!(receiver.pending_transmit, "the start of range B stands");
        receiver.command_sender.as_mut().unwrap().fails_after = None;

        assert!(!ask(&mut receiver, true, ControlId::Power, STANDBY_POWER).await);
        assert!(!receiver.pending_transmit, "and is taken back");
        commands_sent(&radar);
        receiver.process_report(&standby_report()).await.unwrap();
        assert!(commands_sent(&radar).is_empty());

        // Nor does a refused one of range A leave a transmit to be sent,
        // or a refused standby take one back
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver
            .common
            .set_value(&ControlId::Power, Power::Off as i32 as f64);
        receiver.command_sender.as_mut().unwrap().fails_after = Some(0);
        assert!(ask(&mut receiver, false, ControlId::Power, TRANSMIT_POWER).await);
        assert!(!receiver.pending_transmit);
        receiver.command_sender.as_mut().unwrap().fails_after = None;
        assert!(!ask(&mut receiver, false, ControlId::Power, TRANSMIT_POWER).await);
        receiver.command_sender.as_mut().unwrap().fails_after = Some(0);
        assert!(ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert!(receiver.pending_transmit);
        receiver.command_sender.as_mut().unwrap().fails_after = None;
        commands_sent(&radar);
        receiver.process_report(&standby_report()).await.unwrap();
        assert_eq!(commands_sent(&radar), [TRANSMIT.to_vec()]);
    }

    /// A radar found as a Quantum, by the unit type in its beacon, with the
    /// 250 spokes to a turn of one.
    fn found_as_quantum(hardware_id: Option<&str>) -> RaymarineReportReceiver {
        let mut receiver = test_receiver_of(BaseModel::Quantum, false);
        receiver.common.info.spokes_per_revolution = super::QUANTUM_SPOKES_PER_REVOLUTION;
        receiver.common.info.hardware_id = hardware_id.map(String::from);
        receiver
    }

    /// A Cyclone whose beacon gave the unit type of a Quantum has a picture
    /// that none of its spokes fit in. Once it says what it is, it is
    /// forgotten and left for its next beacon to find as a Cyclone; if it
    /// has two ranges too, that is noted at the same time.
    #[tokio::test]
    async fn a_cyclone_found_as_a_quantum_is_found_anew_as_a_cyclone() {
        for (features, two_ranges) in [
            (CYCLONE_FEATURES, false),
            (DUAL_RANGE_CYCLONE_FEATURES, true),
        ] {
            let mut receiver = found_as_quantum(Some("d6800002"));
            receiver.process_features(&features_report(features));
            process_info_report(&mut receiver, &info_report("E70620"));
            assert!(!receiver.found_anew, "not before it is to be shown");
            process_cyclone_status_report(&mut receiver, &cyclone_status_report(0));

            assert!(receiver.found_anew);
            assert!(receiver.common.info.ranges.is_empty(), "never shown");
            assert!(receiver.dual_range_radars.is_cyclone("d6800002"));
            assert_eq!(receiver.dual_range_radars.contains("d6800002"), two_ranges);
        }
    }

    /// One that never sends its features is known by its status report, and
    /// is found anew when the wait for the features is given up.
    #[tokio::test]
    async fn a_cyclone_known_by_its_status_report_alone_is_found_anew() {
        let mut receiver = found_as_quantum(Some("d6800002"));
        process_info_report(&mut receiver, &info_report("E70620"));
        let mut reports = 0;
        while !receiver.found_anew && reports < 10 {
            process_cyclone_status_report(&mut receiver, &cyclone_status_report(0));
            reports += 1;
        }
        assert!(receiver.found_anew);
        assert!(reports > 1, "it waited for the features first");
        assert!(receiver.dual_range_radars.is_cyclone("d6800002"));
        assert!(!receiver.dual_range_radars.contains("d6800002"));
    }

    /// One that says so only after it was shown as a Quantum is found anew
    /// then: as a Quantum it has no picture to lose.
    #[tokio::test]
    async fn a_cyclone_that_says_so_after_it_was_shown_is_found_anew() {
        let mut receiver = found_as_quantum(Some("d6800002"));
        receiver.capabilities_settled = true;
        receiver.process_features(&features_report(CYCLONE_FEATURES));
        assert!(receiver.found_anew);
        assert!(receiver.dual_range_radars.is_cyclone("d6800002"));

        let mut receiver = found_as_quantum(Some("d6800002"));
        receiver.capabilities_settled = true;
        process_info_report(&mut receiver, &info_report("E70620"));
        process_cyclone_status_report(&mut receiver, &cyclone_status_report(0));
        assert!(receiver.found_anew);
        assert!(
            receiver.common.info.ranges.is_empty(),
            "the report is dropped"
        );
    }

    /// A radar found as a Cyclone has nothing to be found anew for, nor has
    /// a Quantum. One without a hardware id cannot be found anew and stays.
    #[tokio::test]
    async fn only_a_cyclone_found_as_a_quantum_is_found_anew_for_its_picture() {
        assert!(!cyclone(0).found_anew);

        let mut receiver = found_as_quantum(Some("d6800002"));
        receiver.process_features(&features_report(FEATURE_QUANTUM));
        process_info_report(&mut receiver, &info_report("E70498"));
        let mut status = [0u8; 260];
        status[..4].copy_from_slice(&0x0028_0002u32.to_le_bytes());
        super::process_status_report(&mut receiver, &status);
        assert!(receiver.capabilities_settled, "it was shown");
        assert!(!receiver.found_anew);
        assert!(!receiver.dual_range_radars.is_cyclone("d6800002"));

        let mut receiver = found_as_quantum(None);
        receiver.process_features(&features_report(CYCLONE_FEATURES));
        process_info_report(&mut receiver, &info_report("E70620"));
        process_cyclone_status_report(&mut receiver, &cyclone_status_report(0));
        assert!(!receiver.found_anew);
        assert!(!receiver.common.info.ranges.is_empty(), "shown as it is");
    }

    /// A factory reset drops the sea clutter curve held for range B too,
    /// once the radar was sent it; one that failed leaves it held.
    #[tokio::test]
    async fn a_factory_reset_drops_the_held_curve_of_range_b_when_it_is_sent() {
        let (mut receiver, _radar) = commanded_cyclone(false).await;
        receiver.process_report(&standby_report()).await.unwrap();
        assert!(!ask(&mut receiver, true, ControlId::SeaClutterCurve, 2).await);
        let held = |receiver: &RaymarineReportReceiver| {
            receiver.range_b.as_ref().unwrap().pending_sea_clutter_curve
        };

        receiver.command_sender.as_mut().unwrap().fails_after = Some(0);
        assert!(ask(&mut receiver, false, ControlId::RestoreDefaults, 1).await);
        assert_eq!(held(&receiver), Some(2.));

        receiver.command_sender.as_mut().unwrap().fails_after = None;
        assert!(!ask(&mut receiver, false, ControlId::RestoreDefaults, 1).await);
        assert_eq!(held(&receiver), None);
    }

    /// A curve that was held stays held when one asked after it could not
    /// be sent: the client was told the first went well.
    #[tokio::test]
    async fn a_held_sea_clutter_curve_outlives_a_failed_one() {
        let (mut receiver, radar) = commanded_cyclone(false).await;
        receiver.process_report(&standby_report()).await.unwrap();
        assert!(!ask(&mut receiver, true, ControlId::SeaClutterCurve, 2).await);
        let range_b = receiver.range_b.as_mut().unwrap();
        range_b.command_sender.as_mut().unwrap().fails_after = Some(0);
        assert!(ask(&mut receiver, true, ControlId::SeaClutterCurve, 3).await);
        let range_b = receiver.range_b.as_mut().unwrap();
        assert_eq!(range_b.pending_sea_clutter_curve, Some(2.));
        range_b.command_sender.as_mut().unwrap().fails_after = None;
        commands_sent(&radar);

        report(&mut receiver, 0).await;
        assert_eq!(
            commands_sent(&radar),
            [vec![0x12, 0x03, 0x28, 0x00, 1, 1, 0, 0]]
        );
    }

    /// A radar that its beacon told to be a Cyclone is commanded as one
    /// before it has sent a features or a status report; a Quantum is not.
    #[tokio::test]
    async fn a_cyclone_known_by_its_beacon_is_commanded_as_one_from_the_start() {
        use crate::Cli;
        use crate::brand::raymarine::{ExternalControllerWitness, settings};
        use clap::Parser;
        use std::sync::Arc;

        let located = |cyclone: bool| {
            let args = Cli::parse_from(["mayara-server", "--replay"]);
            let mut info =
                crate::radar::ui_strings::radar_info(crate::Brand::Raymarine, &args, |id, tx| {
                    if cyclone {
                        settings::new_cyclone(id, tx, &args)
                    } else {
                        settings::new(id, tx, &args, BaseModel::Quantum)
                    }
                });
            info.sparse_spokes = cyclone;
            if !cyclone {
                info.set_picture(crate::brand::raymarine::protocol::QUANTUM_PICTURE);
            }
            RaymarineReportReceiver::new(
                &args,
                info,
                crate::radar::SharedRadars::new(),
                BaseModel::Quantum,
                Arc::new(ExternalControllerWitness::default()),
                Arc::new(crate::brand::raymarine::DualRangeRadars::default()),
            )
        };
        assert!(located(true).cyclone);
        assert!(!located(false).cyclone);
        assert!(!test_receiver_of(BaseModel::Quantum, false).cyclone);
    }

    /// A Quantum keeps the modes it has.
    #[test]
    fn a_quantum_keeps_its_own_modes() {
        let mut receiver = test_receiver_of(BaseModel::Quantum, false);
        receiver.process_features(&features_report(0x004a_7900));
        process_info_report(&mut receiver, &info_report("E70498"));

        assert!(!receiver.cyclone);
        assert_eq!(
            modes(&receiver.common),
            ["Harbor", "Coastal", "Offshore", "Weather"]
        );
    }

    #[test]
    fn spoke_range_scales_by_the_returns_and_refuses_no_scale() {
        assert_eq!(spoke_range(1852, 252, 504), Some(926));
        assert_eq!(spoke_range(1852, 252, 0), None);
        assert_eq!(spoke_range(u32::MAX, u32::MAX, 1), Some(u32::MAX));
    }

    /// A target status with these fields set, by offset.
    fn target_status(fields: &[(usize, u32)]) -> [u8; QUANTUM_TARGET_STATUS_LENGTH] {
        let mut data = [0u8; QUANTUM_TARGET_STATUS_LENGTH];
        data[..4].copy_from_slice(&MSG_QUANTUM_TARGET_STATUS.to_le_bytes());
        for (offset, value) in fields {
            data[*offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        data
    }

    /// The two forms of empty slot that Quantums were captured sending: a
    /// Quantum 2 Doppler sets the word at 12, others leave it clear.
    #[test]
    fn a_numbered_but_empty_slot_is_no_target() {
        let doppler = target_status(&[(4, 23), (12, 1)]);
        assert_eq!(decode_target(&doppler).unwrap(), None);
        let other = target_status(&[(4, 2)]);
        assert_eq!(decode_target(&other).unwrap(), None);
    }

    /// Made up, as no capture holds a target.
    #[test]
    fn a_slot_in_use_gives_its_target() {
        let data = target_status(&[
            (4, 3),
            (8, 2),
            (16, 1),
            (20, 1_852_000),
            (24, 450),
            (28, 1350),
            (32, 7000),
            (36, 2250),
            (40, 5144),
            (44, 2700),
            (48, 92_600),
            (52, 240),
            (56, 900),
            (60, 1),
            (64, 1),
        ]);
        let target = decode_target(&data).unwrap().expect("the slot is in use");
        assert_eq!((target.number, target.state, target.automatic), (3, 2, 0));
        assert_eq!(target.distance_mm, 1_852_000);
        assert_eq!((target.relative_bearing, target.true_bearing), (450, 1350));
        assert_eq!(target.relative_speed_mm_s, 7000);
        assert_eq!(target.relative_course, 2250);
        assert_eq!((target.true_speed_mm_s, target.true_course), (5144, 2700));
        assert_eq!((target.cpa_mm, target.tcpa_s), (92_600, 240));
        assert_eq!(target.own_heading, 900);
        assert_eq!((target.cpa_valid, target.motion_valid), (1, 1));
    }

    #[test]
    fn a_target_status_cut_short_is_refused() {
        let data = target_status(&[(16, 1)]);
        assert!(decode_target(&data[..QUANTUM_TARGET_STATUS_LENGTH - 4]).is_err());
    }

    #[test]
    fn self_test_layout_has_one_label_per_wire_byte() {
        assert_eq!(SELF_TEST_LAYOUT.len(), SELF_TEST_ITEM_COUNT);
    }

    #[test]
    fn self_test_failure_classifier_silent_on_pelagia_capture() {
        // Pelagia Quantum 2, "running" snapshot, 24 wire bytes:
        //   01 01 01 01 01 01 01 01 01 ff 01 ff ff 01 01 ff 01 01 01 01 01 01 00 01
        // None of the items should fire an alarm on this healthy radar.
        let pelagia_running: [u8; SELF_TEST_ITEM_COUNT] = [
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0xff, 0x01, 0xff, 0xff, 0x01,
            0x01, 0xff, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x01,
        ];
        for (i, &(kind, _)) in SELF_TEST_LAYOUT.iter().enumerate() {
            assert!(
                !item_is_failing(kind, pelagia_running[i]),
                "item {} ({:?} = 0x{:02x}) should not flag as failing on a healthy radar",
                i,
                kind,
                pelagia_running[i]
            );
        }
    }

    #[test]
    fn self_test_failure_classifier_flags_fail_and_false_states() {
        // Enum: any byte outside {Pass=0x01, Pending=0xff} is conservatively
        // treated as a failure (the exact wire byte for Fail is unconfirmed).
        assert!(!item_is_failing(SelfTestKind::Enum, 0x01));
        assert!(!item_is_failing(SelfTestKind::Enum, 0xff));
        assert!(item_is_failing(SelfTestKind::Enum, 0x00));
        assert!(item_is_failing(SelfTestKind::Enum, 0x02));

        // Bool: 0 = False = alarm; any non-zero = True = silent.
        assert!(item_is_failing(SelfTestKind::Bool, 0x00));
        assert!(!item_is_failing(SelfTestKind::Bool, 0x01));
        assert!(!item_is_failing(SelfTestKind::Bool, 0xff));

        // BoolInfo and Reserved never alarm.
        assert!(!item_is_failing(SelfTestKind::BoolInfo, 0x00));
        assert!(!item_is_failing(SelfTestKind::Reserved, 0x00));
    }

    use crate::brand::raymarine::report::{LOOKUP_DOPPLER_LENGTH, WireToLegendTable};

    #[test]
    fn known_power_states() {
        assert_eq!(status_to_power(0x00, "k"), Power::Standby);
        assert_eq!(status_to_power(0x01, "k"), Power::Transmit);
        assert_eq!(status_to_power(0x02, "k"), Power::Preparing);
        assert_eq!(status_to_power(0x03, "k"), Power::Off);
    }

    #[test]
    fn transmit_display_inactive_maps_to_transmit() {
        // 0x04 is a wire-confirmed "transmit-but-no-display-consuming" state
        // (Pelagia Q2 healthy capture, 361 occurrences). Mayara has no display
        // concept, so it folds onto the normal Transmit state.
        assert_eq!(status_to_power(0x04, "k"), Power::Transmit);
    }

    #[test]
    fn self_test_fault_maps_to_fault_state() {
        // 0x0a is the documented self-test fault; surface it on the Power
        // control so consumers can distinguish it from a routine standby.
        assert_eq!(status_to_power(0x0a, "k"), Power::Fault);
    }

    #[test]
    fn unknown_status_falls_back_to_standby() {
        // Anything outside the documented set is treated as standby (with a
        // warning) rather than mis-claimed as a fault.
        assert_eq!(status_to_power(0xff, "k"), Power::Standby);
    }

    /// Identity legend so the unpacked bytes equal the wire bytes — keeps the
    /// process_spoke assertions readable.
    fn identity_lookup() -> WireToLegendTable {
        let mut lookup: WireToLegendTable = [[0u8; BYTE_LOOKUP_LENGTH]; LOOKUP_DOPPLER_LENGTH];
        for row in lookup.iter_mut() {
            for (j, slot) in row.iter_mut().enumerate() {
                *slot = j as u8;
            }
        }
        lookup
    }

    #[test]
    fn process_spoke_well_formed_rle_expands_correctly() {
        // `0x5c 0x05 0x42` is "fill 5 with pixel 0x42" — followed by one
        // plain pixel `0x11` for good measure.
        let lookup = identity_lookup();
        let spoke = [0x5c, 0x05, 0x42, 0x11];

        let out = process_spoke(
            /*returns_per_line=*/ 32, &spoke, /*doppler=*/ 1, &lookup,
        );

        assert_eq!(out, vec![0x42, 0x42, 0x42, 0x42, 0x42, 0x11]);
    }

    #[test]
    fn process_spoke_truncated_rle_does_not_panic() {
        // RLE marker `0x5c` followed by only the count byte — the value
        // byte is missing. Before the fix this panicked at `spoke[src+2]`.
        let lookup = identity_lookup();
        let spoke = [0x55, 0x5c, 0x03];

        // Should return what it already decoded (the leading `0x55`) and
        // log a warning about the truncated marker.
        let out = process_spoke(
            /*returns_per_line=*/ 32, &spoke, /*doppler=*/ 1, &lookup,
        );
        assert_eq!(out, vec![0x55]);
    }

    #[test]
    fn process_spoke_marker_at_very_end_does_not_panic() {
        // The marker itself is the last byte — `src_offset + 1` would
        // already be out of bounds before reading the count.
        let lookup = identity_lookup();
        let spoke = [0x12, 0x34, 0x5c];

        let out = process_spoke(
            /*returns_per_line=*/ 32, &spoke, /*doppler=*/ 1, &lookup,
        );
        assert_eq!(out, vec![0x12, 0x34]);
    }

    #[test]
    fn process_spoke_normal_row_skips_doppler_substitution() {
        // Build a table where Normal is identity but Doppler remaps
        // 0xFE/0xFF to sentinel marker values. With the Normal row
        // selected, 0xFE/0xFF must come out unchanged — exercising the
        // row-selection branch that was previously hard-coded to
        // Doppler regardless of the radar's actual mode.
        let mut lookup: WireToLegendTable = [[0u8; BYTE_LOOKUP_LENGTH]; LOOKUP_DOPPLER_LENGTH];
        for row in lookup.iter_mut() {
            for (j, slot) in row.iter_mut().enumerate() {
                *slot = j as u8;
            }
        }
        lookup[1][0xFE] = 0xAA;
        lookup[1][0xFF] = 0xBB;

        let spoke = [0xFEu8, 0xFF, 0x42];

        let normal = process_spoke(
            /*returns_per_line=*/ 32, &spoke, /*doppler=*/ 0, &lookup,
        );
        assert_eq!(normal, vec![0xFE, 0xFF, 0x42]);

        let doppler = process_spoke(
            /*returns_per_line=*/ 32, &spoke, /*doppler=*/ 1, &lookup,
        );
        assert_eq!(doppler, vec![0xAA, 0xBB, 0x42]);
    }

    /// While the radar is still held back — the path every radar we have
    /// captured takes — the features report is the radar's own word and beats
    /// the part-number table, whichever of the two arrives first.
    ///
    /// Once the radar has been published the table's answer is frozen instead,
    /// so that the capability and the control set cannot disagree. That happens
    /// only when the wait for the features report was given up on, and it lives
    /// in `process_features`, not here. See #709.
    #[test]
    fn the_features_report_outranks_the_part_number_table() {
        use super::effective_doppler;

        // Features report already in: it decides, even against the table.
        assert!(
            effective_doppler(true, true, false),
            "a radar reporting Doppler keeps it though its part number says otherwise"
        );
        assert!(
            !effective_doppler(true, false, true),
            "a radar denying Doppler is believed though its part number claims it"
        );

        // No features report yet: the table is all there is.
        assert!(effective_doppler(false, false, true));
        assert!(!effective_doppler(false, true, false));
    }
}
