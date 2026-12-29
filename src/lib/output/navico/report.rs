//! State reports of the emulated HALO (`236.6.7.9:6679`).
//!
//! A plotter learns what the radar is and how it is set from these, and shows
//! a setting as changed only once a report says so. The reports are a real
//! HALO 20+'s, byte for byte, with what tells the HALO models apart and the
//! source radar's power, range, gain, sea, rain and Doppler written into
//! them.

use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::navico::protocol::{CATEGORY_STATE, STATE_MODE};
use crate::radar::settings::ControlId;
use crate::radar::{Power, RadarError, SharedRadars};

use super::beacon::SERIAL_NO;
use super::{METERS_PER_NAUTICAL_MILE, Model, Shared, percent_to_wire};

/// How often the whole state goes out unasked.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// `0xC401` status values.
const STATUS_STANDBY: u8 = 1;
const STATUS_TRANSMIT: u8 = 2;
const STATUS_WARMING_UP: u8 = 3;

const STATE_MODE_LENGTH: usize = 18;
const STATE_MODE_STATUS: usize = 2;
/// Seconds of warm-up left, which a plotter reads while the radar warms up.
const STATE_MODE_WARMUP: usize = 10;

/// Offsets into `0xC402`, see `brand::navico::report::StateSetup`.
const SETUP_RANGE: usize = 2;
const SETUP_GAIN_AUTO: usize = 8;
const SETUP_GAIN: usize = 12;
const SETUP_SEA_AUTO: usize = 13;
const SETUP_SEA: usize = 17;
const SETUP_RAIN: usize = 22;

const DECIMETERS_PER_METER: u32 = 10;

/// The use mode in `0xC402`: custom, the one in which a HALO leaves every
/// setting to the user.
const SETUP_MODE: usize = 7;
const MODE_CUSTOM: u8 = 0;

/// Offsets into `0xC403`, see `brand::navico::report::StateProperties`.
const PROPERTIES_SCANNER_TYPE: usize = 30;
const PROPERTIES_MAX_RANGE: usize = 42;

/// The bearing alignment in `0xC404` and in `0xC406`.
const CONFIG_ALIGNMENT: usize = 6;
const INSTALLATION_ALIGNMENT: usize = 10;

/// Offsets into `0xC408`, see `brand::navico::report`.
const SETUP_EXTENDED_SEA: usize = 14;
const SETUP_EXTENDED_SEA_AUTO_OFFSET: usize = 15;
const SETUP_EXTENDED_DOPPLER: usize = 18;
const SETUP_EXTENDED_MODE: usize = 22;

/// Where the features report holds the use modes a radar has, one bit each,
/// and its longest range.
const FEATURES_USE_MODES: usize = 5;
const FEATURES_MAX_RANGE: usize = 75;
/// A HALO 20 has no bird mode, which is all its features tell it from a
/// HALO 20+ by.
const USE_MODES_HALO_20: u8 = 0x17;

const IDENTITY_SERIAL_NO: usize = 9;

// Reports of a HALO 20+, from `halo20plus-zeus3-menus.pcap`.

/// `0xC402` setup. The state fields are overwritten by [`state_setup`].
const SETUP_HALO: [u8; 99] = [
    0x02, 0xc4, 0xb0, 0x90, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x99, 0x01, 0x00, 0x00,
    0x00, 0xb3, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00,
];

/// `0xC403` properties. The scanner type and the longest range are
/// overwritten by [`properties`].
const PROPERTIES_HALO: [u8; 129] = [
    0x03, 0xc4, 0x01, 0x00, 0x07, 0x00, 0x1c, 0x00, 0x09, 0x00, 0x78, 0xc0, 0x00, 0x00, 0x05, 0x58,
    0x00, 0x00, 0x9b, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x00,
    0x00, 0x00, 0xab, 0x04, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x60, 0x2c, 0x0a, 0x00, 0x01, 0x00,
    0x97, 0x00, 0x07, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x4f, 0x00, 0x63, 0x00, 0x74, 0x00,
    0x20, 0x00, 0x32, 0x00, 0x34, 0x00, 0x20, 0x00, 0x32, 0x00, 0x30, 0x00, 0x32, 0x00, 0x35, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x00, 0x30, 0x00, 0x3a, 0x00,
    0x31, 0x00, 0x38, 0x00, 0x3a, 0x00, 0x32, 0x00, 0x37, 0x00, 0x20, 0x00, 0x32, 0x00, 0x33, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x01,
    0x00,
];

