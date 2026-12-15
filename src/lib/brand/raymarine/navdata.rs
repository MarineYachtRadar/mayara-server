//! Raymarine NavDataMessage sender.
//!
//! The Quantum radar needs position/heading data from the MFD every
//! 100ms for Doppler processing and MARPA target tracking. A Quantum 2
//! marks no Doppler echoes until it is told the speed over ground, and
//! stops when that goes stale.
//!
//! The message is 32 bytes: a 4-byte id, a 4-byte flags bitmask
//! indicating which fields are valid, then 6 × i32 navigation values.
//!
//! A Raymarine plotter sends the same message. A Quantum keeps whichever
//! value arrived last and does not look at the sender, so two senders with
//! different sensors make its Doppler and target tracking unsteady. mayara
//! therefore leaves it to the plotter while there is one.

use deku::DekuWrite;
use std::f64::consts::TAU;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_graceful_shutdown::SubsystemHandle;

use crate::navdata::{get_cog, get_heading_true, get_position, get_sog};
use crate::network::{SocketType, create_udp_listen};
use crate::radar::RadarError;
use crate::replay::RadarSocket;

use super::{RAYMARINE_BEACON_ADDRESS, is_plotter, protocol};

/// NavData is sent every 100ms.
const NAVDATA_INTERVAL: Duration = Duration::from_millis(protocol::NAVDATA_INTERVAL_MS);

/// How long after a plotter's last beacon it still counts as present. A
/// plotter sends one a second, but recordings of a busy network have gaps of
/// up to 6 s. The radar forgets boat data after 5 to 6 s, so waiting longer
/// than needed leaves it without any once the plotter is gone.
const PLOTTER_PRESENT_WINDOW: Duration = Duration::from_secs(10);

/// How long to leave the beacon socket alone after it failed to receive.
const BEACON_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Room for any packet of interest: a plotter's beacon is far smaller.
const BEACON_BUFFER_LEN: usize = 1500;

const METRES_PER_SECOND_PER_KNOT: f64 = 1852.0 / 3600.0;

// Flags indicating which fields are valid
const FLAG_HEADING: u32 = 0x01;
// FLAG_STW (0x02) is not used — speed through water is not available from Signal K nav data
const FLAG_COG: u32 = 0x04;
const FLAG_SOG: u32 = 0x08;
const FLAG_POSITION: u32 = 0x10;

/// Convert radians to the Raymarine 0.0001-radian fixed-point format.
fn radians_to_fixed(rad: f64) -> i32 {
    // Normalize to [0, 2π)
    let mut r = rad % TAU;
    if r < 0.0 {
        r += TAU;
    }
    (r * 10000.0) as i32
}

/// Convert a speed from m/s to the radar's fixed point, 0.1 knot.
fn speed_to_fixed(metres_per_second: f64) -> i32 {
    (metres_per_second / METRES_PER_SECOND_PER_KNOT * 10.0).round() as i32
}

/// Whether a Raymarine plotter is there to feed the radar instead of us.
#[derive(Debug)]
struct PlotterPresence {
    radar_key: String,
    last_heard: Option<Instant>,
    yielding: bool,
}

impl PlotterPresence {
    fn new(radar_key: String) -> Self {
        PlotterPresence {
            radar_key,
            last_heard: None,
            yielding: false,
        }
    }

    fn heard(&mut self, now: Instant) {
        self.last_heard = Some(now);
    }

    /// Whether to leave the boat data to a plotter, logging each change.
    fn should_yield(&mut self, now: Instant) -> bool {
        let present = self
            .last_heard
            .is_some_and(|heard| now.duration_since(heard) < PLOTTER_PRESENT_WINDOW);
        if present != self.yielding {
            self.yielding = present;
            if present {
                log::info!(
                    "{}: Raymarine plotter found, leaving the radar's boat data to it",
                    self.radar_key
                );
            } else {
                log::info!(
                    "{}: Raymarine plotter gone, sending boat data again",
                    self.radar_key
                );
            }
        }
        present
    }
}

/// Listen for plotters on the interface the radar is reached by.
///
/// This is separate from the locator's socket, which closes once a radar has
/// been found. Without it boat data is still sent, plotter or not.
pub(super) fn listen_for_plotters(nic_addr: &Ipv4Addr) -> Option<RadarSocket> {
    let SocketAddr::V4(group) = RAYMARINE_BEACON_ADDRESS else {
        return None;
    };
    create_udp_listen(&group, nic_addr, SocketType::Multicast)
        .inspect_err(|e| log::warn!("via {}: cannot listen for plotters: {}", nic_addr, e))
        .ok()
}

