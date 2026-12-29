//! Reports of the emulated Quantum (`232.1.<n>.1:2574`).
//!
//! A plotter learns what the radar is and how it is set from these, and shows
//! a setting as changed only once a report says so; a Quantum does not
//! acknowledge a command in any other way. The reports are a real Q24C's,
//! from `raymarine-quantum1.pcap.gz`, or a real Q24D's, from
//! `q24d-doppler-approaching-1.pcap.gz`, with the source radar's power,
//! range, gain, sea, rain and Doppler written in.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::raymarine::protocol::{
    DOPPLER_MODE_BOTH, FEATURE_DOPPLER, FEATURE_NO_DUAL_RANGE_RESTRICTIONS, FEATURE_QUANTUM,
    MSG_QUANTUM_DOPPLER_STATUS, MSG_QUANTUM_FEATURES,
};
use crate::radar::settings::ControlId;
use crate::radar::{Power, RadarError};

use super::{Model, Serial, Shared};

/// How often the whole state goes out unasked.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// `0x280002` power states.
const STATUS_STANDBY: u8 = 0;
const STATUS_TRANSMIT: u8 = 1;
const STATUS_WARMING_UP: u8 = 2;

/// Offsets into `0x280002`, see `brand::raymarine::report::quantum`.
const STATUS_POWER: usize = 4;
const STATUS_BEARING_OFFSET: usize = 14;
const STATUS_RANGE_INDEX: usize = 20;
const STATUS_MODE: usize = 21;
/// The first of a Quantum's modes, harbor.
const MODE_HARBOR: u8 = 0;
/// The settings of the first mode, harbor, which is the one the radar is
/// reported in. A Quantum keeps a set for each mode.
const STATUS_CONTROLS: usize = 22;
const CONTROLS_GAIN_AUTO: usize = 0;
const CONTROLS_GAIN: usize = 1;
const CONTROLS_SEA_AUTO: usize = 4;
const CONTROLS_SEA: usize = 5;
const CONTROLS_RAIN_ENABLED: usize = 6;
const CONTROLS_RAIN: usize = 7;
#[cfg(test)]
const STATUS_RANGES: usize = 148;

/// Offsets into `0x280001`.
const ATTRIBUTES_SERIAL: usize = 10;
const ATTRIBUTES_ADDRESS: usize = 20;
const ATTRIBUTES_HARDWARE_ADDRESS: usize = 24;

/// The first two numbers of what looks like the radar's hardware address,
/// made one that no manufacturer has, so it cannot be a real unit's.
const LOCAL_HARDWARE_ADDRESS: [u8; 2] = [0x02, 0x00];

/// A feature bit every Quantum sets; what it says is not known.
const FEATURE_UNKNOWN_8: u32 = 1 << 8;

/// `0x280002` status. The state fields are overwritten by [`status`].
const STATUS_Q24C: [u8; 260] = [
    0x02, 0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x78, 0x00,
    0x4b, 0x03, 0x01, 0x01, 0x01, 0x00, 0x00, 0x14, 0x00, 0x32, 0x00, 0x46, 0x00, 0x00, 0x01, 0x4b,
    0x01, 0x32, 0x01, 0x14, 0x00, 0x00, 0x01, 0x4b, 0x01, 0x32, 0x01, 0x0a, 0x01, 0x31, 0x01, 0x5a,
    0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x32, 0x00, 0x00, 0x01, 0x09, 0x00, 0x01, 0x4b,
    0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x01, 0x4b, 0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x01, 0x4b,
    0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x01, 0x5a, 0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01,
    0xa4, 0x00, 0x00, 0x01, 0x10, 0x27, 0x00, 0x00, 0xe0, 0x2e, 0x00, 0x00, 0x99, 0x0c, 0x77, 0x01,
    0x00, 0x00, 0x00, 0x00, 0xf4, 0x01, 0x00, 0x00, 0xdc, 0x05, 0x00, 0x00, 0x08, 0x07, 0x08, 0x07,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00, 0x3f, 0x00, 0x00, 0x00, 0x7d, 0x00, 0x00, 0x00,
    0xfa, 0x00, 0x00, 0x00, 0x77, 0x01, 0x00, 0x00, 0xf4, 0x01, 0x00, 0x00, 0xee, 0x02, 0x00, 0x00,
    0xe8, 0x03, 0x00, 0x00, 0xdc, 0x05, 0x00, 0x00, 0xd0, 0x07, 0x00, 0x00, 0xb8, 0x0b, 0x00, 0x00,
    0xa0, 0x0f, 0x00, 0x00, 0x70, 0x17, 0x00, 0x00, 0x40, 0x1f, 0x00, 0x00, 0xe0, 0x2e, 0x00, 0x00,
    0x80, 0x3e, 0x00, 0x00, 0xc0, 0x5d, 0x00, 0x00, 0x00, 0x7d, 0x00, 0x00, 0x80, 0xbb, 0x00, 0x00,
    0x00, 0xfa, 0x00, 0x00, 0xee, 0x02, 0x00, 0x00, 0xe8, 0x03, 0x00, 0x00, 0x4a, 0x01, 0x1e, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xd0, 0x07, 0x00, 0x00, 0xc4, 0x09, 0x00, 0x00, 0x96, 0x00, 0xd2, 0x00,
    0x00, 0x00, 0x00, 0x00,
];

