//! Relays the vessel's navigation data to Furuno radars.
//!
//! A Furuno radar has no navigation inputs of its own: a NavNet display
//! broadcasts what its sensors report, and the radar takes it from there. In
//! an installation without a Furuno display mayara does the same. Each
//! broadcast reaches every radar on the link, so one relay per interface
//! serves them all.

use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::time::Duration;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_graceful_shutdown::SubsystemHandle;

use crate::network::{SocketType, create_broadcast_send, create_udp_listen};
use crate::radar::RadarError;

/// Room for the longest frame a display relays.
const MAX_FRAME: usize = 1500;

/// How long to wait before relaying again after the relay failed, such as
/// while the interface is down.
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// One kind of navigation data, and how a display broadcasts it.
pub(super) struct Relay {
    /// What is relayed, for the log and the subsystem's name.
    pub(super) name: &'static str,
    pub(super) address: SocketAddrV4,
    /// How often a display sends it.
    pub(super) interval: Duration,
    /// How long mayara keeps quiet after a display last sent it.
    pub(super) display_hold: Duration,
    /// Whether a frame heard on `address` carries the same data as ours.
    pub(super) is_from_display: fn(&[u8]) -> bool,
    /// The frame to send, from a sequence number and the time since the
    /// relay started; `None` while mayara has no such data.
    pub(super) frame: fn(u8, Duration) -> Option<Vec<u8>>,
}

impl Relay {
    /// Broadcasts out of `nic_addr` for as long as the subsystem is alive,
    /// and nothing while mayara has no data or a display is relaying it. A
    /// failed relay starts again after [`RETRY_DELAY`], since nothing else
    /// restarts it while its radars stay registered.
    pub(super) async fn run(&self, subsys: &mut SubsystemHandle, nic_addr: Ipv4Addr) {
        while let Err(e) = self.relay(subsys, nic_addr).await {
            log::warn!("{}: Unable to relay the {}: {}", nic_addr, self.name, e);
            tokio::select! {
                _ = subsys.on_shutdown_requested() => return,
                _ = sleep(RETRY_DELAY) => {}
            }
        }
    }

    async fn relay(
        &self,
        subsys: &mut SubsystemHandle,
        nic_addr: Ipv4Addr,
    ) -> Result<(), RadarError> {
        let socket = create_broadcast_send(&self.address, &nic_addr)?;
        let mut listener = create_udp_listen(&self.address, &nic_addr, SocketType::Broadcast)?;
        let mut buf = Vec::with_capacity(MAX_FRAME);
        let start = Instant::now();
        let mut deadline = start + self.interval;
        let mut sequence: u8 = 0;
        let mut display = DisplayWatch::new(self.display_hold);

        loop {
            tokio::select! {
                _ = subsys.on_shutdown_requested() => {
                    return Ok(());
                }
                received = listener.recv_buf_from(&mut buf) => {
                    let (_, from) = received?;
                    if from.ip() != IpAddr::V4(nic_addr)
                        && (self.is_from_display)(&buf)
                        && display.heard(Instant::now())
                    {
                        log::info!(
                            "{}: a display relays the {}, so mayara does not",
                            from.ip(),
                            self.name
                        );
                    }
                    buf.clear();
                }
                _ = sleep_until(deadline) => {
                    if display.gone_quiet(Instant::now()) {
                        log::info!("The display stopped relaying the {0}; mayara relays it", self.name);
                    }
                    if !display.relaying()
                        && let Some(frame) = (self.frame)(sequence, deadline - start)
                    {
                        socket.send(&frame).await?;
                        sequence = sequence.wrapping_add(1);
                    }
                    deadline += self.interval;
                }
            }
        }
    }
}

/// Whether a display is relaying, judged by when it last did.
struct DisplayWatch {
    hold: Duration,
    last_heard: Option<Instant>,
}

impl DisplayWatch {
    fn new(hold: Duration) -> Self {
        DisplayWatch {
            hold,
            last_heard: None,
        }
    }

