use deku::DekuRead;

use crate::Brand;
use crate::brand::raymarine::command::Command;
use crate::brand::raymarine::report::wire_to_legend;
use crate::brand::raymarine::{RaymarineModel, hd_to_pixel_values, settings};
use crate::radar::range::{Range, Ranges};
use crate::radar::settings::ControlId;
use crate::radar::spoke::GenericSpoke;
use crate::radar::{CommonRadar, Power, RadarInfo};
use crate::util::decode_head;

use super::{RangeB, RaymarineReportReceiver, ReceiverState};

#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct FrameHeader {
    field01: u32, // 0x00010003
    _zero_1: u32,
    fieldx_1: u32,     // 0x0000001c
    nspokes: u32,      // 0x00000008 - usually but changes
    _spoke_count: u32, // 0x00000000 in regular, counting in HD
    _zero_3: u32,
    fieldx_3: u32,  // 0x00000001
    _fieldx_4: u32, // 0 on an RD418D; on an RD418HD the first spoke's block length
}

#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct SpokeHeader2 {
    field01: u32,
    length: u32, // total block length: 8 where only the two header words follow, 28 on an RD418D
}

#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct SpokeHeader1 {
    field01: u32, // 0x00000001
    length: u32,  // 0x00000028
    azimuth: u32,
    fieldx_2: u32, // 0x00000001 - 0x03 - HD
    fieldx_3: u32, // 0x00000002
    fieldx_4: u32, // 0x00000001 - 0x03 - HD
    fieldx_5: u32, // 0x00000001 - 0x00 - HD
    fieldx_6: u32, // 0x000001f4 - 0x00 - HD
    // Which of the two ranges of a dual range radar the spoke belongs to,
    // see `spoke_range`.
    range_flag: u32,
    fieldx_7: u32, // 0x00000001
}

#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct SpokeHeader3 {
    field01: u32, // 0x00000003
    length: u32,
    data_len: u32,
}

/// One of the two ranges of a dual range radar.
#[derive(Debug, PartialEq, Clone, Copy)]
enum SpokeRange {
    A,
    B,
}

/// The range a spoke belongs to, from the range flag in its header.
///
/// A radar in dual range sends the spokes of both ranges in one stream. Zero
/// is what a radar with a single range sends, in every capture there is. The
/// other two come from the plotters' software and no capture shows them: an
/// Axiom reads the flag in `CRadarSpokes::AddSpokeHeader`@0x1e4542c, and its
/// radar application draws a spoke with flag 1 in the short range picture
/// and one with flag 2 in the long range picture
/// (`PPIRenderer::_updateExpectedRangeIndex`), as a G-Series does
/// (`CPPIRenderController::OnAppProperties`@0x096a7240). That is the range
/// the commands number 0 and 1, plus one.
fn spoke_range(range_flag: u32) -> Option<SpokeRange> {
    match range_flag {
        0 | 2 => Some(SpokeRange::A),
        1 => Some(SpokeRange::B),
        _ => None,
    }
}

/// A spoke reaches twice as far as the range the radar reports: the last
/// sample of a 512-sample D or 1024-sample HD spoke sits at twice the
/// selected range, and a Raymarine MFD draws only the inner half. The
/// Quantum states the same ratio explicitly in its frame header
/// (`scan_len` / `returns_per_range`).
const RD_SPOKE_RANGE_FACTOR: u32 = 2;

// Wire lengths of the structs above. They were `size_of` of packed structs;
// without `repr(packed)` that is no longer the wire size, so each one is
// stated here and checked against its declaration in the tests.
const FRAME_HEADER_LENGTH: usize = 32;
const SPOKE_HEADER_2_LENGTH: usize = 8;
const SPOKE_HEADER_1_LENGTH: usize = 40;
const SPOKE_DATA_LENGTH: usize = 12;

pub(crate) fn process_frame(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    if receiver.state != ReceiverState::StatusRequestReceived {
        log::trace!("{}: Skip scan: not all reports seen", receiver.common.key);
        return;
    }

    if data.len() < FRAME_HEADER_LENGTH + SPOKE_HEADER_1_LENGTH {
        log::warn!(
            "UDP data frame with even less than one spoke, len {} dropped",
            data.len()
        );
        return;
    }
    log::trace!("{}: Scandata {:02X?}", receiver.common.key, data);

    let header = &data[..FRAME_HEADER_LENGTH];
    log::trace!("{}: header1 {:?}", receiver.common.key, header);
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
    log::trace!("{}: header1 {:?}", receiver.common.key, header);
    let nspokes = header.nspokes;

    if header.field01 != 0x00010003
        || header.fieldx_1 != 0x0000001c
        || header.fieldx_3 != 0x00000001
    {
        log::warn!(
            "{}: Packet header1 mismatch {:02X?}",
            receiver.common.key,
            header
        );
        return;
    }

    // No check on _fieldx_4: it is not a radar-type marker. An RD418D sends 0
    // there, an RD418HD the first spoke's block length — which reaches 0x400
    // for an incompressible 1024-sample spoke, so rejecting on it drops valid
    // frames. Unknown frame layouts fail the SpokeHeader1 match below instead.

    if nspokes == 0 || nspokes > 360 {
        log::warn!("{}: Invalid spoke count {}", receiver.common.key, nspokes);
        return;
    }

    receiver.common.new_spoke_message();
    if let Some(range_b) = &mut receiver.range_b {
        range_b.common.new_spoke_message();
    }

    let mut scanline = 0;
    let mut next_offset = FRAME_HEADER_LENGTH;

    while next_offset < data.len() - SPOKE_HEADER_1_LENGTH {
        let spoke_header_1 = &data[next_offset..next_offset + SPOKE_HEADER_1_LENGTH];
        log::trace!("{}: header3 {:?}", receiver.common.key, spoke_header_1);

        let spoke_header_1: SpokeHeader1 = match decode_head(spoke_header_1) {
            Ok(h) => h,
            Err(e) => {
                log::error!(
                    "{}: Failed to deserialize header3: {}",
                    receiver.common.key,
                    e
                );
                return;
            }
        };
        log::trace!("{}: header3 {:?}", receiver.common.key, spoke_header_1);

        if spoke_header_1.field01 != 0x00000001 || spoke_header_1.length != 0x00000028 {
            log::warn!(
                "{}: header3 unknown {:02X?}",
                receiver.common.key,
                spoke_header_1
            );
            break;
        }

        let (hd_type, returns_per_line) = match (
            spoke_header_1.fieldx_2,
            spoke_header_1.fieldx_3,
            spoke_header_1.fieldx_4,
            spoke_header_1.fieldx_5,
            spoke_header_1.fieldx_6,
            spoke_header_1.fieldx_7,
        ) {
            (1, 2, 1, 1, 0x01f4, 1) => (false, 512),
            (3, 2, 3, 1, 0, 1) => (true, 1024),
            _ => {
                log::debug!(
                    "{}: process_frame header unknown {:02X?}",
                    receiver.common.key,
                    spoke_header_1
                );
                break;
            }
        };

        next_offset += SPOKE_HEADER_1_LENGTH;

        // Now check if the optional "Header2" marker is present. The slice is
        // taken to the end of the datagram rather than to a fixed width: a
        // spoke header that ends within eight bytes of it used to index past
        // the end and panic.
        let header2 = &data[next_offset..];
        log::trace!("{}: header2 {:?}", receiver.common.key, header2);

        let header2: SpokeHeader2 = match decode_head(header2) {
            Ok(h) => h,
            Err(e) => {
                log::error!(
                    "{}: Failed to deserialize scan header: {}",
                    receiver.common.key,
                    e
                );
                return;
            }
        };
        log::trace!("{}: header2 {:?}", receiver.common.key, header2);

        if header2.field01 == 0x00000002 {
            // The type-2 sub-block is length-prefixed: an RD418D sends
            // 28-byte blocks with extra data after the two header words
            // (issue #419); a fixed 8-byte skip misreads everything after.
            let block_len = header2.length as usize;
            if block_len < SPOKE_HEADER_2_LENGTH || next_offset + block_len > data.len() {
                log::warn!(
                    "{}: implausible type-2 spoke block length {}",
                    receiver.common.key,
                    block_len
                );
                break;
            }
            next_offset += block_len;
        }

        // Followed by the actual spoke data
        let header3 = &data[next_offset..];
        log::trace!("{}: SpokeData {:?}", receiver.common.key, header3);
        let header3: SpokeHeader3 = match decode_head(header3) {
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
        log::trace!("{}: SpokeData {:?}", receiver.common.key, header3);
        // `length` covers this header plus the payload, so anything shorter
        // than the header itself would underflow the advance below.
        if (header3.field01 & 0x7fffffff) != 0x00000003
            || (header3.length as usize) < SPOKE_DATA_LENGTH
            || header3.length < header3.data_len.saturating_add(8)
        {
            log::warn!(
                "{}: spoke_data header check failed {:02X?}",
                receiver.common.key,
                header3
            );
            break;
        }
        next_offset += SPOKE_DATA_LENGTH;

        let mut data_len = header3.data_len as usize;
        if next_offset + data_len > data.len() {
            data_len = data.len() - next_offset;
        }
        let spoke = &data[next_offset..next_offset + data_len];
        log::trace!("{}: Spoke {:?}", receiver.common.key, spoke);

        let angle = (spoke_header_1.azimuth as u16
            + receiver.common.info.spokes_per_revolution / 2)
            % receiver.common.info.spokes_per_revolution;

        let range = match spoke_range(spoke_header_1.range_flag) {
            // A range has no distance for its spokes until a status report
            // has told it: range A when that report was held back for the
            // features report, and range B as it is added between two.
            Some(SpokeRange::A) => {
                (receiver.range_meters > 0).then_some((&mut receiver.common, receiver.range_meters))
            }
            Some(SpokeRange::B) => receiver
                .range_b
                .as_mut()
                .filter(|range_b| range_b.range_meters > 0)
                .map(|range_b| (&mut range_b.common, range_b.range_meters)),
            None => None,
        };
        match range {
            Some((common, range_meters)) => common.add_spoke(
                range_meters * RD_SPOKE_RANGE_FACTOR,
                angle,
                None,
                process_spoke(hd_type, returns_per_line, spoke, data_len),
            ),
            None => log::trace!(
                "{}: spoke with range flag {} dropped",
                receiver.common.key,
                spoke_header_1.range_flag
            ),
        }

        next_offset += header3.length as usize - SPOKE_DATA_LENGTH;

        scanline += 1;
    }
    if scanline != nspokes {
        log::debug!(
            "{}: Scanline count mismatch, header {} vs actual {}",
            receiver.common.key,
            nspokes,
            scanline
        );
    }

    receiver.common.send_spoke_message();
    if let Some(range_b) = &mut receiver.range_b {
        range_b.common.send_spoke_message();
    }
}

fn process_spoke(
    hd_type: bool,
    returns_per_line: usize,
    spoke: &[u8],
    data_len: usize,
) -> GenericSpoke {
    let mut unpacked_data: Vec<u8> = Vec::with_capacity(10240);
    let mut src_offset: usize = 0;
    while src_offset < data_len {
        // An RLE marker is a 3-byte tuple `(0x5c, count, value)`. A spoke
        // that ends inside one is truncated rather than a fill, so stop
        // here: the buffer comes straight off a UDP payload, and reading
        // the count and value regardless indexes past the end of it.
        if spoke[src_offset] == 0x5c && src_offset + 3 > spoke.len() {
            log::warn!(
                "truncated RD RLE marker at offset {} (spoke len {}); rest of spoke dropped",
                src_offset,
                spoke.len()
            );
            break;
        }

        if hd_type {
            if spoke[src_offset] != 0x5c {
                unpacked_data.push(spoke[src_offset] >> 1);
                src_offset += 1;
            } else {
                let count = spoke[src_offset + 1] as usize; // number to be filled
                let value = spoke[src_offset + 2]; // data to be filled
                for _ in 0..count {
                    unpacked_data.push(value >> 1);
                }
                src_offset += 3;
            }
        } else {
            // not HDtype, extract nibbles and blow up values by 8 so they match HD legend
            let value = spoke[src_offset];
            if value != 0x5c {
                unpacked_data.push((value & 0x0f) << 3);
                unpacked_data.push((value & 0xf0) >> 1);
                src_offset += 1;
            } else {
                let count = spoke[src_offset + 1] as usize; // number to be filled
                let value = spoke[src_offset + 2]; // data to be filled
                for _ in 0..count {
                    unpacked_data.push((value & 0x0f) << 3);
                    unpacked_data.push((value & 0xf0) >> 1);
                }
                src_offset += 3;
            }
        }
    }
    log::trace!("process_spoke unpacked={}", unpacked_data.len());
    unpacked_data.truncate(returns_per_line);

    unpacked_data
}

#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct StatusReport {
    field01: u32,          // 0 - 3
    ranges: [u32; 11],     // 4 - 47
    _fieldx_1a: [u32; 10], // 48 - 87
    _fieldx_1b: [u32; 10], // 88 - 127
    _fieldx_1c: [u32; 13], // 128 - 179

    status: u8, // 2 - warmup, 1 - transmit, 0 - standby, 6 - shutting down (warmup time - countdown), 3 - shutdown  // 180
    _fieldx_2: [u8; 3], // 181
    warmup_time: u8, // 184
    signal_strength: u8, // number of bars   // 185

    _fieldx_3: [u8; 7], // 186
    range_id: u8,       // 193
    _fieldx_4: [u8; 2], // 194
    auto_gain: u8,      // 196
    _fieldx_5: [u8; 3], // 197
    gain: u32,          // 200
    auto_sea: u8,       // 0 - disabled; 1 - harbour, 2 - offshore, 3 - coastal   // 204
    _fieldx_6: [u8; 3], // 205
    sea: u8,            // 208
    rain_enabled: u8,   // 209
    _fieldx_7: [u8; 3], // 210
    rain: u8,           // 213
    ftc_enabled: u8,    // 214
    _fieldx_8: [u8; 3], // 215
    ftc: u8,            // 218
    auto_tune: u8,
    _fieldx_9: [u8; 3],
    tune: u8,
    bearing_offset: i16, // degrees * 10; left - negative, right - positive
    interference_rejection: u8,
    _fieldx_10: [u8; 3],
    target_expansion: u8,
    _fieldx_11: [u8; 13],
    mbs_enabled: u8, // Main Bang Suppression enabled if 1
}

