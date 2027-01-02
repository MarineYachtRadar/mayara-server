//! Koden RADARpc radar protocol — wire-level constants.
//!
//! The protocol is shared by all Koden Ethernet control boxes: MDS-5R,
//! MDS-6R, and MDS-11R.
//!
//! ## Transport
//!
//! All communication uses **UDP port 10001** — discovery, control, keep-alive,
//! and spoke image data share the same port.
//!
//! ## Packet framing
//!
//! Three packet types, distinguished by the first byte:
//!
//! - `&` (0x26) — control commands and responses (warmup, power, error)
//! - `#` (0x23) — status/setting responses
//! - `{{{{` (4 × 0x7B) — image data (spoke frames)
//!
//! Control and status packets are terminated by `\r` (0x0D).

#![allow(dead_code)]

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use crate::radar::NM_F64;
use crate::radar::settings::SharedControls;

// =============================================================================
// Spoke geometry
// =============================================================================

/// Spokes per revolution. An MDS-51R sends 2048 (header word at 0x28); the
/// header's own count is mapped onto this one.
/// The most spokes a turn: the radar sends 2048 or 4096, as its image
/// resolution is set. With 2048 each spoke is drawn twice.
pub(crate) const SPOKES: usize = 4096;

/// Maximum spoke length in pixels. Koden sends 240, 480, or 960
/// samples per spoke depending on range; spokes are passed at their
/// native resolution without stretching.
pub(crate) const SPOKE_LEN: usize = 960;

/// Echo intensity levels. Samples are 4-bit, two to a byte, but only 0–7
/// occur: an MDS-51R at full gain against the lab's walls sent millions of
/// 7s and nothing higher.
pub(crate) const PIXEL_VALUES: u8 = 8;

// =============================================================================
// Network
// =============================================================================

/// UDP port for all Koden radar communication.
pub(crate) const RADAR_PORT: u16 = 10001;

/// Broadcast address for radar discovery.
/// We listen on 0.0.0.0:10001 and broadcast to 255.255.255.255:10001.
pub(crate) const BEACON_ADDRESS: SocketAddr = SocketAddr::V4(BROADCAST_ADDRESS);

/// [`BEACON_ADDRESS`] as the IPv4 address a listen socket is created for.
pub(crate) const BROADCAST_ADDRESS: SocketAddrV4 =
    SocketAddrV4::new(Ipv4Addr::BROADCAST, RADAR_PORT);

// =============================================================================
// Timing
// =============================================================================

/// Keep-alive interval in seconds.
pub(crate) const KEEPALIVE_INTERVAL_SECS: u64 = 10;

/// Radar is declared lost after this many seconds of silence.
pub(crate) const RADAR_LOST_TIMEOUT_SECS: u64 = 15;

// =============================================================================
// Packet start/end markers
// =============================================================================

pub(crate) const CONTROL_PREFIX: u8 = b'&'; // 0x26
pub(crate) const STATUS_PREFIX: u8 = b'#'; // 0x23
/// Prefix Coastal Explorer gives Gain, Gain Mode, STC, STC Mode, Tuning Mode
/// and Coarse Tuning in place of `&`. An MDS-51R ignores those with `&`.
pub(crate) const DOLLAR_PREFIX: u8 = b'$'; // 0x24
pub(crate) const IMAGE_MARKER: [u8; 4] = *b"{{{{";
pub(crate) const PACKET_END: u8 = b'\r'; // 0x0D

// =============================================================================
// Boolean values on the wire
// =============================================================================

pub(crate) const WIRE_FALSE: u8 = 0x00;
pub(crate) const WIRE_TRUE: u8 = 0x11;
pub(crate) const WIRE_AUTO: u8 = 0x22;

// =============================================================================
// Control response types (byte 1 of `&` packets)
// =============================================================================

pub(crate) const RESP_WARMUP: u8 = b'a';
pub(crate) const RESP_ERROR: u8 = b'e';
pub(crate) const RESP_POWER: u8 = b'p';

/// Length of an `&a` packet: prefix, `a`, the time left, end.
pub(crate) const RESP_WARMUP_LENGTH: usize = 4;