    /// Notes a display's frame; true when it is the first in a while.
    fn heard(&mut self, now: Instant) -> bool {
        self.last_heard.replace(now).is_none()
    }

    /// Forgets a display that has been quiet for `hold`; true when it just
    /// went quiet.
    fn gone_quiet(&mut self, now: Instant) -> bool {
        let quiet = self
            .last_heard
            .is_some_and(|t| now.duration_since(t) >= self.hold);
        if quiet {
            self.last_heard = None;
        }
        quiet
    }

    fn relaying(&self) -> bool {
        self.last_heard.is_some()
    }
}

/// `body` as a complete NMEA 0183 sentence.
pub(super) fn nmea_sentence(body: &str) -> String {
    let checksum = body.bytes().fold(0, |sum, b| sum ^ b);
    format!("${body}*{checksum:02X}\r\n")
}

/// An angle in radians as degrees with one decimal, below 360.
pub(super) fn degrees(angle: f64) -> String {
    let tenths = (angle.to_degrees() * 10.).round().rem_euclid(3600.);
    format!("{:.1}", tenths / 10.)
}

#[cfg(test)]
mod tests {
    use super::super::{heading, own_ship};
    use super::*;
    use tokio_graceful_shutdown::{SubsystemBuilder, Toplevel};

    /// TEST-NET-1: no interface holds it, so binding a relay to it fails.
    const NO_SUCH_NIC: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

    /// Long enough for the failed relay to reach its retry delay.
    const SETTLE: Duration = Duration::from_millis(200);

    async fn stops_at_shutdown_while_waiting_to_retry(relay: &'static Relay) {
        assert!(
            create_broadcast_send(&relay.address, &NO_SUCH_NIC).is_err(),
            "the relay must fail for this test to reach its retry delay"
        );
        Toplevel::new(async move |subsys: &mut SubsystemHandle| {
            let (done, stopped) = tokio::sync::oneshot::channel();
            subsys.start(SubsystemBuilder::new(
                relay.name,
                async move |s: &mut SubsystemHandle| {
                    relay.run(s, NO_SUCH_NIC).await;
                    let _ = done.send(());
                    Ok::<(), anyhow::Error>(())
                },
            ));
            tokio::time::sleep(SETTLE).await;

            subsys.request_shutdown();

            let stopped_in_time = tokio::time::timeout(RETRY_DELAY / 2, stopped).await;
            assert!(
                stopped_in_time.is_ok_and(|r| r.is_ok()),
                "the relay outlived shutdown"
            );
        })
        .handle_shutdown_requests(Duration::from_secs(1))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_failing_relay_stops_at_shutdown_while_it_waits_to_retry() {
        stops_at_shutdown_while_waiting_to_retry(&heading::RELAY).await;
        stops_at_shutdown_while_waiting_to_retry(&own_ship::RELAY).await;
    }

    #[test]
    fn mayara_keeps_quiet_while_a_display_relays() {
        for relay in [&heading::RELAY, &own_ship::RELAY] {
            let start = Instant::now();
            let mut display = DisplayWatch::new(relay.display_hold);
            assert!(!display.relaying());

            assert!(display.heard(start), "the first frame is news");
            assert!(!display.heard(start + relay.interval), "the next is not");
            assert!(!display.gone_quiet(start + relay.display_hold));
            assert!(display.relaying());

            let quiet = start + relay.interval + relay.display_hold;
            assert!(display.gone_quiet(quiet));
            assert!(!display.relaying());
            assert!(!display.gone_quiet(quiet), "it went quiet only once");
        }
    }

    #[test]
    fn a_display_that_keeps_its_pace_is_never_thought_gone() {
        for relay in [&heading::RELAY, &own_ship::RELAY] {
            assert!(relay.display_hold >= relay.interval * 2, "{}", relay.name);
        }
    }

    #[test]
    fn an_angle_rounds_to_within_one_turn() {
        assert_eq!(degrees(359.96_f64.to_radians()), "0.0");
        assert_eq!(degrees((-90.0_f64).to_radians()), "270.0");
    }
}