const STATUS_REPORT_LENGTH: usize = 245;

/// Length of the HD (0x018801) status report; the MFD takes no other.
const HD_STATUS_REPORT_LENGTH: usize = 408;

/// Where [`HdStatus`] starts in the HD status report. What precedes it is
/// the range table, which [`StatusReport`] reads, and the guard zones.
const HD_STATUS_OFFSET: usize = 124;

/// Where the settings of each range start in the HD status report, see
/// [`HdRangeStatus`]. Range B, the short range of dual range, comes first.
const HD_RANGE_B_OFFSET: usize = 208;
const HD_RANGE_A_OFFSET: usize = 296;

/// What the radar has once in the HD (0x018801) status report, as an Axiom
/// reads it: every field is 32 bits wide.
#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct HdStatus {
    status: u32,                 // 124, as `StatusReport::status`
    _u00: [u32; 2],              // 128
    warmup_time: u32,            // 136
    signal_strength: u32,        // 140
    _u01: [u32; 2],              // 144, timed transmit
    dual_range: u32,             // 152, not zero while the radar runs two ranges
    _u011: [u32; 2],             // 156
    auto_tune: u32,              // 164
    tune: u32,                   // 168, fine in the low byte, coarse above
    bearing_offset: i16,         // 172
    _u02: u16,                   // 174
    interference_rejection: u32, // 176
    _u03: [u32; 3],              // 180
    scan_speed: u32,             // 192, 48 RPM in the low byte; bit 31 unexplained
}

/// The settings of one range in the HD status report. The report carries
/// this block twice: for range A, the only range of a radar that is not in
/// dual range, and before it for range B, which holds values on a radar
/// with a single range as well.
#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct HdRangeStatus {
    range_id: u32,         // 0
    _u04: [u32; 2],        // 4, a gain that is not the one the user sets
    auto_gain: u32,        // 12
    gain: u32,             // 16
    auto_sea: u32,         // 20
    sea: u32,              // 24
    rain_enabled: u32,     // 28
    rain: u32,             // 32
    ftc_enabled: u32,      // 36
    ftc: u32,              // 40
    _u05: [u32; 2],        // 44
    target_expansion: u32, // 52
    _u06: u32,             // 56
    mbs_enabled: u32,      // 60
}

/// The settings both layouts of the status report carry, each at its own
/// place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Settings {
    status: u8,
    range_id: u8,
    auto_gain: u8,
    gain: u32,
    auto_sea: u8,
    sea: u8,
    rain_enabled: u8,
    rain: u8,
    ftc_enabled: u8,
    ftc: u8,
    auto_tune: u8,
    tune: u8,
    bearing_offset: i16,
    interference_rejection: u8,
    target_expansion: u8,
    mbs_enabled: u8,
    warmup_time: u8,
    signal_strength: u8,
    /// Only the HD report tells whether the radar turns at 48 RPM.
    scan_speed: Option<u8>,
    /// Whether the radar runs two ranges, which only an HD radar can.
    dual_range: bool,
}

impl From<&StatusReport> for Settings {
    fn from(r: &StatusReport) -> Self {
        Settings {
            status: r.status,
            range_id: r.range_id,
            auto_gain: r.auto_gain,
            gain: r.gain,
            auto_sea: r.auto_sea,
            sea: r.sea,
            rain_enabled: r.rain_enabled,
            rain: r.rain,
            ftc_enabled: r.ftc_enabled,
            ftc: r.ftc,
            auto_tune: r.auto_tune,
            tune: r.tune,
            bearing_offset: r.bearing_offset,
            interference_rejection: r.interference_rejection,
            target_expansion: r.target_expansion,
            mbs_enabled: r.mbs_enabled,
            warmup_time: r.warmup_time,
            signal_strength: r.signal_strength,
            scan_speed: None,
            dual_range: false,
        }
    }
}

impl Settings {
    /// The settings of the range at `range_offset` of an HD status report,
    /// with what the radar has once. The MFD keeps the low byte of each of
    /// these fields, as is done here.
    fn of_hd_range(data: &[u8], range_offset: usize) -> Option<Self> {
        if data.len() != HD_STATUS_REPORT_LENGTH {
            return None;
        }
        let r: HdStatus = decode_head(&data[HD_STATUS_OFFSET..]).ok()?;
        let range: HdRangeStatus = decode_head(&data[range_offset..]).ok()?;
        Some(Settings {
            status: r.status as u8,
            range_id: range.range_id as u8,
            auto_gain: range.auto_gain as u8,
            gain: range.gain & 0xff,
            auto_sea: range.auto_sea as u8,
            sea: range.sea as u8,
            rain_enabled: range.rain_enabled as u8,
            rain: range.rain as u8,
            ftc_enabled: range.ftc_enabled as u8,
            ftc: range.ftc as u8,
            auto_tune: r.auto_tune as u8,
            tune: r.tune as u8,
            bearing_offset: r.bearing_offset,
            interference_rejection: r.interference_rejection as u8,
            target_expansion: range.target_expansion as u8,
            mbs_enabled: range.mbs_enabled as u8,
            warmup_time: r.warmup_time as u8,
            signal_strength: r.signal_strength as u8,
            scan_speed: Some(r.scan_speed as u8),
            dual_range: r.dual_range != 0,
        })
    }
}

/// Range B has no transmitter of its own: it transmits while the radar does
/// so in dual range, and is otherwise in the state the radar is in.
fn range_b_power(radar: Power, dual_range: bool) -> Power {
    if radar == Power::Transmit && !dual_range {
        Power::Standby
    } else {
        radar
    }
}

/// Take what one range has of its own from the status report. Returns the
/// range it is set to, in meters.
fn apply_range_settings(common: &mut CommonRadar, settings: &Settings) -> u32 {
    let range_meters = common.info.ranges.get_distance(settings.range_id as usize);
    log::debug!("{}: range_meters={}", common.key, range_meters);
    common.set_value(&ControlId::Range, range_meters as f64);
    common.set_value_auto(&ControlId::Gain, settings.gain as f64, settings.auto_gain);
    common.set_value_auto(&ControlId::Sea, settings.sea, settings.auto_sea);
    common.set_value_enabled(&ControlId::Rain, settings.rain, settings.rain_enabled);
    common.set_value_enabled(&ControlId::Ftc, settings.ftc, settings.ftc_enabled);
    common.set_value(&ControlId::TargetExpansion, settings.target_expansion);
    common.set_value(&ControlId::MainBangSuppression, settings.mbs_enabled);
    range_meters as u32
}

