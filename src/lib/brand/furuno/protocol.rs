//! Furuno NavNet radar protocol — wire-level constants.
//!
//! Opcodes, multicast addresses, ports, packet structures, wire index tables,
//! and frame header bitmasks for the Furuno NavNet radar family.
//!
//! Supported models: DRS4W, DRS4D-NXT, DRS6A-NXT, DRS12A-NXT, DRS25A-NXT,
//! DRS, DRS4DL, DRS6A X-Class, FAR-21x7, FAR-14x7, FAR-14x6, FAR-15x3,
//! FAR-3000.
//!
//! ## Terminology
//!
//! - **Wire index**: Firmware range slot number sent in the `$S62` Range
//!   command. Non-sequential — see [`WIRE_INDEX_TABLE`].
//! - **Wire unit**: Distance unit on the wire: 0 = NM, 1 = km.
//! - **Command mode**: The single ASCII character following `$` in every
//!   command: S (Set), R (Request), N (New/notification).
//! - **Command ID**: Two hex-digit opcode after the mode character, e.g.
//!   `$S63` = Set Gain.
//! - **IMO echo format**: Spoke data encoding used by all models. Three
//!   compression modes (1–3) plus raw (mode 0).
//! - **Scale**: Number of spoke samples that map to the display range
//!   (header bytes 14–15). Samples beyond scale are outside the display range.

#![allow(dead_code)]

use deku::{DekuRead, DekuWrite};
use enum_primitive_derive::Primitive;
use std::fmt::{self, Display};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::LazyLock;
use std::time::Duration;

use crate::radar::{
    FRAC_NM_2, FRAC_NM_4, FRAC_NM_8, FRAC_NM_16, KILOYARD_F64, NM, NM_F64, STATUTE_MILE_F64,
};
use crate::util::encode;

// =============================================================================
// Spoke geometry
// =============================================================================

/// Total number of spokes per revolution (13-bit angle, 0–8191).
pub(crate) const SPOKES: usize = 8192;

/// Maximum spoke length in pixels delivered to the GUI.
///
/// Must be at least as large as any radar's native `sweep_len` (DRS4D-NXT
/// reports 884). Shorter native spokes are stretched to this size by
/// `stretch_spoke` so the inner/outer scale stays consistent. 1024 is a
/// round upper bound that accommodates all known Furuno models.
pub(crate) const SPOKE_LEN: usize = 1024;

/// Number of echo intensity levels in the palette.
///
/// Encoding 3 uses 8-bit values with the two LSBs as a marker field, so the
/// maximum literal value is 0xFC = 252. Raw echo bytes pass straight through
/// to the palette — no shift, no gain. The `default_legend()` function may
/// cap the effective palette size if reserved slots (ARPA, Doppler, history)
/// would push the total beyond 255.
pub(crate) const PIXEL_VALUES: u8 = 252;

// =============================================================================
// Network — ports and addresses
// =============================================================================

/// Base port for all Furuno NavNet services.
pub(crate) const BASE_PORT: u16 = 10000;

/// UDP beacon discovery port (`BASE_PORT + 10`).
pub(crate) const BEACON_PORT: u16 = BASE_PORT + 10;

/// UDP spoke echo data port (`BASE_PORT + 24`).
pub(crate) const DATA_PORT: u16 = BASE_PORT + 24;

/// Broadcast address for beacon discovery.
pub(crate) const BEACON_ADDRESS: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 31, 255, 255)), BEACON_PORT);

/// Broadcast address for spoke echo data (used by DRS4W WiFi radar).
pub(crate) const DATA_BROADCAST_ADDRESS: SocketAddrV4 =
    SocketAddrV4::new(Ipv4Addr::new(172, 31, 255, 255), DATA_PORT);

/// Broadcast address a NavNet display relays the vessel's heading to
/// (`BASE_PORT + 36`).
pub(crate) const HEADING_ADDRESS: SocketAddrV4 =
    SocketAddrV4::new(Ipv4Addr::new(172, 31, 255, 255), BASE_PORT + 36);

/// Broadcast address a NavNet display relays its sensors' NMEA sentences to
/// (`BASE_PORT + 21`).
pub(crate) const NMEA_ADDRESS: SocketAddrV4 =
    SocketAddrV4::new(Ipv4Addr::new(172, 31, 255, 255), BASE_PORT + 21);

/// Length of the header before the sentences sent to [`NMEA_ADDRESS`].
pub(crate) const SENSOR_HEADER_LENGTH: usize = 8;

/// Multicast address for spoke echo data (used by wired DRS/NXT/FAR models).
pub(crate) const SPOKE_DATA_MULTICAST_ADDRESS: SocketAddrV4 =
    SocketAddrV4::new(Ipv4Addr::new(239, 255, 0, 2), DATA_PORT);

// =============================================================================
// Discovery and beacon packets
// =============================================================================

/// Every discovery packet, in either direction, opens with these eight bytes.
/// The length that follows shortly after counts what comes after them.
const OUTER_HEADER: [u8; 8] = [0x1, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x0];

/// Four bytes between the length and the body of a discovery packet. What
/// they mean is not known; a radar sends these, so mayara sends them back.
pub(crate) const BEACON_REPORT_FILLER: [u8; 4] = [0x1, 0x0, 0x0, 0x0];

/// Asks the radars on the link for a report. The two requests mayara sends
/// differ only in which report they ask for.
#[derive(DekuWrite, Debug, Copy, Clone)]
#[deku(endian = "big", magic = b"\x01\x00\x00\x01\x00\x00\x00\x00")]
struct FurunoReportRequest {
    /// Which report to send back.
    report: u8,
    /// Counts everything after the outer header, as it does in a
    /// [`FurunoRadarReport`].
    #[deku(magic = b"\x01")]
    length: u16,
    _filler: [u8; 4],
}

impl FurunoReportRequest {
    const fn new(report: u8) -> Self {
        Self {
            report,
            length: REPORT_REQUEST_LENGTH,
            _filler: BEACON_REPORT_FILLER,
        }
    }
}

/// Asks for a beacon report, which names the radar.
const REPORT_REQUEST_BEACON: u8 = 0x1;

/// Asks for a model report, which carries the model, firmware and serial.
const REPORT_REQUEST_MODEL: u8 = 0x14;

/// What a request states as its length. Stated rather than derived -- once
/// the layout is a deku declaration, `size_of` is no longer the wire size --
/// and pinned by a test, as [`BEACON_REPORT_LENGTH_MIN`] is.
const REPORT_REQUEST_LENGTH: u16 = 8;

/// The trailer a DRS-4D NXT puts after the name in its beacon report. Its
/// meaning is not known and it differs by model, so mayara announces itself
/// with the one model it has been observed sending in full.
const ANNOUNCE_TRAILER: [u8; 8] = [0x1, 0x1, 0x0, 0x2, 0x0, 0x1, 0x0, 0x12];

