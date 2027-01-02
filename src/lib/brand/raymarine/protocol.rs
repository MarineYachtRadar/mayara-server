//! Raymarine radar protocol — wire-level constants.
//!
//! Raymarine marine radars use two protocol families:
//!
//! - **Quantum** (FMCW solid-state): Q24, Q24C, Q24D, Cyclone series.
//!   Message IDs in the `0x2800xx` range, 250 spokes/revolution,
//!   up to 252 samples per spoke; a Cyclone says how many spokes its turn
//!   has, 1024 where seen, with up to 1024 samples.
//!
//! - **RD** (magnetron): RD418/424 HD/D, Magnum, Open Array.
//!   Message IDs in the `0x0100xx` / `0x0188xx` range, 2048
//!   spokes/revolution, up to 1024 samples per spoke.
//!
//! Both protocols share the same multicast discovery on 224.0.0.1:5800.

#![allow(dead_code)]

use crate::radar::resample::{Grid, Picture};

// =============================================================================
// Discovery
// =============================================================================

/// Primary multicast discovery address (wired Ethernet).
pub(crate) const DISCOVERY_ADDRESS_WIRED: &str = "224.0.0.1:5800";

/// WiFi discovery address (Quantum WiFi radars).
pub(crate) const DISCOVERY_ADDRESS_WIFI: &str = "232.1.1.1:5800";

// =============================================================================
// Beacon discovery protocol
//
// Raymarine radars broadcast beacons on 224.0.0.1:5800 (wired) or
// 232.1.1.1:5800 (WiFi). Three beacon formats exist:
//
// 36-byte beacon (beacon_type = 0):
//   Contains the radar's multicast report and unicast command addresses.
//   The locator uses these to create a RadarInfo and start the report
//   receiver. Only processed if the link_id was previously registered
//   by a 56-byte beacon.
//
// 56-byte beacon (beacon_type = 1):
//   Contains a 32-byte model name string. Registers the radar's link_id
//   and base model (Quantum or RD) so that subsequent 36-byte beacons
//   can be matched.
//
// 70-byte beacon (beacon_type = 2):
//   Extended Quantum beacon with additional address fields. Not currently
//   processed — the 56+36 byte pair is sufficient for discovery.
//
// MFDs additionally emit a 56-byte beacon with beacon_type = 2 (subtype
// 0x1e, empty model string) alongside their type-1 MFD announcement. It is
// not a radar identity and is ignored.
//
// A Quantum WiFi radar with a W3 wireless bridge sends both W3 beacons
// (subtype 0x4d/0x29 with its own link_id) and Quantum beacons
// (subtype 0x66 or 0x4c, paired with 0x28, under the radar's link_id). The
// W3 beacons are ignored; the Quantum beacons are authoritative.
// =============================================================================

/// Subtypes in the 36-byte beacon (beacon_type = 0).
pub(crate) mod beacon36 {
    /// beacon_type of the 36-byte address beacon.
    pub(crate) const TYPE_ADDRESS: u32 = 0;

    /// Quantum radar — carries the multicast report and command addresses.
    pub(crate) const QUANTUM: u32 = 0x28;
    /// RD (magnetron) radar.
    pub(crate) const RD: u32 = 0x01;
    /// W3 wireless bridge forwarding a Quantum (different link_id). Ignored.
    pub(crate) const W3: u32 = 0x29;

    /// Subtypes observed on the wire from RD-family radars whose meaning is
    /// unknown (0x24 is emitted by an "Ethernet Dome" radome every beacon
    /// cycle). Ignored without warning.
    pub(crate) const RD_IGNORED: [u32; 7] = [8, 21, 26, 27, 30, 35, 36];

    pub(crate) const LEN: usize = 36;
}