/// Warmup-complete sentinel (byte 2 of `&a` packet).
pub(crate) const WARMUP_COMPLETE: u8 = 0x11;

// =============================================================================
// Status command IDs (byte 1 of `#` packets, sent TO and FROM radar)
// =============================================================================

pub(crate) const CMD_HEADING_LINE: u8 = 0x30;
pub(crate) const CMD_TUNING_MODE: u8 = 0x41;
pub(crate) const CMD_TRIGGER_DELAY: u8 = 0x44;
pub(crate) const CMD_TARGET_EXPANSION: u8 = 0x45;
pub(crate) const CMD_FTC: u8 = 0x46;
pub(crate) const CMD_GAIN: u8 = 0x47;
pub(crate) const CMD_INTERFERENCE_REJECTION: u8 = 0x49;
pub(crate) const CMD_MODEL_INFO: u8 = 0x4E;
pub(crate) const CMD_STC: u8 = 0x53;
pub(crate) const CMD_COARSE_TUNING: u8 = 0x55;
pub(crate) const CMD_TUNING_METER: u8 = 0x63;
pub(crate) const CMD_WRITE_IP: u8 = 0x64;
pub(crate) const CMD_SYSTEM_ERROR: u8 = 0x65;
pub(crate) const CMD_AUTO_GAIN_MODE: u8 = 0x67;
pub(crate) const CMD_TRANSFER_MODE: u8 = 0x69;
pub(crate) const CMD_MODEL_CODE: u8 = 0x72;
pub(crate) const CMD_TRANSMISSION_MODE: u8 = 0x74;

// =============================================================================
// Model code → model name mapping
// =============================================================================

/// Map a model code byte (from CMD_MODEL_CODE response) to a model name.
///
/// Map a model code byte to a human-readable model name.
pub(crate) fn model_name(code: u8) -> &'static str {
    match code {
        0 => "MDS-50R 2kW Dome",
        1 => "MDS-51R 4kW Dome",
        2 => "MDS-52R 4kW Open Array",
        3 => "MDS-61R 6kW Open Array",
        4 => "MDS-62R 12kW Open Array",
        5 => "MDS-63R 25kW Open Array",
        6 => "MDS-1R/8R 2kW Dome",
        10 => "MDS-10R 4kW Open Array",
        14 => "MDS-9R 4kW Dome",
        15 => "MDS-5R Interface",
        _ => "Unknown",
    }
}
pub(crate) const CMD_AUTO_STC_MODE: u8 = 0x80;
pub(crate) const CMD_AUTO_GAIN_PRESET: u8 = 0x81;
pub(crate) const CMD_MANUAL_GAIN_PRESET: u8 = 0x82;
pub(crate) const CMD_AUTO_STC_PRESET: u8 = 0x83;
pub(crate) const CMD_MANUAL_STC_PRESET: u8 = 0x84;
pub(crate) const CMD_AUTO_TUNE_PRESET: u8 = 0x85;
/// Fine tuning, 0-15: `& 0x86`, as Coastal Explorer sends it. (`& 0x54`
/// changed nothing on an MDS-51R.)
pub(crate) const CMD_FINE_TUNING: u8 = 0x86;
pub(crate) const CMD_HARBOR_STC_PRESET: u8 = 0x87;
pub(crate) const CMD_STC_CURVE_PRESET: u8 = 0x88;
pub(crate) const CMD_INFO_BLOCK: u8 = 0x9A;
/// Image resolution, an index into [`RESOLUTIONS`]: `& 0xAD n`, as
/// Expedition sends it before transmitting. An MDS-51R takes it only from
/// standby.
pub(crate) const CMD_RESOLUTION: u8 = 0xAD;
pub(crate) const CMD_BLANKING_SECTOR: u8 = 0x9C;
pub(crate) const CMD_PULSE_LENGTH: u8 = 0xA4;
pub(crate) const CMD_ANTENNA_SPEED: u8 = 0xA5;
pub(crate) const CMD_MAC_ADDRESS: u8 = 0xA7;
pub(crate) const CMD_SET_IP: u8 = 0xA8;
pub(crate) const CMD_RECEIVED_IP: u8 = 0xA9;
pub(crate) const CMD_PARK_ANGLE: u8 = 0xAA;
pub(crate) const CMD_KEEPALIVE_ACK: u8 = 0xAB;
pub(crate) const CMD_DEMO_MODE: u8 = 0xAC;
pub(crate) const CMD_TRANSFER_SIZE: u8 = 0xAD;
pub(crate) const CMD_BROADCAST_SETTING: u8 = 0xFF;