/// Announces mayara to the radars on the link. It is a beacon report -- the
/// one a DRS-4D NXT sends, under mayara's own name -- so it is built from the
/// same declaration those reports are read back with.
pub(crate) static ANNOUNCE_MAYARA_PACKET: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let mut packet = encode(&FurunoRadarReport {
        _header: BEACON_REPORT_HEADER,
        length: BEACON_REPORT_LENGTH_MIN as u8,
        _filler2: BEACON_REPORT_FILLER,
        name: *b"MAYARA\0\0",
    });
    packet.extend_from_slice(&ANNOUNCE_TRAILER);
    packet
});

/// Asks every radar on the link to name itself.
pub(crate) static REQUEST_BEACON_PACKET: LazyLock<Vec<u8>> =
    LazyLock::new(|| encode(&FurunoReportRequest::new(REPORT_REQUEST_BEACON)));

/// Asks every radar on the link for its model, firmware and serial number.
pub(crate) static REQUEST_MODEL_PACKET: LazyLock<Vec<u8>> =
    LazyLock::new(|| encode(&FurunoReportRequest::new(REPORT_REQUEST_MODEL)));

/// Expected header bytes in the 32-byte beacon report (bytes 0–10).
pub(crate) const BEACON_REPORT_HEADER: [u8; 11] =
    [0x1, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x0, 0x0, 0x1, 0x0];

/// Minimum beacon report size: the part [`FurunoRadarReport`] describes.
/// Stated rather than derived -- once the layout is a deku declaration,
/// `size_of` is no longer the wire size -- and pinned by a test.
pub(crate) const BEACON_REPORT_LENGTH_MIN: usize = 24;

/// Fixed length of the 170-byte model report.
pub(crate) const MODEL_REPORT_LENGTH: usize = 170;

// =============================================================================
// Login protocol
// =============================================================================

/// TCP connect / read / write timeout for the COPYRIGHT login handshake.
pub(crate) const LOGIN_TIMEOUT: Duration = Duration::from_millis(500);

/// The login message sent via TCP to port 10010.
///
/// From `fnet.dll` function `login_via_copyright`: a client is let in to a
/// service by quoting Furuno's copyright line back at the radar.
#[derive(DekuWrite, Debug, Copy, Clone)]
#[deku(endian = "big", magic = b"\x08\x01")]
struct FurunoLoginMessage {
    /// The whole message, this header included.
    length: u16,
    _filler1: [u8; 4],
    /// Which of the services a Furuno device offers to log in to.
    service: u16,
    _filler2: [u8; 2],
    copyright: [u8; 44],
}

/// The radar service, as opposed to the others `fnet.dll` can ask for.
const LOGIN_SERVICE_RADAR: u16 = 1;

/// What the login message states as its length. Stated rather than derived,
/// and pinned by a test, as [`REPORT_REQUEST_LENGTH`] is.
const LOGIN_MESSAGE_LENGTH: u16 = 56;

pub(crate) static LOGIN_MESSAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    encode(&FurunoLoginMessage {
        length: LOGIN_MESSAGE_LENGTH,
        _filler1: [0x1, 0x0, 0x0, 0x0],
        service: LOGIN_SERVICE_RADAR,
        _filler2: [0x0, 0x0],
        copyright: *b"COPYRIGHT (C) 2001 FURUNO ELECTRIC CO.,LTD. ",
    })
});

/// Expected 8-byte reply header from the radar after sending [`LOGIN_MESSAGE`].
/// The 4 bytes following this header contain the big-endian port offset.
pub(crate) const LOGIN_EXPECTED_HEADER: [u8; 8] = [0x9, 0x1, 0x0, 0xc, 0x1, 0x0, 0x0, 0x0];

/// The keep-alive a radar and a chartplotter both send every 30 s on the
/// report connection. It carries no line ending, so it arrives ahead of the
/// next `$` report.
pub(crate) const KEEP_ALIVE: &str = "\0\0\0\u{8}\0\0\0\0";

// =============================================================================
// Wire-format report structures
// =============================================================================

// DRS-4D NXT
// [01, 00, 00, 01, 00, 00, 00, 00, 00, 01, 00, 18, 01, 00, 00, 00, 52, 44, 30, 30, 33, 32, 31, 32, 01, 01, 00, 02, 00, 01, 00, 12] len 32
// [ .   .   .   .   .   .   .   .   .   .   .   .   .   .   .   .   R   D   0   0   3   2   1   2   .   .   .   .   .   .   .   .]
//                                               ^__length           ^_name, always 8 long?
// FAR 2127
// [01, 00, 00, 01, 00, 00, 00, 00, 00, 01, 00, 1A, 01, 00, 00, 00, 52, 41, 44, 41, 52, 00, 00, 00, 01, 00, 00, 03, 00, 01, 00, 04, 00, 05] len 34
// [ .   .   .   .   .   .   .   .   .   .   .   .   .   .   .   .   R   A   D   A   R   .   .   .   .   .   .   .   .   .   .   .   .   .]
//
// TimeZero
// [01, 00, 00, 01, 00, 00, 00, 00, 00, 01, 00, 1C, 01, 00, 00, 00, 4D, 46, 30, 30, 33, 31, 35, 30, 01, 01, 00, 04, 00, 0B, 00, 15, 00, 14, 00, 16] len 36
// [ .   .   .   .   .   .   .   .   .   .   .   .   .   .   .   .   M   F   0   0   3   1   5   0   .   .   .   .   .   .   .   .   .   .   .   .]

/// The identifying head of a beacon report. The packets themselves run
/// longer than this -- 32 bytes on a DRS-4D NXT, 34 on a FAR-2127, 36 from
/// TimeZero -- and what follows differs by model, so only the part every
/// radar agrees on is declared. `length` counts everything after the 8-byte
/// outer header, which is what [`BEACON_REPORT_LENGTH_MIN`] is measured
/// against.
#[derive(DekuRead, DekuWrite, Debug, Copy, Clone)]
#[deku(endian = "little")]
pub(crate) struct FurunoRadarReport {
    pub _header: [u8; 11],
    pub length: u8,
    pub _filler2: [u8; 4],
    pub name: [u8; 8],
}

/// 170-byte model report — radar model name, firmware versions, serial number.
#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(endian = "little")]
pub(crate) struct FurunoRadarModelReport {
    pub _filler1: [u8; 18],
    /// MAC address of the device this report describes. Note "describes",
    /// not "sent by": an MFD relaying a radar's report carries the radar's
    /// MAC here, so this must be read from the payload and never taken
    /// from the Ethernet source address.
    ///
    /// The only per-unit-unique field present on every Furuno LAN device —
    /// NavNet 3D era DRS units report an all-zero `serial_no`.
    pub mac: [u8; 6],
    pub model: [u8; 32],
    pub _firmware_versions: [u8; 32],
    pub _firmware_version: [u8; 32],
    pub serial_no: [u8; 32],
    pub _filler2: [u8; 18],
}