/// Subtypes in the 56-byte beacon (beacon_type = 1).
///
/// This field is Raymarine's `UNITINFO::LNET_UNIT_TYPE_T`, a 152-entry enum
/// with a parallel product-ID table, both extracted from the Axiom in
/// `research/raymarine/quantum-generation-detection.md`. The Axiom's own
/// `CLNetSourceList::IsRadar` accepts `0x09..0x0b` (digital radars),
/// `0x4c`, `0x4d`, `0x52`, `0x66` and `0x7d..0x86`.
pub(crate) mod beacon56 {
    /// beacon_type of the 56-byte identity beacon.
    pub(crate) const TYPE_IDENTITY: u32 = 1;
    /// beacon_type of the secondary 56-byte announcement MFDs emit alongside
    /// their type-1 MFD beacon (subtype 0x1e, empty model). Ignored.
    pub(crate) const TYPE_MFD_SIDECAR: u32 = 2;

    /// Quantum radar identity — model name e.g. "QuantumRadar".
    pub(crate) const QUANTUM: u32 = 0x66;
    /// Quantum Radome — the Quantum 1 (E70210, Q24C). Model name
    /// "QuantumRadar", paired with a `beacon36::QUANTUM` address beacon.
    /// Confirmed from `testdata/pcap/raymarine-quantum1.pcap.gz`; first seen in
    /// MarineYachtRadar/mayara-server#701.
    pub(crate) const QUANTUM_ALT: u32 = 0x4c;
    /// Quantum WiFi (E70344, Q24W).
    pub(crate) const QUANTUM_WIFI: u32 = 0x52;
    /// Quantum Johnson Outdoors (750013), an OEM rebadge.
    pub(crate) const QUANTUM_JOHNSON: u32 = 0x53;
    /// Quantum FLIR, an OEM rebadge.
    pub(crate) const QUANTUM_FLIR: u32 = 0x5f;
    /// Cyclone family (E70620..E70633): Cyclone, Pro and Ultra, with and
    /// without camera, with and without KH.
    pub(crate) const CYCLONE_FIRST: u32 = 0x7d;
    pub(crate) const CYCLONE_LAST: u32 = 0x86;

    /// Whether this identity subtype is a Cyclone.
    pub(crate) fn is_cyclone(subtype: u32) -> bool {
        (CYCLONE_FIRST..=CYCLONE_LAST).contains(&subtype)
    }

    /// Whether this identity subtype is a radar of the Quantum family, which
    /// includes the Cyclones: one protocol, one command dialect.
    pub(crate) fn is_quantum_family(subtype: u32) -> bool {
        matches!(
            subtype,
            QUANTUM | QUANTUM_ALT | QUANTUM_WIFI | QUANTUM_JOHNSON | QUANTUM_FLIR
        ) || is_cyclone(subtype)
    }
    /// RD (magnetron) radar identity.
    pub(crate) const RD: u32 = 0x01;
    /// RD identity as an E-Series Classic MFD publishes a cabled RD424
    /// radome over SeaTalkHS; the same MFD publishing a Pathfinder open
    /// array (MarineYachtRadar/mayara-server#579) sends [`RD`]. Whether the
    /// subtype tells the scanner types apart is unconfirmed. Wire-observed
    /// in MarineYachtRadar/mayara-server#926.
    pub(crate) const RD_ANALOG_ALT: u32 = 0x00;
    /// RD Ethernet radome identity — model name "Ethernet Dome".
    /// Wire-observed from an RD418D in MarineYachtRadar/mayara-server#419.
    pub(crate) const RD_DOME: u32 = 0x0b;
    /// RD HD radome identity — model name "Digital Radar".
    /// Wire-observed from an E92142 RD418HD (4kW 18" HD Color Radome).
    pub(crate) const RD_HD: u32 = 0x0a;
    /// W3 wireless bridge identity — model name "Quantum_W3". Ignored.
    pub(crate) const W3: u32 = 0x4d;
    /// MFD announcement. Ignored.
    pub(crate) const MFD: u32 = 0x11;

    pub(crate) const LEN: usize = 56;
    /// Length of the same beacon with its last field cut to 2 bytes, as an
    /// RD418HD behind an E90W sends it (MarineYachtRadar/mayara-server#928).
    pub(crate) const SHORT_LEN: usize = 54;
}

// =============================================================================
// Quantum report message IDs (radar → MFD)
// =============================================================================

