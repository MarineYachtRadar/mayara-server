//! Sending a radar's spokes to a plotter, evenly and only while one listens.
//!
//! Source radars deliver spokes in bursts — a Furuno hands over some 1500 of
//! them every 450 ms — while a real radar trickles them out one at a time. A
//! plotter fed the bursts draws a sweep that jumps and then stalls, so packets
//! are buffered and paced out at the rate they come in.

use std::borrow::Borrow;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use protobuf::Message as _;
use tokio::net::UdpSocket;
use tokio::sync::broadcast;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::protos::RadarMessage::RadarMessage;
use crate::protos::RadarMessage::radar_message::Spoke;
use crate::radar::{RadarError, RadarInfo, SharedRadars};

use super::PlotterWatch;

/// One brand's spoke format.
pub(super) trait SpokeEncoder {
    /// Adopt the radar's picture geometry and legend. Called again and again:
    /// both settle only once the radar has reported which model it is.
    fn configure(&mut self, info: &RadarInfo);

    /// Turn one spoke into packets ready to send, appended to `out`. A format
    /// that carries several spokes a packet may hold on to some.
    fn encode(&mut self, spoke: &Spoke, out: &mut VecDeque<Vec<u8>>);
}

/// Buffer depth in turns of the antenna. More delay than any radar's burst
/// needs; beyond it the network is not keeping up and the oldest spokes are
/// worth less than the newest.
const QUEUE_TURNS: usize = 2;

/// Longest gap between bursts that still says something about how fast spokes
/// arrive. A radar in standby sends nothing for minutes; pacing the first
/// burst after that by how long the silence lasted would trickle it out.
const MAX_BURST_SPACING: Duration = Duration::from_secs(1);

/// Fastest pacing, for an antenna turning implausibly fast.
const MIN_INTERVAL: Duration = Duration::from_micros(100);

/// How often to look whether a plotter is still listening and whether the
/// radar's geometry or legend changed.
const CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Send `key`'s picture through `socket` for as long as mayara runs. The
/// two ranges of a radar that sends both from one address share the socket.
///
/// mayara's auto standby counts who subscribes to a radar's spokes, so the
/// subscription is held only while a plotter is listening.
pub(super) async fn run(
    socket: impl Borrow<UdpSocket>,
    key: String,
    radars: SharedRadars,
    plotter: Arc<PlotterWatch>,
    mut encoder: impl SpokeEncoder,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let socket = socket.borrow();
    loop {
        while !plotter.is_listening() {
            tokio::select! {
                biased;
                _ = subsys.on_shutdown_requested() => return Ok(()),
                _ = tokio::time::sleep(CHECK_INTERVAL) => {}
            }
        }

        let Some(info) = radars.get_by_key(&key) else {
            log::error!("{key}: emulated radar: the radar is gone");
            return Ok(());
        };
        let message_rx = info.message_tx.subscribe();
        drop(info);

        log::info!("{key}: a chartplotter is listening, sending it the picture");
        let sender = Sender {
            socket,
            key: &key,
            radars: &radars,
            plotter: &plotter,
        };
        if sender.send(message_rx, &mut encoder, subsys).await == Ended::Shutdown {
            return Ok(());
        }
        log::info!("{key}: no chartplotter is listening any more, picture stopped");
    }
}

#[derive(PartialEq)]
enum Ended {
    Shutdown,
    PlotterGone,
}

struct Sender<'a> {
    socket: &'a UdpSocket,
    key: &'a str,
    radars: &'a SharedRadars,
    plotter: &'a PlotterWatch,
}