// =============================================================================
// Radar model identification
// =============================================================================

/// All known Furuno radar models.
#[allow(clippy::upper_case_acronyms)]
// Furuno's product line names (DRS, FAR, NXT, …) are themselves all-caps; keeping them as Furuno publishes them
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::EnumIter)]
pub(crate) enum RadarModel {
    Unknown,
    FAR21x7,
    DRS,
    FAR14x7,
    DRS4DL,
    FAR3000,
    DRS2DNXT,
    DRS4DNXT,
    DRS6ANXT,
    DRS6AXCLASS,
    FAR15x3,
    FAR14x6,
    DRS4W,
    DRS12ANXT,
    DRS25ANXT,
}

impl Display for RadarModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s: &'static str = match self {
            RadarModel::Unknown => "Unknown",
            RadarModel::FAR21x7 => "FAR21x7",
            RadarModel::DRS => "DRS",
            RadarModel::FAR14x7 => "FAR14x7",
            RadarModel::DRS4DL => "DRS4DL",
            RadarModel::FAR3000 => "FAR3000",
            RadarModel::DRS2DNXT => "DRS2DNXT",
            RadarModel::DRS4DNXT => "DRS4DNXT",
            RadarModel::DRS6ANXT => "DRS6ANXT",
            RadarModel::DRS6AXCLASS => "DRS6AXCLASS",
            RadarModel::FAR15x3 => "FAR15x3",
            RadarModel::FAR14x6 => "FAR14x6",
            RadarModel::DRS4W => "DRS4W",
            RadarModel::DRS12ANXT => "DRS12ANXT",
            RadarModel::DRS25ANXT => "DRS25ANXT",
        };

        write!(f, "{}", s)
    }
}

impl RadarModel {
    /// Map a 7-digit firmware part number from the `$N96` Modules response to a
    /// [`RadarModel`]. Returns [`RadarModel::Unknown`] for unrecognized codes.
    ///
    /// Source: `Fec.Wrapper.SensorProperty.GetRadarSensorType` (TimeZero).
    pub(crate) fn from_part_number(part: &str) -> RadarModel {
        match part {
            "0359235" => RadarModel::DRS,
            "0359255" => RadarModel::FAR14x7,
            "0359204" => RadarModel::FAR21x7,
            "0359321" => RadarModel::FAR14x7,
            "0359338" => RadarModel::DRS4DL,
            "0359367" => RadarModel::DRS4DL,
            "0359281" => RadarModel::FAR3000,
            "0359286" => RadarModel::FAR3000,
            "0359477" => RadarModel::FAR3000,
            "0359360" => RadarModel::DRS4DNXT,
            "0359421" => RadarModel::DRS6ANXT,
            "0359329" => RadarModel::DRS4W,
            "0359355" => RadarModel::DRS6AXCLASS,
            "0359344" => RadarModel::FAR15x3,
            "0359397" => RadarModel::FAR14x6,
            "0359560" => RadarModel::FAR21x7,
            _ => RadarModel::Unknown,
        }
    }

    /// Map a human-readable model name from the 170-byte beacon model report
    /// to a [`RadarModel`]. Matches on substrings to handle variations like
    /// "DRS4D-NXT" vs "DRS4DNXT".
    pub(crate) fn from_model_name(name: &str) -> RadarModel {
        if name.contains("DRS2D-NXT") || name.contains("DRS2DNXT") {
            RadarModel::DRS2DNXT
        } else if name.contains("DRS4D-NXT") || name.contains("DRS4DNXT") {
            RadarModel::DRS4DNXT
        } else if name.contains("DRS6A-NXT") || name.contains("DRS6ANXT") {
            RadarModel::DRS6ANXT
        } else if name.contains("DRS12A-NXT") || name.contains("DRS12ANXT") {
            RadarModel::DRS12ANXT
        } else if name.contains("DRS25A-NXT") || name.contains("DRS25ANXT") {
            RadarModel::DRS25ANXT
        } else if name.contains("DRS6A") && name.contains("CLASS") {
            RadarModel::DRS6AXCLASS
        } else if name.contains("DRS4W") {
            RadarModel::DRS4W
        } else if name.contains("DRS4DL") {
            RadarModel::DRS4DL
        } else if name.starts_with("DRS") {
            RadarModel::DRS
        } else if name.contains("FAR-21") || name.contains("FAR21") {
            RadarModel::FAR21x7
        } else if name.contains("FAR-14") && name.contains("7") {
            RadarModel::FAR14x7
        } else if name.contains("FAR-14") && name.contains("6") {
            RadarModel::FAR14x6
        } else if name.contains("FAR-15") || name.contains("FAR15") {
            RadarModel::FAR15x3
        } else if name.contains("FAR-3") || name.contains("FAR3") {
            RadarModel::FAR3000
        } else {
            RadarModel::Unknown
        }
    }

    /// The model a `$N96` part number names, told apart by the model the
    /// radar announces where the part number cannot: the DRS2D-NXT and
    /// DRS4D-NXT run the same firmware, so they share its part number. A part
    /// number mayara has no entry for, such as a DRS12A-NXT's, keeps the
    /// announced model rather than discarding it.
    pub(crate) fn as_announced(self, announced: RadarModel) -> RadarModel {
        match (self, announced) {
            (RadarModel::DRS4DNXT, RadarModel::DRS2DNXT) => RadarModel::DRS2DNXT,
            (RadarModel::Unknown, announced) => announced,
            (model, _) => model,
        }
    }

    /// Whether `$N7D` carries this radar's signal-present bits. The DRS4W
    /// sends `$N7D,0,0,0,0` while transmitting, so it reports none.
    pub(crate) fn reports_signal_alarms(&self) -> bool {
        !matches!(self, RadarModel::DRS4W | RadarModel::Unknown)
    }

    /// Whether this is a low-power radar (DRS4W 2.2 kW, DRS) that needs
    /// an aggressive gamma curve for the echo palette mapping.
    pub(crate) fn is_low_power(&self) -> bool {
        matches!(self, RadarModel::DRS4W | RadarModel::DRS)
    }

    /// Whether this model belongs to the DRS-NXT family and supports the
    /// Tile echo format via `ImoEchoSwitch`.
    pub(crate) fn is_nxt(&self) -> bool {
        matches!(
            self,
            RadarModel::DRS2DNXT
                | RadarModel::DRS4DNXT
                | RadarModel::DRS6ANXT
                | RadarModel::DRS12ANXT
                | RadarModel::DRS25ANXT
        )
    }
}

