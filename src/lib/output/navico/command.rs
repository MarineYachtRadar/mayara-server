//! Commands a plotter sends the emulated 3G (`236.6.7.10:6680`).
//!
//! A plotter that shows a radar pings its command address a few times a
//! second, which is the sign a plotter is there. What it sets is passed on to
//! the source radar, which then shows up in the next state report.

use std::net::Ipv4Addr;
use std::sync::Arc;

use serde_json::json;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::navico::protocol::{
    CATEGORY_CONTROL, CATEGORY_QUERY, CMD_GAIN_VARIANT, CMD_RANGE, CMD_TRANSMIT, GAIN_VARIANT_GAIN,
    GAIN_VARIANT_RAIN, GAIN_VARIANT_SEA,
};
use crate::network::{self, SocketType};
use crate::output::{Replies, next_reply, supersede};
use crate::radar::settings::{ControlId, ControlValue};
use crate::radar::{Power, RadarError};
use crate::replay::RadarSocket;

use super::{COMMAND_ADDRESS, Shared, wire_to_percent};

/// Replies to forwarded commands that may queue up before they are read.
const REPLY_CHANNEL_DEPTH: usize = 16;

/// Offsets into the `0xC106` gain, sea and rain commands. The three differ in
/// how wide and in which byte order they declare their fields, but the byte
/// that says automatic and the byte that holds the level sit in the same
/// place in all of them.
const GAIN_VARIANT: usize = 2;
const GAIN_AUTO: usize = 6;
const GAIN_VALUE: usize = 10;

const RANGE_VALUE: usize = 2;
const TRANSMIT_VALUE: usize = 2;

const DECIMETERS_PER_METER: i32 = 10;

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
        log::warn!("Navico 3G command: {:?} rejected: {error}", reply.id);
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
    network::create_udp_listen(&COMMAND_ADDRESS, &local_addr, SocketType::Multicast)
}

/// Act on one datagram sent to the command group. A range request returns
/// the channel its answer comes on.
fn handle(
    datagram: &[u8],
    shared: &Shared,
    reply_tx: &tokio::sync::mpsc::Sender<ControlValue>,
) -> Option<Replies> {
    // Only what a plotter sends counts as one listening: anything else on
    // the group must not keep the radar from standing down.
    if !matches!(datagram.get(1), Some(&CATEGORY_QUERY | &CATEGORY_CONTROL)) {
        return None;
    }
    shared.plotter.heard();

    let mut replies = None;
    if let Some(control) = decode(datagram, shared) {
        log::debug!("Navico 3G command: {datagram:02x?} -> {control:?}");
        let range_m = (control.id == ControlId::Range)
            .then(|| control.as_f64().ok())
            .flatten();
        let reply_tx = match range_m {
            Some(_) => {
                let (tx, rx) = tokio::sync::mpsc::channel(1);
                replies = Some(rx);
                tx
            }
            None => reply_tx.clone(),
        };
        match shared.controls.process_plotter_request(control, reply_tx) {
            // The range is reported as wanted until the radar acts on it,
            // see `PendingRange`.
            Ok(()) => {
                if let Some(meters) = range_m {
                    shared.pending_range.set(meters as u32);
                }
            }
            Err(e) => {
                replies = None;
                log::warn!("Navico 3G command: {datagram:02x?} cannot be forwarded: {e}");
            }
        }
    }
    // A query asks for the state, and a command changes it.
    shared.report_now.notify_one();
    replies
}

