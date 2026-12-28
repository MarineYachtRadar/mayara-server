//! Sends the boat's speed and heading to a Garmin radar (`0x05c5`).
//!
//! A Fantom corrects its Doppler processing for the boat's own movement, so
//! without a speed over ground MotionScope colours still targets as moving
//! once the boat is under way. It uses the heading for its own echo trails.
//!
//! The radar asks for the data with an mDNS service, `_garmin-ds-sink._udp`:
//! the port is where it wants the data, the TXT entry `rate` how often. It
//! drops a value that was not renewed for 5 s.
//!
//! Garmin plotters elect one among them to send. The radar does not look at
//! the sender, so mayara leaves it to the plotters while there is one.
//!
//! ## Wire format
//!
//! ```text
//! c5 05 00 00  07 00 00 00   GMN header: message, payload length
//! 04                         item (varint): 1 course and speed, 4 heading
//! 05                         length of what follows (varint)
//! 01                         number of fields (varint)
//! 03                         field number * 8 + length of the value
//! b7 f5 01                   value (varint): 31415 = 180° in 0.0001 rad
//! ```
//!
//! A varint holds 7 bits a byte, lowest first; the top bit says more follow.
//!
//! The message, item and field numbers, the units and the field tag are as
//! Fantom 18/24 firmware 4.30 reads them and a GPSMAP plotter writes them.
//! A Fantom 18x agrees: its service lists the items 1 and 4 in the TXT entry
//! `items`, and with MotionScope on it corrects for the speed sent this way.

use std::f64::consts::TAU;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use mdns_sd::{IfKind, Receiver, ResolvedService, ServiceDaemon, ServiceEvent};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_graceful_shutdown::SubsystemHandle;

use super::discovery;
use super::protocol::{CDM_HEARTBEAT_ADDRESS, GMN_HEADER_LEN, GmnHeader, MSG_CDM_HEARTBEAT};
use crate::navdata::{external_course_and_speed, external_heading_true};
use crate::network::{self, SocketType};
use crate::radar::RadarError;
use crate::replay::RadarSocket;
use crate::util::{decode_head, encode};

const MSG_BOAT_DATA: u32 = 0x05c5;

const SINK_SERVICE: &str = "_garmin-ds-sink._udp.local.";

/// TXT entry with the milliseconds between messages, a little-endian `u32`.
const SINK_RATE: &str = "rate";

/// For a radar that does not say: how often a Fantom looks for new data.
const DEFAULT_INTERVAL: Duration = Duration::from_millis(100);

/// A plotter keeps the interval it is asked for within these bounds.
const MIN_INTERVAL_MS: u32 = 25;
const MAX_INTERVAL_MS: u32 = 60_000;

const ITEM_COURSE_AND_SPEED: u32 = 1;
const FIELD_SPEED_OVER_GROUND: u32 = 1;

const ITEM_HEADING: u32 = 4;
const FIELD_HEADING: u32 = 0;
const FIELD_HEADING_REFERENCE: u32 = 3;
/// What a plotter sends for its preferred kind of heading; 1 is the other.
const HEADING_REFERENCE_TRUE: u32 = 0;

/// `syc_group_id` of a plotter's heartbeat.
const PLOTTER_GROUP: u8 = 6;

/// How long after its last heartbeat a plotter still counts as present: two
/// of the 5 s between heartbeats, and some slack.
const PLOTTER_PRESENT_WINDOW: Duration = Duration::from_secs(12);

/// Long enough to hear a plotter that is already there.
const LISTEN_FIRST: Duration = Duration::from_secs(6);

/// How long to wait before trying again what the network refused.
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// Room for a heartbeat; a plotter's is about 100 bytes.
const HEARTBEAT_BUFFER_LEN: usize = 1500;

/// Services and heartbeats come seconds apart.
const EVENT_QUEUE: usize = 8;

fn push_varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A message with one item. `fields` are numbers and values.
fn build_message(item: u32, fields: &[(u32, u32)]) -> Vec<u8> {
    let mut body = Vec::new();
    push_varint(&mut body, fields.len() as u32);
    for &(number, value) in fields {
        let mut encoded = Vec::new();
        push_varint(&mut encoded, value);
        push_varint(&mut body, number << 3 | encoded.len() as u32);
        body.extend(encoded);
    }

    let mut payload = Vec::new();
    push_varint(&mut payload, item);
    push_varint(&mut payload, body.len() as u32);
    payload.extend(body);

    let mut message = encode(&GmnHeader {
        packet_type: MSG_BOAT_DATA,
        payload_len: payload.len() as u32,
    });
    message.extend(payload);
    message
}