/// Quantum attributes/capabilities message.
pub(crate) const MSG_QUANTUM_ATTRIBUTES: u32 = 0x280001;

/// Quantum status report (controls state).
pub(crate) const MSG_QUANTUM_STATUS: u32 = 0x280002;

/// Quantum spoke (scan) data.
pub(crate) const MSG_QUANTUM_SPOKE: u32 = 0x280003;

/// Quantum radar mode report.
pub(crate) const MSG_QUANTUM_MODE: u32 = 0x280005;

/// Quantum WiFi signal strength.
pub(crate) const MSG_QUANTUM_SIGNAL: u32 = 0x280006;

/// Quantum feature flags (8 bytes: msg_id + u32 bitfield).
pub(crate) const MSG_QUANTUM_FEATURES: u32 = 0x280007;

/// Quantum parameters (per-range-channel tuning).
pub(crate) const MSG_QUANTUM_PARAMETERS: u32 = 0x280008;

/// Quantum Doppler status: the Doppler mode of each range channel (bytes 4
/// and 5), then the auto-acquire mode (byte 6).
pub(crate) const MSG_QUANTUM_DOPPLER_STATUS: u32 = 0x280030;

/// One slot of the table of targets the radar itself tracks. The radar repeats
/// all 25 slots about once a second, empty ones too. A slot has a fixed length,
/// and another message may follow it in the same datagram.
pub(crate) const MSG_QUANTUM_TARGET_STATUS: u32 = 0x288942;

/// The status report of a Cyclone, which it sends in place of a Quantum's
/// 0x280002.
pub(crate) const MSG_CYCLONE_STATUS: u32 = 0x281002;

/// The preset modes of a Cyclone in the order the Mode control lists them,
/// each with the number the radar knows it by.
///
/// From Axiom v4.09.167 libSystemFunctions, which has no Cyclone names of its
/// own but converts to and from the modes of the other radars:
/// `CRadarProxy::ConvertCycloneToRadarAutoMode`@0x1e50bec and
/// `CLNetQuantumRadarSource::ConvertToCyclonePresetMode`@0x1cc4a10. Preset 0
/// is the mode a Quantum numbers 2, Offshore, preset 2 the one it numbers 0,
/// Harbor, and preset 1 is bird mode. No capture shows a Cyclone.
pub(crate) const CYCLONE_PRESETS: [(&str, u8); 3] = [("Harbor", 2), ("Offshore", 0), ("Bird", 1)];

/// The number a Cyclone knows a value of its Mode control by.
pub(crate) fn cyclone_preset_of_mode(mode: u8) -> Option<u8> {
    CYCLONE_PRESETS
        .get(mode as usize)
        .map(|(_, preset)| *preset)
}

/// The value of the Mode control for a preset mode a Cyclone reports.
pub(crate) fn mode_of_cyclone_preset(preset: u8) -> Option<u8> {
    CYCLONE_PRESETS
        .iter()
        .position(|(_, p)| *p == preset)
        .map(|mode| mode as u8)
}
pub(crate) const QUANTUM_TARGET_STATUS_LENGTH: usize = 72;

// =============================================================================
// RD report message IDs (radar → MFD)
// =============================================================================

/// RD (analogue) status report.
pub(crate) const MSG_RD_STATUS: u32 = 0x010001;

/// RD HD status report.
pub(crate) const MSG_RD_STATUS_HD: u32 = 0x018801;

/// RD fixed capabilities report.
pub(crate) const MSG_RD_FIXED: u32 = 0x010002;

/// RD spoke (scan) data.
pub(crate) const MSG_RD_SPOKE: u32 = 0x010003;

/// RD serial number / info report.
pub(crate) const MSG_RD_INFO: u32 = 0x010006;

// =============================================================================
// Quantum command leads (first 2 bytes of command)
// =============================================================================

/// Quantum power on/off.
pub(crate) const CMD_Q_POWER: [u8; 2] = [0x10, 0x00];

/// Quantum set range.
pub(crate) const CMD_Q_RANGE: [u8; 2] = [0x01, 0x01];

/// Quantum gain mode (auto/manual).
pub(crate) const CMD_Q_GAIN_MODE: [u8; 2] = [0x01, 0x03];

