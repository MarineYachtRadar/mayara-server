//! Posing as a Garmin GMR xHD.
//!
//! Emulates a Garmin GMR xHD radar on the Garmin Marine Network so a Garmin
//! chartplotter can display the picture of any radar mayara supports. The
//! plotter discovers the emulated radar exactly as it would a real xHD, and
//! the controls it offers (range, gain, sea, rain, transmit) are translated
//! into mayara control changes on the source radar. A radar that marks moving
//! targets is shown with MotionScope, which a real xHD does not have: the
//! plotter goes by the capabilities the radar claims, not by its model.
//!
//! Five tasks run concurrently:
//!
//! | Task      | Direction | Endpoint             | Contents                     |
//! |-----------|-----------|----------------------|------------------------------|
//! | `cdm`     | out       | `239.254.2.2:50050`  | discovery heartbeat `0x038e` |
//! | `cdm`     | in/out    | `<local addr>:50051` | who-are-you requests         |
//! | `status`  | out       | `239.254.2.0:50100`  | settings/state reports       |
//! | spokes    | out       | `239.254.2.0:50102`  | sweep data `0x0998`          |
//! | `command` | in        | `<local addr>:50101` | control changes from plotter |

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use network_interface::{NetworkInterface, NetworkInterfaceConfig};
use tokio::sync::mpsc;
use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle};

use crate::brand::garmin::capabilities::cap;
use crate::brand::garmin::protocol::*;
use crate::output::{
    MoreRanges, PendingRange, PlotterWatch, Running, SecondRangeFollows, multicast_send, stream,
};
use crate::radar::settings::{ControlId, SharedControls};
use crate::radar::{Legend, RadarError, RadarInfo, SharedRadars};

mod cdm;
mod command;
mod convert;
mod status;

use convert::{XhdEncoder, nearest_xhd_range};

/// Base address of the Garmin Marine Network, `172.16.0.0/12` together with
/// [`GARMIN_NETMASK`].
const GARMIN_SUBNET: Ipv4Addr = Ipv4Addr::new(172, 16, 0, 0);

/// Range reported until the source radar tells us what it is really doing
/// (2 NM, an entry of the xHD range table).
const DEFAULT_RANGE_M: u32 = 3704;

/// Gain mode as the enhanced protocol expresses it.
pub(super) const GAIN_MODE_MANUAL: u8 = 0;
pub(super) const GAIN_MODE_AUTO: u8 = 2;

/// Sea clutter mode as the enhanced protocol expresses it.
pub(super) const SEA_MODE_OFF: u8 = 0;
pub(super) const SEA_MODE_MANUAL: u8 = 1;
pub(super) const SEA_MODE_AUTO: u8 = 2;

/// Command acknowledgements that may queue up before the report stream gets
/// round to them. The plotter cannot change more settings at once than this.
const ECHO_DEPTH: usize = 32;

/// The message ids and capability bits of one range. A Garmin radar reports
/// and takes the settings of its two ranges under ids of their own.
pub(super) struct RangeIds {
    range: u32,
    gain_mode: u32,
    gain: u32,
    sea_mode: u32,
    sea_gain: u32,
    sea_state: u32,
    rain_mode: u32,
    rain_gain: u32,
    doppler_mode: u32,
    cap_range: u32,
    cap_gain_mode: u32,
    cap_gain: u32,
    cap_sea_mode: u32,
    cap_sea_gain: u32,
    cap_rain_control: u32,
    cap_rain_mode: u32,
    cap_rain_gain: u32,
    cap_doppler: u32,
}