/// Speed over ground, which the radar wants in 0.01 m/s.
fn speed_message(metres_per_second: f64) -> Vec<u8> {
    let speed = (metres_per_second * 100.0).round() as u32;
    build_message(ITEM_COURSE_AND_SPEED, &[(FIELD_SPEED_OVER_GROUND, speed)])
}

/// True heading, which the radar wants in 0.0001 rad.
fn heading_message(radians: f64) -> Vec<u8> {
    let heading = (radians.rem_euclid(TAU) * 10_000.0) as u32;
    build_message(
        ITEM_HEADING,
        &[
            (FIELD_HEADING, heading),
            (FIELD_HEADING_REFERENCE, HEADING_REFERENCE_TRUE),
        ],
    )
}

/// Where and how often a radar wants its boat data.
#[derive(Debug, Clone, PartialEq)]
struct Sink {
    fullname: String,
    address: SocketAddrV4,
    interval: Duration,
}

impl Sink {
    /// The sink a service describes, if it is the one of `radar`: another
    /// radar on the network has its own sender.
    fn of_radar(service: &ResolvedService, radar: &Ipv4Addr) -> Option<Self> {
        if !service.get_addresses_v4().contains(radar) {
            return None;
        }
        let interval = service
            .get_property_val(SINK_RATE)
            .flatten()
            .and_then(|rate| rate.try_into().ok())
            .map(u32::from_le_bytes)
            .map_or(DEFAULT_INTERVAL, |rate| {
                Duration::from_millis(rate.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS).into())
            });
        Some(Sink {
            fullname: service.get_fullname().to_string(),
            address: SocketAddrV4::new(*radar, service.get_port()),
            interval,
        })
    }
}

/// Follow the services coming and going. Returns whether `sink` changed.
fn update_sink(sink: &mut Option<Sink>, event: ServiceEvent, radar: &Ipv4Addr) -> bool {
    let updated = match event {
        ServiceEvent::ServiceResolved(service) => match Sink::of_radar(&service, radar) {
            Some(found) => Some(found),
            None => return false,
        },
        ServiceEvent::ServiceRemoved(_, fullname)
            if sink.as_ref().is_some_and(|s| s.fullname == fullname) =>
        {
            None
        }
        _ => return false,
    };
    let changed = *sink != updated;
    *sink = updated;
    changed
}

/// A running search for sinks; ends when dropped.
struct SinkBrowser {
    daemon: ServiceDaemon,
    events: Receiver<ServiceEvent>,
}

impl SinkBrowser {
    fn start(nic_addr: &Ipv4Addr) -> Result<Self, mdns_sd::Error> {
        let daemon = ServiceDaemon::new()?;
        // Only the radar's network: the others have nothing to answer.
        if let Some((name, _)) = network::interface_for(nic_addr) {
            daemon.disable_interface(IfKind::All)?;
            daemon.enable_interface(IfKind::Name(name))?;
        }
        let events = daemon.browse(SINK_SERVICE)?;
        Ok(SinkBrowser { daemon, events })
    }

    /// Returns when the search has ended.
    async fn forward_to(&self, services: &mpsc::Sender<ServiceEvent>) {
        while let Ok(event) = self.events.recv_async().await {
            if services.send(event).await.is_err() {
                return;
            }
        }
    }
}