/// `0xC404` configuration. The bearing alignment is overwritten by
/// [`without_alignment`]; the blanking sectors are switched off.
const CONFIG_HALO: [u8; 66] = [
    0x04, 0xc4, 0x00, 0x00, 0x00, 0x00, 0x76, 0x0a, 0x00, 0x00, 0x70, 0x17, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0xb4, 0x00,
    0x00, 0x00, 0x00, 0x74, 0x09, 0x30, 0x0c, 0x00, 0x84, 0x0d, 0x78, 0x00, 0x00, 0x20, 0x03, 0xe8,
    0x03, 0x00, 0xe2, 0x04, 0xaa, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00,
];

/// `0xC406` installation, which repeats the bearing alignment.
const INSTALLATION_HALO: [u8; 68] = [
    0x06, 0xc4, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x0e, 0x00, 0x76, 0x0a, 0x70, 0x17, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x03,
    0x00, 0x15, 0x00, 0x04, 0x00, 0x74, 0x09, 0x30, 0x0c, 0x00, 0x84, 0x0d, 0x78, 0x00, 0x00, 0x20,
    0x03, 0xe8, 0x03, 0x00, 0xe2, 0x04, 0xaa, 0x05, 0x05, 0x00, 0x01, 0x00, 0x00, 0x06, 0x00, 0x03,
    0x00, 0x00, 0x90, 0x01,
];