/// The same of a Q24D.
const STATUS_Q24D: [u8; 260] = [
    0x02, 0x00, 0x28, 0x00, 0x01, 0x00, 0x00, 0x00, 0x03, 0x1e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x4b, 0x03, 0x01, 0x01, 0x08, 0x01, 0x01, 0x41, 0x01, 0x28, 0x00, 0x00, 0x01, 0x0d, 0x00, 0x5c,
    0x01, 0x28, 0x01, 0x02, 0x00, 0x00, 0x01, 0x41, 0x01, 0x28, 0x01, 0x05, 0x01, 0x16, 0x01, 0x5a,
    0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x86, 0x00, 0x00, 0x01, 0x09, 0x00, 0x01, 0x41,
    0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x01, 0x4b, 0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x01, 0x4b,
    0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x01, 0x5a, 0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01,
    0xa4, 0x00, 0x00, 0x01, 0xee, 0x02, 0x00, 0x00, 0xe8, 0x03, 0x00, 0x00, 0x4a, 0x01, 0x1e, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xd0, 0x07, 0x00, 0x00, 0xc4, 0x09, 0x00, 0x00, 0x96, 0x00, 0xd2, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x7a, 0x03, 0x0e, 0x0b, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00, 0x3f, 0x00, 0x00, 0x00, 0x7d, 0x00, 0x00, 0x00,
    0xfa, 0x00, 0x00, 0x00, 0x77, 0x01, 0x00, 0x00, 0xf4, 0x01, 0x00, 0x00, 0xee, 0x02, 0x00, 0x00,
    0xe8, 0x03, 0x00, 0x00, 0xdc, 0x05, 0x00, 0x00, 0xd0, 0x07, 0x00, 0x00, 0xb8, 0x0b, 0x00, 0x00,
    0xa0, 0x0f, 0x00, 0x00, 0x70, 0x17, 0x00, 0x00, 0x40, 0x1f, 0x00, 0x00, 0xe0, 0x2e, 0x00, 0x00,
    0x80, 0x3e, 0x00, 0x00, 0xc0, 0x5d, 0x00, 0x00, 0x00, 0x7d, 0x00, 0x00, 0x80, 0xbb, 0x00, 0x00,
    0x00, 0xfa, 0x00, 0x00, 0x94, 0x11, 0x00, 0x00, 0x70, 0x17, 0x00, 0x00, 0xb2, 0x0c, 0x5e, 0x01,
    0x00, 0x00, 0x00, 0x00, 0x58, 0x02, 0x00, 0x00, 0x34, 0x08, 0x00, 0x00, 0x08, 0x07, 0x08, 0x07,
    0x00, 0x00, 0x00, 0x00,
];

/// `0x280001` attributes. The serial number, address and hardware address
/// are overwritten by [`attributes`].
const ATTRIBUTES_Q24C: [u8; 68] = [
    0x01, 0x00, 0x28, 0x00, 0x45, 0x37, 0x30, 0x32, 0x31, 0x30, 0x30, 0x33, 0x37, 0x30, 0x35, 0x36,
    0x39, 0x00, 0x00, 0x00, 0x9b, 0x00, 0xa8, 0xc0, 0x5c, 0xf8, 0x21, 0xcc, 0x4b, 0xc7, 0x01, 0x3e,
    0x00, 0x00, 0x01, 0x3e, 0x02, 0x69, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x04, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x01, 0xca, 0x0d, 0x04, 0x02, 0x2c, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
];