/// The control change a command asks for, if it is one the emulation passes
/// on.
fn decode(datagram: &[u8], shared: &Shared) -> Option<ControlValue> {
    let (&command, &category) = (datagram.first()?, datagram.get(1)?);
    if category != CATEGORY_CONTROL {
        return None;
    }

    match command {
        CMD_TRANSMIT => {
            let power = match *datagram.get(TRANSMIT_VALUE)? {
                0 => Power::Standby,
                _ => Power::Transmit,
            };
            Some(ControlValue::new(ControlId::Power, json!(power as u32)))
        }
        CMD_RANGE => {
            let decimeters = i32::from_le_bytes(
                datagram
                    .get(RANGE_VALUE..RANGE_VALUE + 4)?
                    .try_into()
                    .ok()?,
            );
            let meters = u32::try_from(decimeters / DECIMETERS_PER_METER).ok()?;
            Some(ControlValue::new(ControlId::Range, json!(meters)))
        }
        CMD_GAIN_VARIANT => {
            let automatic = *datagram.get(GAIN_AUTO)? != 0;
            let percent = wire_to_percent(*datagram.get(GAIN_VALUE)?);
            match *datagram.get(GAIN_VARIANT)? {
                GAIN_VARIANT_GAIN => Some(level(ControlId::Gain, automatic, percent)),
                GAIN_VARIANT_SEA => Some(level(ControlId::Sea, automatic, percent)),
                // A 3G has no rain switch: no rain filtering is level 0.
                GAIN_VARIANT_RAIN => Some(ControlValue {
                    enabled: shared
                        .control_enabled(ControlId::Rain)
                        .map(|_| percent > 0.0),
                    ..level(ControlId::Rain, false, percent)
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A control switched to automatic, or set to a level by hand.
fn level(id: ControlId, automatic: bool, percent: f64) -> ControlValue {
    if automatic {
        ControlValue {
            auto: Some(true),
            value: None,
            ..ControlValue::new(id, serde_json::Value::Null)
        }
    } else {
        ControlValue {
            auto: Some(false),
            ..ControlValue::new(id, json!(percent))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::navico::tests::{controls, controls_with_rain_switch};

    fn decoded(packet: &[u8]) -> Option<ControlValue> {
        decode(packet, &Shared::new(controls()))
    }

    #[test]
    fn the_transmit_button_powers_the_radar() {
        let on = decoded(&[0x01, 0xc1, 0x01]).unwrap();
        assert_eq!(on.id, ControlId::Power);
        assert_eq!(on.value, Some(json!(Power::Transmit as u32)));

        let off = decoded(&[0x01, 0xc1, 0x00]).unwrap();
        assert_eq!(off.value, Some(json!(Power::Standby as u32)));
    }

    /// What a Zeus3 sends for 1/4 NM: 4630 dm.
    const RANGE_QUARTER_NM: [u8; 6] = [0x03, 0xc1, 0x16, 0x12, 0x00, 0x00];

    #[test]
    fn a_range_is_forwarded_in_meters_and_remembered() {
        let shared = Shared::new(controls());
        let mut updates = shared.controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        handle(&RANGE_QUARTER_NM, &shared, &reply_tx);

        let control = updates.try_recv().unwrap().control_value;
        assert_eq!(control.id, ControlId::Range);
        assert_eq!(control.as_f64().unwrap(), 463.0);
        assert_eq!(
            shared.range_m(),
            Some(463),
            "reported before the radar acts"
        );
    }

    /// The plotter is told the range it asked for until the radar reports
    /// it. A radar that refuses the request must not leave that standing.
    #[test]
    fn a_range_the_radar_refuses_is_dropped_at_once() {
        let shared = Shared::new(controls());
        let _updates = shared.controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        let replies = handle(&RANGE_QUARTER_NM, &shared, &reply_tx);
        assert!(
            replies.is_some(),
            "a range request has an answer of its own"
        );
        assert_eq!(shared.range_m(), Some(463));

        let refused = ControlValue {
            error: Some("cannot reach the radar".to_string()),
            ..ControlValue::new(ControlId::Range, json!(463))
        };
        range_answered(&shared, &refused);
        assert_eq!(shared.range_m(), None);
    }

    /// Nobody takes commands for the radar: its receiver is gone.
    #[test]
    fn a_range_that_cannot_be_forwarded_is_not_reported() {
        let shared = Shared::new(controls());
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        handle(&RANGE_QUARTER_NM, &shared, &reply_tx);

        assert_eq!(shared.range_m(), None);
    }

    #[test]
    fn only_a_command_or_query_counts_as_a_plotter_listening() {
        let shared = Shared::new(controls());
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        // A radar's own report, and noise.
        handle(&[0x01, 0xc4, 0x12], &shared, &reply_tx);
        handle(&[0xa0], &shared, &reply_tx);
        assert!(!shared.plotter.is_listening());

        handle(&[0xa0, 0xc1], &shared, &reply_tx);
        assert!(shared.plotter.is_listening());
    }

    /// A radar with its own rain switch reads a level without the switch as
    /// "off".
    #[test]
    fn rain_carries_the_switch_of_a_radar_that_has_one() {
        let shared = Shared::new(controls_with_rain_switch());
        let rain =
            |wire: u8| decode(&[0x06, 0xc1, 0x04, 0, 0, 0, 0, 0, 0, 0, wire], &shared).unwrap();
        assert_eq!(rain(0x80).enabled, Some(true));
        assert_eq!(rain(0).enabled, Some(false));

        let plain = decoded(&[0x06, 0xc1, 0x04, 0, 0, 0, 0, 0, 0, 0, 0x80]).unwrap();
        assert_eq!(plain.enabled, None);
    }

    #[test]
    fn sea_clutter_arrives_as_a_zeus3_sends_it() {
        // Manual at 0xb3 would be auto 0; these are harbor (1) and offshore (2).
        let harbor = decoded(&[0x06, 0xc1, 0x02, 0, 0, 0, 1, 0, 0, 0, 0xb3]).unwrap();
        assert_eq!(harbor.id, ControlId::Sea);
        assert_eq!(harbor.auto, Some(true));
        assert_eq!(harbor.value, None);

        let manual = decoded(&[0x06, 0xc1, 0x02, 0, 0, 0, 0, 0, 0, 0, 0xb3]).unwrap();
        assert_eq!(manual.auto, Some(false));
        assert_eq!(manual.value, Some(json!(70.0)));
    }

    #[test]
    fn gain_and_rain_arrive_as_percentages() {
        let gain = decoded(&[0x06, 0xc1, 0x00, 0, 0, 0, 0, 0, 0, 0, 0x80]).unwrap();
        assert_eq!(gain.id, ControlId::Gain);
        assert_eq!(gain.value, Some(json!(50.0)));

        let auto_gain = decoded(&[0x06, 0xc1, 0x00, 0, 0, 0, 1, 0, 0, 0, 0x80]).unwrap();
        assert_eq!(auto_gain.auto, Some(true));

        let rain = decoded(&[0x06, 0xc1, 0x04, 0, 0, 0, 0, 0, 0, 0, 0xff]).unwrap();
        assert_eq!(rain.id, ControlId::Rain);
        assert_eq!(rain.value, Some(json!(100.0)));
    }

    #[test]
    fn pings_queries_and_truncated_commands_change_nothing() {
        assert!(decoded(&[0xa0, 0xc1]).is_none());
        assert!(decoded(&[0x04, 0xc2]).is_none());
        assert!(decoded(&[0x03, 0xc1, 0x16]).is_none());
        assert!(decoded(&[0x06, 0xc1, 0x00]).is_none());
        assert!(decoded(&[]).is_none());
    }
}