/// `0xC407` extended properties.
const PROPERTIES_EXTENDED_HALO: [u8; 188] = [
    0x07, 0xc4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xcd, 0x9c, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0xf9, 0xff,
    0x00, 0x80, 0x00, 0x00, 0x00, 0x30, 0x00, 0x00, 0x6b, 0x25, 0x06, 0x00, 0xb1, 0xb8, 0x03, 0x00,
    0x1b, 0x5c, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00, 0x23, 0x00, 0x00, 0x00, 0x23, 0x00, 0x00, 0x00,
    0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// `0xC408` extended setup. Sea clutter, Doppler and the use mode are
/// overwritten by [`state_setup_extended`].
const SETUP_EXTENDED_HALO: [u8; 32] = [
    0x08, 0xc4, 0x02, 0x00, 0x03, 0x01, 0x00, 0x00, 0x00, 0x66, 0x00, 0x00, 0x02, 0x02, 0x46, 0x00,
    0x01, 0x00, 0x01, 0x34, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// `0xC409` features. The use modes and the longest range are overwritten
/// by [`features`].
const FEATURES_HALO: [u8; 399] = [
    0x09, 0xc4, 0x02, 0x00, 0x04, 0x37, 0x00, 0x00, 0x00, 0x03, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x83,
    0x80, 0x04, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x03, 0x00, 0x05, 0x00, 0x05, 0x07, 0x00, 0x00, 0x02,
    0x20, 0x06, 0x00, 0x05, 0x07, 0x00, 0x00, 0x82, 0x80, 0x07, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x03,
    0x00, 0x08, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x03, 0x00, 0x09, 0x00, 0x04, 0x00, 0xff, 0x00, 0x80,
    0x0a, 0x00, 0x01, 0x00, 0x0b, 0x00, 0x08, 0xf4, 0x01, 0x00, 0x00, 0x60, 0x2c, 0x0a, 0x00, 0x0c,
    0x00, 0x05, 0x0f, 0x00, 0x00, 0x03, 0x20, 0x0d, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x83, 0x80, 0x0e,
    0x00, 0x05, 0x0f, 0x00, 0x00, 0x03, 0x00, 0x0f, 0x00, 0x05, 0x00, 0x64, 0xce, 0x32, 0x80, 0x10,
    0x00, 0x01, 0x84, 0x11, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x20, 0x3e, 0x00, 0x05, 0x01, 0x00,
    0x00, 0x00, 0x00, 0x38, 0x00, 0x05, 0x20, 0x00, 0x00, 0x00, 0x00, 0x12, 0x00, 0x05, 0x07, 0x00,
    0x00, 0x82, 0x80, 0x13, 0x00, 0x05, 0x80, 0x00, 0x00, 0x3a, 0x06, 0x14, 0x00, 0x05, 0x03, 0x00,
    0x00, 0x01, 0x20, 0x15, 0x00, 0x05, 0x03, 0x00, 0x00, 0x81, 0x80, 0x42, 0x00, 0x05, 0x03, 0x00,
    0x00, 0x01, 0x00, 0x16, 0x00, 0x01, 0x80, 0x17, 0x00, 0x05, 0x03, 0x00, 0x00, 0x01, 0x20, 0x18,
    0x00, 0x03, 0x20, 0x00, 0xff, 0x19, 0x00, 0x03, 0x20, 0x00, 0xff, 0x39, 0x00, 0x09, 0x80, 0xfa,
    0x00, 0x00, 0x00, 0x60, 0xea, 0x00, 0x00, 0x3a, 0x00, 0x02, 0x20, 0x01, 0x3b, 0x00, 0x05, 0x07,
    0x00, 0x00, 0x82, 0x80, 0x1a, 0x00, 0x01, 0x20, 0x1b, 0x00, 0x01, 0x80, 0x1c, 0x00, 0x01, 0x20,
    0x1d, 0x00, 0x01, 0x80, 0x1e, 0x00, 0x01, 0x80, 0x1f, 0x00, 0x01, 0x20, 0x21, 0x00, 0x03, 0x80,
    0x00, 0x01, 0x22, 0x00, 0x01, 0x20, 0x23, 0x00, 0x05, 0x20, 0xf0, 0x00, 0xe0, 0x01, 0x24, 0x00,
    0x05, 0x03, 0x00, 0x00, 0x01, 0x20, 0x25, 0x00, 0x01, 0x80, 0x26, 0x00, 0x01, 0x80, 0x27, 0x00,
    0x01, 0x20, 0x28, 0x00, 0x01, 0x20, 0x29, 0x00, 0x01, 0x80, 0x2a, 0x00, 0x01, 0x80, 0x2b, 0x00,
    0x01, 0x80, 0x2c, 0x00, 0x01, 0x80, 0x2d, 0x00, 0x01, 0x80, 0x37, 0x00, 0x01, 0x80, 0x2e, 0x00,
    0x01, 0x80, 0x2f, 0x00, 0x01, 0x20, 0x41, 0x00, 0x09, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x30, 0x00, 0x05, 0x80, 0xe8, 0x03, 0x00, 0x00, 0x35, 0x00, 0x05, 0x80, 0x00, 0x21,
    0x1b, 0x00, 0x36, 0x00, 0x02, 0x80, 0x01, 0x31, 0x00, 0x09, 0x80, 0x14, 0x00, 0x10, 0x0e, 0x14,
    0x00, 0x10, 0x0e, 0x32, 0x00, 0x01, 0x80, 0x33, 0x00, 0x01, 0x80, 0x34, 0x00, 0x05, 0x07, 0x00,
    0x00, 0x82, 0x80, 0x43, 0x00, 0x09, 0x80, 0x08, 0x00, 0x40, 0x00, 0x00, 0x04, 0x00, 0x00,
];

/// `0xC40A` additional state.
const ADDITIONAL_HALO: [u8; 28] = [
    0x0a, 0xc4, 0xa8, 0x61, 0x00, 0x00, 0xfe, 0x01, 0xcc, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00,
];

/// `0xC410`, which names the radar by its serial number, overwritten by
/// [`identity`].
const IDENTITY_HALO: [u8; 74] = [
    0x10, 0xc4, 0x48, 0x00, 0x00, 0x00, 0x02, 0x12, 0x00, 0x31, 0x39, 0x39, 0x39, 0x39, 0x39, 0x30,
    0x30, 0x30, 0x37, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
];

/// `0xC416`. What it says is not known.
const STATE_16_HALO: [u8; 22] = [
    0x16, 0xc4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// `0xC611`, sent with every `0xC401`. What it says is not known. The
/// `0xC600` a HALO also sends is left out: it is the alarm of its guard zone.
const STATE_11: [u8; 3] = [0x11, 0xc6, 0x00];

/// `0xC401`: whether the radar transmits.
fn state_mode(shared: &Shared) -> Vec<u8> {
    let power = shared
        .control(ControlId::Power)
        .and_then(|v| Power::from_value(&serde_json::json!(v as i64)).ok())
        .unwrap_or(Power::Standby);
    let mut report = vec![0u8; STATE_MODE_LENGTH];
    report[0] = STATE_MODE;
    report[1] = CATEGORY_STATE;
    report[STATE_MODE_STATUS] = match power {
        Power::Transmit => STATUS_TRANSMIT,
        Power::Preparing => STATUS_WARMING_UP,
        // A radar that is off or faulted cannot be reached through the
        // plotter either way; the picture stopping says the rest.
        _ => STATUS_STANDBY,
    };
    if power == Power::Preparing {
        let seconds = shared.control(ControlId::WarmupTime).unwrap_or_default();
        let seconds = seconds.max(0.) as u32;
        report[STATE_MODE_WARMUP..][..4].copy_from_slice(&seconds.to_le_bytes());
    }
    report
}

/// `0xC402`: range, gain, sea and rain.
fn state_setup(shared: &Shared, range_m: u32) -> Vec<u8> {
    let mut report = SETUP_HALO.to_vec();
    report[SETUP_MODE] = MODE_CUSTOM;
    let decimeters = range_m.saturating_mul(DECIMETERS_PER_METER);
    report[SETUP_RANGE..][..4].copy_from_slice(&decimeters.to_le_bytes());
    let wire = |id| percent_to_wire(shared.control(id).unwrap_or_default());
    report[SETUP_GAIN_AUTO] = u8::from(shared.control_auto(ControlId::Gain));
    report[SETUP_GAIN] = wire(ControlId::Gain);
    report[SETUP_SEA_AUTO] = u8::from(shared.control_auto(ControlId::Sea));
    report[SETUP_SEA..][..4].copy_from_slice(&(wire(ControlId::Sea) as u32).to_le_bytes());
    // A HALO has no rain switch: rain filtering switched off is level 0.
    report[SETUP_RAIN] = match shared.control_enabled(ControlId::Rain) {
        Some(false) => 0,
        _ => wire(ControlId::Rain),
    };
    report
}

/// `0xC408`: sea clutter as a HALO reports it, and Doppler.
fn state_setup_extended(shared: &Shared) -> Vec<u8> {
    let mut report = SETUP_EXTENDED_HALO.to_vec();
    let sea = shared.control(ControlId::Sea).unwrap_or_default();
    report[SETUP_EXTENDED_SEA] = sea.round().clamp(0., 100.) as u8;
    report[SETUP_EXTENDED_SEA_AUTO_OFFSET] = 0;
    report[SETUP_EXTENDED_DOPPLER] = shared.doppler() as u8;
    report[SETUP_EXTENDED_MODE] = MODE_CUSTOM;
    report
}

/// The reports that change when the plotter changes something.
///
/// The setup report waits for the source radar's range: until then its
/// range would be the one of the radar the report was captured from.
fn state_reports(shared: &Shared) -> Vec<Vec<u8>> {
    let mut reports = vec![state_mode(shared), STATE_11.to_vec()];
    if let Some(range_m) = shared.range_m() {
        reports.push(state_setup(shared, range_m));
    }
    reports.push(state_setup_extended(shared));
    reports
}

/// `0xC403`: which HALO this is.
fn properties(model: Model) -> Vec<u8> {
    let mut report = PROPERTIES_HALO.to_vec();
    report[PROPERTIES_SCANNER_TYPE..][..4].copy_from_slice(&model.scanner_type().to_le_bytes());
    report[PROPERTIES_MAX_RANGE..][..4].copy_from_slice(&max_range_dm(model).to_le_bytes());
    report
}

/// `0xC409`: what this HALO can do.
fn features(model: Model) -> Vec<u8> {
    let mut report = FEATURES_HALO.to_vec();
    if model == Model::Halo20 {
        report[FEATURES_USE_MODES] = USE_MODES_HALO_20;
    }
    report[FEATURES_MAX_RANGE..][..4].copy_from_slice(&max_range_dm(model).to_le_bytes());
    report
}

fn max_range_dm(model: Model) -> u32 {
    model.max_range_nm() * METERS_PER_NAUTICAL_MILE * DECIMETERS_PER_METER
}

/// A report without the bearing alignment of the radar it was captured
/// from: the source radar's own alignment is in its spokes already.
fn without_alignment(report: &[u8], offset: usize) -> Vec<u8> {
    let mut report = report.to_vec();
    report[offset..][..2].fill(0);
    report
}

/// `0xC410`: the serial number the beacon gives.
fn identity() -> Vec<u8> {
    let mut report = IDENTITY_HALO.to_vec();
    report[IDENTITY_SERIAL_NO..][..SERIAL_NO.len()].copy_from_slice(SERIAL_NO);
    report
}

/// The reports that only say what the radar is.
fn identity_reports(model: Model) -> Vec<Vec<u8>> {
    vec![
        properties(model),
        without_alignment(&CONFIG_HALO, CONFIG_ALIGNMENT),
        without_alignment(&INSTALLATION_HALO, INSTALLATION_ALIGNMENT),
        PROPERTIES_EXTENDED_HALO.to_vec(),
        features(model),
        ADDITIONAL_HALO.to_vec(),
        identity(),
        STATE_16_HALO.to_vec(),
    ]
}

pub(super) async fn run(
    socket: UdpSocket,
    shared: Arc<Shared>,
    radars: SharedRadars,
    key: String,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let send = async |report: &[u8]| {
        if let Err(e) = socket.send(report).await {
            log::warn!("Navico HALO report: send failed: {e}");
        }
    };

    let mut interval = tokio::time::interval(REPORT_INTERVAL);
    loop {
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            _ = shared.report_now.notified() => {
                for report in state_reports(&shared) {
                    send(&report).await;
                }
            }
            _ = interval.tick() => {
                for report in state_reports(&shared) {
                    send(&report).await;
                }
                if let Some(info) = radars.get_by_key(&key) {
                    shared.settle_model(&key, Model::for_radar(&info));
                }
                for report in identity_reports(shared.model()) {
                    send(&report).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brand::navico::power_of_status;
    use crate::output::navico::tests::{controls, controls_with_rain_switch};

    #[test]
    fn standby_and_transmit_are_reported_as_a_radar_does() {
        let shared = Shared::new(controls(), Model::Halo20Plus);

        let standby = state_mode(&shared);
        assert_eq!(standby.len(), STATE_MODE_LENGTH);
        assert_eq!(standby[..3], [0x01, 0xc4, STATUS_STANDBY]);

        shared
            .controls
            .set(&ControlId::Power, Power::Transmit as i32 as f64, None)
            .unwrap();
        assert_eq!(state_mode(&shared)[STATE_MODE_STATUS], STATUS_TRANSMIT);
    }

    #[test]
    fn a_warming_up_radar_is_reported_with_the_time_it_still_needs() {
        let shared = Shared::new(controls(), Model::Halo20Plus);
        let set = |id, value| shared.controls.set(&id, value, None).unwrap();
        set(ControlId::WarmupTime, 90.);

        set(ControlId::Power, Power::Preparing as i32 as f64);
        let warming = state_mode(&shared);
        assert_eq!(warming[STATE_MODE_STATUS], STATUS_WARMING_UP);
        assert_eq!(warming[STATE_MODE_WARMUP..][..4], 90u32.to_le_bytes());
        // Mayara reading this report sees a radar that is not ready yet.
        assert_eq!(
            power_of_status(warming[STATE_MODE_STATUS]),
            Some(Power::Preparing)
        );

        // Left over from the warm-up, the time says nothing once it is over.
        set(ControlId::Power, Power::Standby as i32 as f64);
        assert_eq!(state_mode(&shared)[STATE_MODE_WARMUP..][..4], [0; 4]);
    }

    #[test]
    fn rain_switched_off_on_the_radar_is_reported_as_no_rain_filtering() {
        let shared = Shared::new(controls_with_rain_switch(), Model::Halo20Plus);
        let rain = |enabled: bool| {
            shared
                .controls
                .set_value_auto_enabled(&ControlId::Rain, 100., None, Some(enabled))
                .unwrap();
            state_setup(&shared, 1852)[SETUP_RAIN]
        };
        assert_eq!(rain(true), 255);
        assert_eq!(rain(false), 0);
    }

    #[test]
    fn the_setup_report_carries_the_radars_settings() {
        let shared = Shared::new(controls(), Model::Halo20Plus);
        shared.controls.set(&ControlId::Range, 1852., None).unwrap();
        shared
            .controls
            .set(&ControlId::Gain, 50., Some(false))
            .unwrap();
        shared
            .controls
            .set(&ControlId::Sea, 20., Some(true))
            .unwrap();
        shared
            .controls
            .set(&ControlId::Rain, 100., Some(false))
            .unwrap();

        let report = state_setup(&shared, shared.range_m().unwrap());
        assert_eq!(report.len(), SETUP_HALO.len());
        assert_eq!(report[SETUP_MODE], MODE_CUSTOM);
        assert_eq!(report[..2], [0x02, 0xc4]);
        assert_eq!(report[SETUP_RANGE..][..4], 18520u32.to_le_bytes());
        assert_eq!(report[SETUP_GAIN_AUTO], 0);
        assert_eq!(report[SETUP_GAIN], 127);
        assert_eq!(report[SETUP_SEA_AUTO], 1);
        assert_eq!(report[SETUP_SEA], 51);
        assert_eq!(report[SETUP_RAIN], 255);
    }

    #[test]
    fn no_setup_is_reported_until_the_radar_has_a_range() {
        let shared = Shared::new(controls(), Model::Halo20Plus);
        assert!(state_reports(&shared).iter().all(|r| r[0] != SETUP_HALO[0]));

        shared.controls.set(&ControlId::Range, 1852., None).unwrap();
        let reports = state_reports(&shared);
        let setup = reports.iter().find(|r| r[0] == SETUP_HALO[0]).unwrap();
        assert_eq!(setup[SETUP_RANGE..][..4], 18520u32.to_le_bytes());
    }

    #[test]
    fn the_range_the_plotter_asked_for_is_reported_at_once() {
        let shared = Shared::new(controls(), Model::Halo20Plus);
        shared.controls.set(&ControlId::Range, 1852., None).unwrap();
        shared.pending_range.set(3704);

        let report = state_setup(&shared, shared.range_m().unwrap());
        assert_eq!(report[SETUP_RANGE..][..4], 37040u32.to_le_bytes());
    }

    fn u32_at(report: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(report[offset..][..4].try_into().unwrap())
    }

    #[test]
    fn each_halo_says_which_it_is_and_how_far_it_reaches() {
        // The values a real radar of each model was captured reporting.
        for (model, scanner_type, max_range_dm) in [
            (Model::Halo20, 17, 444_480),
            (Model::Halo20Plus, 18, 666_720),
            (Model::Halo24, 16, 888_960),
            (Model::Halo3000, 20, 1_777_920),
        ] {
            let properties = properties(model);
            assert_eq!(u32_at(&properties, PROPERTIES_SCANNER_TYPE), scanner_type);
            assert_eq!(u32_at(&properties, PROPERTIES_MAX_RANGE), max_range_dm);
            assert_eq!(u32_at(&features(model), FEATURES_MAX_RANGE), max_range_dm);
        }
    }

    #[test]
    fn a_halo_20_plus_reports_what_the_real_one_did() {
        assert_eq!(properties(Model::Halo20Plus), PROPERTIES_HALO);
        assert_eq!(features(Model::Halo20Plus), FEATURES_HALO);
    }

    #[test]
    fn a_halo_20_has_no_bird_mode() {
        let features = features(Model::Halo20);
        assert_eq!(features[FEATURES_USE_MODES], 0x17);
        assert_eq!(FEATURES_HALO[FEATURES_USE_MODES], 0x37);
    }

    #[test]
    fn the_bearing_alignment_of_the_captured_radar_is_not_passed_on() {
        let reports = identity_reports(Model::Halo20Plus);
        let config = reports.iter().find(|r| r[0] == CONFIG_HALO[0]).unwrap();
        let installation = reports
            .iter()
            .find(|r| r[0] == INSTALLATION_HALO[0])
            .unwrap();

        assert_ne!(CONFIG_HALO[CONFIG_ALIGNMENT..][..2], [0, 0]);
        assert_eq!(config[CONFIG_ALIGNMENT..][..2], [0, 0]);
        assert_eq!(installation[INSTALLATION_ALIGNMENT..][..2], [0, 0]);
    }

    #[test]
    fn the_radar_is_named_by_the_serial_number_its_beacon_gives() {
        let identity = identity();
        assert_eq!(identity.len(), IDENTITY_HALO.len());
        assert_eq!(
            identity[IDENTITY_SERIAL_NO..][..SERIAL_NO.len()],
            *SERIAL_NO
        );
    }

    #[test]
    fn the_extended_setup_carries_sea_clutter_and_doppler() {
        let shared = Shared::new(controls(), Model::Halo20Plus);
        shared
            .controls
            .set(&ControlId::Sea, 70., Some(false))
            .unwrap();
        let report = state_setup_extended(&shared);
        assert_eq!(report.len(), SETUP_EXTENDED_HALO.len());
        assert_eq!(report[SETUP_EXTENDED_SEA], 70);
        assert_eq!(report[SETUP_EXTENDED_DOPPLER], 0);
        assert_eq!(report[SETUP_EXTENDED_MODE], MODE_CUSTOM);

        shared.controls.set(&ControlId::Doppler, 1., None).unwrap();
        assert_eq!(state_setup_extended(&shared)[SETUP_EXTENDED_DOPPLER], 1);
        shared
            .approaching_only
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(state_setup_extended(&shared)[SETUP_EXTENDED_DOPPLER], 2);
    }
}