/// Wait for a plotter's beacon; for ever if there is nothing to listen on.
async fn plotter_beacon(listener: &mut Option<RadarSocket>) {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    let mut buf = Vec::with_capacity(BEACON_BUFFER_LEN);
    loop {
        buf.clear();
        match listener.recv_buf_from(&mut buf).await {
            Ok((_, SocketAddr::V4(from))) if is_plotter(&buf, from.ip()) => return,
            Ok(_) => {}
            Err(e) => {
                log::debug!("receiving plotter beacons: {}", e);
                sleep(BEACON_RETRY_DELAY).await;
            }
        }
    }
}

/// Run the NavData sender loop. Sends position/heading to the radar
/// every 100ms for as long as the subsystem is alive, except while
/// `plotters` hears a plotter that does so.
pub(super) async fn run(
    subsys: &mut SubsystemHandle,
    socket: UdpSocket,
    plotters: Option<RadarSocket>,
    radar_key: String,
) -> Result<(), RadarError> {
    tokio::select! {
        _ = subsys.on_shutdown_requested() => {}
        _ = send_boat_data(socket, plotters, radar_key) => {}
    }
    Ok(())
}

async fn send_boat_data(socket: UdpSocket, mut plotters: Option<RadarSocket>, radar_key: String) {
    let mut deadline = Instant::now() + NAVDATA_INTERVAL;
    let mut presence = PlotterPresence::new(radar_key);

    loop {
        tokio::select! {
            _ = plotter_beacon(&mut plotters) => presence.heard(Instant::now()),
            _ = sleep_until(deadline) => {
                if !presence.should_yield(Instant::now()) {
                    let msg = build_navdata_message();
                    let _ = socket.send(&msg).await;
                }
                deadline += NAVDATA_INTERVAL;
            }
        }
    }
}

/// The 32-byte message. A field the vessel has no value for is sent as zero
/// and its flag left clear, which is what `flags` is for.
#[derive(DekuWrite, Debug, Default, PartialEq)]
#[deku(endian = "little")]
struct NavDataMessage {
    id: u32,
    flags: u32,
    heading: i32,
    /// Speed through water, which Signal K does not give us; always zero.
    stw: i32,
    cog: i32,
    sog: i32,
    latitude: i32,
    longitude: i32,
}

fn build_navdata_message() -> Vec<u8> {
    let mut msg = NavDataMessage {
        id: protocol::MSG_QUANTUM_NAVDATA,
        ..Default::default()
    };

    if let Some(heading) = get_heading_true() {
        msg.flags |= FLAG_HEADING;
        msg.heading = radians_to_fixed(heading);
    }

    if let Some(cog) = get_cog() {
        msg.flags |= FLAG_COG;
        msg.cog = radians_to_fixed(cog);
    }

    if let Some(sog) = get_sog() {
        msg.flags |= FLAG_SOG;
        msg.sog = speed_to_fixed(sog);
    }

    let (lat, lon) = get_position();
    if let (Some(lat), Some(lon)) = (lat, lon) {
        msg.flags |= FLAG_POSITION;
        // Degrees × 1e7, as the Axiom sends them
        msg.latitude = (lat * 1e7) as i32;
        msg.longitude = (lon * 1e7) as i32;
    }

    crate::util::encode(&msg)
}

#[cfg(test)]
mod tests {
    use super::{
        FLAG_COG, FLAG_HEADING, FLAG_POSITION, FLAG_SOG, NAVDATA_INTERVAL, NavDataMessage,
        PlotterPresence, build_navdata_message, radians_to_fixed, send_boat_data, speed_to_fixed,
    };
    use crate::brand::raymarine::{protocol, tests::PLOTTER_BEACON};
    use crate::replay::{RadarSocket, ReplayPacket, ReplayReceiver};
    use crate::util::encode;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::Duration;
    use tokio::net::UdpSocket;
    use tokio::sync::mpsc;
    use tokio::time::{Instant, timeout};

    const NAVDATA_MESSAGE_LENGTH: usize = 32;

    /// Nothing pinned this message's bytes before. The radar reads the flags
    /// word to decide which of the six values to believe, so the flags and
    /// the values have to agree about where they are.
    #[test]
    fn navdata_message_layout() {
        let msg = NavDataMessage {
            id: protocol::MSG_QUANTUM_NAVDATA,
            flags: FLAG_HEADING | FLAG_COG | FLAG_SOG | FLAG_POSITION,
            heading: radians_to_fixed(std::f64::consts::PI),
            stw: 0,
            cog: 1000,
            sog: 55,
            latitude: 523_456_789,
            longitude: -43_210_987,
        };

        let bytes = encode(&msg);

        assert_eq!(bytes.len(), NAVDATA_MESSAGE_LENGTH);
        assert_eq!(bytes[0..4], [0x20, 0x00, 0x28, 0x00]);
        assert_eq!(bytes[4..8], 0x1du32.to_le_bytes()); // heading|cog|sog|position
        assert_eq!(bytes[8..12], 31415i32.to_le_bytes()); // π in 0.0001 rad
        assert_eq!(bytes[12..16], 0i32.to_le_bytes()); // speed through water
        assert_eq!(bytes[16..20], 1000i32.to_le_bytes());
        assert_eq!(bytes[20..24], 55i32.to_le_bytes());
        assert_eq!(bytes[24..28], 523_456_789i32.to_le_bytes());
        assert_eq!(bytes[28..32], (-43_210_987i32).to_le_bytes());
    }