// =============================================================================
// Command mode
// =============================================================================

/// ASCII mode character prefixing every NavNet command.
pub(crate) enum CommandMode {
    /// `'S'` — Set (write a control value).
    Set,
    /// `'R'` — Request (read a control value).
    Request,
    /// `'N'` — New/Notification (radar → client).
    New,
    /// `'X'` — Reserved/extended (no arguments).
    X,
    /// `'E'` — Reserved/event (no arguments).
    E,
    /// `'O'` — Reserved/option (no arguments).
    O,
}

impl CommandMode {
    pub(crate) fn to_char(&self) -> char {
        match self {
            CommandMode::Set => 'S',
            CommandMode::Request => 'R',
            CommandMode::New => 'N',
            CommandMode::X => 'X',
            CommandMode::E => 'E',
            CommandMode::O => 'O',
        }
    }
}

impl From<u8> for CommandMode {
    fn from(item: u8) -> Self {
        match item {
            b'S' => CommandMode::Set,
            b'R' => CommandMode::Request,
            b'N' => CommandMode::New,
            b'X' => CommandMode::X,
            b'E' => CommandMode::E,
            b'O' => CommandMode::O,
            _ => CommandMode::New,
        }
    }
}

// =============================================================================
// Command IDs (opcodes)
// =============================================================================

/// Two-digit hex opcode following the mode character in `$<mode><hex>,...`.
#[derive(Primitive, PartialEq, Eq, Debug, Clone)]
pub(crate) enum CommandId {
    /// `0x60` — Connection control.
    Connect = 0x60,
    /// `0x61` — Display mode.
    DispMode = 0x61,
    /// `0x62` — Range selection: `$S62,<wire_index>,<wire_unit>,<drid>`.
    Range = 0x62,
    /// `0x63` — Gain control: `$S63,<auto>,<value>,<drid>,<auto_val>,0`.
    Gain = 0x63,
    /// `0x64` — Sea clutter: `$S64,<auto>,<value>,<auto_val>,<drid>,0,0`.
    Sea = 0x64,
    /// `0x65` — Rain clutter: `$S65,<mode>,<value>,0,<drid>,0,0`.
    Rain = 0x65,
    /// `0x66` — Custom picture (requested after every set).
    CustomPictureAll = 0x66,
    /// `0x67` — Signal processing (multi-purpose): feature 0 = IR, feature 3 = NR.
    SignalProcessing = 0x67,
    /// `0x68` — Pulse width.
    PulseWidth = 0x68,
    /// `0x69` — Power status / timed idle (watchman).
    Status = 0x69,
    /// `0x6D` — Unknown.
    U6D = 0x6D,
    /// `0x6E` — Antenna type (read-only, 7 params).
    AntennaType = 0x6E,

    /// `0x70` — Guard zone alarm status: `$N70,<count>,<status0>,<status1>`.
    GuardStatus = 0x70,

    /// `0x75` — Tuning: `$S75,<auto>,<value>,<drid>`.
    Tune = 0x75,
    /// `0x76` — Tune indicator feedback (read-only).
    TuneIndicator = 0x76,
    /// `0x77` — No-transmit sector (sector blanking):
    /// `$S77,<x>,<start1>,<width1>,<start2>,<width2>` in degrees. A sector
    /// blanks whenever its width is not zero; the radar ignores `x`.
    BlindSector = 0x77,
    /// `0x7D` — Radar alarm: `$N7D,<status>,<d1>,<d2>,<d3>`. The low four
    /// status bits flag the heading line, azimuth, trigger and video signals
    /// as present; `$N7D,15` is a healthy transmitting radar.
    Alarm = 0x7D,

    /// `0x80` — Attenuation.
    Att = 0x80,
    /// `0x81` — Heading alignment in tenths of a degree, `$S81,<tenths>,0`.
    HeadingAdjust = 0x81,
    /// `0x83` — Main bang suppression.
    MainBangSize = 0x83,
    /// `0x84` — Antenna height.
    AntennaHeight = 0x84,
    /// `0x85` — Near STC curve.
    NearSTC = 0x85,
    /// `0x86` — Middle STC curve.
    MiddleSTC = 0x86,
    /// `0x87` — Far STC curve.
    FarSTC = 0x87,
    /// `0x88` — Ring suppression.
    RingSuppression = 0x88,
    /// `0x89` — Scan speed (NXT: 0 = 24 RPM, 2 = Auto).
    ScanSpeed = 0x89,
    /// `0x8A` — Antenna switch.
    AntennaSwitch = 0x8A,
    /// `0x8D` — Antenna number.
    AntennaNo = 0x8D,
    /// `0x8E` — Operating hours (read-only).
    OnTime = 0x8E,
    /// `0x8F` — Transmit hours (read-only).
    TxTime = 0x8F,

    /// `0x96` — Firmware/model query.
    Modules = 0x96,
    /// `0x98` — Guard zone mode: `$S98,<mode>,<param>,<zoneIndex>`.
    GuardMode = 0x98,
    /// `0x99` — Guard zone fan parameters:
    /// `$S99,<zoneNo>,<startAngle>,<endAngle>,<innerRange>,<outerRange>`.
    GuardFan = 0x99,

    /// `0x9E` — Drift.
    Drift = 0x9E,
    /// `0xA3` — Trail mode.
    TrailMode = 0xA3,
    /// `0xAA` — Conning position.
    ConningPosition = 0xAA,
    /// `0xAC` — Wake-up count.
    WakeUpCount = 0xAC,
    /// `0xAF` — ARPA subsystem alarm/status bitmask: `$NAF,<bits>`.
    ArpaAlarm = 0xAF,

    /// `0xB8` — IMO/Tile echo format switch (NXT only).
    /// `$SB8,1` = request Tile format, `$SB8,0` = request IMO format.
    ImoEchoSwitch = 0xB8,