pub(super) static RANGE_A: RangeIds = RangeIds {
    range: MSG_RANGE_A,
    gain_mode: MSG_RANGE_A_GAIN_MODE,
    gain: MSG_RANGE_A_GAIN,
    sea_mode: MSG_RANGE_A_SEA_MODE,
    sea_gain: MSG_RANGE_A_SEA_GAIN,
    sea_state: MSG_RANGE_A_SEA_STATE,
    rain_mode: MSG_RANGE_A_RAIN_MODE,
    rain_gain: MSG_RANGE_A_RAIN_GAIN,
    doppler_mode: MSG_RANGE_A_DOPPLER_MODE,
    cap_range: cap::RANGE_A,
    cap_gain_mode: cap::RANGE_A_GAIN_MODE,
    cap_gain: cap::RANGE_A_GAIN,
    cap_sea_mode: cap::RANGE_A_SEA_MODE,
    cap_sea_gain: cap::RANGE_A_SEA_GAIN,
    cap_rain_control: cap::RANGE_A_RAIN_CONTROL,
    cap_rain_mode: cap::RANGE_A_RAIN_MODE,
    cap_rain_gain: cap::RANGE_A_RAIN_GAIN,
    cap_doppler: cap::DOPPLER_RANGE_A,
};

pub(super) static RANGE_B: RangeIds = RangeIds {
    range: MSG_RANGE_B,
    gain_mode: MSG_RANGE_B_GAIN_MODE,
    gain: MSG_RANGE_B_GAIN,
    sea_mode: MSG_RANGE_B_SEA_MODE,
    sea_gain: MSG_RANGE_B_SEA_GAIN,
    sea_state: MSG_RANGE_B_SEA_STATE,
    rain_mode: MSG_RANGE_B_RAIN_MODE,
    rain_gain: MSG_RANGE_B_RAIN_GAIN,
    doppler_mode: MSG_RANGE_B_DOPPLER_MODE,
    cap_range: cap::RANGE_B,
    cap_gain_mode: cap::RANGE_B_GAIN_MODE,
    cap_gain: cap::RANGE_B_GAIN,
    cap_sea_mode: cap::RANGE_B_SEA_MODE,
    cap_sea_gain: cap::RANGE_B_SEA_GAIN,
    cap_rain_control: cap::RANGE_B_RAIN_CONTROL,
    cap_rain_mode: cap::RANGE_B_RAIN_MODE,
    cap_rain_gain: cap::RANGE_B_RAIN_GAIN,
    cap_doppler: cap::DOPPLER_RANGE_B,
};

/// One range of the emulated radar: the controls of that range of the source
/// radar, and the range the plotter was last told.
#[derive(Clone, Copy)]
pub(super) struct Range<'a> {
    pub(super) ids: &'static RangeIds,
    pub(super) controls: &'a SharedControls,
    pending_range: &'a PendingRange,
    doppler_picture: &'a AtomicBool,
}

impl Range<'_> {
    /// Value of a numeric control on the source radar.
    fn control(&self, id: ControlId) -> Option<f64> {
        self.controls.get(&id).and_then(|c| c.value)
    }

    /// Whether a control is in automatic mode.
    fn control_auto(&self, id: ControlId) -> bool {
        self.controls
            .get(&id)
            .and_then(|c| c.auto)
            .unwrap_or_default()
    }

    /// Whether a control the source radar switches on and off apart from its
    /// level is switched on. `None` for a control that only has a level.
    fn control_enabled(&self, id: ControlId) -> Option<bool> {
        self.controls
            .get(&id)
            .filter(|c| c.has_enabled())
            .map(|c| c.enabled.unwrap_or_default())
    }

    /// Whether the source radar can mark moving targets, which a Garmin
    /// plotter offers as MotionScope.
    fn has_doppler(&self) -> bool {
        self.doppler_picture.load(Ordering::Relaxed)
            && self.controls.contains_key(&ControlId::Doppler)
    }

    /// Whether the source radar marks moving targets right now. A radar with
    /// several Doppler modes has it on in any of them.
    fn doppler_on(&self) -> bool {
        self.control(ControlId::Doppler)
            .is_some_and(|mode| mode > 0.0)
    }

    /// Range to report to the plotter, always an entry of the xHD range table.
    fn range_m(&self) -> u32 {
        // A radar that has not reported a range yet leaves the control at
        // zero, which is not a range the plotter can be told about.
        let radar_range = self
            .control(ControlId::Range)
            .filter(|&meters| meters > 0.0)
            .map(|meters| nearest_xhd_range(meters as u32));

        self.pending_range
            .resolve(radar_range)
            .unwrap_or(DEFAULT_RANGE_M)
    }

    /// Take from the legend of this range's picture whether it marks moving
    /// targets. Each range has a legend of its own, and one may know before
    /// the other.
    fn settle_doppler(&self, legend: &Legend) {
        let marks_moving_targets = legend.doppler_approaching.is_some();
        self.doppler_picture
            .store(marks_moving_targets, Ordering::Relaxed);
    }

    fn set_pending_range(&self, range_m: u32) {
        self.pending_range.set(range_m);
    }

    fn clear_pending_range(&self) {
        self.pending_range.clear();
    }
}