/// The same of a Q24D. The last numbers before the zeros change from one
/// report to the next on a real one.
const ATTRIBUTES_Q24D: [u8; 68] = [
    0x01, 0x00, 0x28, 0x00, 0x45, 0x37, 0x30, 0x34, 0x39, 0x38, 0x30, 0x38, 0x36, 0x32, 0x37, 0x35,
    0x31, 0x00, 0x00, 0x00, 0xb5, 0x00, 0xa8, 0xc0, 0x18, 0x2c, 0x65, 0xf6, 0xdb, 0xe9, 0x02, 0x3b,
    0x00, 0x00, 0x02, 0x3b, 0x02, 0x1e, 0x01, 0x44, 0x01, 0x44, 0x01, 0x44, 0x02, 0x04, 0x00, 0x00,
    0xfb, 0x00, 0x01, 0x01, 0xd4, 0x0d, 0x34, 0x01, 0x3f, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
];

impl Model {
    fn status(self) -> &'static [u8; 260] {
        match self {
            Self::Q24c => &STATUS_Q24C,
            Self::Q24d => &STATUS_Q24D,
        }
    }

    fn attributes(self) -> &'static [u8; 68] {
        match self {
            Self::Q24c => &ATTRIBUTES_Q24C,
            Self::Q24d => &ATTRIBUTES_Q24D,
        }
    }
}

/// `0x280007`: what the radar can do, which decides the controls the plotter
/// offers. A Q24C's: no Doppler, no target tracking, no sector blanking. A
/// Q24D's with Doppler alone: its target tracking and sector blanking are
/// not passed on.
fn features(model: Model) -> Vec<u8> {
    let mut features = FEATURE_UNKNOWN_8 | FEATURE_NO_DUAL_RANGE_RESTRICTIONS | FEATURE_QUANTUM;
    if model == Model::Q24d {
        features |= FEATURE_DOPPLER;
    }
    let mut report = MSG_QUANTUM_FEATURES.to_le_bytes().to_vec();
    report.extend_from_slice(&features.to_le_bytes());
    report
}

/// `0x280001`: which unit this is.
fn attributes(local_addr: Ipv4Addr, model: Model) -> Vec<u8> {
    let mut report = model.attributes().to_vec();
    let serial = Serial::new(local_addr).digits();
    report[ATTRIBUTES_SERIAL..][..serial.len()].copy_from_slice(serial.as_bytes());
    report[ATTRIBUTES_ADDRESS..][..4].copy_from_slice(&u32::from(local_addr).to_le_bytes());
    report[ATTRIBUTES_HARDWARE_ADDRESS..][..2].copy_from_slice(&LOCAL_HARDWARE_ADDRESS);
    report[ATTRIBUTES_HARDWARE_ADDRESS + 2..][..4].copy_from_slice(&local_addr.octets());
    report
}

/// `0x280002`: power, range, gain, sea and rain.
fn status(shared: &Shared) -> Vec<u8> {
    let mut report = shared.model().status().to_vec();
    report[STATUS_MODE] = MODE_HARBOR;

    let power = shared
        .control(ControlId::Power)
        .and_then(|v| Power::from_value(&serde_json::json!(v as i64)).ok())
        .unwrap_or(Power::Standby);
    report[STATUS_POWER] = match power {
        Power::Transmit => STATUS_TRANSMIT,
        Power::Preparing => STATUS_WARMING_UP,
        // A radar that is off or faulted cannot be reached through the
        // plotter either way; the picture stopping says the rest.
        _ => STATUS_STANDBY,
    };
    // The source radar's picture arrives aligned already.
    report[STATUS_BEARING_OFFSET..][..2].copy_from_slice(&0i16.to_le_bytes());
    if let Some(index) = shared.range_index() {
        report[STATUS_RANGE_INDEX] = index;
    }

    let percent = |id| shared.control(id).unwrap_or_default().clamp(0., 100.) as u8;
    let controls = &mut report[STATUS_CONTROLS..];
    controls[CONTROLS_GAIN_AUTO] = u8::from(shared.control_auto(ControlId::Gain));
    controls[CONTROLS_GAIN] = percent(ControlId::Gain);
    controls[CONTROLS_SEA_AUTO] = u8::from(shared.control_auto(ControlId::Sea));
    controls[CONTROLS_SEA] = percent(ControlId::Sea);
    // A radar without a rain switch filters rain whenever the level is not
    // zero, so its switch is shown as on: shown as off, the plotter would
    // have no way to raise the level again.
    controls[CONTROLS_RAIN_ENABLED] =
        u8::from(shared.control_enabled(ControlId::Rain).unwrap_or(true));
    controls[CONTROLS_RAIN] = percent(ControlId::Rain);
    report
}