    /// `0xD2` — STC range.
    STCRange = 0xD2,
    /// `0xD3` — Custom memory.
    CustomMemory = 0xD3,
    /// `0xD4` — Build-up time.
    BuildUpTime = 0xD4,
    /// `0xD5` — Display unit information.
    DisplayUnitInformation = 0xD5,
    /// `0xE1` — Trail processing.
    TrailProcess = 0xE1,
    /// `0xE0` — Custom ATF settings.
    CustomATFSettings = 0xE0,
    /// `0xE3` — Alive check (keepalive ping).
    AliveCheck = 0xE3,
    /// `0xE8` — Anti-jamming filter: `$SE8,<value>`. Supported on all Furuno models.
    JammingAble = 0xE8,
    /// `0xEA` — ATF settings (NXT, 6 params).
    ATFSettings = 0xEA,
    /// `0xEC` — Transmit channel of a solid-state radar: 0 = Auto, 1-3 = that
    /// channel.
    TxChannel = 0xEC,
    /// `0xED` — Bird mode (NXT: 0 = Off, 1 = Low, 2 = Med, 3 = High).
    BirdMode = 0xED,
    /// `0xEE` — Target Separation / RezBoost (beam sharpening).
    RezBoost = 0xEE,
    /// `0xEF` — Target Analyzer / Doppler mode.
    TargetAnalyzer = 0xEF,
    /// `0xF0` — Auto acquire.
    AutoAcquire = 0xF0,
    /// `0xF5` — NN3 hardware diagnostics (frequent, read-only):
    /// `$NF5,<sub>,<p1>,<p2>,<p3>,<p4>`; subs 3 and 4 are the 12 V and 5 V rails.
    NN3Command = 0xF5,
    /// `0xF6` — SetMemory: `$SF6,<status>,<memory>`. Memory 0 erases the
    /// radar's stored settings and restarts it; status 2 keeps its network
    /// settings, while the status 0 Furuno's plotters send also resets its
    /// address. Memory 1 resets only target tracking. The NXT firmware does
    /// nothing for other values.
    SetMemory = 0xF6,
    /// `0xFE` — Range select (24-arg form).
    RangeSelect = 0xFE,
}

// =============================================================================
// Wire range index tables and conversions
// =============================================================================

/// Wire unit value for nautical miles.
pub(crate) const WIRE_UNIT_NM: i32 = 0;

/// Wire unit value for kilometres.
pub(crate) const WIRE_UNIT_KM: i32 = 1;

/// Wire unit value for statute miles. The wire index counts the same
/// numbers as in nautical miles.
pub(crate) const WIRE_UNIT_SM: i32 = 2;

/// Wire unit value for kiloyards. The wire index counts the same numbers as
/// in kilometres.
pub(crate) const WIRE_UNIT_KYD: i32 = 3;

/// Metres per kilometre, to rescale the kilometre steps into kiloyards.
const KILOMETER_F64: f64 = 1000.;

fn rescale(meters: i32, from: f64, to: f64) -> i32 {
    (f64::from(meters) * to / from).round() as i32
}

/// The statute mile range that counts the same number as `meters` does in
/// nautical miles.
pub(crate) fn nautical_to_statute(meters: i32) -> i32 {
    rescale(meters, NM_F64, STATUTE_MILE_F64)
}

/// The kiloyard range that counts the same number as `meters` does in
/// kilometres.
pub(crate) fn metric_to_kiloyards(meters: i32) -> i32 {
    rescale(meters, KILOMETER_F64, KILOYARD_F64)
}

/// Wire index → meters mapping (NM mode, wire unit 0).
///
/// Wire indices are **non-sequential**. The radar uses specific slot numbers
/// that do not correspond to a sorted range order. Verified via Wireshark
/// captures from TimeZero ↔ DRS4D-NXT.
pub(crate) const WIRE_INDEX_TABLE: [(i32, i32); 22] = [
    (21, FRAC_NM_16), // 1/16 nm — wire index 21!
    (0, FRAC_NM_8),   // 1/8 nm
    (1, FRAC_NM_4),   // 1/4 nm
    (2, FRAC_NM_2),   // 1/2 nm
    (3, NM * 3 / 4),  // 3/4 nm
    (4, NM),          // 1 nm
    (5, NM * 3 / 2),  // 1.5 nm
    (6, NM * 2),      // 2 nm
    (7, NM * 3),      // 3 nm
    (8, NM * 4),      // 4 nm
    (9, NM * 6),      // 6 nm
    (10, NM * 8),     // 8 nm
    (11, NM * 12),    // 12 nm
    (12, NM * 16),    // 16 nm
    (13, NM * 24),    // 24 nm
    (14, NM * 32),    // 32 nm
    (19, NM * 36),    // 36 nm (OUT OF SEQUENCE!)
    (15, NM * 48),    // 48 nm
    (20, NM * 64),    // 64 nm (OUT OF SEQUENCE!)
    (16, NM * 72),    // 72 nm
    (17, NM * 96),    // 96 nm
    (18, NM * 120),   // 120 nm
];

/// Wire index → meters mapping (km mode, wire unit 1).
/// Wire index 21 (0.0625 km) is **not** available in km mode.
pub(crate) const WIRE_INDEX_TABLE_KM: [(i32, i32); 21] = [
    (0, 125),     // 0.125 km
    (1, 250),     // 0.25 km
    (2, 500),     // 0.5 km
    (3, 750),     // 0.75 km
    (4, 1000),    // 1 km
    (5, 1500),    // 1.5 km
    (6, 2000),    // 2 km
    (7, 3000),    // 3 km
    (8, 4000),    // 4 km
    (9, 6000),    // 6 km
    (10, 8000),   // 8 km
    (11, 12000),  // 12 km
    (12, 16000),  // 16 km
    (13, 24000),  // 24 km
    (14, 32000),  // 32 km
    (19, 36000),  // 36 km (OUT OF SEQUENCE!)
    (15, 48000),  // 48 km
    (20, 64000),  // 64 km (OUT OF SEQUENCE!)
    (16, 72000),  // 72 km
    (17, 96000),  // 96 km
    (18, 120000), // 120 km
];

/// Convert meters to the nearest wire index (NM table).
pub(crate) fn meters_to_wire_index(meters: i32) -> i32 {
    lookup_wire_index(&WIRE_INDEX_TABLE, meters)
}

/// Convert meters to the nearest wire index (km table).
pub(crate) fn meters_to_wire_index_km(meters: i32) -> i32 {
    lookup_wire_index(&WIRE_INDEX_TABLE_KM, meters)
}

/// Convert meters to the nearest wire index for the given wire unit.
pub(crate) fn meters_to_wire_index_for_unit(meters: i32, wire_unit: i32) -> i32 {
    match wire_unit {
        WIRE_UNIT_KM => meters_to_wire_index_km(meters),
        WIRE_UNIT_SM => meters_to_wire_index(rescale(meters, STATUTE_MILE_F64, NM_F64)),
        WIRE_UNIT_KYD => meters_to_wire_index_km(rescale(meters, KILOYARD_F64, KILOMETER_F64)),
        _ => meters_to_wire_index(meters),
    }
}

fn lookup_wire_index(table: &[(i32, i32)], meters: i32) -> i32 {
    table
        .iter()
        .min_by_key(|(_, m)| (i64::from(*m) - i64::from(meters)).abs())
        .map(|(idx, _)| *idx)
        .unwrap_or(15)
}

/// Convert a wire index to meters (NM table).
pub(crate) fn wire_index_to_meters(wire_index: i32) -> Option<i32> {
    WIRE_INDEX_TABLE
        .iter()
        .find(|(idx, _)| *idx == wire_index)
        .map(|(_, meters)| *meters)
}