/// State the outgoing tasks share with the command listener.
pub(super) struct Shared {
    /// The first range of the source radar, or its only one.
    controls: SharedControls,
    pending_range: PendingRange,
    /// The second range of a radar that has two, once it is found, with
    /// what [`Shared::pending_range`] and [`Shared::doppler_picture`] are
    /// for the first.
    second: OnceLock<(SharedControls, PendingRange, AtomicBool)>,
    /// Whether the plotter asked for both ranges. It asks for the second one
    /// only on a page that shows it.
    both_ranges: AtomicBool,
    /// Takes the second range to transmit and standby with the first.
    second_follows: SecondRangeFollows,
    /// Fed by everything a plotter sends the emulated radar.
    plotter: Arc<PlotterWatch>,
    /// Command acknowledgements waiting to go out on the report stream, which
    /// owns the socket they have to be sent from.
    echo_tx: mpsc::Sender<Vec<u8>>,
    /// Whether the picture of the first range has colours for moving
    /// targets. A radar may have the Doppler control without (a HALO 20),
    /// and says what it is only some time after it is found.
    doppler_picture: AtomicBool,
}

impl Shared {
    fn new(controls: SharedControls) -> (Self, mpsc::Receiver<Vec<u8>>) {
        let (echo_tx, echo_rx) = mpsc::channel(ECHO_DEPTH);
        (
            Self {
                controls,
                pending_range: PendingRange::default(),
                second: OnceLock::new(),
                both_ranges: AtomicBool::new(false),
                second_follows: SecondRangeFollows::default(),
                plotter: Arc::default(),
                echo_tx,
                doppler_picture: AtomicBool::new(false),
            },
            echo_rx,
        )
    }

    /// Acknowledge a command by having the report stream send `packet`.
    fn echo(&self, packet: Vec<u8>) {
        if self.echo_tx.try_send(packet).is_err() {
            log::warn!("Garmin xHD: dropped a command acknowledgement");
        }
    }

    fn first(&self) -> Range<'_> {
        Range {
            ids: &RANGE_A,
            controls: &self.controls,
            pending_range: &self.pending_range,
            doppler_picture: &self.doppler_picture,
        }
    }

    /// The second range, for a radar that has one.
    fn second(&self) -> Option<Range<'_>> {
        self.second
            .get()
            .map(|(controls, pending_range, doppler_picture)| Range {
                ids: &RANGE_B,
                controls,
                pending_range,
                doppler_picture,
            })
    }

    /// The range with these ids, if the radar has it.
    fn range(&self, ids: &'static RangeIds) -> Option<Range<'_>> {
        if std::ptr::eq(ids, &RANGE_B) {
            self.second()
        } else {
            Some(self.first())
        }
    }

    /// The second range of the source radar was found.
    fn add_second(&self, controls: SharedControls) {
        let _ = self
            .second
            .set((controls, PendingRange::default(), AtomicBool::new(false)));
    }

    /// Whether both ranges are sent: the radar has two and the plotter asked
    /// for them.
    fn both_ranges(&self) -> bool {
        self.second.get().is_some() && self.both_ranges.load(Ordering::Relaxed)
    }

    /// Value of a numeric control of the source radar's first range.
    fn control(&self, id: ControlId) -> Option<f64> {
        self.first().control(id)
    }
}

