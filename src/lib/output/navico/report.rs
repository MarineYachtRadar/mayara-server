//! State reports of the emulated 3G (`236.6.7.9:6679`).
//!
//! A plotter learns what the radar is and how it is set from these, and shows
//! a setting as changed only once a report says so. The reports that describe
//! the radar itself are a real Broadband 3G's, byte for byte; the two that
//! carry state are that radar's too, with the source radar's power, range,
//! gain, sea and rain written into them.

use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::navico::protocol::{CATEGORY_STATE, STATE_MODE};
use crate::radar::settings::ControlId;
use crate::radar::{Power, RadarError};

use super::{Shared, percent_to_wire};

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

// Reports of a Broadband 3G, from `3g-with-mayara.pcap`.

/// `0xC402` setup. The state fields are overwritten by [`state_setup`].
const SETUP_3G: [u8; 99] = [
    0x02, 0xc4, 0x16, 0x12, 0x00, 0x00, 0x00, 0xff, 0x01, 0x00, 0x00, 0x00, 0x87, 0x01, 0x00, 0x00,
    0x00, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00,
];

/// `0xC403` properties: scanner type 12 (a 3G), 24 NM maximum range.
const PROPERTIES_3G: [u8; 129] = [
    0x03, 0xc4, 0x01, 0x00, 0x06, 0x00, 0x1b, 0x00, 0x04, 0x00, 0x00, 0x00, 0xec, 0x07, 0x00, 0x00,
    0x00, 0x00, 0x5c, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x00,
    0x00, 0x00, 0xc9, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x40, 0xc8, 0x06, 0x00, 0x02, 0x00,
    0x02, 0x00, 0x03, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x44, 0x00, 0x65, 0x00, 0x63, 0x00,
    0x20, 0x00, 0x31, 0x00, 0x32, 0x00, 0x20, 0x00, 0x32, 0x00, 0x30, 0x00, 0x31, 0x00, 0x36, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x00, 0x30, 0x00, 0x3a, 0x00,
    0x30, 0x00, 0x32, 0x00, 0x3a, 0x00, 0x32, 0x00, 0x38, 0x00, 0x20, 0x00, 0x31, 0x00, 0x37, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00,
];

/// `0xC404` configuration: no bearing alignment, no blanking sectors.
const CONFIG_3G: [u8; 66] = [
    0x04, 0xc4, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0xb8, 0x0b, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x0a, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00,
];

/// `0xC407` extended properties.
const PROPERTIES_EXTENDED_3G: [u8; 188] = [
    0x07, 0xc4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x9a, 0x9d, 0x06, 0x00, 0x6a, 0x80, 0x03, 0x00,
    0xef, 0x23, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00,
    0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// `0xC408` extended setup.
const SETUP_EXTENDED_3G: [u8; 18] = [
    0x08, 0xc4, 0x01, 0x03, 0x01, 0x01, 0x00, 0x00, 0x00, 0xbd, 0x68, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00,
];

/// `0xC409` features.
const FEATURES_3G: [u8; 13] = [
    0x09, 0xc4, 0x01, 0x00, 0x01, 0x01, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00,
];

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
    let mut report = SETUP_3G.to_vec();
    let decimeters = range_m.saturating_mul(DECIMETERS_PER_METER);
    report[SETUP_RANGE..][..4].copy_from_slice(&decimeters.to_le_bytes());
    let wire = |id| percent_to_wire(shared.control(id).unwrap_or_default());
    report[SETUP_GAIN_AUTO] = u8::from(shared.control_auto(ControlId::Gain));
    report[SETUP_GAIN] = wire(ControlId::Gain);
    report[SETUP_SEA_AUTO] = u8::from(shared.control_auto(ControlId::Sea));
    report[SETUP_SEA..][..4].copy_from_slice(&(wire(ControlId::Sea) as u32).to_le_bytes());
    // A 3G has no rain switch: rain filtering switched off is level 0.
    report[SETUP_RAIN] = match shared.control_enabled(ControlId::Rain) {
        Some(false) => 0,
        _ => wire(ControlId::Rain),
    };
    report
}

/// The two reports that change when the plotter changes something.
///
/// The setup report waits for the source radar's range: until then its
/// range would be the one of the radar the report was captured from.
fn state_reports(shared: &Shared) -> Vec<Vec<u8>> {
    let mut reports = vec![state_mode(shared)];
    if let Some(range_m) = shared.range_m() {
        reports.push(state_setup(shared, range_m));
    }
    reports
}

/// The reports that only say what the radar is.
const IDENTITY_REPORTS: [&[u8]; 5] = [
    &PROPERTIES_3G,
    &CONFIG_3G,
    &PROPERTIES_EXTENDED_3G,
    &SETUP_EXTENDED_3G,
    &FEATURES_3G,
];

pub(super) async fn run(
    socket: UdpSocket,
    shared: Arc<Shared>,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let send = async |report: &[u8]| {
        if let Err(e) = socket.send(report).await {
            log::warn!("Navico 3G report: send failed: {e}");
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
                for report in IDENTITY_REPORTS {
                    send(report).await;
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
    fn standby_and_transmit_are_reported_as_a_3g_does() {
        let shared = Shared::new(controls());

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
        let shared = Shared::new(controls());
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
        let shared = Shared::new(controls_with_rain_switch());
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
        let shared = Shared::new(controls());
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
        assert_eq!(report.len(), SETUP_3G.len());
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
        let shared = Shared::new(controls());
        assert_eq!(state_reports(&shared).len(), 1, "the mode only");

        shared.controls.set(&ControlId::Range, 1852., None).unwrap();
        let reports = state_reports(&shared);
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[1][SETUP_RANGE..][..4], 18520u32.to_le_bytes());
    }

    #[test]
    fn the_range_the_plotter_asked_for_is_reported_at_once() {
        let shared = Shared::new(controls());
        shared.controls.set(&ControlId::Range, 1852., None).unwrap();
        shared.pending_range.set(3704);

        let report = state_setup(&shared, shared.range_m().unwrap());
        assert_eq!(report[SETUP_RANGE..][..4], 37040u32.to_le_bytes());
    }
}