// =============================================================================
// Startup packet sequence
// =============================================================================

/// Information request sent after radar responds to discovery.
/// Five 4-byte sub-commands packed into one 20-byte send.
pub(crate) const STARTUP_REQUEST: [u8; 20] = [
    0x26, 0xFF, 0x11, 0x0D, // Broadcast setting = 0x11
    0x26, 0x9A, 0x11, 0x0D, // Request info block
    0x26, 0xA7, 0x11, 0x0D, // Request MAC address
    0x24, 0x4E, 0x11, 0x0D, // Request model/serial info
    0x26, 0x72, 0xFF, 0x0D, // Request model code
];

/// Standalone MAC address request. The radar answers with a `0xA7`
/// status packet carrying its own MAC, on the same port discovery runs
/// on — so the locator can ask for a radar's identity before it decides
/// what to call it, rather than waiting for the report receiver's
/// [`STARTUP_REQUEST`].
pub(crate) const MAC_ADDRESS_REQUEST: [u8; 4] = [0x26, CMD_MAC_ADDRESS, 0x11, 0x0D];

/// Keep-alive packet (4 bytes), every [`KEEPALIVE_INTERVAL_SECS`]: `&` 0xAB
/// 0x11, as Coastal Explorer sends it (`uStack_4 = 0xd11ab26` in its "Send
/// keep alive" path). The radar answers with a [`CMD_KEEPALIVE_ACK`] status.
pub(crate) const KEEPALIVE_PACKET: [u8; 4] = [0x26, CMD_KEEPALIVE_ACK, 0x11, 0x0D];

// =============================================================================
// Image header offsets (from start of `{{{{` packet)
// =============================================================================

pub(crate) const IMG_TRANSFER_TYPE: usize = 0x0E;
pub(crate) const IMG_STATUS_CHANGED: usize = 0x0F;
pub(crate) const IMG_RANGE_INDEX: usize = 0x10;
pub(crate) const IMG_RANGE_INDEX_2: usize = 0x11;
// Settings an MDS-51R reports in every frame, seen to follow its commands
// within 10 ms. While it transmits it answers nothing else, so these are the
// only confirmation of a change.
/// Gain, 0-99 (`$ 0x47`).
pub(crate) const IMG_GAIN: usize = 0x15;
/// FTC (rain), 0-99 (`& 0x46`).
pub(crate) const IMG_FTC: usize = 0x18;
/// STC (sea) mode: 0 manual, 1 auto, 2 harbor (`$ 0x80` 0x00/0x11/0x22).
pub(crate) const IMG_STC_MODE: usize = 0x1A;
/// STC (sea), 0-99 (`$ 0x53`).
pub(crate) const IMG_STC: usize = 0x1B;
/// Pulse length, 0 short or 1 long (`& 0xA4`).
pub(crate) const IMG_PULSE_LENGTH: usize = 0x12;
/// Interference rejection, 0-3 (`& 0x49` 0x00-0x33).
pub(crate) const IMG_INTERFERENCE_REJECTION: usize = 0x1D;
/// Target expansion: 0 on, 1 off, as on the wire (`& 0x45` 0x00/0x11).
pub(crate) const IMG_TARGET_EXPANSION: usize = 0x1E;
// 0x22-0x23, little-endian, went from 1200 to 16 on manual coarse tune 1,
// but did not follow fine tune or auto tune: not read.
pub(crate) const IMG_NUM_SPOKES: usize = 0x25;
pub(crate) const IMG_SAMPLES_PER_SPOKE_LO: usize = 0x26;
pub(crate) const IMG_SAMPLES_PER_SPOKE_HI: usize = 0x27;
pub(crate) const IMG_TOTAL_SPOKES_LO: usize = 0x28;
pub(crate) const IMG_TOTAL_SPOKES_HI: usize = 0x29;
pub(crate) const IMG_START_ANGLE_LO: usize = 0x2A;
pub(crate) const IMG_START_ANGLE_HI: usize = 0x2B;
pub(crate) const IMG_SPOKE_DATA: usize = 0x2C;