/// Quantum gain value (manual).
pub(crate) const CMD_Q_GAIN_VALUE: [u8; 2] = [0x02, 0x83];

/// Quantum color gain mode.
pub(crate) const CMD_Q_COLOR_GAIN_MODE: [u8; 2] = [0x03, 0x03];

/// Quantum color gain value.
pub(crate) const CMD_Q_COLOR_GAIN_VALUE: [u8; 2] = [0x04, 0x03];

/// Quantum sea clutter mode.
pub(crate) const CMD_Q_SEA_MODE: [u8; 2] = [0x05, 0x03];

/// Quantum sea clutter value.
pub(crate) const CMD_Q_SEA_VALUE: [u8; 2] = [0x06, 0x03];

/// Quantum rain clutter enable.
pub(crate) const CMD_Q_RAIN_ENABLE: [u8; 2] = [0x0b, 0x03];

/// Quantum rain clutter value.
pub(crate) const CMD_Q_RAIN_VALUE: [u8; 2] = [0x0c, 0x03];

/// Quantum target expansion.
pub(crate) const CMD_Q_TARGET_EXPANSION: [u8; 2] = [0x0f, 0x03];

/// Quantum interference rejection.
pub(crate) const CMD_Q_INTERFERENCE_REJECTION: [u8; 2] = [0x11, 0x03];

/// Quantum operating mode (Harbor/Coastal/Offshore/Weather).
pub(crate) const CMD_Q_MODE: [u8; 2] = [0x14, 0x03];

/// Quantum Doppler mode (0x00=off, 0x03=on).
pub(crate) const CMD_Q_DOPPLER: [u8; 2] = [0x17, 0x03];

/// Quantum bearing alignment.
pub(crate) const CMD_Q_BEARING_ALIGNMENT: [u8; 2] = [0x01, 0x04];

/// Quantum main bang suppression.
pub(crate) const CMD_Q_MBS: [u8; 2] = [0x0a, 0x04];

/// Quantum sea clutter curve.
pub(crate) const CMD_Q_SEA_CURVE: [u8; 2] = [0x12, 0x03];

/// Quantum no-transmit sector 1.
pub(crate) const CMD_Q_BLANK_SECTOR_1: [u8; 2] = [0x05, 0x04];

/// Quantum no-transmit sector 2.
pub(crate) const CMD_Q_BLANK_SECTOR_2: [u8; 2] = [0x03, 0x04];

// =============================================================================
// Quantum heartbeat / keep-alive
// =============================================================================

/// 1-second keep-alive for Quantum (12 bytes, contains "Radar").
pub(crate) const HEARTBEAT_QUANTUM_1S: [u8; 12] = [
    0x00, 0x00, 0x28, 0x00, 0x52, 0x61, 0x64, 0x61, 0x72, 0x00, 0x00, 0x00,
];

/// 5-second extended keep-alive for Quantum (36 bytes).
pub(crate) const HEARTBEAT_QUANTUM_5S: [u8; 36] = [
    0x03, 0x89, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x9e, 0x03, 0x00, 0x00, 0xb4, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
];

/// WiFi-path wake nudge: unicast `10 00 28 00 00 00 00 00` to the radar's
/// command socket. Derived from `CLNetQuantumRadarSource::SetRadarMode(0)` in
/// the Axiom MFD firmware (path A in research/raymarine/radar-wakeup-analysis.md).
/// Byte-identical to `ControlId::Power` → Standby — sending it to a discovered
/// but idle radar nudges it from sleep into standby without disturbing a radar
/// that's already in standby. Must NOT be sent to a transmitting radar.
pub(crate) const WAKE_WIFI: [u8; 8] = [0x10, 0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00];

/// Quantum `SetRadarMode` → Transmit (`10 00 28 00 01 …`), mode code 1. Used to
/// re-apply a transmit request once a cold radar has reached Standby (see
/// `pending_transmit`), matching the byte the command path sends for
/// `ControlId::Power` → Transmit.
pub(crate) const SET_TRANSMIT_QUANTUM: [u8; 8] = [0x10, 0x00, 0x28, 0x00, 0x01, 0x00, 0x00, 0x00];