impl Drop for SinkBrowser {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

/// Whether `packet` is the heartbeat of a Garmin plotter. Another mayara
/// announces itself as one too, but has no identifier; if it counted, two of
/// them would each leave the boat data to the other.
fn is_plotter_heartbeat(packet: &[u8]) -> bool {
    decode_head::<GmnHeader>(packet).is_ok_and(|header| header.packet_type == MSG_CDM_HEARTBEAT)
        && discovery::parse(&packet[GMN_HEADER_LEN..])
            .is_some_and(|hb| hb.syc_group_id == PLOTTER_GROUP && hb.unique_id != Some(0))
}

/// Report every plotter heartbeat on `listener` until receiving fails.
async fn report_plotters(mut listener: RadarSocket, heard: &mpsc::Sender<()>) -> io::Result<()> {
    let mut buf = Vec::with_capacity(HEARTBEAT_BUFFER_LEN);
    loop {
        buf.clear();
        listener.recv_buf_from(&mut buf).await?;
        if is_plotter_heartbeat(&buf) && heard.send(()).await.is_err() {
            return Ok(());
        }
    }
}

/// Listen for plotters on the interface the radar is reached by, for as long
/// as this is polled. Without it boat data is still sent, plotter or not.
async fn watch_plotters(nic_addr: Ipv4Addr, heard: mpsc::Sender<()>) {
    let SocketAddr::V4(group) = CDM_HEARTBEAT_ADDRESS else {
        unreachable!("CDM_HEARTBEAT_ADDRESS is statically V4");
    };
    loop {
        let result = match network::create_udp_listen(&group, &nic_addr, SocketType::Multicast) {
            Ok(listener) => report_plotters(listener, &heard).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            log::warn!("via {}: cannot listen for plotters: {}", nic_addr, e);
        }
        sleep(RETRY_DELAY).await;
    }
}

/// Search for sinks for as long as this is polled.
async fn watch_sinks(nic_addr: Ipv4Addr, services: mpsc::Sender<ServiceEvent>) {
    loop {
        match SinkBrowser::start(&nic_addr) {
            Ok(browser) => {
                browser.forward_to(&services).await;
                log::warn!("via {}: the search for boat data sinks ended", nic_addr);
            }
            Err(e) => log::warn!("via {}: cannot search for boat data sinks: {}", nic_addr, e),
        }
        sleep(RETRY_DELAY).await;
    }
}

/// A message for each value that still comes in. The radar cannot tell that a
/// value is old while it keeps being sent.
fn boat_data() -> Vec<Vec<u8>> {
    let (_, speed) = external_course_and_speed();
    let speed = speed.map(speed_message);
    let heading = external_heading_true().map(heading_message);
    speed.into_iter().chain(heading).collect()
}

/// Feeds one radar.
pub(super) struct BoatDataSender {
    radar_key: String,
    radar: Ipv4Addr,
    nic_addr: Ipv4Addr,
    /// How long to listen for a plotter before the first message.
    listen_first: Duration,
}

impl BoatDataSender {
    pub(super) fn new(radar_key: String, radar: Ipv4Addr, nic_addr: Ipv4Addr) -> Self {
        BoatDataSender {
            radar_key,
            radar,
            nic_addr,
            listen_first: LISTEN_FIRST,
        }
    }

    pub(super) async fn run(self, subsys: &mut SubsystemHandle) -> Result<(), RadarError> {
        let (services, sinks) = mpsc::channel(EVENT_QUEUE);
        let (heard, plotters) = mpsc::channel(EVENT_QUEUE);
        tokio::select! {
            _ = subsys.on_shutdown_requested() => {}
            _ = watch_sinks(self.nic_addr, services) => {}
            _ = watch_plotters(self.nic_addr, heard) => {}
            _ = self.feed(sinks, plotters, boat_data) => {}
        }
        Ok(())
    }

    /// Open the socket to a sink, logging what became of it.
    fn connect(&self, sink: &Sink) -> Option<UdpSocket> {
        match network::create_connected_send_from_any_port(&sink.address, &self.nic_addr) {
            Ok(socket) => {
                log::info!(
                    "{}: sending boat data to {} every {:?}",
                    self.radar_key,
                    sink.address,
                    sink.interval
                );
                Some(socket)
            }
            Err(e) => {
                log::warn!(
                    "{}: cannot send boat data to {}: {}",
                    self.radar_key,
                    sink.address,
                    e
                );
                None
            }
        }
    }

