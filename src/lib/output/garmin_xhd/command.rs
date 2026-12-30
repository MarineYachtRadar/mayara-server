//! Control commands from the plotter (`<local addr>:50101`).
//!
//! The plotter sends one packet per control it changes, in the same TLV form
//! the radar reports its state in. Each is translated into a mayara control
//! change on the source radar and echoed back on the report stream, which is
//! how a real radar acknowledges a command.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::json;
use socket2::SockAddr;
use tokio::net::UdpSocket;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::garmin::protocol::*;
use crate::output::{Replies, next_reply, supersede};
use crate::radar::settings::{ControlId, ControlValue};
use crate::radar::{Power, RadarError};

use super::convert::nearest_xhd_range;
use super::{
    GAIN_MODE_AUTO, RANGE_B, Range, RangeIds, SEA_MODE_AUTO, SEA_MODE_MANUAL, SEA_MODE_OFF, Shared,
    packet_u8, parse,
};

/// Rain clutter gain used when the plotter switches rain filtering on without
/// saying how much. The xHD protocol has a separate on/off and gain command,
/// and the plotter sends the gain only once the user moves the slider.
const RAIN_DEFAULT_PERCENT: f64 = 50.0;

/// Depth of the reply channel the control system answers on. Replies only
/// carry errors worth logging, so a command whose reply is dropped because
/// the channel is full has still been sent to the radar.
const REPLY_CHANNEL_DEPTH: usize = 16;

/// Largest command the plotter sends is a few dozen bytes; this is room to
/// spare for anything else that lands on the port.
const RECEIVE_BUFFER: usize = 2048;

pub(super) async fn run(
    socket: UdpSocket,
    shared: Arc<Shared>,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel::<ControlValue>(REPLY_CHANNEL_DEPTH);
    // The answer to the latest range request of each range, which has a
    // channel of its own: a reply does not say which request it answers, so
    // this is how a refusal is known to be of the range the plotter is being
    // told about.
    let mut first_reply: Option<Replies> = None;
    let mut second_reply: Option<Replies> = None;
    let mut buffer = [0u8; RECEIVE_BUFFER];

    loop {
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            Some(reply) = reply_rx.recv() => log_rejection(&reply),
            reply = next_reply(&mut first_reply) => match reply {
                Some(reply) => range_answered(shared.first(), &reply),
                None => first_reply = None,
            },
            reply = next_reply(&mut second_reply) => match (reply, shared.second()) {
                (Some(reply), Some(second)) => range_answered(second, &reply),
                _ => second_reply = None,
            },
            received = socket.recv_from(&mut buffer) => {
                let length = match received {
                    Ok((length, _)) => length,
                    Err(e) => {
                        log::warn!("Garmin xHD command: receive failed: {e}");
                        continue;
                    }
                };
                if let Some((ids, replies)) = handle(&buffer[..length], &shared, &reply_tx) {
                    let range_reply = if std::ptr::eq(ids, &RANGE_B) {
                        &mut second_reply
                    } else {
                        &mut first_reply
                    };
                    supersede(range_reply, replies, log_rejection);
                }
            }
        }
    }
}

fn log_rejection(reply: &ControlValue) {
    if let Some(error) = &reply.error {
        log::warn!("Garmin xHD command: {:?} rejected: {error}", reply.id);
    }
}

/// The radar answered the latest request for the range of `range`. A range
/// it refused is no longer reported to the plotter as the one in use.
fn range_answered(range: Range, reply: &ControlValue) {
    log_rejection(reply);
    if reply.error.is_some() {
        range.clear_pending_range();
    }
}

pub(super) fn listen(local_addr: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let socket = crate::network::new_socket()?;
    socket.bind(&SockAddr::from(SocketAddr::new(
        IpAddr::V4(local_addr),
        COMMAND_PORT,
    )))?;
    UdpSocket::from_std(socket.into())
}

/// Values of mayara's Doppler control: off, and the first of the modes a
/// radar has it on in.
/// MotionScope on, on the wire. Off is zero; a radar refuses anything higher.
const MOTIONSCOPE_ON: u8 = 1;
const DOPPLER_OFF: f64 = 0.0;
const DOPPLER_FIRST_MODE: f64 = 1.0;