/// Offset of spoke data for 'R' (rotated) transfer type.
pub(crate) const IMG_SPOKE_DATA_ROTATED: usize = 0xA8;

/// Transfer type values.
pub(crate) const TRANSFER_NORMAL: u8 = 2;
pub(crate) const TRANSFER_ROTATED: u8 = 0x52; // 'R'

/// Minimum image packet size (header only, no spoke data).
pub(crate) const IMG_MIN_SIZE: usize = 0x2C;

// =============================================================================
// Range table
// =============================================================================

/// Range table: index → nautical miles.
/// 20 entries mapping range index to nautical miles.
pub(crate) const RANGE_TABLE_NM: [f64; 20] = [
    0.125, 0.25, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0, 12.0, 16.0, 24.0, 32.0, 36.0, 48.0,
    64.0, 72.0, 96.0,
];

/// The automatic sea (STC) modes, as Sea State lists them. Manual is Sea
/// with its Auto off.
pub(crate) const SEA_STATES: &[&str] = &["Auto", "Harbor"];

/// STC mode on the wire (`$ 0x80`) for Sea State index `state`.
pub(crate) fn stc_mode_wire(state: i32) -> u8 {
    if state == 1 { 0x22 } else { 0x11 }
}

/// Sea's auto and Sea State's index from an STC mode, given as the radar
/// reports it: 0, 1, 2 in the image header or 0x00, 0x11, 0x22 in a status.
/// `None` for a value it is not seen to use.
pub(crate) fn sea_from_stc_mode(mode: u8) -> Option<(bool, Option<f64>)> {
    match mode {
        0x00 => Some((false, None)),
        0x01 | 0x11 => Some((true, Some(0.))),
        0x02 | 0x22 => Some((true, Some(1.))),
        _ => None,
    }
}

/// Highest gain, STC and FTC level on the wire.
pub(crate) const MAX_LEVEL: f64 = 99.0;

/// The ranges a model has, in metres, rounded down: the radar takes the
/// next range at or above what it is sent, so 1/8 NM sent as 232 m (231.5
/// rounded) gave 1/4 NM. An MDS-51R (model code 1) stopped at index 15,
/// 36 NM: 48 NM left it there. Others keep the whole table until seen.
pub(crate) fn range_table_meters(model_code: u8) -> Vec<i32> {
    let max_nm = match model_code {
        1 => 36.0,
        _ => f64::INFINITY,
    };
    RANGE_TABLE_NM
        .iter()
        .filter(|nm| **nm <= max_nm)
        .map(|nm| (nm * NM_F64).floor() as i32)
        .collect()
}

/// Range command (5 bytes): `& 0x20|(m >> 16) (m >> 8) m \r`, `m` the range
/// in metres, 18 bits, as Coastal Explorer's "Send Range" builds it. An
/// MDS-51R takes the next range in its table at or above `m` (1500 m gave
/// index 4, 1 NM) and echoes the command as its 0x20 status.
pub(crate) fn range_packet(meters: u32) -> [u8; 5] {
    let m = meters.min(0x3FFFF);
    [
        CONTROL_PREFIX,
        0x20 | (m >> 16) as u8,
        (m >> 8) as u8,
        m as u8,
        PACKET_END,
    ]
}

/// Convert a range index to meters.
pub(crate) fn range_index_to_meters(index: u8) -> f64 {
    let idx = index as usize;
    if idx < RANGE_TABLE_NM.len() {
        RANGE_TABLE_NM[idx] * NM_F64
    } else {
        // Fallback for unknown indices
        RANGE_TABLE_NM[RANGE_TABLE_NM.len() - 1] * NM_F64
    }
}

// =============================================================================
// Spoke sample count mapping
// =============================================================================

/// Bytes a spoke takes in an image frame: its samples are 4-bit, two to a
/// byte, low nibble first, so half the wire samples_per_spoke. An MDS-51R
/// frame of 8 spokes at 0x100 samples is 0x2C + 8 * 128 bytes.
pub(crate) fn spoke_stride(wire_samples: u16) -> usize {
    wire_samples as usize / 2
}