/// `0x280030`: the Doppler mode of each of a Q24D's two ranges, and a third
/// number that a real one always has at 1. A plotter that reads 0 there
/// shows its Doppler switch as off whatever the mode. The second range is
/// not shown.
const DOPPLER_STATUS_ALWAYS: u8 = 1;

fn doppler_status(shared: &Shared) -> Vec<u8> {
    let mode = if shared.doppler_on() {
        DOPPLER_MODE_BOTH
    } else {
        0
    };
    let mut report = MSG_QUANTUM_DOPPLER_STATUS.to_le_bytes().to_vec();
    report.extend_from_slice(&[mode, 0, DOPPLER_STATUS_ALWAYS, 0]);
    report
}

/// `0x280031`, which a Q24D sends after every Doppler status: whether Doppler
/// is on, and a number that is the same in every capture.
const MSG_DOPPLER_ACTIVE: u32 = 0x280031;
const DOPPLER_ACTIVE_UNKNOWN: u16 = 0x0136;

fn doppler_active(shared: &Shared) -> Vec<u8> {
    let mut report = MSG_DOPPLER_ACTIVE.to_le_bytes().to_vec();
    report.extend_from_slice(&[u8::from(shared.doppler_on()), 0]);
    report.extend_from_slice(&DOPPLER_ACTIVE_UNKNOWN.to_le_bytes());
    report
}

/// The state a plotter waits for after a command.
fn state(shared: &Shared) -> Vec<Vec<u8>> {
    let mut reports = vec![status(shared)];
    if shared.model() == Model::Q24d {
        reports.push(doppler_status(shared));
        reports.push(doppler_active(shared));
    }
    reports
}