/// Decode one command packet and act on it. A range request returns the
/// range it is for and the channel its answer comes on.
fn handle(
    datagram: &[u8],
    shared: &Shared,
    reply_tx: &tokio::sync::mpsc::Sender<ControlValue>,
) -> Option<(&'static RangeIds, Replies)> {
    let Some((message_id, payload)) = parse(datagram) else {
        log::debug!(
            "Garmin xHD command: ignoring {} bytes of something else",
            datagram.len()
        );
        return None;
    };
    let byte = payload.first().copied();
    let word = payload
        .get(0..2)
        .map(|p| u16::from_le_bytes(p.try_into().unwrap()));
    let long = payload
        .get(0..4)
        .map(|p| u32::from_le_bytes(p.try_into().unwrap()));

    // Percent as the enhanced protocol carries it: percent × 100.
    let percent = || word.map(|w| w as f64 / GAIN_SCALE as f64);

    // Which ranges the plotter shows. A Garmin radar transmits on both or
    // on one with this; a radar whose second range is switched on and off
    // by itself (Furuno) has it follow the first.
    if message_id == MSG_RANGE_MODE
        && let Some(second) = shared.second()
        && let Some(mode) = byte
    {
        let both = mode != 0;
        shared.both_ranges.store(both, Ordering::Relaxed);
        shared.plotter.heard();
        log::debug!("Garmin xHD command: 0x{message_id:04x} -> both ranges {both}");
        if !both {
            // The second range may still be waiting for the first.
            shared.second_follows.forget_transmit();
        }
        match (shared.controls.get_status(), both) {
            (Some(Power::Transmit), true) => set_power(second, Power::Transmit, reply_tx),
            (Some(Power::Transmit), false) => set_power(second, Power::Standby, reply_tx),
            // Still starting up after a Transmit that was for one range.
            (Some(Power::Preparing), true) => shared.second_follows.follow(
                shared.controls.clone(),
                second.controls.clone(),
                Power::Transmit,
                // A plotter that goes back to one range has it forgotten.
                || true,
                reply_tx.clone(),
            ),
            _ => {}
        }
        shared.echo(datagram.to_vec());
        return None;
    }

    // The settings of a range have ids of their own for each range.
    let second = shared
        .second()
        .filter(|second| is_of_range(second.ids, message_id));
    let range = second.unwrap_or(shared.first());
    let ids = range.ids;

    let control = match message_id {
        MSG_TRANSMIT_MODE => byte.map(|on| {
            let power = if on != 0 {
                Power::Transmit
            } else {
                Power::Standby
            };
            ControlValue::new(ControlId::Power, json!(power as u32))
        }),

        id if id == ids.range => long.map(|meters| {
            // The plotter can only pick a range mayara offered it, but a
            // radar with a range table of its own will land on whatever it
            // has that is closest.
            ControlValue::new(ControlId::Range, json!(meters))
        }),

        id if id == ids.gain_mode => byte.map(|mode| auto(ControlId::Gain, mode == GAIN_MODE_AUTO)),
        id if id == ids.gain => percent().map(|p| manual(ControlId::Gain, p)),

        id if id == ids.sea_mode => byte.and_then(|mode| match mode {
            SEA_MODE_AUTO => Some(auto(ControlId::Sea, true)),
            SEA_MODE_MANUAL => Some(auto(ControlId::Sea, false)),
            SEA_MODE_OFF => Some(manual(ControlId::Sea, 0.0)),
            // Switching sea clutter off is not the safe reading of a mode we
            // do not know: it is the one that quietly changes the picture.
            _ => {
                log::warn!("Garmin xHD command: unknown sea clutter mode {mode}");
                None
            }
        }),
        id if id == ids.sea_gain => percent().map(|p| manual(ControlId::Sea, p)),

        // Rain filtering has no automatic mode on an xHD: it is off, or it is
        // set to a level. Switching it on before the user has picked a level
        // has to mean something, so it means half. A radar with a switch of
        // its own for rain filtering keeps its level while switched off.
        id if id == ids.rain_mode => byte.map(|mode| {
            let on = mode != 0;
            let has_switch = range.control_enabled(ControlId::Rain).is_some();
            let level = range.control(ControlId::Rain).filter(|&v| v > 0.0);
            let percent = match (on, has_switch) {
                (true, _) => level.unwrap_or(RAIN_DEFAULT_PERCENT),
                (false, true) => level.unwrap_or_default(),
                (false, false) => 0.0,
            };
            ControlValue {
                enabled: has_switch.then_some(on),
                ..manual(ControlId::Rain, percent)
            }
        }),
        // The plotter offers the level only while rain filtering is on, so a
        // level says the switch is on too. Reading the switch from the radar
        // instead would switch it off again when the level follows the
        // switch command faster than the radar reports back.
        id if id == ids.rain_gain => percent().map(|p| ControlValue {
            enabled: range.control_enabled(ControlId::Rain).map(|_| true),
            ..manual(ControlId::Rain, p)
        }),

        // MotionScope is on or off, and a real radar refuses anything else.
        // A radar with more Doppler modes than that is switched to its
        // first, and keeps the one it is in when it is on already.
        id if id == ids.doppler_mode && range.has_doppler() => {
            byte.filter(|&on| on <= MOTIONSCOPE_ON).map(|on| {
                let mode = match (on == MOTIONSCOPE_ON, range.control(ControlId::Doppler)) {
                    (false, _) => DOPPLER_OFF,
                    (true, Some(mode)) if mode > DOPPLER_OFF => mode,
                    (true, _) => DOPPLER_FIRST_MODE,
                };
                ControlValue::new(ControlId::Doppler, json!(mode))
            })
        }

        _ => {
            log::debug!("Garmin xHD command: ignoring 0x{message_id:04x}");
            return None;
        }
    };

    // Either the payload was too short for the value this message carries, or
    // it held a value we do not understand — which is logged where it is seen.
    let Some(control) = control else {
        log::warn!("Garmin xHD command: 0x{message_id:04x} carries nothing we can act on");
        return None;
    };
    // Only a command mayara understands counts as a plotter listening:
    // anything else landing on the port must not keep the radar from
    // standing down.
    shared.plotter.heard();

    log::debug!("Garmin xHD command: 0x{message_id:04x} -> {control:?}");
    let asked_range = (message_id == ids.range).then_some(long).flatten();
    let (control_reply_tx, replies) = match asked_range {
        Some(_) => {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            (tx, Some(rx))
        }
        None => (reply_tx.clone(), None),
    };
    if let Err(e) = range
        .controls
        .process_plotter_request(control, control_reply_tx)
    {
        log::warn!("Garmin xHD command: 0x{message_id:04x} cannot be forwarded: {e}");
        return None;
    }
    if let Some(meters) = asked_range {
        range.set_pending_range(nearest_xhd_range(meters));
    }
    // The plotter has one Transmit for the radar, so the second range goes
    // with it while the plotter shows both, and to standby with it always.
    if message_id == MSG_TRANSMIT_MODE
        && let Some(second) = shared.second()
    {
        let follow = |power| {
            shared.second_follows.follow(
                shared.controls.clone(),
                second.controls.clone(),
                power,
                || true,
                reply_tx.clone(),
            );
        };
        if byte.is_some_and(|on| on == 0) {
            follow(Power::Standby);
        } else if shared.both_ranges() {
            follow(Power::Transmit);
        }
    }

    // Acknowledge by echoing the command, exactly as a real radar reports
    // back the value it was told to take. The plotter waits for this before
    // it shows the new setting.
    shared.echo(datagram.to_vec());
    if message_id == MSG_TRANSMIT_MODE {
        let state = if byte.is_some_and(|on| on != 0) {
            STATE_TRANSMIT
        } else {
            STATE_STANDBY
        };
        shared.echo(packet_u8(MSG_SCANNER_STATE, state as u8));
    }
    replies.map(|replies| (ids, replies))
}