/// TLV packet: 4-byte message id, 4-byte payload length, payload.
fn packet(msg_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + payload.len());
    p.extend_from_slice(&msg_id.to_le_bytes());
    p.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    p.extend_from_slice(payload);
    p
}

/// The message id and payload of a TLV packet, if `datagram` is one.
fn parse(datagram: &[u8]) -> Option<(u32, &[u8])> {
    let message_id = u32::from_le_bytes(datagram.get(0..4)?.try_into().unwrap());
    let payload_len = u32::from_le_bytes(datagram.get(4..8)?.try_into().unwrap()) as usize;
    let payload = datagram.get(GMN_HEADER_LEN..GMN_HEADER_LEN.checked_add(payload_len)?)?;
    Some((message_id, payload))
}

fn packet_u8(msg_id: u32, value: u8) -> Vec<u8> {
    packet(msg_id, &[value])
}

fn packet_u16(msg_id: u32, value: u16) -> Vec<u8> {
    packet(msg_id, &value.to_le_bytes())
}

fn packet_u32(msg_id: u32, value: u32) -> Vec<u8> {
    packet(msg_id, &value.to_le_bytes())
}

/// Whether `ip` is an address Garmin equipment uses: `172.16.x.x`. The rest of
/// the network's `/12` is where a Furuno radar (`172.31`) and Docker and
/// friends (`172.17` and up) live, on the same host or even the same NIC.
fn is_garmin_address(ip: Ipv4Addr) -> bool {
    ip.octets()[..2] == GARMIN_SUBNET.octets()[..2]
}

/// Local address to emulate the radar from: a Garmin address on the same NIC
/// as the source radar, which is how a single-NIC installation is set up, or
/// failing that one on any other NIC.
fn local_addr(radar_nic: Ipv4Addr) -> Option<Ipv4Addr> {
    let interfaces: Vec<Vec<Ipv4Addr>> = NetworkInterface::show()
        .ok()?
        .iter()
        .map(|iface| {
            iface
                .addr
                .iter()
                .filter_map(|a| match a.ip() {
                    IpAddr::V4(ip) => Some(ip),
                    IpAddr::V6(_) => None,
                })
                .collect()
        })
        .collect();
    choose_addr(&interfaces, radar_nic)
}

/// [`local_addr`], given the addresses of each network interface.
fn choose_addr(interfaces: &[Vec<Ipv4Addr>], radar_nic: Ipv4Addr) -> Option<Ipv4Addr> {
    let garmin =
        |addresses: &Vec<Ipv4Addr>| addresses.iter().copied().find(|ip| is_garmin_address(*ip));
    interfaces
        .iter()
        .find(|addresses| addresses.contains(&radar_nic))
        .and_then(garmin)
        .or_else(|| interfaces.iter().find_map(garmin))
}