impl Sender<'_> {
    async fn send(
        &self,
        mut message_rx: broadcast::Receiver<Bytes>,
        encoder: &mut impl SpokeEncoder,
        subsys: &mut SubsystemHandle,
    ) -> Ended {
        let key = self.key;
        let mut queue: VecDeque<Vec<u8>> = VecDeque::new();
        let mut queue_max = 0;
        let mut interval = MIN_INTERVAL;
        let mut next_send = Instant::now();
        let mut last_batch = Instant::now();
        let mut check = tokio::time::interval(CHECK_INTERVAL);

        loop {
            while let Some(packet) = queue.front() {
                if Instant::now() < next_send {
                    break;
                }
                if let Err(e) = self.socket.send(packet).await {
                    log::warn!("{key}: emulated radar: send failed: {e}");
                }
                queue.pop_front();
                next_send += interval;
            }

            // With an empty queue there is nothing to pace, so wait for the
            // next batch and start the clock when it arrives.
            let wait = if queue.is_empty() {
                None
            } else {
                Some(next_send.saturating_duration_since(Instant::now()))
            };

            tokio::select! {
                biased;
                _ = subsys.on_shutdown_requested() => return Ended::Shutdown,
                _ = tokio::time::sleep(wait.unwrap_or_default()), if wait.is_some() => {}
                _ = check.tick() => {
                    if !self.plotter.is_listening() {
                        return Ended::PlotterGone;
                    }
                    let Some(info) = self.radars.get_by_key(key) else {
                        return Ended::PlotterGone;
                    };
                    encoder.configure(&info);
                    queue_max = info.picture_spokes() as usize * QUEUE_TURNS;
                }
                message = message_rx.recv() => {
                    let bytes = match message {
                        Ok(bytes) => bytes,
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            log::warn!("{key}: emulated radar: dropped {n} messages");
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => return Ended::Shutdown,
                    };

                    let was_empty = queue.is_empty();
                    enqueue(&bytes, encoder, &mut queue, queue_max, key);

                    // Drain what is buffered over the time the next burst is
                    // expected to take, which is how long this one took to
                    // arrive.
                    let elapsed = last_batch.elapsed().min(MAX_BURST_SPACING);
                    last_batch = Instant::now();
                    if !queue.is_empty() {
                        interval = (elapsed / queue.len() as u32).max(MIN_INTERVAL);
                    }
                    if was_empty {
                        next_send = Instant::now();
                    }
                }
            }
        }
    }
}

/// Encode one broadcast message onto the queue.
fn enqueue(
    bytes: &[u8],
    encoder: &mut impl SpokeEncoder,
    queue: &mut VecDeque<Vec<u8>>,
    queue_max: usize,
    key: &str,
) {
    let message = match RadarMessage::parse_from_bytes(bytes) {
        Ok(message) => message,
        Err(e) => {
            log::warn!("{key}: emulated radar: cannot parse message: {e}");
            return;
        }
    };

    for spoke in &message.spokes {
        // The plotter scales the image by the distance the samples cover, so
        // a spoke that does not say what that is cannot be drawn.
        if spoke.range == 0 {
            continue;
        }
        encoder.encode(spoke, queue);
    }

    if queue.len() > queue_max {
        let dropped = queue.len() - queue_max;
        queue.drain(..dropped);
        log::warn!("{key}: emulated radar: behind by {dropped} packets, dropping the oldest");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An encoder that sends each spoke's angle as its packet.
    struct Angles;

    impl SpokeEncoder for Angles {
        fn configure(&mut self, _info: &RadarInfo) {}

        fn encode(&mut self, spoke: &Spoke, out: &mut VecDeque<Vec<u8>>) {
            out.push_back(spoke.angle.to_le_bytes().to_vec());
        }
    }

    /// A batch of spokes as a brand would broadcast it, serialized.
    fn message(spokes: impl IntoIterator<Item = (u32, u32)>) -> Vec<u8> {
        let mut message = RadarMessage::new();
        for (angle, range) in spokes {
            let mut spoke = Spoke::new();
            spoke.angle = angle;
            spoke.range = range;
            spoke.data = vec![1u8; 512];
            message.spokes.push(spoke);
        }
        message.write_to_bytes().expect("serializable")
    }

    #[test]
    fn a_message_that_is_not_a_radar_message_is_dropped() {
        let mut queue = VecDeque::new();
        enqueue(b"\xff\xff not protobuf", &mut Angles, &mut queue, 100, "t");
        assert!(queue.is_empty());
    }

    #[test]
    fn spokes_without_a_range_are_skipped() {
        let mut queue = VecDeque::new();
        let batch = message([(0, 0), (1, 0), (2, 3704)]);
        enqueue(&batch, &mut Angles, &mut queue, 100, "t");
        assert_eq!(queue, [2u32.to_le_bytes().to_vec()]);
    }

    #[test]
    fn a_queue_that_runs_away_is_trimmed_to_the_newest_spokes() {
        let mut queue = VecDeque::new();
        let batch = message((0..1440).map(|angle| (angle, 3704)));

        for _ in 0..3 {
            enqueue(&batch, &mut Angles, &mut queue, 2880, "t");
        }

        assert_eq!(queue.len(), 2880);
        assert_eq!(queue.back(), Some(&1439u32.to_le_bytes().to_vec()));
    }
}