/// Convert a wire index to meters (km table).
pub(crate) fn wire_index_to_meters_km(wire_index: i32) -> Option<i32> {
    WIRE_INDEX_TABLE_KM
        .iter()
        .find(|(idx, _)| *idx == wire_index)
        .map(|(_, meters)| *meters)
}

/// Convert a wire index to meters for the given wire unit.
pub(crate) fn wire_index_to_meters_for_unit(wire_index: i32, wire_unit: i32) -> Option<i32> {
    match wire_unit {
        WIRE_UNIT_KM => wire_index_to_meters_km(wire_index),
        WIRE_UNIT_SM => wire_index_to_meters(wire_index).map(nautical_to_statute),
        WIRE_UNIT_KYD => wire_index_to_meters_km(wire_index).map(metric_to_kiloyards),
        _ => wire_index_to_meters(wire_index),
    }
}

/// Determine the wire unit for a range value in meters.
/// Metric distances (km-based) use wire unit 1, nautical use wire unit 0.
pub(crate) fn wire_unit_for_meters(meters: i32) -> i32 {
    if WIRE_INDEX_TABLE_KM.iter().any(|(_, m)| *m == meters)
        && crate::radar::range::Range::is_metric_distance(meters)
    {
        return WIRE_UNIT_KM;
    }
    WIRE_UNIT_NM
}

// =============================================================================
// Spoke frame header — field offsets and bitmasks
// =============================================================================
//
// The 16-byte IMO frame header, as the radar firmware builds it and TimeZero
// and the NavNet displays read it; research/furuno/spoke-frame-header.md
// has the sources.
//   [0]      magic (FRAME_MAGIC)
//   [1]      sequence, counted separately for range A and B
//   [2-7]    constant 00 01 00 00 00 00
//   [8-9]    bits 0-8: spoke data length in 4-byte words; bits 9-15: spoke count
//   [10-11]  bits 0-10: samples per spoke; bits 11-12: encoding;
//            bits 13-15: unknown, constant per model
//   [12]     bits 0-4: range wire index; bit 5: unknown; bits 6-7: range unit
//   [13]     bit 0: ATF on; bits 1-2: ATF high-gain level;
//            bit 3: Target Analyzer active; bits 4-7: unknown
//   [14-15]  bits 0-10: scale; bit 11: FPGA counter alive;
//            bits 12-13: heading state; bit 14: dual range id; bit 15: reserved

/// Byte 0 of every IMO echo frame must be this value.
pub(crate) const FRAME_MAGIC: u8 = 0x02;

/// The 16-byte header an IMO echo frame opens with.
///
/// Most of its fields are runs of bits rather than whole bytes, and they run
/// from the least significant bit up, so the declaration reads them in that
/// order. A field that crosses a byte boundary -- `sweep_len` and `scale`
/// both do -- is one field here, not a high half to be shifted onto a low
/// one by hand.
#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(
    endian = "little",
    bit_order = "lsb",
    magic = b"\x02",
    ctx = "_: deku::ctx::Endian",
    ctx_default = "deku::ctx::Endian::Little"
)]
pub(crate) struct FurunoImoFrameHeader {
    /// Counted separately for range A and B.
    pub _sequence: u8,
    /// `00 01 00 00 00 00` from the radar's template, not a length and a
    /// timestamp.
    pub _constant: [u8; 6],
    /// Bytes 8-9: the length of the spoke data in 4-byte words, and the
    /// number of spokes that follow this header.
    #[deku(bits = 9)]
    pub _spoke_data_words: u16,
    #[deku(bits = 7)]
    pub sweep_count: u32,
    /// Bytes 10-11: how many samples each spoke carries, and how they are
    /// encoded.
    #[deku(bits = 11)]
    pub sweep_len: u32,
    #[deku(bits = 2)]
    pub encoding: u8,
    /// The same for every frame from one model: 0b110 from a DRS-NXT,
    /// 0b001 from a DRS2D.
    #[deku(bits = 3)]
    pub _model_bits: u8,
    /// Byte 12: which range the radar is on, as an index into the wire index
    /// table rather than a distance.
    #[deku(bits = 5)]
    pub wire_index: u8,
    /// Always 0.
    #[deku(bits = 1)]
    pub _unknown: u8,
    /// The unit the wire index counts in: [`WIRE_UNIT_NM`], [`WIRE_UNIT_KM`],
    /// [`WIRE_UNIT_SM`] or [`WIRE_UNIT_KYD`].
    #[deku(bits = 2)]
    pub range_unit: u8,
    /// Byte 13: the radar's ATF setting for this range, and whether Target
    /// Analyzer puts Doppler classes in the samples' top two bits.
    #[deku(bits = 1)]
    pub _atf_on: u8,
    #[deku(bits = 2)]
    pub _atf_high_gain_level: u8,
    #[deku(bits = 1)]
    pub _target_analyzer: u8,
    /// Always 0.
    #[deku(bits = 4)]
    pub _unknown_range_bits: u8,
    /// Bytes 14-15: how many of the `sweep_len` samples cover the configured
    /// display range, whether the spokes carry a heading, and which of a
    /// dual range's two ranges this is.
    #[deku(bits = 11)]
    pub scale: u32,
    /// Set while the radar sees its FPGA counter advance.
    #[deku(bits = 1)]
    pub _fpga_alive: u8,
    /// [`HEADING_STATE_VALID`] when the spokes carry the radar's heading;
    /// without one the radar sends 0 and a heading of 0.
    #[deku(bits = 2)]
    pub heading_state: u8,
    #[deku(bits = 1)]
    pub radar_no: u8,
    /// Always cleared by the radar.
    #[deku(bits = 1)]
    pub _reserved: u8,
}

/// [`FurunoImoFrameHeader::heading_state`] of a frame whose spokes carry a
/// heading. The radar firmware sets it whenever it has a valid heading, and
/// TimeZero and the NavNet displays read only this value as one.
pub(crate) const HEADING_STATE_VALID: u8 = 1;

/// Per-spoke sub-header: bits 0–4 of angle/heading byte 1 or 3.
pub(crate) const SPOKE_ANGLE_HIGH_MASK: u8 = 0x1F;

// =============================================================================
// Spoke encoding constants
// =============================================================================

/// Encoding modes 1/2: a zero repeat count means 128.
pub(crate) const ENCODING_1_REPEAT_DEFAULT: usize = 0x80;

/// Encoding mode 3: a zero repeat count means 64.
pub(crate) const ENCODING_3_REPEAT_DEFAULT: usize = 0x40;

/// Bitmask for rounding consumed bytes up to 4-byte alignment:
/// `used = (used + 3) & SPOKE_ALIGNMENT_MASK`.
pub(crate) const SPOKE_ALIGNMENT_MASK: usize = !3;