/// 1-second keep-alive for RD/E120 (12 bytes, contains "RADAR").
pub(crate) const HEARTBEAT_RD_1S: [u8; 12] = [
    0x00, 0x80, 0x01, 0x00, 0x52, 0x41, 0x44, 0x41, 0x52, 0x00, 0x00, 0x00,
];

/// 5-second extended keep-alive for RD/E120 (36 bytes).
pub(crate) const HEARTBEAT_RD_5S: [u8; 36] = [
    0x03, 0x89, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x68, 0x01, 0x00, 0x00, 0x9e, 0x03, 0x00, 0x00, 0xb4, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
];

// =============================================================================
// Feature flags (from the 0x280007 or 0x010007 Features message)
// =============================================================================

// Bit numbers read out of the Axiom's own accessors — each is a
// `ubfx rN, rN, #<bit>, #1` on the one u32 this message carries. See
// research/raymarine/quantum-generation-detection.md for the addresses.
// Bits 3, 7, 8, 15 and 26..31 have no accessor at all: bit 8 is set by every
// Quantum of both generations and read by nothing.
pub(crate) const FEATURE_ANALOGUE: u32 = 1 << 0;
pub(crate) const FEATURE_NGS: u32 = 1 << 1;
pub(crate) const FEATURE_DIGITAL: u32 = 1 << 2;
/// `IsDualRangeScanner` (`CRadarProxy::IsDualRangeScanner`, which reads
/// `byte[0] << 0x1b >> 0x1f`). Long mistaken for an "is a Quantum" flag, which
/// is why that read clear on every Quantum.
///
/// This bit is all the Axiom goes by: its `CRadarFacade::IsDualRangeSupported`
/// is `_queryProperty(0x364)`, and that slot of the interface inside
/// `CRadarProxy` is the thunk to `IsDualRangeScanner`. An RD418HD sets it;
/// neither Quantum we have captured does, even though
/// `CLNetQuantumRadarSource::SetDualRange` has a real implementation.
pub(crate) const FEATURE_DUAL_RANGE_SCANNER: u32 = 1 << 4;
pub(crate) const FEATURE_48_RPM_SCANNER: u32 = 1 << 5;
pub(crate) const FEATURE_SEAHAWK_SCANNER: u32 = 1 << 6;
pub(crate) const FEATURE_EDOME: u32 = 1 << 9;
pub(crate) const FEATURE_BIRD_MODE: u32 = 1 << 10;
pub(crate) const FEATURE_NO_DUAL_RANGE_RESTRICTIONS: u32 = 1 << 11;
/// `IsQuantumScanner` — the real one.
pub(crate) const FEATURE_QUANTUM: u32 = 1 << 12;
pub(crate) const FEATURE_SECTOR_BLANKING: u32 = 1 << 13;
pub(crate) const FEATURE_MARPA: u32 = 1 << 14;
pub(crate) const FEATURE_DUAL_RANGE_MARPA: u32 = 1 << 16;
pub(crate) const FEATURE_MARPA_BEYOND_12NM: u32 = 1 << 17;
pub(crate) const FEATURE_AUTO_RAIN: u32 = 1 << 18;
pub(crate) const FEATURE_DOPPLER: u32 = 1 << 19;
pub(crate) const FEATURE_DOPPLER_AUTO_ACQUIRE: u32 = 1 << 20;
pub(crate) const FEATURE_96NM_RANGE: u32 = 1 << 21;
/// The radar sends the 0x280008 parameters report.
pub(crate) const FEATURE_PARAMETERS_MESSAGE: u32 = 1 << 22;
pub(crate) const FEATURE_CYCLONE: u32 = 1 << 23;
pub(crate) const FEATURE_CLOSE_TARGET_EXPANSION: u32 = 1 << 24;
pub(crate) const FEATURE_DOPPLER_BIRD_MODE: u32 = 1 << 25;

// =============================================================================
// Spoke geometry
// =============================================================================