pub(super) fn process_status_report(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    if receiver.state < ReceiverState::FixedRequestReceived {
        log::trace!("{}: Skip status: not all reports seen", receiver.common.key);
        return;
    }

    if data.len() < STATUS_REPORT_LENGTH {
        log::warn!(
            "{}: Invalid data length for quantum info report: {}",
            receiver.common.key,
            data.len()
        );
        return;
    }
    // Dump the whole datagram, not just the part StatusReport covers: the HD
    // variant carries power and range past its end, and the words following
    // the range table are still unidentified.
    log::info!(
        "{}: status report len={} {:02X?}",
        receiver.common.key,
        data.len(),
        data
    );
    let report: StatusReport = match decode_head(&data[..STATUS_REPORT_LENGTH]) {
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
    log::info!("{}: status report {:02X?}", receiver.common.key, report);

    if report.field01 != 0x010001 && report.field01 != 0x018801 {
        log::error!(
            "{}: Packet header1 mismatch {:02X?}",
            receiver.common.key,
            report
        );
        return;
    }

    let hd = report.field01 == 0x00018801;

    // A report that is not one must not count as one: not for the wait for
    // the features report, which ends after a few status reports, and not
    // for the spokes, which are taken once a status report has come.
    let settings = if hd {
        let Some(settings) = Settings::of_hd_range(data, HD_RANGE_A_OFFSET) else {
            log::warn!(
                "{}: Invalid data length for HD status report: {}",
                receiver.common.key,
                data.len()
            );
            return;
        };
        settings
    } else {
        Settings::from(&report)
    };

    if receiver.state == ReceiverState::FixedRequestReceived {
        receiver.state = ReceiverState::StatusRequestReceived;
    }

    // An HD radar is held back until its features report has told whether
    // it has a second range, since that decides the key it is known by. One
    // that has is forgotten here and found again by its next beacon, as
    // range A. One already found so has nothing to wait for.
    if !receiver.capabilities_settled {
        let waits = hd && receiver.common.info.dual.is_none();
        if receiver.hold_for_features(waits) {
            return;
        }
        receiver.capabilities_settled = true;
        if waits && receiver.features.is_dual_range_scanner() {
            receiver.find_anew_with_two_ranges();
            return;
        }
    }

    let status = match settings.status {
        0x00 => Power::Standby,
        0x01 => Power::Transmit,
        0x02 => Power::Preparing,
        0x03 => Power::Off,
        _ => {
            log::warn!(
                "{}: Unknown status {}",
                receiver.common.key,
                settings.status
            );
            Power::Standby // Default to Standby if unknown
        }
    };
    receiver
        .common
        .set_value(&ControlId::Power, status as i32 as f64);

    if receiver.common.info.ranges.is_empty() {
        let mut ranges = Ranges::empty();
        for (i, &raw) in report.ranges.iter().enumerate() {
            let meters = (raw as f64 * 1.852f64) as i32; // Convert to nautical miles

            ranges.push(Range::new(meters, i));
        }
        // When we set ranges, the UI starts showing this radar, so this should be the
        // last thing we do -- eg. only do this once model and min/max info is known
        receiver.set_ranges(crate::radar::range::Ranges::new(ranges.all));
        log::info!(
            "{}: Ranges initialized: {}",
            receiver.common.key,
            receiver.common.info.ranges
        );
    }
    receiver.range_meters = apply_range_settings(&mut receiver.common, &settings);
    super::settle(&mut receiver.asked_range_meters, receiver.range_meters);
    receiver
        .common
        .set_value_auto(&ControlId::Tune, settings.tune, settings.auto_tune);
    receiver.common.set_value(
        &ControlId::InterferenceRejection,
        settings.interference_rejection,
    );
    receiver
        .common
        .set_value(&ControlId::BearingAlignment, settings.bearing_offset);
    receiver.common.set_value_enabled(
        &ControlId::WarmupTime,
        settings.warmup_time,
        settings.warmup_time,
    );
    receiver
        .common
        .set_value(&ControlId::SignalStrength, settings.signal_strength);
    // The control is there only once the features report has offered it
    if let Some(scan_speed) = settings.scan_speed
        && receiver.features.has_48_rpm()
    {
        receiver.common.set_value(&ControlId::ScanSpeed, scan_speed);
    }

    receiver.note_dual_range(settings.dual_range);
    // What mayara asked for a moment ago, if this report is from before
    let dual_range = receiver.dual_range;
    // Kept for a range B that this very report lets be added
    receiver.range_b_report = hd
        .then(|| Settings::of_hd_range(data, HD_RANGE_B_OFFSET))
        .flatten()
        .map(|settings_b| (settings_b, status));
    if let Some(range_b) = &mut receiver.range_b
        && let Some((settings_b, status)) = &receiver.range_b_report
    {
        apply_range_b_report(range_b, settings_b, *status, dual_range);
    }
}

/// Take what the status report tells of range B.
fn apply_range_b_report(range_b: &mut RangeB, settings: &Settings, radar: Power, dual_range: bool) {
    range_b.range_meters = apply_range_settings(&mut range_b.common, settings);
    super::settle(&mut range_b.asked_range_meters, range_b.range_meters);
    let power = range_b_power(radar, dual_range);
    range_b
        .common
        .set_value(&ControlId::Power, power as i32 as f64);
}

/// Add range B of a dual range radar, once everything its controls are
/// built from is known: the model and the ranges, which the beacon that
/// found range A does not tell. That is also when range A gets its ranges
/// and is shown, so the two appear together. Returns whether it was added
/// just now.
pub(super) fn add_range_b(receiver: &mut RaymarineReportReceiver) -> bool {
    // The ranges can be the ones saved for the radar, known before it has
    // said a word. Range B waits for the status report all the same: that
    // tells where both ranges are, which a request for range B is judged by.
    if receiver.range_b.is_some()
        || receiver.common.info.dual.as_deref() != Some("A")
        || receiver.common.info.ranges.is_empty()
        || receiver.range_b_report.is_none()
    {
        return false;
    }
    let Some(model) = receiver.model.clone().filter(|model| model.hd) else {
        return false;
    };

    let a = &receiver.common.info;
    // No serial number here: the key of range A was made before the radar
    // told its own, and that of range B must differ in the "B" alone.
    let mut info = RadarInfo::new(
        &receiver.radars,
        &receiver.args,
        Brand::Raymarine,
        None,
        a.hardware_id.as_deref(),
        Some("B"),
        hd_to_pixel_values(model.hd),
        a.spokes_per_revolution as usize,
        model.max_spoke_len,
        a.addr,
        a.nic_addr,
        a.spoke_data_addr,
        a.report_addr,
        a.send_command_addr,
        |id, tx| settings::new_range_b(id, tx, &receiver.args),
        false,
        false,
    );
    info.legacy_addr = a.legacy_addr;
    info.serial_no = a.serial_no.clone();
    info.dual_range = true;
    info.shares_transmitter = true;
    info.controls
        .set_string(&ControlId::UserName, info.key())
        .unwrap();
    // A range B left behind by a receiver that is gone serves nobody.
    receiver.radars.remove(&info.key());
    let identity = info.clone();
    settings::update_when_model_known(&mut info.controls, &model, &identity);
    info.set_ranges(a.ranges.clone());

    let Some(info) = receiver.radars.add(info) else {
        return false;
    };
    log::info!(
        "{}: dual range radar, range B is {}",
        receiver.common.key,
        info.key()
    );

    let command_sender = receiver.command_sender.is_some().then(|| {
        let mut sender = Command::new_range_b(info.clone(), receiver.unicast_mode);
        if let Some(socket) = &receiver.unicast_socket {
            sender.set_shared_socket(socket.clone());
        }
        sender
    });
    let key = info.key();
    let control_update_rx = info.control_update_subscribe();
    let mut common = CommonRadar::new(
        &receiver.args,
        key,
        info,
        receiver.radars.clone(),
        control_update_rx,
        receiver.common.replay,
        receiver.radars.get_arpa_tx(),
    );
    common.set_spoke_batch_threshold(common.info.spokes_per_revolution.div_ceil(32) as usize);
    for level in HD_LEVELS {
        common.map_wire_range(&level, HD_LEVEL_MIN, HD_LEVEL_MAX);
    }
    common.update();
    let mut range_b = RangeB {
        common,
        command_sender,
        range_meters: 0,
        asked_range_meters: None,
    };
    // The status report that gave range A its ranges tells of range B too.
    // Without it range B would have no range until the next one, and a
    // request for it in between would be judged without.
    if let Some((settings_b, status)) = &receiver.range_b_report {
        apply_range_b_report(&mut range_b, settings_b, *status, receiver.dual_range);
    }
    receiver.range_b = Some(range_b);

    receiver.common.info.dual_range = true;
    receiver.common.update();
    true
}

#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct FixedReport {
    heater_time: u16, // tenths of an hour, the MFD's "Heater hour count"
    _fieldx_2: [u8; 6],
    magnetron_current: u8,
    _fieldx_3: [u8; 11],
    _rotation_time: u16, // We ignore rotation time in the report, we count our own rotation time

    _fieldx_4: [u8; 13],
    _fieldx_41: u8,
    _fieldx_5: [u8; 2],
    _fieldx_42: [u8; 3],
    _fieldx_43: [u8; 3], // 3 bytes (fine-tune values for SP, MP, LP)
    _fieldx_6: [u8; 6],
    display_timing: u8,
    _fieldx_7: [u8; 12],
    _fieldx_71: u8,
    _fieldx_8: [u8; 12],
    gain_min: u8,
    gain_max: u8,
    sea_min: u8,
    sea_max: u8,
    rain_min: u8,
    rain_max: u8,
    ftc_min: u8,
    ftc_max: u8,
    _fieldx_81: u8,
    _fieldx_82: u8,
    _fieldx_83: u8,
    _fieldx_84: u8,
    signal_strength_value: u8,
    _fieldx_9: [u8; 2],
}

const FIXED_REPORT_LENGTH: usize = 91;
const FIXED_REPORT_PREFIX: usize = 217;