/// Start posing as a GMR xHD that shows `info`, unless the host has no
/// address on the Garmin Marine Network.
pub(super) fn spawn(
    info: &RadarInfo,
    radars: &SharedRadars,
    subsys: &SubsystemHandle,
) -> Option<(Running, Option<MoreRanges>)> {
    let key = info.key();

    let Some(local_addr) = local_addr(info.nic_addr) else {
        log::error!(
            "{key}: --emulate garmin: no address on the Garmin Marine Network \
             ({GARMIN_SUBNET}/12) found; give the network port the chartplotter is on \
             an address in 172.16.x.x"
        );
        return None;
    };
    // Every socket is opened before anything is announced: a radar the
    // plotter can command but that cannot report back, or the reverse, is
    // worse than none.
    let sockets = multicast_send(&DATA_ADDRESS, local_addr).and_then(|spokes| {
        Ok((
            spokes,
            multicast_send(&REPORT_ADDRESS, local_addr)?,
            command::listen(local_addr)?,
            cdm::open(local_addr)?,
        ))
    });
    let (spoke_socket, report_socket, command_socket, (heartbeat_socket, identity_socket)) =
        match sockets {
            Ok(sockets) => sockets,
            Err(e) => {
                log::error!(
                    "{key}: --emulate garmin: cannot open its sockets on {local_addr}: {e}"
                );
                return None;
            }
        };

    log::info!("{key}: shown to Garmin chartplotters as a GMR xHD on {local_addr}");

    let (shared, echo_rx) = Shared::new(info.controls.clone());
    let shared = Arc::new(shared);
    let encoder = XhdEncoder::new(
        shared.clone(),
        &RANGE_A,
        info.picture_spokes(),
        &info.get_legend(),
    );
    let radars = radars.clone();
    let spoke_socket = Arc::new(spoke_socket);
    let dual_range = info.dual.is_some();
    let (more_ranges, mut second_range) = tokio::sync::mpsc::unbounded_channel::<RadarInfo>();

    let tasks = subsys.start(SubsystemBuilder::new(
        format!("{key}/GarminXhd"),
        async move |s: &mut SubsystemHandle| {
            s.start(SubsystemBuilder::new(
                "Heartbeat",
                async move |s: &mut SubsystemHandle| cdm::run(heartbeat_socket, s).await,
            ));

            let plotter = shared.plotter.clone();
            s.start(SubsystemBuilder::new(
                "Identity",
                async move |s: &mut SubsystemHandle| {
                    cdm::run_control(identity_socket, plotter, s).await
                },
            ));

            let status_shared = shared.clone();
            s.start(SubsystemBuilder::new(
                "Status",
                async move |s: &mut SubsystemHandle| {
                    status::run(report_socket, status_shared, echo_rx, s).await
                },
            ));

            let plotter = shared.plotter.clone();
            let first_socket = spoke_socket.clone();
            let first_radars = radars.clone();
            s.start(SubsystemBuilder::new(
                "Spokes",
                async move |s: &mut SubsystemHandle| {
                    stream::run(first_socket, key, first_radars, plotter, encoder, s).await
                },
            ));

            let command_shared = shared.clone();
            s.start(SubsystemBuilder::new(
                "Command",
                async move |s: &mut SubsystemHandle| {
                    command::run(command_socket, command_shared, s).await
                },
            ));

            // The second range of a radar that has two: it reports and is
            // commanded with the first, and sends its picture next to it.
            loop {
                tokio::select! {
                    biased;
                    _ = s.on_shutdown_requested() => break,
                    Some(second) = second_range.recv() => {
                        shared.add_second(second.controls.clone());
                        let encoder = XhdEncoder::new(
                            shared.clone(),
                            &RANGE_B,
                            second.picture_spokes(),
                            &second.get_legend(),
                        );
                        let plotter = shared.plotter.clone();
                        let socket = spoke_socket.clone();
                        let radars = radars.clone();
                        let key = second.key();
                        s.start(SubsystemBuilder::new(
                            "SpokesB",
                            async move |s: &mut SubsystemHandle| {
                                stream::run(socket, key, radars, plotter, encoder, s).await
                            },
                        ));
                    }
                }
            }
            Ok::<(), RadarError>(())
        },
    ));

    Some((
        Running::new(tasks, local_addr),
        dual_range.then_some(more_ranges),
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::Cli;
    use clap::Parser as _;
    use std::collections::HashMap;

    /// Controls of a radar that offers everything the bridge can translate.
    pub(super) fn controls() -> SharedControls {
        controls_with(
            &[ControlId::Range],
            &[ControlId::Gain, ControlId::Sea, ControlId::Rain],
        )
    }

    /// Controls of a radar that also marks moving targets, with the modes a
    /// Furuno NXT has.
    pub(super) fn controls_with_doppler() -> SharedControls {
        use crate::radar::settings::{HAS_AUTO_NOT_ADJUSTABLE, new_auto, new_list, new_numeric};

        let mut controls = HashMap::new();
        new_numeric(ControlId::Range, 0., 100_000.).build(&mut controls);
        new_auto(ControlId::Gain, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
        new_list(ControlId::Doppler, &["Off", "Target", "Rain"]).build(&mut controls);
        SharedControls::new(
            "test".to_string(),
            tokio::sync::broadcast::Sender::new(1),
            &Cli::parse_from(["mayara"]),
            controls,
        )
    }

    /// The legend of a picture that marks moving targets.
    pub(super) fn doppler_legend() -> Legend {
        use crate::TargetMode;
        use crate::radar::default_legend;

        default_legend(&TargetMode::None, 1, false, 16)
    }

    /// A radar that marks moving targets, in its controls and its picture.
    pub(super) fn shared_with_doppler() -> (Shared, mpsc::Receiver<Vec<u8>>) {
        let (shared, echo_rx) = Shared::new(controls_with_doppler());
        shared.first().settle_doppler(&doppler_legend());
        (shared, echo_rx)
    }

    /// The two ranges learn what their pictures show one after the other,
    /// each from its own legend. What the one has not learnt yet must not
    /// take MotionScope from the other.
    #[test]
    fn each_range_knows_of_its_own_picture_whether_it_marks_moving_targets() {
        use crate::TargetMode;
        use crate::radar::default_legend;

        let (shared, _second, _echo_rx) = shared_with_two_ranges();
        let plain = default_legend(&TargetMode::None, 0, false, 16);

        shared.second().unwrap().settle_doppler(&plain);

        assert!(shared.first().has_doppler());
        assert!(!shared.second().unwrap().has_doppler());
    }

    /// The state of a radar with two ranges, both found, and the controls of
    /// its second range.
    pub(super) fn shared_with_two_ranges() -> (Shared, SharedControls, mpsc::Receiver<Vec<u8>>) {
        let (shared, echo_rx) = shared_with_doppler();
        let second = controls_with_doppler();
        shared.add_second(second.clone());
        shared.second().unwrap().settle_doppler(&doppler_legend());
        (shared, second, echo_rx)
    }

    /// Controls as a brand registers them: those in `manual` have no automatic
    /// mode, those in `automatic` do. `Power` comes with every radar, added by
    /// [`SharedControls::new`].
    pub(super) fn controls_with(manual: &[ControlId], automatic: &[ControlId]) -> SharedControls {
        use crate::radar::settings::{HAS_AUTO_NOT_ADJUSTABLE, new_auto, new_numeric};

        let mut controls = HashMap::new();
        for &id in manual {
            new_numeric(id, 0., 100_000.).build(&mut controls);
        }
        for &id in automatic {
            new_auto(id, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
        }
        SharedControls::new(
            "test".to_string(),
            tokio::sync::broadcast::Sender::new(1),
            &Cli::parse_from(["mayara"]),
            controls,
        )
    }

    /// Controls of a radar that switches rain filtering on and off apart from
    /// its level, as a Raymarine does.
    pub(super) fn controls_with_rain_switch() -> SharedControls {
        use crate::radar::settings::new_numeric;

        let mut controls = HashMap::new();
        new_numeric(ControlId::Rain, 0., 100.)
            .has_enabled()
            .build(&mut controls);
        SharedControls::new(
            "test".to_string(),
            tokio::sync::broadcast::Sender::new(1),
            &Cli::parse_from(["mayara"]),
            controls,
        )
    }

    #[test]
    fn range_falls_back_until_the_radar_reports_one() {
        let (shared, _echo_rx) = Shared::new(controls());
        assert_eq!(shared.first().range_m(), DEFAULT_RANGE_M);
    }

    #[test]
    fn reported_range_is_snapped_to_the_xhd_table() {
        let (shared, _echo_rx) = Shared::new(controls());
        shared.controls.set(&ControlId::Range, 5000., None).unwrap();
        assert_eq!(shared.first().range_m(), 5556);
    }

    #[test]
    fn the_range_the_plotter_asked_for_holds_until_the_radar_confirms() {
        let (shared, _echo_rx) = Shared::new(controls());
        shared.controls.set(&ControlId::Range, 3704., None).unwrap();

        shared.first().set_pending_range(11112);
        assert_eq!(
            shared.first().range_m(),
            11112,
            "the radar has not acted yet"
        );

        shared
            .controls
            .set(&ControlId::Range, 11112., None)
            .unwrap();
        assert_eq!(shared.first().range_m(), 11112);

        // Once confirmed, the radar is back in charge of what is reported.
        shared.controls.set(&ControlId::Range, 3704., None).unwrap();
        assert_eq!(shared.first().range_m(), 3704);
    }

    #[test]
    fn a_range_the_radar_never_takes_stops_being_reported() {
        let (shared, _echo_rx) = Shared::new(controls());
        shared.controls.set(&ControlId::Range, 3704., None).unwrap();

        shared.first().set_pending_range(11112);
        shared.pending_range.expire();
        assert_eq!(shared.first().range_m(), 3704);
    }

    #[test]
    fn packets_carry_message_id_length_and_value() {
        assert_eq!(packet_u8(0x0919, 1), vec![0x19, 0x09, 0, 0, 1, 0, 0, 0, 1]);
        assert_eq!(
            packet_u16(0x0925, 0x1234),
            vec![0x25, 0x09, 0, 0, 2, 0, 0, 0, 0x34, 0x12]
        );
        assert_eq!(
            packet_u32(0x091e, 3704),
            vec![0x1e, 0x09, 0, 0, 4, 0, 0, 0, 0x78, 0x0e, 0, 0]
        );
    }

    #[test]
    fn only_a_whole_packet_parses() {
        assert_eq!(parse(&packet_u8(0x0919, 1)), Some((0x0919, &[1u8][..])));
        assert_eq!(parse(&packet(0x0391, &[])), Some((0x0391, &[][..])));
        assert_eq!(parse(&[0x19, 0x09, 0, 0]), None, "no length");
        assert_eq!(parse(&[0x19, 0x09, 0, 0, 2, 0, 0, 0, 1]), None, "cut short");
    }

    /// A Furuno radar and the Garmin network share a NIC, and both addresses
    /// are in `172.16.0.0/12`: only the `172.16.x.x` one is Garmin's.
    #[test]
    fn the_garmin_address_is_chosen_not_another_in_the_slash_12() {
        let furuno = Ipv4Addr::new(172, 31, 254, 217);
        let garmin = Ipv4Addr::new(172, 16, 254, 217);
        let docker = Ipv4Addr::new(172, 17, 0, 1);
        let lan = Ipv4Addr::new(192, 168, 1, 10);

        let shared_nic = [vec![docker], vec![furuno, garmin]];
        assert_eq!(choose_addr(&shared_nic, furuno), Some(garmin));

        let own_nic = [vec![lan], vec![furuno], vec![garmin]];
        assert_eq!(choose_addr(&own_nic, furuno), Some(garmin));

        assert_eq!(choose_addr(&[vec![docker], vec![furuno]], furuno), None);
    }

    /// The radar's own NIC wins when two have a Garmin address.
    #[test]
    fn the_radars_own_interface_is_preferred() {
        let radar = Ipv4Addr::new(192, 168, 1, 10);
        let near = Ipv4Addr::new(172, 16, 3, 1);
        let far = Ipv4Addr::new(172, 16, 9, 9);
        assert_eq!(
            choose_addr(&[vec![far], vec![radar, near]], radar),
            Some(near)
        );
    }
}