/// The image resolutions, samples per spoke × spokes a turn, in the order
/// of their `& 0xAD` index.
pub(crate) const RESOLUTIONS: &[&str] = &[
    "256 × 2048",
    "256 × 4096",
    "512 × 2048",
    "512 × 4096",
    "1024 × 2048 (outer third blank)",
    "1024 × 4096 (outer third blank)",
];
/// 512 × 4096: on an MDS-51R clean on every range, and sharper than 256.
pub(crate) const DEFAULT_RESOLUTION: u8 = 3;

/// The [`RESOLUTIONS`] index of an image's geometry.
pub(crate) fn resolution_index(samples: u16, spokes: u16) -> Option<u8> {
    let s = match samples {
        256 => 0,
        512 => 2,
        1024 => 4,
        _ => return None,
    };
    match spokes {
        2048 => Some(s),
        4096 => Some(s + 1),
        _ => None,
    }
}

/// How many of a spoke's samples carry echoes. At 1024 samples an MDS-51R
/// filled only the first 682 (2/3), on 1.5 and 2 NM alike, and repeated a
/// stale buffer beyond, which showed as rings in the outer quarter.
pub(crate) fn echo_samples(wire_samples: u16) -> usize {
    match wire_samples {
        0x400 => 682,
        n => actual_spoke_pixels(n) as usize,
    }
}

/// Map the wire samples_per_spoke to the actual pixel count.
pub(crate) fn actual_spoke_pixels(wire_samples: u16) -> u16 {
    match wire_samples {
        0x100 => 0xF0,  // 256 → 240
        0x200 => 0x1E0, // 512 → 480
        0x400 => 0x3C0, // 1024 → 960
        _ => 0,
    }
}

/// The steps in a turn of the angles the radar is sent and reports.
pub(crate) const WIRE_TURN: u16 = 1024;

pub(crate) const KODEN_ANGLE_SCALE: f64 = WIRE_TURN as f64 / 360.0;

/// Koden wire angle (0–1023) to radians (0–2π).
pub(crate) fn koden_angle_to_radians(angle: u16) -> f64 {
    (angle as f64) * std::f64::consts::TAU / 1024.0
}

/// The unit's identity from its model info reply (`# 0x4E`), as Coastal
/// Explorer decodes it: ROM version letter, software version (high nibble of
/// byte 3) and a 20-bit serial number (low nibble of byte 3, bytes 4-5).
/// An MDS-51R sent `23 4E 43 00 03 36 0D`: ROM C, software 0, serial 822,
/// which Coastal Explorer shows as "C000-822".
pub(crate) fn model_info(data: &[u8]) -> Option<(char, u8, u32)> {
    if data.len() < 6 {
        return None;
    }
    let serial = ((data[3] & 0x0F) as u32) << 16 | (data[4] as u32) << 8 | data[5] as u32;
    Some((data[2] as char, data[3] >> 4, serial))
}

/// Degrees, any range, to Koden wire angle (0–1023).
pub(crate) fn degrees_to_koden_angle(deg: f64) -> u16 {
    ((deg.rem_euclid(360.0) * KODEN_ANGLE_SCALE).round() as u16) % 1024
}

/// The bearing alignment as a wire angle (0–1023).
pub(crate) fn wire_alignment(controls: &SharedControls) -> u16 {
    degrees_to_koden_angle(controls.mayara_bearing_alignment().unwrap_or(0.))
}

/// The bearing alignment in spokes, within one turn.
pub(crate) fn spoke_alignment(controls: &SharedControls) -> u16 {
    let degrees = controls.mayara_bearing_alignment().unwrap_or(0.);
    (degrees * SPOKES as f64 / 360.)
        .round()
        .rem_euclid(SPOKES as f64) as u16
}

/// Radians to Koden wire angle (0–1023, unsigned).
/// Accepts any input range; the result is normalized to 0–1023.
pub(crate) fn radians_to_koden_angle(rad: f64) -> u16 {
    let normalized = rad.rem_euclid(std::f64::consts::TAU);
    (normalized * 1024.0 / std::f64::consts::TAU).round() as u16 % 1024
}