pub(super) fn process_fixed_report(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    if receiver.state < ReceiverState::InfoRequestReceived {
        log::trace!(
            "{}: Skip fixed report: no info report seen",
            receiver.common.key
        );
        return;
    }

    if data.len() < FIXED_REPORT_PREFIX + FIXED_REPORT_LENGTH {
        log::warn!(
            "{}: Invalid data length for fixed report: {}",
            receiver.common.key,
            data.len()
        );
        return;
    }
    log::trace!(
        "{}: ignoring fixed report prefix {:02X?}",
        receiver.common.key,
        &data[0..FIXED_REPORT_PREFIX]
    );
    let report = &data[FIXED_REPORT_PREFIX..FIXED_REPORT_PREFIX + FIXED_REPORT_LENGTH];
    log::trace!("{}: fixed report {:02X?}", receiver.common.key, report);
    let report: FixedReport = match decode_head(report) {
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
    log::debug!("{}: fixed report {:02X?}", receiver.common.key, report);

    if receiver.state == ReceiverState::InfoRequestReceived {
        receiver.state = ReceiverState::FixedRequestReceived;
    }

    if receiver.model.is_some() {
        receiver
            .common
            .set_value(&ControlId::OperatingTime, report.heater_time);
        receiver
            .common
            .set_value(&ControlId::MagnetronCurrent, report.magnetron_current);
        receiver
            .common
            .set_value(&ControlId::SignalStrength, report.signal_strength_value);
        receiver
            .common
            .set_value(&ControlId::DisplayTiming, report.display_timing);

        receiver
            .common
            .map_wire_range(&ControlId::Gain, report.gain_min, report.gain_max);
        receiver
            .common
            .map_wire_range(&ControlId::Sea, report.sea_min, report.sea_max);
        receiver
            .common
            .map_wire_range(&ControlId::Rain, report.rain_min, report.rain_max);
        receiver
            .common
            .map_wire_range(&ControlId::Ftc, report.ftc_min, report.ftc_max);
    }
}

/// The info report's model field holds the E-number, on some radars with the
/// serial number appended without a separator (an RD418D sends
/// "E921300530192"). Try the whole field first, then the 6-character
/// E-number prefix.
fn model_from_serial(model_serial: &str) -> Option<RaymarineModel> {
    RaymarineModel::try_into(model_serial)
        .or_else(|| model_serial.get(..6).and_then(RaymarineModel::try_into))
}

/// Resolve an info report's model field to a model.
///
/// A field that names no radome still describes a usable radar, reached over
/// SeaTalkHS by a device that will not identify itself. Two flavours arrive
/// here: a purely numeric field, and — from an E-Series Classic MFD
/// publishing a cabled scanner — a 0x010006 report that is zero-filled apart
/// from its message id, leaving the field empty. Anything else is a model we
/// do not know.
fn model_from_info_field(model_serial: &str) -> Option<RaymarineModel> {
    model_from_serial(model_serial).or_else(|| {
        (model_serial.is_empty() || model_serial.parse::<u64>().is_ok())
            .then(RaymarineModel::new_seatalk_hs)
    })
}

pub(super) fn process_info_report(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    if receiver.model.is_some() {
        return;
    }

    if data.len() < 27 {
        log::warn!(
            "{}: Invalid data length for RD info report: {}",
            receiver.common.key,
            data.len()
        );
        return;
    }
    let serial_nr = &data[4..11];
    let serial_nr = String::from_utf8_lossy(serial_nr)
        .trim_end_matches('\0')
        .to_string();

    let model_field = &data[20..];
    let model_field = &model_field[..model_field
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(model_field.len())];
    let model_serial = String::from_utf8_lossy(model_field).to_string();

    let Some(model) = model_from_info_field(&model_serial) else {
        log::error!(
            "{}: Unknown model serial: {}",
            receiver.common.key,
            model_serial
        );
        log::error!("{}: report {:02X?}", receiver.common.key, data);
        return;
    };
    apply_model(receiver, model, Some(serial_nr).filter(|s| !s.is_empty()));
    receiver.state = ReceiverState::InfoRequestReceived;
}

/// Store the identified model and serial number and update the controls,
/// legend and pixel geometry accordingly. The caller advances the receiver
/// state, which differs per info-report flavour.
fn apply_model(
    receiver: &mut RaymarineReportReceiver,
    model: RaymarineModel,
    serial_nr: Option<String>,
) {
    log::info!(
        "{}: Detected model {} with serialnr {}",
        receiver.common.key,
        model.name,
        serial_nr.as_deref().unwrap_or("<unknown>")
    );
    if let Some(serial_nr) = serial_nr {
        receiver
            .common
            .set_string(&ControlId::SerialNumber, serial_nr.clone());
        receiver.common.info.serial_no = Some(serial_nr);
    }
    // spokes_per_revolution keeps the locator's RD_SPOKES_PER_REVOLUTION:
    // an RD418D sends azimuths 0..2047 even though its spokes carry only
    // 512 samples (issue #419) — spoke count and sample count are distinct.
    receiver.common.info.max_spoke_len = model.max_spoke_len as u16;
    let info2 = receiver.common.info.clone();
    settings::update_when_model_known(&mut receiver.common.info.controls, &model, &info2);
    receiver
        .common
        .info
        .set_pixel_values(hd_to_pixel_values(model.hd));

    receiver.common.info.set_doppler(model.doppler);
    receiver.wire_to_legend = wire_to_legend(&receiver.common.info.get_legend());
    receiver.common.update();
    receiver.model = Some(model);
}

/// The controls whose limits the other RD radars send in their fixed report.
/// An HD radar sends none; its plotter takes 0..100 for each.
const HD_LEVELS: [ControlId; 4] = [
    ControlId::Gain,
    ControlId::Sea,
    ControlId::Rain,
    ControlId::Ftc,
];
const HD_LEVEL_MIN: u8 = 0;
const HD_LEVEL_MAX: u8 = 100;

/// Marker introducing an identity block in the HD 0x018701 report.
const HD_INFO_BLOCK_MARKER: [u8; 6] = [0xff, 0x01, 0x50, 0x50, 0x50, 0x41];

/// The identity block is a grid of 16-byte string slots after the marker.
const HD_INFO_SLOT_LEN: usize = 16;
/// Slot offset (relative to the marker) of the 7-digit serial number.
const HD_INFO_SERIAL_SLOT: usize = 16;
/// Slot offset (relative to the marker) of the model + unit number string.
const HD_INFO_MODEL_SLOT: usize = 32;

/// Read a Pascal-style string from a 16-byte identity slot:
/// a length byte followed by ASCII characters, padded with 0xff.
fn hd_info_string(slot: &[u8]) -> Option<String> {
    let len = *slot.first()? as usize;
    if len == 0 || len >= HD_INFO_SLOT_LEN {
        return None;
    }
    let bytes = slot.get(1..1 + len)?;
    if !bytes.iter().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// HD-generation radomes (e.g. an E92142 RD418HD) never send the 0x010006
/// info or 0x010002 fixed reports; their ~1 Hz 0x018701 report carries the
/// unit identity instead. It holds one identity block per subassembly, each
/// starting with `HD_INFO_BLOCK_MARKER` followed by 16-byte string slots:
/// the board serial ("9137606") and the model with the unit number appended
/// ("E921421220193" = E92142 + unit, the same concatenation style as the
/// RD418D's 0x010006 model field). Parse the first block and treat it as
/// info + fixed combined, so the next status report completes the state
/// machine and spokes flow.
pub(super) fn process_hd_info_report(receiver: &mut RaymarineReportReceiver, data: &[u8]) {
    if receiver.model.is_some() {
        return;
    }

    let Some(marker) = data
        .windows(HD_INFO_BLOCK_MARKER.len())
        .position(|w| w == HD_INFO_BLOCK_MARKER)
    else {
        log::warn!(
            "{}: HD info report without identity block, len {}",
            receiver.common.key,
            data.len()
        );
        return;
    };

    let slot = |offset: usize| data.get(marker + offset..marker + offset + HD_INFO_SLOT_LEN);
    let serial_nr = slot(HD_INFO_SERIAL_SLOT).and_then(hd_info_string);
    let model_serial = slot(HD_INFO_MODEL_SLOT).and_then(hd_info_string);

    let Some(model_serial) = model_serial else {
        log::error!(
            "{}: HD info report identity block without model string: {:02X?}",
            receiver.common.key,
            &data[marker..data.len().min(marker + 64)]
        );
        return;
    };

    let Some(model) = model_from_serial(&model_serial) else {
        log::error!(
            "{}: Unknown model serial: {}",
            receiver.common.key,
            model_serial
        );
        return;
    };

    apply_model(receiver, model, serial_nr);
    for level in HD_LEVELS {
        receiver
            .common
            .map_wire_range(&level, HD_LEVEL_MIN, HD_LEVEL_MAX);
    }
    if let Some(command_sender) = &mut receiver.command_sender {
        command_sender.set_hd();
    }
    // No fixed report will ever come; this report covers both.
    receiver.state = ReceiverState::FixedRequestReceived;
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, UdpSocket};

    use super::{
        FIXED_REPORT_LENGTH, FRAME_HEADER_LENGTH, FixedReport, FrameHeader, HD_RANGE_A_OFFSET,
        HD_RANGE_B_OFFSET, HD_STATUS_OFFSET, HD_STATUS_REPORT_LENGTH, HdRangeStatus, HdStatus,
        SPOKE_DATA_LENGTH, SPOKE_HEADER_1_LENGTH, SPOKE_HEADER_2_LENGTH, STATUS_REPORT_LENGTH,
        Settings, SpokeHeader1, SpokeHeader2, SpokeHeader3, SpokeRange, StatusReport, add_range_b,
        hd_info_string, model_from_info_field, model_from_serial, process_spoke, range_b_power,
        spoke_range,
    };
    use crate::brand::raymarine::BaseModel;
    use crate::brand::raymarine::report::RaymarineReportReceiver;
    use crate::brand::raymarine::report::tests::{
        rd_features_report, rd418hd_identity_report, test_receiver_of,
    };
    use crate::protos::RadarMessage::RadarMessage;
    use crate::radar::Power;
    use crate::radar::settings::ControlId;
    use crate::util::{decode_exact, decode_head};
    use protobuf::Message;

    /// The first status report in testdata/pcap/raymarine-rd418hd.pcap.gz,
    /// from an RD418HD in standby: automatic gain at 65, automatic sea
    /// clutter, and the gain no plotter offers in manual at 24.
    const HD_STATUS_REPORT: [u8; HD_STATUS_REPORT_LENGTH] = [
        0x01, 0x88, 0x01, 0x00, 0x7d, 0x00, 0x00, 0x00, 0xfa, 0x00, 0x00, 0x00, 0xf4, 0x01, 0x00,
        0x00, 0xee, 0x02, 0x00, 0x00, 0xdc, 0x05, 0x00, 0x00, 0xb8, 0x0b, 0x00, 0x00, 0x70, 0x17,
        0x00, 0x00, 0xe0, 0x2e, 0x00, 0x00, 0xc0, 0x5d, 0x00, 0x00, 0x80, 0xbb, 0x00, 0x00, 0x40,
        0x19, 0x01, 0x00, 0x7d, 0x00, 0x00, 0x00, 0x7d, 0x00, 0x00, 0x00, 0x7d, 0x00, 0x00, 0x00,
        0x7d, 0x00, 0x00, 0x00, 0x7d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x94, 0x11, 0x00, 0x00, 0x70, 0x17, 0x00, 0x00, 0xb2, 0x0c,
        0x00, 0x00, 0x5e, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x58, 0x02, 0x00, 0x00, 0x34, 0x08, 0x00, 0x00, 0x08, 0x07, 0x00, 0x00,
        0x08, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xfe, 0xff,
        0xff, 0x00, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x80, 0x14, 0x00, 0x00, 0xbf, 0xff, 0xff, 0xff, 0x01, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x4b,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x04, 0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x13,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5a, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x18, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x41, 0x00, 0x00,
        0x00, 0x03, 0x00, 0x00, 0x00, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x13, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x5a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x07, 0x00, 0x00, 0x6c,
        0x07, 0x00, 0x00,
    ];

    /// The settings are read where an Axiom reads them, from the block of
    /// the range in use and not from the second range's stale copy before it.
    #[test]
    fn the_settings_of_an_hd_radar_are_read() {
        assert_eq!(
            Settings::of_hd_range(&HD_STATUS_REPORT, HD_RANGE_A_OFFSET).unwrap(),
            Settings {
                status: 0,
                range_id: 7,
                auto_gain: 1,
                gain: 65,
                auto_sea: 3,
                sea: 13,
                rain_enabled: 0,
                rain: 0,
                ftc_enabled: 0,
                ftc: 0,
                auto_tune: 1,
                tune: 0x80,
                bearing_offset: -65,
                interference_rejection: 1,
                target_expansion: 0,
                mbs_enabled: 1,
                warmup_time: 0,
                signal_strength: 6,
                scan_speed: Some(0),
                dual_range: false,
            }
        );
    }

    /// The RD418HD behind an E90W reports 0x80000001 for its rotation speed;
    /// an Axiom takes the low byte, and calls 1 the 48 RPM mode.
    #[test]
    fn the_scan_speed_of_an_hd_radar_is_read() {
        let mut bytes = HD_STATUS_REPORT;
        bytes[192..196].copy_from_slice(&0x8000_0001u32.to_le_bytes());
        let settings = Settings::of_hd_range(&bytes, HD_RANGE_A_OFFSET).unwrap();
        assert_eq!(settings.scan_speed, Some(1));
    }

    /// A radar that warms up says so in its status, with the time left.
    #[test]
    fn the_warm_up_of_an_hd_radar_is_read() {
        let mut bytes = HD_STATUS_REPORT;
        bytes[124] = 2;
        bytes[136] = 45;
        let settings = Settings::of_hd_range(&bytes, HD_RANGE_A_OFFSET).unwrap();
        assert_eq!((settings.status, settings.warmup_time), (2, 45));
    }

    /// Each struct is read at a length stated as a constant. That used to be
    /// `size_of` of a packed struct; now the declaration and the constant are
    /// two separate statements of the same fact, and this is what stops them
    /// drifting apart. `decode_exact` fails both when a struct wants more
    /// bytes than the constant and when it leaves some unread.
    #[test]
    fn rd_structs_are_as_long_as_the_code_reads_them() {
        assert!(decode_exact::<FrameHeader>(&[0u8; FRAME_HEADER_LENGTH]).is_ok());
        assert!(decode_head::<FrameHeader>(&[0u8; FRAME_HEADER_LENGTH - 1]).is_err());

        assert!(decode_exact::<SpokeHeader1>(&[0u8; SPOKE_HEADER_1_LENGTH]).is_ok());
        assert!(decode_head::<SpokeHeader1>(&[0u8; SPOKE_HEADER_1_LENGTH - 1]).is_err());

        assert!(decode_exact::<SpokeHeader2>(&[0u8; SPOKE_HEADER_2_LENGTH]).is_ok());
        assert!(decode_head::<SpokeHeader2>(&[0u8; SPOKE_HEADER_2_LENGTH - 1]).is_err());

        assert!(decode_exact::<SpokeHeader3>(&[0u8; SPOKE_DATA_LENGTH]).is_ok());
        assert!(decode_head::<SpokeHeader3>(&[0u8; SPOKE_DATA_LENGTH - 1]).is_err());

        assert!(decode_exact::<StatusReport>(&[0u8; STATUS_REPORT_LENGTH]).is_ok());
        assert!(decode_head::<StatusReport>(&[0u8; STATUS_REPORT_LENGTH - 1]).is_err());

        // What the radar has once ends where the blocks of its ranges start,
        // bar three words nobody reads; the blocks lie back to back.
        const HD_STATUS_LENGTH: usize = 72;
        const HD_RANGE_STATUS_LENGTH: usize = 64;
        assert!(decode_exact::<HdStatus>(&[0u8; HD_STATUS_LENGTH]).is_ok());
        assert!(decode_exact::<HdRangeStatus>(&[0u8; HD_RANGE_STATUS_LENGTH]).is_ok());
        const { assert!(HD_STATUS_OFFSET + HD_STATUS_LENGTH <= HD_RANGE_B_OFFSET) };
        const { assert!(HD_RANGE_B_OFFSET + HD_RANGE_STATUS_LENGTH <= HD_RANGE_A_OFFSET) };
        const { assert!(HD_RANGE_A_OFFSET + HD_RANGE_STATUS_LENGTH <= HD_STATUS_REPORT_LENGTH) };

        assert!(decode_exact::<FixedReport>(&[0u8; FIXED_REPORT_LENGTH]).is_ok());
        assert!(decode_head::<FixedReport>(&[0u8; FIXED_REPORT_LENGTH - 1]).is_err());
    }

    /// A whole RLE marker still fills, on both radar generations. HD halves
    /// each sample; a D radar splits every byte into two nibbles.
    #[test]
    fn process_spoke_fills_from_a_whole_rle_marker() {
        // `0x5c 0x03 0x42` is "fill 3 with 0x42", then one plain sample.
        let spoke = [0x5c, 0x03, 0x42, 0x11];

        let hd = process_spoke(true, 32, &spoke, spoke.len());
        assert_eq!(hd, vec![0x21, 0x21, 0x21, 0x08]);

        // A D radar splits 0x42 into (0x2 << 3, 0x40 >> 1) = (0x10, 0x20).
        let d = process_spoke(false, 32, &spoke, spoke.len());
        assert_eq!(d, vec![0x10, 0x20, 0x10, 0x20, 0x10, 0x20, 0x08, 0x08]);
    }

    /// A spoke whose last bytes are half an RLE marker used to read past the
    /// end of the datagram and panic, taking the report receiver with it.
    /// The Quantum decoder already guards this; the RD one did not.
    #[test]
    fn process_spoke_truncated_rle_does_not_panic() {
        // Marker and count, but the value byte never arrived.
        let spoke = [0x55, 0x5c, 0x03];

        assert_eq!(process_spoke(true, 32, &spoke, spoke.len()), vec![0x2a]);
        assert_eq!(
            process_spoke(false, 32, &spoke, spoke.len()),
            vec![0x28, 0x28]
        );
    }

    /// The marker is the very last byte, so even the count is missing.
    #[test]
    fn process_spoke_marker_at_very_end_does_not_panic() {
        let spoke = [0x12, 0x34, 0x5c];

        assert_eq!(
            process_spoke(true, 32, &spoke, spoke.len()),
            vec![0x09, 0x1a]
        );
        assert_eq!(
            process_spoke(false, 32, &spoke, spoke.len()),
            vec![0x10, 0x08, 0x20, 0x18]
        );
    }

    #[test]
    fn model_from_concatenated_serial() {
        // RD418D wire data (issue #419): E-number with the serial appended.
        assert_eq!(model_from_serial("E921300530192").unwrap().name, "RD418D");
        // RD418HD wire data: model + unit number from the 0x018701 report.
        assert_eq!(model_from_serial("E921421220193").unwrap().name, "RD418HD");
        // NUL-padded fields arrive here already truncated and match exactly.
        assert_eq!(model_from_serial("E92130").unwrap().name, "RD418D");
        // An RD424D reporting its other part number (issue #867).
        assert_eq!(model_from_serial("E921311280022").unwrap().name, "RD424D");
        assert_eq!(model_from_serial("E92129").unwrap().name, "RD418D");
        assert_eq!(model_from_serial("E70498").unwrap().name, "Quantum Q24D");
        // Numeric E-series fields are no model; the caller falls back.
        assert!(model_from_serial("1234567").is_none());
        assert!(model_from_serial("E9999").is_none());
    }

    #[test]
    fn info_field_without_a_radome_name_is_a_seatalk_hs_radar() {
        // An E120 Classic sends its 0x010006 report zero-filled, so the
        // model field arrives empty.
        assert_eq!(model_from_info_field("").unwrap().name, "SeaTalkHS");
        // A purely numeric field names no radome either.
        assert_eq!(model_from_info_field("1234567").unwrap().name, "SeaTalkHS");
        // A named radome still wins over the fallback.
        assert_eq!(
            model_from_info_field("E921300530192").unwrap().name,
            "RD418D"
        );
        // A field that is neither stays unknown.
        assert!(model_from_info_field("E9999").is_none());
    }

    #[test]
    fn hd_info_slot_strings() {
        // Real identity slots from an E92142 RD418HD 0x018701 report:
        // Pascal length byte, ASCII characters, 0xff padding.
        const SERIAL_SLOT: [u8; 16] = [
            0x07, 0x39, 0x31, 0x33, 0x37, 0x36, 0x30, 0x36, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff,
        ];
        const MODEL_SLOT: [u8; 16] = [
            0x0d, 0x45, 0x39, 0x32, 0x31, 0x34, 0x32, 0x31, 0x32, 0x32, 0x30, 0x31, 0x39, 0x33,
            0xff, 0xff,
        ];
        assert_eq!(hd_info_string(&SERIAL_SLOT).as_deref(), Some("9137606"));
        assert_eq!(
            hd_info_string(&MODEL_SLOT).as_deref(),
            Some("E921421220193")
        );

        // Length byte out of range or non-printable content is rejected.
        assert_eq!(hd_info_string(&[0x00; 16]), None);
        assert_eq!(hd_info_string(&[0xff; 16]), None);
        let mut bad = SERIAL_SLOT;
        bad[1] = 0xff;
        assert_eq!(hd_info_string(&bad), None);
    }

    // ----- dual range -----
    //
    // All of it is what the plotters' software does. The status report is a
    // captured one, of a radar with a single range; the dual range in it and
    // the spokes are made up to match, as no capture shows a radar in dual
    // range.

    /// The feature word of an RD418HD: dual range, and no restrictions on it.
    const RD418HD_FEATURES: u32 = 0x0000_8d3c;

    /// A status report with the radar transmitting, in dual range or not.
    fn status_report(dual_range: bool) -> [u8; HD_STATUS_REPORT_LENGTH] {
        let mut report = HD_STATUS_REPORT;
        report[124] = 1;
        report[152] = dual_range as u8;
        report
    }

    /// That of an HD radar with a single range: an RD418HD's without the
    /// dual range bit.
    const SINGLE_RANGE_HD_FEATURES: u32 = RD418HD_FEATURES & !0x10;

    /// An HD radar as its beacon found it, that has named itself since.
    async fn located_hd(dual: Option<&str>) -> RaymarineReportReceiver {
        let mut receiver = test_receiver_of(BaseModel::RD, false);
        receiver.common.info.dual = dual.map(String::from);
        receiver.common.info.hardware_id = Some("d6800001".to_string());
        receiver
            .process_report(&rd418hd_identity_report())
            .await
            .unwrap();
        receiver
    }

    /// An HD radar with these features that is shown: the one radar it is,
    /// or range A of the two.
    async fn shown_hd(dual: Option<&str>, features: u32) -> RaymarineReportReceiver {
        let mut receiver = located_hd(dual).await;
        receiver
            .process_report(&rd_features_report(features))
            .await
            .unwrap();
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(!receiver.common.info.ranges.is_empty());
        receiver
    }

    /// An HD radar with a single range.
    async fn rd418hd() -> RaymarineReportReceiver {
        shown_hd(None, SINGLE_RANGE_HD_FEATURES).await
    }

    /// An RD418HD with both its ranges.
    async fn dual_range_rd418hd() -> RaymarineReportReceiver {
        let mut receiver = shown_hd(Some("A"), RD418HD_FEATURES).await;
        assert!(add_range_b(&mut receiver));
        receiver
    }

    /// A frame of HD spokes, each with its azimuth and range flag.
    fn hd_frame(spokes: &[(u32, u32)]) -> Vec<u8> {
        const SAMPLES: [u8; 16] = [0x40; 16];
        let words = |words: &[u32]| -> Vec<u8> {
            words.iter().flat_map(|word| word.to_le_bytes()).collect()
        };
        let mut frame = words(&[0x0001_0003, 0, 0x1c, spokes.len() as u32, 0, 0, 1, 0]);
        for &(azimuth, range_flag) in spokes {
            frame.extend(words(&[1, 0x28, azimuth, 3, 2, 3, 1, 0, range_flag, 1]));
            let length = (SPOKE_DATA_LENGTH + SAMPLES.len()) as u32;
            frame.extend(words(&[3, length, SAMPLES.len() as u32]));
            frame.extend(SAMPLES);
        }
        // The decoder wants more than a spoke header behind the last spoke
        frame.resize(frame.len() + SPOKE_HEADER_1_LENGTH + 1, 0);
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
    fn the_range_flag_of_a_spoke_names_its_range() {
        assert_eq!(spoke_range(0), Some(SpokeRange::A), "a single range");
        assert_eq!(spoke_range(1), Some(SpokeRange::B), "the short range");
        assert_eq!(spoke_range(2), Some(SpokeRange::A), "the long range");
        assert_eq!(spoke_range(3), None);
    }

    /// Range B transmits only while the radar does so in dual range.
    #[test]
    fn range_b_transmits_only_in_dual_range() {
        assert_eq!(range_b_power(Power::Transmit, true), Power::Transmit);
        assert_eq!(range_b_power(Power::Transmit, false), Power::Standby);
        for dual_range in [false, true] {
            for radar in [Power::Standby, Power::Preparing, Power::Off] {
                assert_eq!(range_b_power(radar, dual_range), radar);
            }
        }
    }

    /// The status report holds the settings of both ranges, also when the
    /// radar runs one: range B has its own range, gain and sea clutter.
    #[test]
    fn the_status_report_has_a_block_for_each_range() {
        let a = Settings::of_hd_range(&HD_STATUS_REPORT, HD_RANGE_A_OFFSET).unwrap();
        let b = Settings::of_hd_range(&HD_STATUS_REPORT, HD_RANGE_B_OFFSET).unwrap();

        assert_eq!((a.range_id, a.auto_gain, a.gain), (7, 1, 65));
        assert_eq!((b.range_id, b.auto_gain, b.gain), (0, 1, 75));
        assert_eq!((a.auto_sea, a.sea), (3, 13));
        assert_eq!((b.auto_sea, b.sea), (0, 2));
        // What the radar has once reads the same through either
        assert_eq!(a.bearing_offset, b.bearing_offset);
        assert_eq!(a.interference_rejection, b.interference_rejection);
        assert!(!a.dual_range && !b.dual_range);

        let on = Settings::of_hd_range(&status_report(true), HD_RANGE_A_OFFSET).unwrap();
        assert!(on.dual_range);
    }

    /// An HD radar is not shown until its features report has told whether
    /// it has a second range. One that has is then forgotten, for its next
    /// beacon to find it as range A.
    #[tokio::test]
    async fn an_hd_radar_with_two_ranges_is_held_back_and_found_anew() {
        let mut receiver = located_hd(None).await;
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(receiver.common.info.ranges.is_empty(), "held back");
        assert!(!receiver.found_anew);
        let radars = receiver.radars.clone();
        let locator_woken =
            || tokio::time::timeout(std::time::Duration::ZERO, radars.locator_woken());
        assert!(locator_woken().await.is_err());

        receiver
            .process_report(&rd_features_report(RD418HD_FEATURES))
            .await
            .unwrap();
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(receiver.found_anew);
        // The locator stops listening once it has found a radar
        assert!(locator_woken().await.is_ok(), "to hear the next beacon");
        assert!(receiver.common.info.ranges.is_empty(), "never shown");
        assert!(!add_range_b(&mut receiver));
    }

    /// One with a single range is shown as soon as it has said so, under
    /// the key it always had.
    #[tokio::test]
    async fn an_hd_radar_with_a_single_range_is_shown_once_it_said_so() {
        let mut receiver = located_hd(None).await;
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(receiver.common.info.ranges.is_empty(), "held back");

        receiver
            .process_report(&rd_features_report(SINGLE_RANGE_HD_FEATURES))
            .await
            .unwrap();
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(!receiver.found_anew);
        assert!(!receiver.common.info.ranges.is_empty());
        assert_eq!(receiver.common.info.dual, None);
    }

    /// An HD radar that never sends its features is shown all the same, as
    /// a radar with a single range. Features that turn up after that do not
    /// change the radar under its clients.
    #[tokio::test]
    async fn an_hd_radar_without_a_features_report_is_shown_with_a_single_range() {
        use crate::brand::raymarine::report::MAX_STATUS_REPORTS_WITHOUT_FEATURES as MAX;

        let mut receiver = located_hd(None).await;
        for _ in 0..MAX {
            receiver
                .process_report(&status_report(false))
                .await
                .unwrap();
            assert!(receiver.common.info.ranges.is_empty(), "held back");
        }
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(!receiver.common.info.ranges.is_empty(), "shown anyway");

        receiver
            .process_report(&rd_features_report(RD418HD_FEATURES))
            .await
            .unwrap();
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(!receiver.found_anew);
        assert!(!add_range_b(&mut receiver));
    }

    /// Range A, found as such, is not held back: it is known to have two
    /// ranges. Range B is added beside it when it is shown: same antenna, a
    /// "B" to its key and its name.
    #[tokio::test]
    async fn range_a_of_a_dual_range_radar_gets_a_range_b() {
        let mut receiver = located_hd(Some("A")).await;
        assert!(!add_range_b(&mut receiver), "not before its ranges");

        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(add_range_b(&mut receiver));
        assert!(!add_range_b(&mut receiver), "and only once");

        let a = &receiver.common.info;
        let b = &receiver.range_b.as_ref().unwrap().common.info;
        assert_eq!(
            (a.dual.as_deref(), b.dual.as_deref()),
            (Some("A"), Some("B"))
        );
        assert!(b.key().ends_with('B'));
        assert!(a.dual_range && b.dual_range);
        assert_eq!(b.ranges.len(), a.ranges.len());
        assert_eq!(b.controls.user_name(), "RD418HD 9137606 B");
        for per_range in [ControlId::Gain, ControlId::Sea, ControlId::Rain] {
            assert!(b.controls.get(&per_range).is_some(), "{per_range:?}");
        }
        for once in [
            ControlId::BearingAlignment,
            ControlId::InterferenceRejection,
        ] {
            assert!(a.controls.get(&once).is_some(), "{once:?}");
            assert!(b.controls.get(&once).is_none(), "{once:?}");
        }
    }

    /// A radar without the feature stays the one radar it is.
    #[tokio::test]
    async fn a_radar_with_a_single_range_gets_no_range_b() {
        let mut receiver = rd418hd().await;

        assert!(!add_range_b(&mut receiver));
        assert!(receiver.range_b.is_none());
        assert!(!receiver.common.info.dual_range);
    }

    /// Each range is given its own block of the status report, and range B
    /// the power that follows from the radar's and its dual range.
    #[tokio::test]
    async fn each_range_reads_its_own_block_of_the_status_report() {
        let mut receiver = dual_range_rd418hd().await;
        let value = |receiver: &RaymarineReportReceiver, b: bool, id: ControlId| {
            let common = match b {
                true => &receiver.range_b.as_ref().unwrap().common,
                false => &receiver.common,
            };
            common.info.controls.get(&id).and_then(|c| c.value)
        };
        let transmit = Some(Power::Transmit as i32 as f64);
        let standby = Some(Power::Standby as i32 as f64);

        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert_eq!(value(&receiver, false, ControlId::Gain), Some(65.));
        assert_eq!(value(&receiver, true, ControlId::Gain), Some(75.));
        assert_eq!(value(&receiver, false, ControlId::Range), Some(22224.));
        assert_eq!(value(&receiver, true, ControlId::Range), Some(231.));
        assert_eq!(value(&receiver, false, ControlId::Power), transmit);
        assert_eq!(value(&receiver, true, ControlId::Power), standby);
        assert!(!receiver.dual_range);

        receiver.process_report(&status_report(true)).await.unwrap();
        assert_eq!(value(&receiver, false, ControlId::Power), transmit);
        assert_eq!(value(&receiver, true, ControlId::Power), transmit);
        assert!(receiver.dual_range);
    }

    /// A request for the longest range on range B, and whether it is refused.
    async fn longest_range_b_is_refused(receiver: &RaymarineReportReceiver) -> bool {
        use crate::radar::settings::{ControlUpdate, ControlValue};

        let longest = receiver.common.info.ranges.len() - 1;
        let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel(1);
        let request = ControlUpdate {
            reply_tx,
            control_value: ControlValue::new(ControlId::Range, serde_json::json!(longest)),
        };
        let refused = receiver.refuse_range_request(true, &request).await;
        assert_eq!(
            reply_rx.try_recv().is_ok(),
            refused,
            "the client is told of a refusal"
        );
        refused
    }

    /// A radar that does not say its ranges are unrestricted keeps range B
    /// within range A while it runs both. An RD418HD says so, and may set
    /// each range as it likes.
    #[tokio::test]
    async fn only_a_radar_with_range_restrictions_keeps_range_b_within_range_a() {
        const NO_RESTRICTIONS: u32 = 0x800;
        assert_ne!(RD418HD_FEATURES & NO_RESTRICTIONS, 0);

        let mut restricted = shown_hd(Some("A"), RD418HD_FEATURES & !NO_RESTRICTIONS).await;
        assert!(add_range_b(&mut restricted));
        assert!(
            !longest_range_b_is_refused(&restricted).await,
            "single range: range B is not running"
        );
        restricted
            .process_report(&status_report(true))
            .await
            .unwrap();
        assert!(longest_range_b_is_refused(&restricted).await);

        let mut unrestricted = dual_range_rd418hd().await;
        unrestricted
            .process_report(&status_report(true))
            .await
            .unwrap();
        assert!(!longest_range_b_is_refused(&unrestricted).await);
    }

    /// In dual range the spokes of both ranges come in one stream, here one
    /// of each in turn. Each goes to its own range, at that range's distance.
    #[tokio::test]
    async fn spokes_go_to_the_range_their_flag_names() {
        let mut receiver = dual_range_rd418hd().await;
        receiver.process_report(&status_report(true)).await.unwrap();
        let mut rx_a = receiver.common.info.message_tx.subscribe();
        let range_b = receiver.range_b.as_ref().unwrap();
        let mut rx_b = range_b.common.info.message_tx.subscribe();

        let spokes: Vec<(u32, u32)> = (0..400).map(|i| (i, 2 - i % 2)).collect();
        for frame in spokes.chunks(8) {
            receiver.process_report(&hd_frame(frame)).await.unwrap();
        }

        let (a, b) = (broadcast(&mut rx_a), broadcast(&mut rx_b));
        assert!(
            a.len() > 100 && b.len() > 100,
            "{} and {}",
            a.len(),
            b.len()
        );
        // Azimuth 0 is astern, so every angle is half a turn on
        assert!(a.iter().all(|(angle, _)| angle % 2 == 0), "long range");
        assert!(b.iter().all(|(angle, _)| angle % 2 == 1), "short range");
        assert!(a.iter().all(|&(_, range)| range == 2 * 22224));
        assert!(b.iter().all(|&(_, range)| range == 2 * 231));
    }

    /// The status report that lets range B be added tells its range too: a
    /// radar that runs two ranges already has its range B drawn at once.
    #[tokio::test]
    async fn range_b_has_its_range_from_the_report_that_let_it_be_added() {
        let mut receiver = located_hd(Some("A")).await;
        receiver
            .process_report(&rd_features_report(RD418HD_FEATURES))
            .await
            .unwrap();
        receiver.process_report(&status_report(true)).await.unwrap();
        assert!(add_range_b(&mut receiver));

        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(range_b.range_meters, 231);
        assert_eq!(
            range_b.common.info.controls.get_status(),
            Some(Power::Transmit)
        );
        let mut rx_b = range_b.common.info.message_tx.subscribe();
        let spokes: Vec<(u32, u32)> = (0..400).map(|i| (i, 1)).collect();
        for frame in spokes.chunks(8) {
            receiver.process_report(&hd_frame(frame)).await.unwrap();
        }
        let b = broadcast(&mut rx_b);
        assert!(b.len() > 100, "{}", b.len());
        assert!(b.iter().all(|&(_, range)| range == 2 * 231));
    }

    /// A range B whose range is not known takes no spokes: they would be
    /// drawn at no distance.
    #[tokio::test]
    async fn range_b_takes_no_spokes_while_its_range_is_not_known() {
        let mut receiver = dual_range_rd418hd().await;
        let range_b = receiver.range_b.as_mut().unwrap();
        range_b.range_meters = 0;
        let mut rx_b = range_b.common.info.message_tx.subscribe();
        let spokes: Vec<(u32, u32)> = (0..400).map(|i| (i, 1)).collect();

        for frame in spokes.chunks(8) {
            receiver.process_report(&hd_frame(frame)).await.unwrap();
        }
        assert!(broadcast(&mut rx_b).is_empty());

        receiver.process_report(&status_report(true)).await.unwrap();
        for frame in spokes.chunks(8) {
            receiver.process_report(&hd_frame(frame)).await.unwrap();
        }
        let b = broadcast(&mut rx_b);
        assert!(b.len() > 100, "{}", b.len());
    }

    /// A report with the id of a status report and another length is not
    /// one. It does not end the wait for the features report, after which
    /// a radar with two ranges would be shown with one for good.
    #[tokio::test]
    async fn a_malformed_status_report_does_not_end_the_wait_for_features() {
        let mut receiver = located_hd(None).await;
        let malformed = &status_report(false)[..HD_STATUS_REPORT_LENGTH - 4];
        for _ in 0..6 {
            receiver.process_report(malformed).await.unwrap();
        }
        assert!(!receiver.capabilities_settled);
        assert_ne!(receiver.state, super::ReceiverState::StatusRequestReceived);

        receiver
            .process_report(&rd_features_report(RD418HD_FEATURES))
            .await
            .unwrap();
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(receiver.found_anew);
    }

    /// `--transmit` has every radar in standby asked to transmit. Range B
    /// stands by whenever the radar runs a single range, and asking it to
    /// transmit would switch the radar to dual range, which nobody asked.
    #[tokio::test]
    async fn range_b_is_not_started_by_the_transmit_option() {
        let mut receiver = dual_range_rd418hd().await;
        let radars = receiver.radars.clone();
        radars.add(receiver.common.info.clone()).unwrap();
        let mut standby = status_report(false);
        standby[124] = 0;
        receiver.process_report(&standby).await.unwrap();
        let power = |common: &crate::radar::CommonRadar| common.info.controls.get_status();
        assert_eq!(power(&receiver.common), Some(Power::Standby));

        radars.request_transmit_all();
        assert!(receiver.common.control_update_rx.try_recv().is_ok());
        let range_b = receiver.range_b.as_mut().unwrap();
        assert!(range_b.common.control_update_rx.try_recv().is_err());

        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        let range_b = receiver.range_b.as_mut().unwrap();
        assert_eq!(power(&range_b.common), Some(Power::Standby));
        radars.request_transmit_all();
        assert!(range_b.common.control_update_rx.try_recv().is_err());
        assert!(receiver.common.control_update_rx.try_recv().is_err());
    }

    const DUAL_RANGE_ON: [u8; 8] = [0x03, 0x81, 0x01, 0x00, 1, 0, 0, 0];
    const DUAL_RANGE_OFF: [u8; 8] = [0x03, 0x81, 0x01, 0x00, 0, 0, 0, 0];
    const TRANSMIT: [u8; 8] = [0x01, 0x80, 0x01, 0x00, 1, 0, 0, 0];
    const STANDBY: [u8; 8] = [0x01, 0x80, 0x01, 0x00, 0, 0, 0, 0];

    /// The command that sets range B to the range with this index.
    fn range_b_command(index: usize) -> Vec<u8> {
        vec![0x01, 0x81, 0x01, 0x00, 0, 0, 0, 0, index as u8, 0, 0, 0]
    }

    /// An RD418HD with both ranges, with or without restrictions on them,
    /// commanded over a socket the test can read.
    async fn commanded_dual_range(restricted: bool) -> (RaymarineReportReceiver, UdpSocket) {
        let features = RD418HD_FEATURES & !((restricted as u32) << 11);
        let mut receiver = shown_hd(Some("A"), features).await;
        assert!(add_range_b(&mut receiver));
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        let radar = commanded(&mut receiver).await;
        (receiver, radar)
    }

    /// Have both ranges commanded over a socket the test can read.
    async fn commanded(receiver: &mut RaymarineReportReceiver) -> UdpSocket {
        use crate::brand::raymarine::command::Command;

        let radar = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        radar
            .set_read_timeout(Some(std::time::Duration::from_millis(100)))
            .unwrap();
        let commands = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        commands.connect(radar.local_addr().unwrap()).await.unwrap();
        let commands = std::sync::Arc::new(commands);

        let mut sender = Command::new(receiver.common.info.clone(), BaseModel::RD, true);
        sender.set_hd();
        sender.set_shared_socket(commands.clone());
        receiver.command_sender = Some(sender);
        let range_b = receiver.range_b.as_mut().unwrap();
        let mut sender = Command::new_range_b(range_b.common.info.clone(), true);
        sender.set_shared_socket(commands);
        range_b.command_sender = Some(sender);
        radar
    }

    /// Every command the radar was sent since this was last asked.
    fn commands_sent(radar: &UdpSocket) -> Vec<Vec<u8>> {
        let mut buf = [0u8; 64];
        std::iter::from_fn(|| radar.recv(&mut buf).ok().map(|len| buf[..len].to_vec())).collect()
    }

    /// Ask one of the two ranges for something. Returns whether the client
    /// was told of an error.
    async fn ask(
        receiver: &mut RaymarineReportReceiver,
        range_b: bool,
        id: ControlId,
        value: usize,
    ) -> bool {
        use crate::radar::settings::{ControlUpdate, ControlValue};

        let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel(1);
        let request = ControlUpdate {
            reply_tx,
            control_value: ControlValue::new(id, serde_json::json!(value)),
        };
        if range_b {
            receiver.process_range_b_request(request).await;
        } else {
            receiver.process_range_a_request(request).await;
        }
        reply_rx.try_recv().is_ok_and(|reply| reply.error.is_some())
    }

    const TRANSMIT_POWER: usize = Power::Transmit as usize;
    const STANDBY_POWER: usize = Power::Standby as usize;

    /// The index of the range that range A is reported to be set to.
    fn range_a_index(receiver: &RaymarineReportReceiver) -> usize {
        let ranges = &receiver.common.info.ranges;
        (0..ranges.len())
            .find(|&i| ranges.get_distance(i) as u32 == receiver.range_meters)
            .unwrap()
    }

    /// Starting range B is two commands. When the second fails, the first
    /// has still put the radar in dual range, which is then mayara's to end.
    #[tokio::test]
    async fn a_range_b_start_that_failed_halfway_is_still_ours_to_end() {
        let (mut receiver, radar) = commanded_dual_range(false).await;
        receiver
            .range_b
            .as_mut()
            .unwrap()
            .command_sender
            .as_mut()
            .unwrap()
            .fails_after = Some(1);

        assert!(ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        assert_eq!(commands_sent(&radar), [DUAL_RANGE_ON.to_vec()]);

        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert_eq!(
            commands_sent(&radar),
            [STANDBY.to_vec(), DUAL_RANGE_OFF.to_vec()]
        );
    }

    /// A range B stopped and started again before the radar has reported
    /// in between is a dual range mayara started, and ends with range A.
    #[tokio::test]
    async fn a_range_b_started_again_at_once_is_ours_to_end() {
        let (mut receiver, radar) = commanded_dual_range(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        receiver.process_report(&status_report(true)).await.unwrap();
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

    /// A status report from before the radar took the command still says
    /// dual range. It does not make a plotter's of what mayara ended.
    #[tokio::test]
    async fn an_old_report_of_dual_range_does_not_undo_a_stopped_range_b() {
        let (mut receiver, radar) = commanded_dual_range(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        receiver.process_report(&status_report(true)).await.unwrap();

        assert!(!ask(&mut receiver, true, ControlId::Power, STANDBY_POWER).await);
        receiver.process_report(&status_report(true)).await.unwrap();
        assert!(!receiver.dual_range, "asked for a single range just now");
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        commands_sent(&radar);
        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert_eq!(
            commands_sent(&radar),
            [STANDBY.to_vec(), DUAL_RANGE_OFF.to_vec()]
        );

        // A radar that keeps saying dual range is believed in the end
        for _ in 0..4 {
            receiver.process_report(&status_report(true)).await.unwrap();
        }
        assert!(receiver.dual_range);
    }

    /// The order of the two ranges is checked against what was asked of the
    /// radar, not only against what it last reported.
    #[tokio::test]
    async fn a_second_range_request_is_checked_against_the_first() {
        let (mut receiver, radar) = commanded_dual_range(true).await;
        receiver.process_report(&status_report(true)).await.unwrap();
        let a = range_a_index(&receiver);
        assert!(a >= 2, "range A is reported at index {a}");

        assert!(!ask(&mut receiver, true, ControlId::Range, a - 1).await);
        assert_eq!(commands_sent(&radar), [range_b_command(a - 1)]);
        assert!(
            ask(&mut receiver, false, ControlId::Range, a - 2).await,
            "below the range that range B was just asked for"
        );
        assert!(commands_sent(&radar).is_empty());

        // A report from before the radar took the command changes nothing
        receiver.process_report(&status_report(true)).await.unwrap();
        assert!(ask(&mut receiver, false, ControlId::Range, a - 2).await);

        // Nor do the reports that it took it: range B is there now
        let mut report = status_report(true);
        report[HD_RANGE_B_OFFSET] = (a - 1) as u8;
        for _ in 0..4 {
            receiver.process_report(&report).await.unwrap();
        }
        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(range_b.asked_range_meters, None, "the radar's word now");
        assert!(ask(&mut receiver, false, ControlId::Range, a - 2).await);
        assert!(commands_sent(&radar).is_empty());
    }

    /// Two requests for one range, the second back to where it was. A
    /// report from before them agrees with the second, and one from
    /// between them tells of the first: neither undoes the second.
    #[tokio::test]
    async fn a_report_from_between_two_range_requests_does_not_undo_the_second() {
        let (mut receiver, radar) = commanded_dual_range(true).await;
        receiver.process_report(&status_report(true)).await.unwrap();
        let a = range_a_index(&receiver);
        assert!(!ask(&mut receiver, false, ControlId::Range, a + 1).await);
        assert!(!ask(&mut receiver, false, ControlId::Range, a).await);
        commands_sent(&radar);

        receiver.process_report(&status_report(true)).await.unwrap();
        let mut between = status_report(true);
        between[HD_RANGE_A_OFFSET] = (a + 1) as u8;
        receiver.process_report(&between).await.unwrap();

        assert!(
            ask(&mut receiver, true, ControlId::Range, a + 1).await,
            "range A was last asked to be shorter than that"
        );
        assert!(commands_sent(&radar).is_empty());
    }

    /// A command can be lost. A radar that keeps reporting the range it had
    /// has the last word, for either range.
    #[tokio::test]
    async fn a_range_the_radar_never_took_is_given_up() {
        let (mut receiver, radar) = commanded_dual_range(true).await;
        receiver.process_report(&status_report(true)).await.unwrap();
        let a = range_a_index(&receiver);
        assert!(!ask(&mut receiver, true, ControlId::Range, a - 1).await);
        assert!(!ask(&mut receiver, false, ControlId::Range, a).await);
        assert!(receiver.asked_range_meters.is_some());
        commands_sent(&radar);

        for _ in 0..4 {
            receiver.process_report(&status_report(true)).await.unwrap();
        }

        assert_eq!(receiver.asked_range_meters, None);
        assert_eq!(receiver.range_b.as_ref().unwrap().asked_range_meters, None);
        assert!(!ask(&mut receiver, false, ControlId::Range, a - 2).await);
    }

    /// The two ranges are kept in order from the moment dual range is asked
    /// for, not from the radar's first report of it; also when the transmit
    /// command that follows did not go out.
    #[tokio::test]
    async fn the_ranges_are_kept_in_order_as_soon_as_range_b_is_started() {
        for transmit_fails in [false, true] {
            let (mut receiver, radar) = commanded_dual_range(true).await;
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

    /// A status report from before the radar took the command still says a
    /// single range. The dual range stays ours to end all the same.
    #[tokio::test]
    async fn an_old_report_of_a_single_range_does_not_disown_a_started_range_b() {
        let (mut receiver, radar) = commanded_dual_range(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(receiver.dual_range, "asked for dual range just now");
        let range_b = receiver.range_b.as_ref().unwrap();
        assert_eq!(
            range_b.common.info.controls.get_status(),
            Some(Power::Transmit),
            "and shown so"
        );
        commands_sent(&radar);

        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert_eq!(
            commands_sent(&radar),
            [STANDBY.to_vec(), DUAL_RANGE_OFF.to_vec()]
        );
    }

    /// A radar that never went to dual range is believed in the end, and
    /// there is then no dual range of ours left to end.
    #[tokio::test]
    async fn a_dual_range_the_radar_never_took_is_given_up() {
        let (mut receiver, radar) = commanded_dual_range(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        for _ in 0..4 {
            receiver
                .process_report(&status_report(false))
                .await
                .unwrap();
        }
        assert!(!receiver.dual_range);
        commands_sent(&radar);

        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert_eq!(commands_sent(&radar), [STANDBY.to_vec()]);
    }

    /// A status report that comes before the features report is held back,
    /// and leaves range A without a distance. A radar that is shown already,
    /// with the ranges saved for it, does not get its spokes drawn at none.
    #[tokio::test]
    async fn range_a_takes_no_spokes_until_its_range_is_known() {
        let mut receiver = located_hd(None).await;
        let saved = rd418hd().await.common.info.ranges.clone();
        receiver.set_ranges(saved);
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert_eq!(receiver.range_meters, 0, "held back");
        let mut rx = receiver.common.info.message_tx.subscribe();
        let spokes: Vec<(u32, u32)> = (0..400).map(|i| (i, 0)).collect();

        for frame in spokes.chunks(8) {
            receiver.process_report(&hd_frame(frame)).await.unwrap();
        }
        assert!(broadcast(&mut rx).is_empty());

        receiver
            .process_report(&rd_features_report(SINGLE_RANGE_HD_FEATURES))
            .await
            .unwrap();
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        for frame in spokes.chunks(8) {
            receiver.process_report(&hd_frame(frame)).await.unwrap();
        }
        let a = broadcast(&mut rx);
        assert!(a.len() > 100, "{}", a.len());
        assert!(a.iter().all(|&(_, range)| range == 2 * 22224));
    }

    /// Range B is brought within range A when it starts, also when its
    /// longer range was asked for a moment ago and not reported yet.
    #[tokio::test]
    async fn starting_range_b_brings_the_range_just_asked_for_within_range_a() {
        let (mut receiver, radar) = commanded_dual_range(true).await;
        let a = range_a_index(&receiver);
        let longest = receiver.common.info.ranges.len() - 1;
        assert!(longest > a);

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
    }

    /// A radar whose range B is longer than its range A when it is found
    /// has that known from the report that lets range B be added, so that
    /// a range B started before the next report is brought within range A.
    #[tokio::test]
    async fn a_range_b_started_before_its_second_report_is_brought_within_range_a() {
        let mut receiver = located_hd(Some("A")).await;
        receiver
            .process_report(&rd_features_report(RD418HD_FEATURES & !0x800))
            .await
            .unwrap();
        let mut report = status_report(false);
        let longest = report[HD_RANGE_A_OFFSET] + 1;
        report[HD_RANGE_B_OFFSET] = longest;
        receiver.process_report(&report).await.unwrap();
        assert!(add_range_b(&mut receiver));
        let radar = commanded(&mut receiver).await;
        let a = range_a_index(&receiver);
        assert_eq!(a + 1, longest as usize);

        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);

        assert_eq!(
            commands_sent(&radar),
            [
                range_b_command(a),
                DUAL_RANGE_ON.to_vec(),
                TRANSMIT.to_vec()
            ]
        );
    }

    /// The command that ends our dual range when range A stops can fail to
    /// go out. It is sent on a later status report, once.
    #[tokio::test]
    async fn a_dual_range_that_could_not_be_ended_is_ended_later() {
        let (mut receiver, radar) = commanded_dual_range(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        receiver.process_report(&status_report(true)).await.unwrap();
        commands_sent(&radar);

        receiver.command_sender.as_mut().unwrap().fails_after = Some(1);
        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        assert_eq!(commands_sent(&radar), [STANDBY.to_vec()]);
        receiver.process_report(&status_report(true)).await.unwrap();
        assert!(commands_sent(&radar).is_empty(), "still failing");

        receiver.command_sender.as_mut().unwrap().fails_after = None;
        receiver.process_report(&status_report(true)).await.unwrap();
        assert_eq!(commands_sent(&radar), [DUAL_RANGE_OFF.to_vec()]);
        receiver.process_report(&status_report(true)).await.unwrap();
        assert!(commands_sent(&radar).is_empty(), "sent once");
    }

    /// A client that starts range B again wants the dual range after all,
    /// and a dual range that is ours is not ended just for being ours.
    #[tokio::test]
    async fn a_dual_range_that_could_not_be_ended_stays_when_range_b_is_started_again() {
        let (mut receiver, radar) = commanded_dual_range(false).await;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        receiver.process_report(&status_report(true)).await.unwrap();
        assert!(commands_sent(&radar).len() == 2, "ours, and nothing owed");

        receiver.command_sender.as_mut().unwrap().fails_after = Some(1);
        assert!(!ask(&mut receiver, false, ControlId::Power, STANDBY_POWER).await);
        receiver.command_sender.as_mut().unwrap().fails_after = None;
        assert!(!ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);
        commands_sent(&radar);

        receiver.process_report(&status_report(true)).await.unwrap();
        assert!(commands_sent(&radar).is_empty());
    }

    /// The ranges saved for a radar are known before it has said a word.
    /// Range B is not added on those alone: where the two ranges are set is
    /// in the status report, and a request for range B is judged by that.
    #[tokio::test]
    async fn range_b_waits_for_a_status_report() {
        let saved = rd418hd().await.common.info.ranges.clone();
        let mut receiver = located_hd(Some("A")).await;
        receiver.set_ranges(saved);
        assert!(!add_range_b(&mut receiver));

        receiver
            .process_report(&rd_features_report(RD418HD_FEATURES))
            .await
            .unwrap();
        receiver
            .process_report(&status_report(false))
            .await
            .unwrap();
        assert!(add_range_b(&mut receiver));
        assert_eq!(receiver.range_b.as_ref().unwrap().range_meters, 231);
    }

    /// When range B cannot be brought within range A, it is not started:
    /// the radar is not asked for two ranges it may not combine.
    #[tokio::test]
    async fn range_b_does_not_start_when_its_range_cannot_be_brought_within_range_a() {
        let (mut receiver, radar) = commanded_dual_range(true).await;
        let longest = receiver.common.info.ranges.len() - 1;
        assert!(!ask(&mut receiver, true, ControlId::Range, longest).await);
        commands_sent(&radar);
        let range_b = receiver.range_b.as_mut().unwrap();
        range_b.command_sender.as_mut().unwrap().fails_after = Some(0);

        assert!(ask(&mut receiver, true, ControlId::Power, TRANSMIT_POWER).await);

        assert!(commands_sent(&radar).is_empty());
        assert!(!receiver.dual_range_is_ours);
    }

    /// A radar with a single range flags every spoke 0, and gets them all.
    /// A spoke of a second range it is not known to have is not drawn in
    /// the picture of the first.
    #[tokio::test]
    async fn a_single_range_takes_the_spokes_flagged_for_it_alone() {
        let mut receiver = rd418hd().await;
        let mut rx = receiver.common.info.message_tx.subscribe();

        let spokes: Vec<(u32, u32)> = (0..400).map(|i| (i, (i % 4 == 3) as u32)).collect();
        for frame in spokes.chunks(8) {
            receiver.process_report(&hd_frame(frame)).await.unwrap();
        }

        let spokes = broadcast(&mut rx);
        assert!(spokes.len() > 100, "{}", spokes.len());
        assert!(spokes.iter().all(|(angle, _)| angle % 4 != 3));
    }
}
