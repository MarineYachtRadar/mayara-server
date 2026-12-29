//! Commands a plotter sends the emulated Quantum (its own address, port 2575).
//!
//! A command is eight bytes: two that say which, the two of the Quantum
//! family, and four of value. A setting that has a channel — the Quantum 2
//! has two ranges — takes the channel in the first value byte and the value
//! in the second; power takes its value in the first.
//!
//! Besides commands a plotter sends the radar it shows a heartbeat every
//! second and its heading and position ten times a second. Those are what
//! says a plotter is listening.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;

use serde_json::json;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::raymarine::protocol::{
    CMD_Q_DOPPLER, CMD_Q_GAIN_MODE, CMD_Q_GAIN_VALUE, CMD_Q_POWER, CMD_Q_RAIN_ENABLE,
    CMD_Q_RAIN_VALUE, CMD_Q_RANGE, CMD_Q_SEA_MODE, CMD_Q_SEA_VALUE,
};
use crate::network::{self, SocketType};
use crate::output::{Replies, next_reply, supersede};
use crate::radar::settings::{ControlId, ControlValue};
use crate::radar::{Power, RadarError};
use crate::replay::RadarSocket;

use super::{COMMAND_PORT, Model, Shared, range_index_to_meters};

/// Replies to forwarded commands that may queue up before they are read.
const REPLY_CHANNEL_DEPTH: usize = 16;

/// What every message to or from a Quantum carries after its two lead bytes.
const QUANTUM_FAMILY: [u8; 2] = [0x28, 0x00];

const COMMAND_LENGTH: usize = 8;
/// Where power has its value, and the other settings their channel.
const VALUE_FIRST: usize = 4;
/// Where a setting with a channel has its value.
const VALUE_SECOND: usize = 5;

/// The Doppler control of a source radar: off, and the first of its modes.
const DOPPLER_OFF: f64 = 0.;
const DOPPLER_FIRST_MODE: f64 = 1.;

const POWER_STANDBY: u8 = 0;
const POWER_TRANSMIT: u8 = 1;

/// The gain level as an Axiom sends it; `CMD_Q_GAIN_VALUE` is how older
/// software does.
const CMD_GAIN_VALUE_AXIOM: [u8; 2] = [0x02, 0x03];

pub(super) async fn run(
    mut socket: RadarSocket,
    shared: Arc<Shared>,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel::<ControlValue>(REPLY_CHANNEL_DEPTH);
    let mut range_reply: Option<Replies> = None;
    let mut buffer = Vec::with_capacity(1500);

    loop {
        buffer.clear();
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            Some(reply) = reply_rx.recv() => log_rejection(&reply),
            reply = next_reply(&mut range_reply) => match reply {
                Some(reply) => range_answered(&shared, &reply),
                None => range_reply = None,
            },
            received = socket.recv_buf_from(&mut buffer) => {
                if received.is_err() {
                    continue;
                }
                if let Some(replies) = handle(&buffer, &shared, &reply_tx) {
                    supersede(&mut range_reply, replies, log_rejection);
                }
            }
        }
    }
}

fn log_rejection(reply: &ControlValue) {
    if let Some(error) = &reply.error {
        log::warn!("Quantum command: {:?} rejected: {error}", reply.id);
    }
}

/// The radar answered the latest range request. A range it refused is no
/// longer reported to the plotter as the one in use.
fn range_answered(shared: &Shared, reply: &ControlValue) {
    log_rejection(reply);
    if reply.error.is_some() {
        shared.pending_range.clear();
        shared.report_now.notify_one();
    }
}

/// The socket a plotter's commands arrive on.
pub(super) fn listen(local_addr: Ipv4Addr) -> std::io::Result<RadarSocket> {
    network::create_udp_listen(
        &SocketAddrV4::new(local_addr, COMMAND_PORT),
        &local_addr,
        SocketType::Unicast,
    )
}