/// Minimum palette index for non-zero echo values. Skips the dimmest
/// indices so weak returns are visually distinct from transparent black.
pub(crate) const ECHO_FLOOR: u16 = 10;

// =============================================================================
// Tile echo format (NXT only)
// =============================================================================

/// Bits 29-31 of the first header word must equal this value for a Tile frame.
pub(crate) const TILE_MAGIC: u32 = 2;

/// The word at byte 8 of a frame, which is what tells the two echo formats
/// apart: on a Tile frame its top three bits are [`TILE_MAGIC`]. The same
/// bytes are `_spoke_data_words` and `sweep_count` in an IMO frame.
#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(
    endian = "little",
    bit_order = "lsb",
    ctx = "_: deku::ctx::Endian",
    ctx_default = "deku::ctx::Endian::Little"
)]
pub(crate) struct FurunoTileFrameHeader {
    /// Where the spoke records end, measured from byte 8 less seven.
    #[deku(bits = 11)]
    pub content_length: u16,
    #[deku(bits = 18)]
    pub _unknown: u32,
    #[deku(bits = 3)]
    pub magic: u8,
}

/// Tile echo format uses a hardcoded scale of 496 at all ranges.
/// From `DecodeTileEchoFormat` in libNAVNETDLL.so (Ghidra decompilation).
pub(crate) const TILE_SCALE: u32 = 496;

/// Tile RLE: a zero repeat count (low 7 bits) means 128 repeats.
pub(crate) const TILE_REPEAT_DEFAULT: usize = 128;

// =============================================================================
// Guard zone constants
// =============================================================================

/// Guard mode value: zone disabled.
pub(crate) const GUARD_MODE_OFF: i32 = 0;

/// Guard mode value: fan (sector) zone.
pub(crate) const GUARD_MODE_FAN: i32 = 1;

// =============================================================================
// Installation constants
// =============================================================================

/// A full turn in the tenths of a degree `$S81` counts in. The radar takes
/// 0..3599 and refuses a negative number.
pub(crate) const HEADING_ADJUST_FULL_TURN: i32 = 3600;

/// The `$SEC` channel that leaves the choice to the radar.
pub(crate) const TX_CHANNEL_AUTO: i32 = 0;