/// Put one range of the source radar in transmit or standby.
fn set_power(range: Range, power: Power, reply_tx: &tokio::sync::mpsc::Sender<ControlValue>) {
    let control = ControlValue::new(ControlId::Power, json!(power as u32));
    if let Err(e) = range
        .controls
        .process_plotter_request(control, reply_tx.clone())
    {
        log::warn!("Garmin xHD command: {power:?} of the second range cannot be forwarded: {e}");
    }
}

/// Whether `message_id` is a setting of the range with these ids.
fn is_of_range(ids: &RangeIds, message_id: u32) -> bool {
    [
        ids.range,
        ids.gain_mode,
        ids.gain,
        ids.sea_mode,
        ids.sea_gain,
        ids.rain_mode,
        ids.rain_gain,
        ids.doppler_mode,
    ]
    .contains(&message_id)
}

/// A control set to a value, in whatever units mayara models it in.
fn manual(id: ControlId, value: f64) -> ControlValue {
    ControlValue {
        auto: Some(false),
        ..ControlValue::new(id, json!(value))
    }
}

/// A control switched between automatic and manual, leaving its value alone.
fn auto(id: ControlId, automatic: bool) -> ControlValue {
    ControlValue {
        auto: Some(automatic),
        value: None,
        ..ControlValue::new(id, serde_json::Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::garmin_xhd::tests::{controls, controls_with_rain_switch};
    use crate::output::garmin_xhd::{packet_u16, packet_u32};

    /// Feed one command packet to the bridge and return the control change it
    /// asked the radar for, if any.
    fn command(shared: &Shared, packet: &[u8]) -> Option<ControlValue> {
        let mut updates = shared.controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);
        handle(packet, shared, &reply_tx);
        updates.try_recv().ok().map(|update| update.control_value)
    }

    #[test]
    fn transmit_button_powers_the_radar() {
        let (shared, mut echo_rx) = Shared::new(controls());

        let control = command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 1)).expect("control change");
        assert_eq!(control.id, ControlId::Power);
        assert_eq!(control.as_f64().unwrap(), Power::Transmit as u32 as f64);

        // The plotter is told the radar took the command, twice over: the
        // command itself and the scanner state that follows from it.
        assert_eq!(echo_rx.try_recv().unwrap(), packet_u8(MSG_TRANSMIT_MODE, 1));
        assert_eq!(
            echo_rx.try_recv().unwrap(),
            packet_u8(MSG_SCANNER_STATE, STATE_TRANSMIT as u8)
        );

        let control = command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 0)).expect("control change");
        assert_eq!(control.as_f64().unwrap(), Power::Standby as u32 as f64);
    }

    #[test]
    fn range_is_forwarded_and_reported_back_before_the_radar_confirms() {
        let (shared, _echo_rx) = Shared::new(controls());

        let control = command(&shared, &packet_u32(MSG_RANGE_A, 5556)).expect("control change");
        assert_eq!(control.id, ControlId::Range);
        assert_eq!(control.as_f64().unwrap(), 5556.0);
        assert_eq!(shared.first().range_m(), 5556);
    }

    #[test]
    fn gain_arrives_as_a_percentage() {
        let (shared, _echo_rx) = Shared::new(controls());

        let control =
            command(&shared, &packet_u16(MSG_RANGE_A_GAIN, 7500)).expect("control change");
        assert_eq!(control.id, ControlId::Gain);
        assert_eq!(control.as_f64().unwrap(), 75.0);
        assert_eq!(control.auto, Some(false));

        let control = command(
            &shared,
            &packet_u8(MSG_RANGE_A_GAIN_MODE, super::GAIN_MODE_AUTO),
        )
        .expect("control change");
        assert_eq!(control.auto, Some(true));
        assert!(control.value.is_none(), "auto must not change the value");
    }

    #[test]
    fn sea_clutter_modes_reach_the_radar() {
        let (shared, _echo_rx) = Shared::new(controls());

        let off = command(&shared, &packet_u8(MSG_RANGE_A_SEA_MODE, 0)).expect("control change");
        assert_eq!(off.as_f64().unwrap(), 0.0);
        assert_eq!(off.auto, Some(false));

        let auto = command(
            &shared,
            &packet_u8(MSG_RANGE_A_SEA_MODE, super::SEA_MODE_AUTO),
        )
        .expect("control change");
        assert_eq!(auto.auto, Some(true));

        let manual = command(
            &shared,
            &packet_u8(MSG_RANGE_A_SEA_MODE, super::SEA_MODE_MANUAL),
        )
        .expect("control change");
        assert_eq!(manual.auto, Some(false));
        assert!(manual.value.is_none(), "manual must not change the value");

        // A mode we do not know must not be read as "switch sea clutter off",
        // which would quietly change the picture.
        assert!(command(&shared, &packet_u8(MSG_RANGE_A_SEA_MODE, 9)).is_none());
    }

    #[test]
    fn rain_filtering_switched_on_without_a_level_picks_one() {
        let (shared, _echo_rx) = Shared::new(controls());

        let on = command(&shared, &packet_u8(MSG_RANGE_A_RAIN_MODE, 1)).expect("control change");
        assert_eq!(on.id, ControlId::Rain);
        assert_eq!(on.as_f64().unwrap(), RAIN_DEFAULT_PERCENT);

        shared.controls.set(&ControlId::Rain, 20., None).unwrap();
        let on = command(&shared, &packet_u8(MSG_RANGE_A_RAIN_MODE, 1)).expect("control change");
        assert_eq!(on.as_f64().unwrap(), 20.0, "a level already set is kept");

        let off = command(&shared, &packet_u8(MSG_RANGE_A_RAIN_MODE, 0)).expect("control change");
        assert_eq!(off.as_f64().unwrap(), 0.0);
    }

    /// A radar with its own rain switch reads a command without the switch
    /// as "off", and would then drop the level too.
    #[test]
    fn rain_commands_carry_the_switch_of_a_radar_that_has_one() {
        let (shared, _echo_rx) = Shared::new(controls_with_rain_switch());
        let rain = |value: f64, enabled: bool| {
            shared
                .controls
                .set_value_auto_enabled(&ControlId::Rain, value, None, Some(enabled))
                .unwrap();
        };

        rain(30., false);
        let on = command(&shared, &packet_u8(MSG_RANGE_A_RAIN_MODE, 1)).expect("control change");
        assert_eq!(on.enabled, Some(true));
        assert_eq!(on.as_f64().unwrap(), 30.0);

        // The radar has not reported the switch on yet: the level must not
        // switch it off again.
        let level =
            command(&shared, &packet_u16(MSG_RANGE_A_RAIN_GAIN, 6000)).expect("control change");
        assert_eq!(level.enabled, Some(true));
        assert_eq!(level.as_f64().unwrap(), 60.0);

        let off = command(&shared, &packet_u8(MSG_RANGE_A_RAIN_MODE, 0)).expect("control change");
        assert_eq!(off.enabled, Some(false));
        assert_eq!(
            off.as_f64().unwrap(),
            30.0,
            "switched off, the level is kept"
        );
    }

    #[test]
    fn a_radar_without_a_rain_switch_gets_none() {
        let (shared, _echo_rx) = Shared::new(controls());
        let on = command(&shared, &packet_u8(MSG_RANGE_A_RAIN_MODE, 1)).expect("control change");
        assert_eq!(on.enabled, None);
    }

    /// Nobody takes commands for the radar: its receiver is gone.
    #[test]
    fn a_range_that_cannot_be_forwarded_is_not_reported() {
        let (shared, mut echo_rx) = Shared::new(controls());
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        handle(&packet_u32(MSG_RANGE_A, 5556), &shared, &reply_tx);

        assert_eq!(shared.first().range_m(), super::super::DEFAULT_RANGE_M);
        assert!(echo_rx.try_recv().is_err(), "nothing to acknowledge");
    }

    /// The plotter is told the range it asked for until the radar reports
    /// it. A radar that refuses the request must not leave that standing.
    #[test]
    fn a_range_the_radar_refuses_is_dropped_at_once() {
        let (shared, _echo_rx) = Shared::new(controls());
        shared.controls.set(&ControlId::Range, 3704., None).unwrap();
        let _updates = shared.controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        let replies = handle(&packet_u32(MSG_RANGE_A, 11112), &shared, &reply_tx);
        assert!(
            replies.is_some(),
            "a range request has an answer of its own"
        );
        assert_eq!(shared.first().range_m(), 11112);

        let accepted = ControlValue::new(ControlId::Range, json!(11112));
        range_answered(shared.first(), &accepted);
        assert_eq!(
            shared.first().range_m(),
            11112,
            "still waiting for the radar"
        );

        let refused = ControlValue {
            error: Some("cannot reach the radar".to_string()),
            ..accepted
        };
        range_answered(shared.first(), &refused);
        assert_eq!(shared.first().range_m(), 3704);
    }

    /// The radar may still answer a range request the plotter has replaced,
    /// and must find someone listening.
    #[tokio::test]
    async fn a_superseded_range_request_can_still_be_answered() {
        let (first_tx, first_rx) = tokio::sync::mpsc::channel(1);
        let (_second_tx, second_rx) = tokio::sync::mpsc::channel(1);
        let mut range_reply = Some(first_rx);

        supersede(&mut range_reply, second_rx, log_rejection);

        let refused = ControlValue {
            error: Some("cannot reach the radar".to_string()),
            ..ControlValue::new(ControlId::Range, json!(11112))
        };
        assert!(first_tx.send(refused.clone()).await.is_ok());
        // Twice, so the first was taken off the one-deep channel.
        assert!(first_tx.send(refused).await.is_ok());
    }

    /// Only a range request is answered on its own channel: the answer to
    /// anything else must not be taken for a refused range.
    #[test]
    fn other_commands_share_the_reply_channel() {
        let (shared, _echo_rx) = Shared::new(controls());
        let _updates = shared.controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        assert!(handle(&packet_u8(MSG_TRANSMIT_MODE, 1), &shared, &reply_tx).is_none());
    }

    #[test]
    fn only_a_command_counts_as_a_plotter_listening() {
        let (shared, _echo_rx) = Shared::new(controls());
        command(&shared, &[0x19, 0x09, 0, 0]);
        command(&shared, b"anything else that lands on the port");
        command(&shared, &packet_u8(MSG_RPM_MODE, 1));
        // A command we know, without the value it should carry.
        command(&shared, &[0x19, 0x09, 0, 0, 0, 0, 0, 0]);
        assert!(!shared.plotter.is_listening());

        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 1));
        assert!(shared.plotter.is_listening());
    }

    #[test]
    fn motionscope_switches_the_radars_doppler_on_and_off() {
        use crate::output::garmin_xhd::tests::shared_with_doppler;

        let (shared, _echo_rx) = shared_with_doppler();
        let doppler = |on: u8| {
            command(&shared, &packet_u8(MSG_RANGE_A_DOPPLER_MODE, on))
                .expect("control change")
                .value
        };
        assert_eq!(doppler(1), Some(json!(1.0)), "the radar's first mode");
        assert_eq!(doppler(0), Some(json!(0.0)));

        // Switched on again while on, the mode the radar is in is kept.
        shared.controls.set(&ControlId::Doppler, 2., None).unwrap();
        assert_eq!(doppler(1), Some(json!(2.0)));

        // A radar refuses anything but on and off.
        assert!(command(&shared, &packet_u8(MSG_RANGE_A_DOPPLER_MODE, 2)).is_none());
    }

    /// A HALO 20 has the Doppler control but no Doppler.
    #[test]
    fn a_radar_whose_picture_marks_no_moving_targets_is_not_asked_for_doppler() {
        use crate::output::garmin_xhd::tests::controls_with_doppler;

        let (shared, _echo_rx) = Shared::new(controls_with_doppler());
        assert!(command(&shared, &packet_u8(MSG_RANGE_A_DOPPLER_MODE, 1)).is_none());
    }

    #[test]
    fn the_settings_of_the_second_range_reach_that_range() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        let mut first_updates = shared.controls.control_update_subscribe();
        let mut second_updates = second.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        handle(&packet_u16(MSG_RANGE_B_GAIN, 4000), &shared, &reply_tx);
        let control = second_updates.try_recv().expect("sent to the second range");
        assert_eq!(control.control_value.id, ControlId::Gain);
        assert!(first_updates.try_recv().is_err(), "and not to the first");

        handle(&packet_u32(MSG_RANGE_B, 926), &shared, &reply_tx);
        assert_eq!(shared.second().unwrap().range_m(), 926);
        assert_ne!(shared.first().range_m(), 926);
    }

    /// A Furuno's second range is put in transmit by itself. The plotter has
    /// one Transmit, so the second range follows it while both are shown.
    #[tokio::test(start_paused = true)]
    async fn the_second_range_transmits_with_the_first_while_both_are_shown() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        let mut second_updates = second.control_update_subscribe();
        let mut asked_of_second = || {
            second_updates
                .try_recv()
                .ok()
                .map(|update| update.control_value.value)
        };
        let (transmit, standby) = (
            json!(Power::Transmit as u32 as f64),
            json!(Power::Standby as u32 as f64),
        );

        // One range shown: the second is left in standby.
        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 1));
        assert_eq!(asked_of_second(), None);

        // Both asked for while transmitting.
        shared
            .controls
            .set(&ControlId::Power, Power::Transmit as u32 as f64, None)
            .unwrap();
        command(&shared, &packet_u8(MSG_RANGE_MODE, 1));
        assert_eq!(asked_of_second(), Some(Some(transmit.clone())));

        // Standby is the first range's to pass on; a second range that
        // then still transmits is stood down.
        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 0));
        assert_eq!(asked_of_second(), None);
        let set = |controls: &crate::radar::settings::SharedControls, power: Power| {
            controls
                .set(&ControlId::Power, power as u32 as f64, None)
                .unwrap();
        };
        set(&shared.controls, Power::Standby);
        set(&second, Power::Transmit);
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert_eq!(asked_of_second(), Some(Some(standby.clone())));
        set(&second, Power::Standby);

        // The second range is asked to transmit once the first does: a
        // radar that is still starting up ignores it.
        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 1));
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert_eq!(asked_of_second(), None);
        set(&shared.controls, Power::Transmit);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert_eq!(asked_of_second(), Some(Some(transmit)));

        // Back to one range while transmitting.
        command(&shared, &packet_u8(MSG_RANGE_MODE, 0));
        assert_eq!(asked_of_second(), Some(Some(standby)));
    }

    /// Each range has a request of its own waiting: a refusal of the one
    /// must not end what the plotter is told of the other.
    #[test]
    fn a_refused_range_leaves_the_other_range_waiting() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        let _first_updates = shared.controls.control_update_subscribe();
        let _second_updates = second.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);

        let (ids, _replies) = handle(&packet_u32(MSG_RANGE_A, 11112), &shared, &reply_tx).unwrap();
        assert!(std::ptr::eq(ids, &crate::output::garmin_xhd::RANGE_A));
        let (ids, _replies) = handle(&packet_u32(MSG_RANGE_B, 926), &shared, &reply_tx).unwrap();
        assert!(std::ptr::eq(ids, &RANGE_B));

        let refused = ControlValue {
            error: Some("no such range".to_string()),
            ..ControlValue::new(ControlId::Range, json!(926))
        };
        range_answered(shared.second().unwrap(), &refused);

        assert_ne!(shared.second().unwrap().range_m(), 926);
        assert_eq!(shared.first().range_m(), 11112);
    }

    /// Transmit pressed with one range shown asks nothing of the second.
    /// Both ranges asked for while the radar still starts up must not leave
    /// the second behind once it transmits.
    #[tokio::test(start_paused = true)]
    async fn both_ranges_asked_for_during_start_up_have_the_second_follow() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        let mut second_updates = second.control_update_subscribe();
        let set = |power: Power| {
            shared
                .controls
                .set(&ControlId::Power, power as u32 as f64, None)
                .unwrap();
        };

        set(Power::Preparing);
        command(&shared, &packet_u8(MSG_RANGE_MODE, 1));
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(second_updates.try_recv().is_err(), "not while starting up");

        set(Power::Transmit);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let asked = second_updates.try_recv().expect("asked of the second");
        assert_eq!(
            asked.control_value.value,
            Some(json!(Power::Transmit as u32 as f64))
        );
    }

    /// Both ranges asked for and given up again before the radar transmits:
    /// the second range has nothing to follow any more.
    #[tokio::test(start_paused = true)]
    async fn one_range_asked_for_during_start_up_leaves_the_second_in_standby() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        let mut second_updates = second.control_update_subscribe();
        let set = |power: Power| {
            shared
                .controls
                .set(&ControlId::Power, power as u32 as f64, None)
                .unwrap();
        };

        set(Power::Preparing);
        command(&shared, &packet_u8(MSG_RANGE_MODE, 1));
        command(&shared, &packet_u8(MSG_RANGE_MODE, 0));
        set(Power::Transmit);
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        assert!(second_updates.try_recv().is_err(), "left in standby");
    }

    /// One range asked for just as the radar starts to transmit: the second
    /// range is stood down, and what was waiting must not start it again.
    #[tokio::test(start_paused = true)]
    async fn one_range_asked_for_as_the_radar_transmits_stands_the_second_down() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        let mut second_updates = second.control_update_subscribe();
        shared.both_ranges.store(true, Ordering::Relaxed);

        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 1));
        shared
            .controls
            .set(&ControlId::Power, Power::Transmit as u32 as f64, None)
            .unwrap();
        command(&shared, &packet_u8(MSG_RANGE_MODE, 0));
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        let asked = second_updates.try_recv().expect("stood down");
        assert_eq!(
            asked.control_value.value,
            Some(json!(Power::Standby as u32 as f64))
        );
        assert!(second_updates.try_recv().is_err(), "and left there");
    }

    /// A standby the second range is to follow stands when one range is
    /// asked for meanwhile.
    #[tokio::test(start_paused = true)]
    async fn one_range_asked_for_keeps_a_standby_the_second_is_to_follow() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        let mut second_updates = second.control_update_subscribe();
        let set = |controls: &crate::radar::settings::SharedControls, power: Power| {
            controls
                .set(&ControlId::Power, power as u32 as f64, None)
                .unwrap();
        };
        shared.both_ranges.store(true, Ordering::Relaxed);
        set(&second, Power::Transmit);
        set(&shared.controls, Power::Preparing);

        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 0));
        command(&shared, &packet_u8(MSG_RANGE_MODE, 0));
        set(&shared.controls, Power::Standby);
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;

        let asked = second_updates.try_recv().expect("stood down");
        assert_eq!(
            asked.control_value.value,
            Some(json!(Power::Standby as u32 as f64))
        );
    }

    /// Which ranges are shown is in the one byte the command carries.
    /// Without it nothing is known, and nothing changes.
    #[test]
    fn a_range_mode_that_says_nothing_changes_nothing() {
        use crate::output::garmin_xhd::packet;
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, mut echo_rx) = shared_with_two_ranges();
        let mut second_updates = second.control_update_subscribe();
        shared.both_ranges.store(true, Ordering::Relaxed);
        shared
            .controls
            .set(&ControlId::Power, Power::Transmit as u32 as f64, None)
            .unwrap();

        command(&shared, &packet(MSG_RANGE_MODE, &[]));

        assert!(shared.both_ranges());
        assert!(second_updates.try_recv().is_err(), "left transmitting");
        assert!(echo_rx.try_recv().is_err(), "nothing to acknowledge");
        assert!(!shared.plotter.is_listening());
    }

    /// Standby and then Transmit again, before the second range was looked
    /// at: it transmits as asked and must not be stood down for the standby
    /// that no longer holds.
    #[tokio::test(start_paused = true)]
    async fn a_standby_taken_back_does_not_stand_the_second_range_down() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        let mut second_updates = second.control_update_subscribe();
        let set = |controls: &crate::radar::settings::SharedControls, power: Power| {
            controls
                .set(&ControlId::Power, power as u32 as f64, None)
                .unwrap();
        };
        shared.both_ranges.store(true, Ordering::Relaxed);
        set(&shared.controls, Power::Transmit);
        set(&second, Power::Transmit);

        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 0));
        set(&shared.controls, Power::Standby);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 1));
        set(&shared.controls, Power::Transmit);
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

        assert!(second_updates.try_recv().is_err(), "left transmitting");
    }

    /// The same with a radar that is slow to say it transmits again: when
    /// the second range is looked at, the first still reports standby.
    #[tokio::test(start_paused = true)]
    async fn a_standby_taken_back_is_dropped_before_the_radar_reports_it() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, second, _echo_rx) = shared_with_two_ranges();
        let mut second_updates = second.control_update_subscribe();
        let set = |controls: &crate::radar::settings::SharedControls, power: Power| {
            controls
                .set(&ControlId::Power, power as u32 as f64, None)
                .unwrap();
        };
        shared.both_ranges.store(true, Ordering::Relaxed);
        set(&second, Power::Transmit);
        set(&shared.controls, Power::Standby);

        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 0));
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        command(&shared, &packet_u8(MSG_TRANSMIT_MODE, 1));
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(second_updates.try_recv().is_err(), "left transmitting");

        set(&shared.controls, Power::Transmit);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(second_updates.try_recv().is_err(), "it transmits already");
    }

    #[test]
    fn the_plotter_says_whether_it_shows_both_ranges() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;

        let (shared, _second, mut echo_rx) = shared_with_two_ranges();
        assert!(!shared.both_ranges());
        assert!(command(&shared, &packet_u8(MSG_RANGE_MODE, 1)).is_none());
        assert!(shared.both_ranges());
        assert_eq!(echo_rx.try_recv().unwrap(), packet_u8(MSG_RANGE_MODE, 1));
        command(&shared, &packet_u8(MSG_RANGE_MODE, 0));
        assert!(!shared.both_ranges());

        // A radar with one range has nothing to switch.
        let (single, _echo_rx) = Shared::new(controls());
        command(&single, &packet_u8(MSG_RANGE_MODE, 1));
        assert!(!single.both_ranges());
    }

    #[test]
    fn a_radar_without_doppler_is_not_asked_for_it() {
        let (shared, _echo_rx) = Shared::new(controls());
        assert!(command(&shared, &packet_u8(MSG_RANGE_A_DOPPLER_MODE, 1)).is_none());
    }

    #[test]
    fn unhandled_and_malformed_commands_are_ignored() {
        let (shared, _echo_rx) = Shared::new(controls());

        assert!(command(&shared, &packet_u8(MSG_RPM_MODE, 1)).is_none());
        assert!(command(&shared, &[]).is_none());
        assert!(command(&shared, &[0x19, 0x09, 0, 0]).is_none());
        // Says it carries four bytes but carries none.
        assert!(command(&shared, &[0x1e, 0x09, 0, 0, 4, 0, 0, 0]).is_none());
    }
}