/// Quantum: 250 spokes per revolution.
pub(crate) const QUANTUM_SPOKES_PER_REVOLUTION: u16 = 250;

/// RD: 2048 spokes per revolution.
pub(crate) const RD_SPOKES_PER_REVOLUTION: u16 = 2048;

/// Quantum: maximum 252 samples per spoke.
pub(crate) const QUANTUM_MAX_SPOKE_LEN: usize = 252;

/// Cyclone: the angles mayara's picture of a Cyclone has.
///
/// A Cyclone says in each spoke how many spokes its turn has, and the number
/// is not known to be fixed: the 7168 spokes of a Cyclone built into Axiom
/// v4.09.167 for its simulator (`RADAR_SIM_DATA::CycloneRadarSimData1` and
/// `2` in libSystemFunctions) all say 1024, and no capture of a radar shows
/// any other. 2048 is what the plotter takes a spoke that says none to mean
/// (`PPIRenderer::OnReceivedSpokes`) and the width of the picture it draws
/// into, so it is the most a turn is taken to have; a turn of fewer is
/// spread over these angles.
pub(crate) const CYCLONE_SPOKES_PER_REVOLUTION: u16 = 2048;

/// Cyclone: maximum 1024 samples per spoke, the room the plotter has for an
/// unpacked spoke (`CRadarSpokes::AddQuantumSpoke`@0x1e55e84). The spokes of
/// its simulator have 926.
pub(crate) const CYCLONE_MAX_SPOKE_LEN: usize = 1024;

/// mayara's finest grid for a Quantum, as fine as the plotter's 2048 × 1024.
/// Every grid is a whole multiple of the 250 spokes and 252 samples, so each
/// real spoke and sample keeps its own place and the cells are even.
const QUANTUM_IMAGE: Grid = Grid {
    spokes: 2000,
    samples: 1008,
};

/// The Quantum image resolutions, samples per spoke × spokes a turn, and the
/// grid each resamples onto; the native picture is sent as it is.
pub(crate) const QUANTUM_RESOLUTIONS: [(&str, Option<Grid>); 3] = [
    ("Native (252 × 250)", None),
    (
        "504 × 1000",
        Some(Grid {
            spokes: 1000,
            samples: 504,
        }),
    ),
    ("1008 × 2000", Some(QUANTUM_IMAGE)),
];

/// Clients get a Quantum's picture on the finest grid whatever resolution is
/// chosen; a coarser one, the native picture included, sends fewer spokes.
pub(crate) const QUANTUM_PICTURE: Picture = Picture {
    grid: QUANTUM_IMAGE,
    resolutions: &QUANTUM_RESOLUTIONS,
};

/// RD HD: maximum 1024 samples per spoke.
pub(crate) const RD_HD_MAX_SPOKE_LEN: usize = 1024;

/// RD non-HD: 512 samples per spoke.
pub(crate) const RD_MAX_SPOKE_LEN: usize = 512;

/// RLE escape byte in spoke data.
pub(crate) const RLE_MARKER: u8 = 0x5c;

// =============================================================================
// Doppler pixel encoding
// =============================================================================

/// Doppler mode: mark approaching echoes only.
pub(crate) const DOPPLER_MODE_APPROACHING: u8 = 0x01;

/// Doppler mode: mark receding echoes only.
pub(crate) const DOPPLER_MODE_RECEDING: u8 = 0x02;

/// Doppler mode: mark both.
pub(crate) const DOPPLER_MODE_BOTH: u8 = DOPPLER_MODE_APPROACHING | DOPPLER_MODE_RECEDING;

/// Spoke pixel value for Doppler receding targets.
pub(crate) const DOPPLER_RECEDING: u8 = 0xfe;

/// Spoke pixel value for Doppler approaching targets.
pub(crate) const DOPPLER_APPROACHING: u8 = 0xff;

// =============================================================================
// NavData message
// =============================================================================

/// NavData message id, the same on a Quantum 1 and a Quantum 2.
pub(crate) const MSG_QUANTUM_NAVDATA: u32 = 0x280020;

/// NavData interval.
pub(crate) const NAVDATA_INTERVAL_MS: u64 = 100;