pub(super) async fn run(
    local_addr: Ipv4Addr,
    socket: UdpSocket,
    shared: Arc<Shared>,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let send = async |report: &[u8]| {
        if let Err(e) = socket.send(report).await {
            log::warn!("Quantum report: send failed: {e}");
        }
    };
    let mut interval = tokio::time::interval(REPORT_INTERVAL);
    loop {
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            _ = shared.report_now.notified() => {}
            _ = interval.tick() => {
                let model = shared.model();
                send(&features(model)).await;
                send(&attributes(local_addr, model)).await;
            }
        }
        for report in state(&shared) {
            send(&report).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::raymarine::tests::{controls, controls_with_rain_switch};
    use crate::output::raymarine::{RANGES_MILLI_NM, range_index_to_meters};

    fn set(shared: &Shared, id: ControlId, value: f64) {
        shared.controls.set(&id, value, None).unwrap();
    }

    #[test]
    fn the_features_are_a_real_q24cs() {
        assert_eq!(
            features(Model::Q24c),
            [0x07, 0x00, 0x28, 0x00, 0x00, 0x19, 0x00, 0x00]
        );
    }

    #[test]
    fn a_q24d_says_it_has_doppler_and_what_it_is_set_to() {
        use crate::output::raymarine::tests::controls_with_doppler;

        // A real Q24D's features with Doppler alone of what it adds.
        assert_eq!(
            features(Model::Q24d),
            [0x07, 0x00, 0x28, 0x00, 0x00, 0x19, 0x08, 0x00]
        );
        let report = attributes(Ipv4Addr::new(198, 18, 0, 2), Model::Q24d);
        assert_eq!(&report[4..17], b"E704980100002");

        let shared = Shared::new(controls_with_doppler(), Model::Q24d);
        // As a real one reports Doppler off, and on for its first range.
        assert_eq!(
            state(&shared)[1..],
            [
                [0x30, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x00],
                [0x31, 0x00, 0x28, 0x00, 0x00, 0x00, 0x36, 0x01]
            ]
        );
        set(&shared, ControlId::Doppler, 1.);
        assert_eq!(
            state(&shared)[1..],
            [
                [0x30, 0x00, 0x28, 0x00, 0x03, 0x00, 0x01, 0x00],
                [0x31, 0x00, 0x28, 0x00, 0x01, 0x00, 0x36, 0x01]
            ]
        );
        assert_eq!(status(&shared)[STATUS_MODE], MODE_HARBOR);
    }

    /// A radar may say only after it was found that it has Doppler. From
    /// then on a plotter must be told of a Q24D everywhere it looks.
    #[test]
    fn a_radar_found_to_have_doppler_is_a_q24d_from_then_on() {
        use crate::output::raymarine::beacon::beacons;
        use crate::output::raymarine::tests::controls_with_doppler;

        let addr = Ipv4Addr::new(198, 18, 0, 2);
        let shared = Shared::new(controls_with_doppler(), Model::Q24c);
        assert_eq!(beacons(addr, shared.model()), beacons(addr, Model::Q24c));
        assert_eq!(state(&shared).len(), 1);

        shared.settle_model("test", Model::Q24d);

        assert_eq!(beacons(addr, shared.model()), beacons(addr, Model::Q24d));
        assert_ne!(beacons(addr, Model::Q24d), beacons(addr, Model::Q24c));
        let reports = state(&shared);
        assert_eq!(reports.len(), 3);
        assert_eq!(reports[1][..4], MSG_QUANTUM_DOPPLER_STATUS.to_le_bytes());
        assert_eq!(reports[2][..4], MSG_DOPPLER_ACTIVE.to_le_bytes());
    }

    #[test]
    fn a_q24c_reports_no_doppler() {
        let shared = Shared::new(controls(), Model::Q24c);
        assert_eq!(state(&shared).len(), 1);
    }

    #[test]
    fn the_attributes_name_this_unit_and_no_real_one() {
        let report = attributes(Ipv4Addr::new(198, 18, 0, 2), Model::Q24c);
        assert_eq!(report.len(), ATTRIBUTES_Q24C.len());
        assert_eq!(&report[4..17], b"E702100100002");
        assert_eq!(report[20..24], [2, 0, 18, 198]);
        assert_eq!(report[24..30], [0x02, 0x00, 198, 18, 0, 2]);
        assert_eq!(report[30..], ATTRIBUTES_Q24C[30..]);
    }

    #[test]
    fn the_range_table_is_the_one_ranges_are_named_by() {
        let table: Vec<u32> = STATUS_Q24C[STATUS_RANGES..][..RANGES_MILLI_NM.len() * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|entry| u32::from_le_bytes(*entry))
            .collect();
        assert_eq!(table, RANGES_MILLI_NM);
    }

    #[test]
    fn the_radar_is_reported_in_the_mode_whose_settings_are_written() {
        let shared = Shared::new(controls(), Model::Q24c);
        assert_eq!(status(&shared)[STATUS_MODE], MODE_HARBOR);
    }

    #[test]
    fn power_and_range_are_reported_as_a_quantum_does() {
        let shared = Shared::new(controls(), Model::Q24c);
        let standby = status(&shared);
        assert_eq!(standby.len(), STATUS_Q24C.len());
        assert_eq!(standby[STATUS_POWER], STATUS_STANDBY);
        assert_eq!(standby[STATUS_BEARING_OFFSET..][..2], [0, 0]);

        set(&shared, ControlId::Power, Power::Transmit as u32 as f64);
        set(
            &shared,
            ControlId::Range,
            range_index_to_meters(6).unwrap() as f64,
        );
        let transmitting = status(&shared);
        assert_eq!(transmitting[STATUS_POWER], STATUS_TRANSMIT);
        assert_eq!(transmitting[STATUS_RANGE_INDEX], 6);
    }

    #[test]
    fn gain_sea_and_rain_are_reported_in_percent() {
        let shared = Shared::new(controls(), Model::Q24c);
        set(&shared, ControlId::Gain, 42.);
        set(&shared, ControlId::Sea, 17.);
        set(&shared, ControlId::Rain, 5.);

        let controls = &status(&shared)[STATUS_CONTROLS..][..8];
        assert_eq!(controls[CONTROLS_GAIN_AUTO], 0);
        assert_eq!(controls[CONTROLS_GAIN], 42);
        assert_eq!(controls[CONTROLS_SEA_AUTO], 0);
        assert_eq!(controls[CONTROLS_SEA], 17);
        assert_eq!(controls[CONTROLS_RAIN_ENABLED], 1);
        assert_eq!(controls[CONTROLS_RAIN], 5);
    }

    #[test]
    fn a_rain_switch_is_reported_as_the_radar_has_it() {
        let shared = Shared::new(controls_with_rain_switch(), Model::Q24c);
        assert_eq!(status(&shared)[STATUS_CONTROLS + CONTROLS_RAIN_ENABLED], 0);
    }
}