    /// The radar drops a message whose id it does not know without a word, and
    /// then never marks a Doppler echo.
    #[test]
    fn the_message_sent_has_the_id_a_quantum_accepts() {
        assert_eq!(build_navdata_message()[0..4], [0x20, 0x00, 0x28, 0x00]);
    }

    #[test]
    fn speed_is_sent_in_tenths_of_a_knot() {
        let six_knots = 6.0 * 1852.0 / 3600.0;
        assert_eq!(speed_to_fixed(six_knots), 60);
        assert_eq!(speed_to_fixed(0.0), 0);
    }

    /// A vessel with no data at all still sends a well-formed message: the
    /// radar is told that none of the values mean anything.
    #[test]
    fn navdata_message_without_any_data_flags_nothing() {
        let bytes = encode(&NavDataMessage {
            id: protocol::MSG_QUANTUM_NAVDATA,
            ..Default::default()
        });

        assert_eq!(bytes.len(), NAVDATA_MESSAGE_LENGTH);
        assert_eq!(bytes[4..8], 0u32.to_le_bytes());
        assert!(bytes[8..].iter().all(|&b| b == 0));
    }

    fn presence() -> PlotterPresence {
        PlotterPresence::new("radar".into())
    }

    #[test]
    fn boat_data_is_ours_to_send_when_no_plotter_was_heard() {
        assert!(!presence().should_yield(Instant::now()));
    }

    #[test]
    fn a_plotter_is_present_until_ten_seconds_after_its_last_beacon() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs_f64(seconds);
        let mut presence = presence();

        presence.heard(start);
        assert!(presence.should_yield(start));

        // The longest gap between beacons in a recording is 6 s.
        assert!(presence.should_yield(after(6.0)));
        presence.heard(after(6.0));

        assert!(presence.should_yield(after(15.9)));
        assert!(!presence.should_yield(after(16.0)));
        assert!(!presence.should_yield(after(60.0)));

        presence.heard(after(61.0));
        assert!(presence.should_yield(after(61.0)));
    }

    /// Long enough for several messages, had they been sent.
    const SILENCE: Duration = Duration::from_millis(5 * NAVDATA_INTERVAL.as_millis() as u64);

    async fn receives_boat_data(radar: &UdpSocket) -> bool {
        let mut buf = [0; NAVDATA_MESSAGE_LENGTH];
        timeout(SILENCE, radar.recv(&mut buf)).await.is_ok()
    }

    #[tokio::test]
    async fn the_sender_goes_quiet_when_it_hears_a_plotter() {
        let radar = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        socket.connect(radar.local_addr().unwrap()).await.unwrap();
        let (beacons, rx) = mpsc::channel(1);
        let listener = RadarSocket::Replay(ReplayReceiver::new(rx));
        let sender = tokio::spawn(send_boat_data(socket, Some(listener), "radar".into()));

        assert!(receives_boat_data(&radar).await);

        beacons
            .send(ReplayPacket {
                data: PLOTTER_BEACON.to_vec(),
                from: SocketAddrV4::new(Ipv4Addr::new(198, 18, 3, 182), 5800),
                #[cfg(feature = "pcap-replay")]
                timestamp: Duration::ZERO,
            })
            .await
            .unwrap();
        // At most the messages already under way still arrive.
        tokio::time::sleep(2 * NAVDATA_INTERVAL).await;
        let mut buf = [0; NAVDATA_MESSAGE_LENGTH];
        while radar.try_recv(&mut buf).is_ok() {}

        assert!(!receives_boat_data(&radar).await);
        sender.abort();
    }

    /// Nothing to listen on must not cost the radar its boat data.
    #[tokio::test]
    async fn the_sender_sends_without_a_plotter_listener() {
        let radar = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        socket.connect(radar.local_addr().unwrap()).await.unwrap();
        let sender = tokio::spawn(send_boat_data(socket, None, "radar".into()));

        assert!(receives_boat_data(&radar).await);
        sender.abort();
    }
}