/// Act on one datagram sent to the command port. A range request returns
/// the channel its answer comes on.
fn handle(
    datagram: &[u8],
    shared: &Shared,
    reply_tx: &tokio::sync::mpsc::Sender<ControlValue>,
) -> Option<Replies> {
    // Only what a plotter sends a Quantum counts as one listening: anything
    // else that reaches the port must not keep the radar from standing down.
    if datagram.get(2..4) != Some(&QUANTUM_FAMILY) {
        return None;
    }
    shared.plotter.heard();

    if datagram.len() != COMMAND_LENGTH {
        return None;
    }
    let Some(control) = decode(datagram, shared) else {
        log::debug!("Quantum command: {datagram:02x?} is not passed on");
        return None;
    };
    log::debug!("Quantum command: {datagram:02x?} -> {control:?}");

    let range_m = (control.id == ControlId::Range)
        .then(|| control.as_f64().ok())
        .flatten();
    let mut replies = None;
    let reply_tx = match range_m {
        Some(_) => {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            replies = Some(rx);
            tx
        }
        None => reply_tx.clone(),
    };
    match shared.controls.process_plotter_request(control, reply_tx) {
        // The range is reported as wanted until the radar acts on it, see
        // `PendingRange`.
        Ok(()) => {
            if let Some(meters) = range_m {
                shared.pending_range.set(meters as u32);
            }
        }
        Err(e) => {
            replies = None;
            log::warn!("Quantum command: {datagram:02x?} cannot be forwarded: {e}");
        }
    }
    // A Quantum confirms a command by reporting its new state.
    shared.report_now.notify_one();
    replies
}

/// The control change a command asks for, if it is one the emulation passes
/// on.
fn decode(datagram: &[u8], shared: &Shared) -> Option<ControlValue> {
    let lead = [datagram[0], datagram[1]];
    let first = datagram[VALUE_FIRST];
    let second = datagram[VALUE_SECOND];
    let percent = second as f64;

    if lead == CMD_Q_POWER {
        let power = match first {
            POWER_STANDBY => Power::Standby,
            POWER_TRANSMIT => Power::Transmit,
            // Putting the radar to sleep, and states a plotter cannot ask
            // for.
            _ => return None,
        };
        Some(ControlValue::new(ControlId::Power, json!(power as u32)))
    } else if lead == CMD_Q_RANGE {
        let meters = range_index_to_meters(second)?;
        Some(ControlValue::new(ControlId::Range, json!(meters)))
    } else if lead == CMD_Q_GAIN_MODE {
        Some(automatic(ControlId::Gain, second != 0, shared))
    } else if lead == CMD_GAIN_VALUE_AXIOM || lead == CMD_Q_GAIN_VALUE {
        Some(level(ControlId::Gain, percent))
    } else if lead == CMD_Q_SEA_MODE {
        Some(automatic(ControlId::Sea, second != 0, shared))
    } else if lead == CMD_Q_SEA_VALUE {
        Some(level(ControlId::Sea, percent))
    } else if lead == CMD_Q_RAIN_ENABLE {
        Some(rain_switch(second != 0, shared))
    } else if lead == CMD_Q_RAIN_VALUE {
        Some(ControlValue {
            enabled: shared.control_enabled(ControlId::Rain).map(|_| true),
            ..level(ControlId::Rain, percent)
        })
    } else if lead == CMD_Q_DOPPLER && shared.model() == Model::Q24d {
        Some(doppler(second != 0, shared))
    } else {
        None
    }
}

/// A control set to a level by hand.
fn level(id: ControlId, percent: f64) -> ControlValue {
    ControlValue {
        auto: Some(false),
        ..ControlValue::new(id, json!(percent))
    }
}

/// A control switched to automatic, or back to the level it had.
fn automatic(id: ControlId, automatic: bool, shared: &Shared) -> ControlValue {
    if automatic {
        ControlValue {
            auto: Some(true),
            value: None,
            ..ControlValue::new(id, serde_json::Value::Null)
        }
    } else {
        level(id, shared.control(id).unwrap_or_default())
    }
}

/// Doppler switched on or off. A radar with several Doppler modes keeps the
/// one it is in when it is on already.
fn doppler(on: bool, shared: &Shared) -> ControlValue {
    let mode = match shared.control(ControlId::Doppler) {
        _ if !on => DOPPLER_OFF,
        Some(mode) if mode >= DOPPLER_FIRST_MODE => mode,
        _ => DOPPLER_FIRST_MODE,
    };
    ControlValue::new(ControlId::Doppler, json!(mode))
}