    /// Send what `messages` returns to the radar's sink, once `sinks` has told
    /// where that is and for as long as `plotters` hears none.
    async fn feed(
        &self,
        mut sinks: mpsc::Receiver<ServiceEvent>,
        mut plotters: mpsc::Receiver<()>,
        messages: fn() -> Vec<Vec<u8>>,
    ) {
        let mut sink: Option<Sink> = None;
        let mut socket = None;
        let mut next_send = Instant::now();
        // A plotter already there may have sent its heartbeat just before.
        let mut quiet_until = Instant::now() + self.listen_first;
        let mut plotter_present = false;

        loop {
            tokio::select! {
                Some(event) = sinks.recv() => {
                    if update_sink(&mut sink, event, &self.radar) {
                        socket = None;
                        next_send = Instant::now();
                    }
                }
                Some(()) = plotters.recv() => {
                    if !plotter_present {
                        plotter_present = true;
                        log::info!(
                            "{}: Garmin plotter found, leaving the radar's boat data to it",
                            self.radar_key
                        );
                    }
                    quiet_until = Instant::now() + PLOTTER_PRESENT_WINDOW;
                }
                _ = sleep_until(next_send.max(quiet_until)), if sink.is_some() => {
                    let Some(sink) = &sink else { continue };
                    if plotter_present {
                        plotter_present = false;
                        log::info!(
                            "{}: Garmin plotter gone, sending boat data again",
                            self.radar_key
                        );
                    }
                    if socket.is_none() {
                        socket = self.connect(sink);
                    }
                    let Some(socket) = &socket else {
                        next_send = Instant::now() + RETRY_DELAY;
                        continue;
                    };
                    for message in messages() {
                        let _ = socket.send(&message).await;
                    }
                    next_send = Instant::now() + sink.interval;
                }
                else => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brand::garmin::cdm_heartbeat;
    use crate::replay::{ReplayPacket, ReplayReceiver};
    use mdns_sd::{ServiceInfo, TxtProperty};
    use std::f64::consts::PI;
    use std::net::IpAddr;
    use tokio::time::timeout;

    const RADAR: Ipv4Addr = Ipv4Addr::new(172, 16, 2, 0);

    /// The heartbeats of the plotter and the radar in
    /// `testdata/pcap/garmin-fantom-pro.pcap.gz`.
    const PLOTTER_HEARTBEAT: &str = "8e0300005d00000002d9fd0d0000060111ffffff19000000540001001a0001005000010051000100590001005e000000030001001600010008000300570001004300010017000000440001005b0001004500010015000000e0d13c040204b70000000a0000";
    const RADAR_HEARTBEAT: &str =
        "8e0300001e000000028c2c0f0000020102000000170000000100020030cec2040104b3000000";

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    /// The radar firmware's own decoder reads this as 5.14 m/s, 10 knots.
    #[test]
    fn speed_message_is_what_the_radar_decodes() {
        assert_eq!(speed_message(5.14), hex("c5050000060000000104010a8204"));
        assert_eq!(speed_message(0.0), hex("c5050000050000000103010900"));
    }

    /// The radar firmware's own decoder reads this as 180° true.
    #[test]
    fn heading_message_is_what_the_radar_decodes() {
        assert_eq!(
            heading_message(PI),
            hex("c50500000900000004070203b7f5011900")
        );
        assert_eq!(heading_message(-PI), heading_message(PI));
    }

    #[test]
    fn heading_stays_below_a_full_turn() {
        assert_eq!(heading_message(TAU), heading_message(0.0));
        assert_eq!(heading_message(-1e-20), heading_message(TAU - 1e-9));
    }

    fn service(name: &str, address: Ipv4Addr, port: u16, rate: Option<&[u8]>) -> ServiceEvent {
        let txt: Vec<TxtProperty> = rate
            .map(|rate| (SINK_RATE, rate).into())
            .into_iter()
            .collect();
        let info = ServiceInfo::new(
            SINK_SERVICE,
            name,
            "radar.local.",
            IpAddr::V4(address),
            port,
            txt,
        );
        ServiceEvent::ServiceResolved(Box::new(info.unwrap().as_resolved_service()))
    }

    fn removed(name: &str) -> ServiceEvent {
        ServiceEvent::ServiceRemoved(SINK_SERVICE.into(), format!("{name}.{SINK_SERVICE}"))
    }

    #[test]
    fn only_the_service_of_our_own_radar_is_used() {
        let other = Ipv4Addr::new(172, 16, 2, 1);
        let mut sink = None;

        assert!(!update_sink(
            &mut sink,
            service("b", other, 4000, None),
            &RADAR
        ));
        assert_eq!(sink, None);

        assert!(update_sink(
            &mut sink,
            service("a", RADAR, 5000, None),
            &RADAR
        ));
        assert!(!update_sink(
            &mut sink,
            service("a", RADAR, 5000, None),
            &RADAR
        ));
        assert!(!update_sink(&mut sink, removed("b"), &RADAR));
        assert_eq!(
            sink.as_ref().unwrap().address,
            SocketAddrV4::new(RADAR, 5000)
        );

        assert!(update_sink(&mut sink, removed("a"), &RADAR));
        assert_eq!(sink, None);
    }

    #[test]
    fn the_radar_sets_the_rate_within_a_plotters_bounds() {
        let interval = |rate: Option<&[u8]>| {
            let mut sink = None;
            update_sink(&mut sink, service("a", RADAR, 5000, rate), &RADAR);
            sink.unwrap().interval.as_millis()
        };

        assert_eq!(interval(Some(&200u32.to_le_bytes())), 200);
        assert_eq!(interval(Some(&0u32.to_le_bytes())), 25);
        assert_eq!(interval(Some(&u32::MAX.to_le_bytes())), 60_000);
        assert_eq!(interval(Some(&[1])), 100);
        assert_eq!(interval(None), 100);
    }

    #[test]
    fn only_a_real_plotter_counts_as_one() {
        assert!(is_plotter_heartbeat(&hex(PLOTTER_HEARTBEAT)));
        assert!(!is_plotter_heartbeat(&hex(RADAR_HEARTBEAT)));
        assert!(!is_plotter_heartbeat(&cdm_heartbeat::build(1)));
        assert!(!is_plotter_heartbeat(&speed_message(5.14)));
        assert!(!is_plotter_heartbeat(&[]));
    }

    /// Whether anything arrives in the time several messages take.
    async fn receives_boat_data(radar: &UdpSocket) -> bool {
        let mut buf = [0; 64];
        timeout(5 * DEFAULT_INTERVAL, radar.recv(&mut buf))
            .await
            .is_ok()
    }

    /// Drop what was already under way.
    async fn drain(radar: &UdpSocket) {
        sleep(2 * DEFAULT_INTERVAL).await;
        let mut buf = [0; 64];
        while radar.try_recv(&mut buf).is_ok() {}
    }

    struct Feed {
        radar: UdpSocket,
        sinks: mpsc::Sender<ServiceEvent>,
        plotters: mpsc::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    }

    /// A running sender, already told where its radar wants the data.
    async fn start_feed(listen_first: Duration) -> Feed {
        let radar = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = radar.local_addr().unwrap().port();
        let (sinks, services) = mpsc::channel(1);
        let (plotters, heard) = mpsc::channel(1);
        let sender = BoatDataSender {
            listen_first,
            ..BoatDataSender::new("radar".into(), Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST)
        };
        let messages = || vec![speed_message(5.14)];
        let task = tokio::spawn(async move { sender.feed(services, heard, messages).await });
        sinks
            .send(service("a", Ipv4Addr::LOCALHOST, port, None))
            .await
            .unwrap();
        Feed {
            radar,
            sinks,
            plotters,
            task,
        }
    }

    #[tokio::test]
    async fn boat_data_is_sent_until_a_plotter_appears() {
        let feed = start_feed(Duration::ZERO).await;
        assert!(receives_boat_data(&feed.radar).await);

        feed.plotters.send(()).await.unwrap();
        drain(&feed.radar).await;
        assert!(!receives_boat_data(&feed.radar).await);
        feed.task.abort();
    }

    #[tokio::test]
    async fn boat_data_stops_when_the_radar_withdraws_its_service() {
        let feed = start_feed(Duration::ZERO).await;
        assert!(receives_boat_data(&feed.radar).await);

        feed.sinks.send(removed("a")).await.unwrap();
        drain(&feed.radar).await;
        assert!(!receives_boat_data(&feed.radar).await);
        feed.task.abort();
    }

    #[tokio::test]
    async fn a_plotter_already_there_is_heard_before_anything_is_sent() {
        let feed = start_feed(7 * DEFAULT_INTERVAL).await;
        assert!(!receives_boat_data(&feed.radar).await);
        assert!(receives_boat_data(&feed.radar).await);
        feed.task.abort();
    }

    #[tokio::test]
    async fn only_plotter_heartbeats_are_reported() {
        let (packets, rx) = mpsc::channel(2);
        let (heard, mut plotters) = mpsc::channel(2);
        for packet in [RADAR_HEARTBEAT, PLOTTER_HEARTBEAT] {
            let packet = ReplayPacket {
                data: hex(packet),
                from: SocketAddrV4::new(RADAR, 50050),
                #[cfg(feature = "pcap-replay")]
                timestamp: Duration::ZERO,
            };
            packets.send(packet).await.unwrap();
        }
        drop(packets);

        let listener = RadarSocket::Replay(ReplayReceiver::new(rx));
        // The closed recording is an error, which ends it for a retry.
        assert!(report_plotters(listener, &heard).await.is_err());
        assert_eq!(plotters.try_recv(), Ok(()));
        assert!(plotters.try_recv().is_err());
    }
}