/// The highest channel `$SEC` selects; the channels start at 1.
pub(crate) const TX_CHANNEL_MAX: i32 = 3;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::decode_head;

    /// Statute miles count the nautical mile steps, 1/16 included, and
    /// kiloyards the kilometre steps, which have no 1/16.
    #[test]
    fn statute_miles_and_kiloyards_count_the_steps_of_their_neighbours() {
        assert_eq!(wire_index_to_meters_for_unit(4, WIRE_UNIT_SM), Some(1609));
        assert_eq!(wire_index_to_meters_for_unit(21, WIRE_UNIT_SM), Some(100));
        assert_eq!(
            wire_index_to_meters_for_unit(18, WIRE_UNIT_SM),
            Some(193_121)
        );
        assert_eq!(wire_index_to_meters_for_unit(4, WIRE_UNIT_KYD), Some(914));
        assert_eq!(
            wire_index_to_meters_for_unit(18, WIRE_UNIT_KYD),
            Some(109_728)
        );
        assert_eq!(wire_index_to_meters_for_unit(21, WIRE_UNIT_KYD), None);
    }

    /// The beacon names a DRS2D-NXT as one, not as the DRS before the NXT
    /// generation that a bare "DRS" prefix would make it.
    #[test]
    fn a_drs2d_nxt_beacon_names_an_nxt() {
        for name in ["DRS2D-NXT", "DRS2DNXT"] {
            let model = RadarModel::from_model_name(name);
            assert_eq!(model, RadarModel::DRS2DNXT, "{name}");
            assert!(model.is_nxt(), "{name}");
        }
        assert_eq!(
            RadarModel::from_model_name("DRS4D-NXT"),
            RadarModel::DRS4DNXT
        );
    }

    /// An unrecognised `$N96` part number leaves the model the beacon
    /// announced in place, and a recognised one still wins.
    #[test]
    fn an_unknown_part_number_keeps_the_announced_model() {
        assert_eq!(
            RadarModel::from_part_number("0000000").as_announced(RadarModel::DRS12ANXT),
            RadarModel::DRS12ANXT
        );
        assert_eq!(
            RadarModel::from_part_number("0359360").as_announced(RadarModel::DRS2DNXT),
            RadarModel::DRS2DNXT
        );
        assert_eq!(
            RadarModel::from_part_number("0359421").as_announced(RadarModel::DRS4DNXT),
            RadarModel::DRS6ANXT
        );
    }

    /// The DRS4W sends `$N7D,0,0,0,0` while it transmits, so its zero bits
    /// are no lost signals; a model mayara does not know yet is not trusted.
    #[test]
    fn the_drs4w_reports_no_signal_alarms() {
        assert!(!RadarModel::DRS4W.reports_signal_alarms());
        assert!(!RadarModel::Unknown.reports_signal_alarms());
        assert!(RadarModel::DRS4DNXT.reports_signal_alarms());
        assert!(RadarModel::FAR21x7.reports_signal_alarms());
    }

    /// The packets mayara sends are built from declarations now rather than
    /// written out by hand. These are the bytes that went out before, kept
    /// here so the declarations cannot quietly start saying something else to
    /// radars that have been answering them all along.
    #[test]
    fn the_outgoing_packets_are_the_bytes_that_always_went_out() {
        assert_eq!(
            REQUEST_BEACON_PACKET.as_slice(),
            [
                0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x08, 0x01, 0x00,
                0x00, 0x00
            ]
        );
        assert_eq!(
            REQUEST_MODEL_PACKET.as_slice(),
            [
                0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x14, 0x01, 0x00, 0x08, 0x01, 0x00,
                0x00, 0x00
            ]
        );
        assert_eq!(
            ANNOUNCE_MAYARA_PACKET.as_slice(),
            [
                0x1, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x0, 0x0, 0x1, 0x0, 0x18, 0x1, 0x0, 0x0, 0x0,
                b'M', b'A', b'Y', b'A', b'R', b'A', 0x0, 0x0, 0x1, 0x1, 0x0, 0x2, 0x0, 0x1, 0x0,
                0x12
            ]
        );
        assert_eq!(
            LOGIN_MESSAGE.as_slice(),
            [
                0x8, 0x1, 0x0, 0x38, 0x1, 0x0, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x43, 0x4f, 0x50,
                0x59, 0x52, 0x49, 0x47, 0x48, 0x54, 0x20, 0x28, 0x43, 0x29, 0x20, 0x32, 0x30, 0x30,
                0x31, 0x20, 0x46, 0x55, 0x52, 0x55, 0x4e, 0x4f, 0x20, 0x45, 0x4c, 0x45, 0x43, 0x54,
                0x52, 0x49, 0x43, 0x20, 0x43, 0x4f, 0x2e, 0x2c, 0x4c, 0x54, 0x44, 0x2e, 0x20
            ]
        );
    }

    /// Each packet states its own length, and a radar that disagrees with it
    /// drops the packet. The numbers are written down rather than measured,
    /// because `size_of` stopped being the wire size once the layout became a
    /// deku declaration, so this is what holds the two together.
    #[test]
    fn the_stated_lengths_match_the_packets_carrying_them() {
        assert_eq!(
            REQUEST_BEACON_PACKET.len(),
            OUTER_HEADER.len() + REPORT_REQUEST_LENGTH as usize
        );
        assert_eq!(
            ANNOUNCE_MAYARA_PACKET.len(),
            OUTER_HEADER.len() + BEACON_REPORT_LENGTH_MIN
        );
        assert_eq!(LOGIN_MESSAGE.len(), LOGIN_MESSAGE_LENGTH as usize);
    }

    /// Every discovery packet opens the same way, which is what the locator
    /// recognises them by -- including the one announcing mayara, since a
    /// radar answers that with a report of its own.
    #[test]
    fn the_discovery_packets_share_an_outer_header() {
        for packet in [
            &*REQUEST_BEACON_PACKET,
            &*REQUEST_MODEL_PACKET,
            &*ANNOUNCE_MAYARA_PACKET,
        ] {
            assert_eq!(packet[..OUTER_HEADER.len()], OUTER_HEADER);
        }
        assert_eq!(BEACON_REPORT_HEADER[..OUTER_HEADER.len()], OUTER_HEADER);
    }

    /// A DRS2D-NXT with a network heading, then with none: only the heading
    /// state in byte 15 tells them apart.
    #[test]
    fn a_frame_header_says_whether_its_spokes_carry_a_heading() {
        let mut frame = [2, 186, 0, 1, 0, 0, 0, 0, 33, 8, 100, 219, 70, 0, 240, 0x19];
        let header: FurunoImoFrameHeader = decode_head(&frame).unwrap();
        assert_eq!(header.heading_state, HEADING_STATE_VALID);

        frame[15] = 0x09;
        let header: FurunoImoFrameHeader = decode_head(&frame).unwrap();
        assert_eq!(header.heading_state, 0);
    }

    /// A DRS2D-NXT on the same wire index, set to kilometres and then to
    /// nautical miles.
    #[test]
    fn a_frame_header_names_the_unit_of_its_range() {
        let mut frame = [
            2, 186, 0, 1, 0, 0, 0, 0, 33, 8, 100, 219, 0x46, 0, 240, 0x19,
        ];
        let header: FurunoImoFrameHeader = decode_head(&frame).unwrap();
        assert_eq!(
            (header.wire_index, header.range_unit),
            (6, WIRE_UNIT_KM as u8)
        );

        frame[12] = 0x06;
        let header: FurunoImoFrameHeader = decode_head(&frame).unwrap();
        assert_eq!(
            (header.wire_index, header.range_unit),
            (6, WIRE_UNIT_NM as u8)
        );
    }

    /// Byte 12 bit 5 sits between the wire index and its unit, and byte 13
    /// packs the ATF and Target Analyzer state from its lowest bit up.
    #[test]
    fn a_frame_header_keeps_the_bits_beside_the_wire_index_apart() {
        let frame = [
            2, 186, 0, 1, 0, 0, 0, 0, 33, 8, 100, 219, 0x26, 0b1101, 240, 0x19,
        ];
        let header: FurunoImoFrameHeader = decode_head(&frame).unwrap();

        assert_eq!(
            (header.wire_index, header._unknown, header.range_unit),
            (6, 1, WIRE_UNIT_NM as u8)
        );
        assert_eq!(
            (
                header._atf_on,
                header._atf_high_gain_level,
                header._target_analyzer
            ),
            (1, 2, 1)
        );
    }

    /// The header a DRS-4D NXT sends, as captured in the notes above
    /// `parse_metadata_header`, which read it apart by hand with masks and
    /// shifts. Its fields are bit runs counted from the least significant bit
    /// up, and two of them cross a byte boundary, so this pins that the
    /// declaration lands them where the masks used to.
    #[test]
    fn a_captured_imo_frame_header_reads_as_it_always_did() {
        let header: FurunoImoFrameHeader =
            decode_head(&[2, 149, 0, 1, 0, 0, 0, 0, 48, 17, 116, 219, 6, 0, 240, 9]).unwrap();

        assert_eq!(header.sweep_count, 8);
        assert_eq!(header.sweep_len, 884);
        assert_eq!(header.encoding, 3);
        assert_eq!(header.heading_state, 0);
        assert_eq!(header.wire_index, 6);
        assert_eq!(header.radar_no, 0);
        assert_eq!(header.scale, 496);

        // And one from a FAR-2127, a different model entirely.
        let header: FurunoImoFrameHeader =
            decode_head(&[2, 250, 0, 1, 0, 0, 0, 0, 36, 49, 116, 59, 0, 0, 240, 9]).unwrap();

        assert_eq!(header.sweep_count, 24);
        assert_eq!(header.sweep_len, 884);
        assert_eq!(header.encoding, 3);
        assert_eq!(header.wire_index, 0);
        assert_eq!(header.scale, 496);
    }

    /// A frame that is not an IMO echo frame has to fail to decode rather
    /// than be read as one, which is what the magic byte is for now that the
    /// dispatcher no longer checks it separately.
    #[test]
    fn a_frame_without_the_magic_is_not_an_imo_frame() {
        let mut data = [2, 149, 0, 1, 0, 0, 0, 0, 48, 17, 116, 219, 6, 0, 240, 9];
        data[0] = 0x03;

        assert!(decode_head::<FurunoImoFrameHeader>(&data).is_err());
    }

    /// The two echo formats are told apart by the top three bits of the word
    /// at byte 8, so that word has to come out of the same bytes the hand
    /// written `u32::from_le_bytes` used to read.
    #[test]
    fn the_tile_magic_sits_where_the_frame_dispatcher_looks() {
        let tile: FurunoTileFrameHeader = decode_head(&[0x2c, 0x01, 0x00, 0x40]).unwrap();
        assert_eq!(tile.magic as u32, TILE_MAGIC);
        assert_eq!(tile.content_length, 300);

        // The same offset in the captured IMO header above, which must not
        // look like a Tile frame.
        let not_tile: FurunoTileFrameHeader = decode_head(&[48, 17, 116, 219]).unwrap();
        assert_ne!(not_tile.magic as u32, TILE_MAGIC);
    }
}