/// Rain filtering switched on or off. A radar without such a switch stops
/// filtering at level zero, and is left alone when asked to switch on: the
/// level that follows does that.
fn rain_switch(on: bool, shared: &Shared) -> ControlValue {
    let current = shared.control(ControlId::Rain).unwrap_or_default();
    match shared.control_enabled(ControlId::Rain) {
        Some(_) => ControlValue {
            enabled: Some(on),
            ..level(ControlId::Rain, current)
        },
        None => level(ControlId::Rain, if on { current } else { 0. }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::raymarine::tests::{controls, controls_with_rain_switch};

    fn decoded(packet: &[u8; 8]) -> Option<ControlValue> {
        decode(packet, &Shared::new(controls(), Model::Q24c))
    }

    #[test]
    fn the_transmit_button_powers_the_radar() {
        let on = decoded(&[0x10, 0x00, 0x28, 0x00, 0x01, 0x00, 0x00, 0x00]).unwrap();
        assert_eq!(on.id, ControlId::Power);
        assert_eq!(on.value, Some(json!(Power::Transmit as u32)));

        let off = decoded(&[0x10, 0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00]).unwrap();
        assert_eq!(off.value, Some(json!(Power::Standby as u32)));
    }

    #[test]
    fn putting_the_radar_to_sleep_is_not_passed_on() {
        assert!(decoded(&[0x10, 0x00, 0x28, 0x00, 0x03, 0x00, 0x00, 0x00]).is_none());
    }

    #[test]
    fn a_range_is_taken_from_its_place_in_the_table() {
        // As a plotter sent it to a wired Quantum, for 1/16 NM.
        let range = decoded(&[0x01, 0x01, 0x28, 0x00, 0x00, 0x01, 0x00, 0x00]).unwrap();
        assert_eq!(range.id, ControlId::Range);
        assert_eq!(range.value, Some(json!(117)));

        assert!(decoded(&[0x01, 0x01, 0x28, 0x00, 0x00, 0x14, 0x00, 0x00]).is_none());
    }

    #[test]
    fn gain_and_sea_take_a_level_or_automatic() {
        let gain = decoded(&[0x02, 0x03, 0x28, 0x00, 0x00, 0x2a, 0x00, 0x00]).unwrap();
        assert_eq!(gain.id, ControlId::Gain);
        assert_eq!(gain.value, Some(json!(42.)));
        assert_eq!(gain.auto, Some(false));

        let older = decoded(&[0x02, 0x83, 0x28, 0x00, 0x00, 0x2a, 0x00, 0x00]).unwrap();
        assert_eq!(older.value, Some(json!(42.)));

        let sea_auto = decoded(&[0x05, 0x03, 0x28, 0x00, 0x00, 0x01, 0x00, 0x00]).unwrap();
        assert_eq!(sea_auto.id, ControlId::Sea);
        assert_eq!(sea_auto.auto, Some(true));
        assert_eq!(sea_auto.value, None);

        let sea = decoded(&[0x06, 0x03, 0x28, 0x00, 0x00, 0x11, 0x00, 0x00]).unwrap();
        assert_eq!(sea.value, Some(json!(17.)));
    }

    #[test]
    fn leaving_automatic_keeps_the_level_the_radar_had() {
        let shared = Shared::new(controls(), Model::Q24c);
        shared.controls.set(&ControlId::Gain, 61., None).unwrap();

        let manual = decode(&[0x01, 0x03, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00], &shared).unwrap();
        assert_eq!(manual.auto, Some(false));
        assert_eq!(manual.value, Some(json!(61.)));
    }

    #[test]
    fn the_rain_switch_is_level_zero_on_a_radar_without_one() {
        let shared = Shared::new(controls(), Model::Q24c);
        shared.controls.set(&ControlId::Rain, 30., None).unwrap();

        let off = decode(&[0x0b, 0x03, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00], &shared).unwrap();
        assert_eq!(off.value, Some(json!(0.)));
        assert_eq!(off.enabled, None);

        let on = decode(&[0x0b, 0x03, 0x28, 0x00, 0x00, 0x01, 0x00, 0x00], &shared).unwrap();
        assert_eq!(on.value, Some(json!(30.)));
    }

    #[test]
    fn the_rain_switch_is_passed_on_to_a_radar_that_has_one() {
        let shared = Shared::new(controls_with_rain_switch(), Model::Q24c);
        shared.controls.set(&ControlId::Rain, 30., None).unwrap();

        let off = decode(&[0x0b, 0x03, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00], &shared).unwrap();
        assert_eq!(off.enabled, Some(false));
        assert_eq!(off.value, Some(json!(30.)));

        let level = decode(&[0x0c, 0x03, 0x28, 0x00, 0x00, 0x28, 0x00, 0x00], &shared).unwrap();
        assert_eq!(level.enabled, Some(true));
        assert_eq!(level.value, Some(json!(40.)));
    }

    #[test]
    fn doppler_is_switched_on_a_q24d_and_keeps_the_mode_the_radar_is_in() {
        use crate::output::raymarine::tests::controls_with_doppler;

        // As an Axiom sent them to a Q24D.
        const ON: [u8; 8] = [0x17, 0x03, 0x28, 0x00, 0x00, 0x03, 0x00, 0x00];
        const OFF: [u8; 8] = [0x17, 0x03, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00];
        let shared = Shared::new(controls_with_doppler(), Model::Q24d);
        let mode = |packet| decode(packet, &shared).and_then(|c| c.as_f64().ok());

        assert_eq!(mode(&ON), Some(1.));
        assert_eq!(mode(&OFF), Some(0.));
        shared.controls.set(&ControlId::Doppler, 2., None).unwrap();
        assert_eq!(mode(&ON), Some(2.));

        // A Q24C has no Doppler to switch.
        assert!(decode(&ON, &Shared::new(controls(), Model::Q24c)).is_none());
    }

    #[test]
    fn a_heartbeat_says_a_plotter_is_listening_and_changes_nothing() {
        use crate::brand::raymarine::protocol::HEARTBEAT_QUANTUM_1S;

        let shared = Shared::new(controls(), Model::Q24c);
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);
        assert!(!shared.plotter.is_listening());

        assert!(handle(b"ABCDEFGHIJKLMNOP", &shared, &reply_tx).is_none());
        assert!(!shared.plotter.is_listening());

        assert!(handle(&HEARTBEAT_QUANTUM_1S, &shared, &reply_tx).is_none());
        assert!(shared.plotter.is_listening());
    }

    const RANGE_THREE_QUARTER_NM: [u8; 8] = [0x01, 0x01, 0x28, 0x00, 0x00, 0x06, 0x00, 0x00];

    #[test]
    fn a_range_is_forwarded_in_meters_and_remembered() {
        let shared = Shared::new(controls(), Model::Q24c);
        let mut updates = shared.controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        handle(&RANGE_THREE_QUARTER_NM, &shared, &reply_tx);

        let control = updates.try_recv().unwrap().control_value;
        assert_eq!(control.id, ControlId::Range);
        assert_eq!(control.as_f64().unwrap(), 1389.0);
        assert_eq!(
            shared.range_index(),
            Some(6),
            "reported before the radar acts"
        );
    }

    /// The plotter is told the range it asked for until the radar reports
    /// it. A radar that refuses the request must not leave that standing.
    #[test]
    fn a_range_the_radar_refuses_is_dropped_at_once() {
        let shared = Shared::new(controls(), Model::Q24c);
        let _updates = shared.controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        let replies = handle(&RANGE_THREE_QUARTER_NM, &shared, &reply_tx);
        assert!(
            replies.is_some(),
            "a range request has an answer of its own"
        );
        assert_eq!(shared.range_index(), Some(6));

        let refused = ControlValue {
            error: Some("cannot reach the radar".to_string()),
            ..ControlValue::new(ControlId::Range, json!(1389))
        };
        range_answered(&shared, &refused);
        assert_eq!(shared.range_index(), None);
    }

    /// Nobody takes commands for the radar: its receiver is gone.
    #[test]
    fn a_range_that_cannot_be_forwarded_is_not_reported() {
        let shared = Shared::new(controls(), Model::Q24c);
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        handle(&RANGE_THREE_QUARTER_NM, &shared, &reply_tx);

        assert_eq!(shared.range_index(), None);
    }
}
