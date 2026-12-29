//! Posing as a Raymarine Quantum.
//!
//! Emulates a wired Quantum so a Raymarine Axiom can display the picture of
//! any radar mayara supports. A first-generation Quantum, the Q24C, is the
//! plainest radar a current Raymarine plotter knows: one range, no Doppler,
//! and a spoke to a packet. A radar that marks moving targets is shown as a
//! Quantum 2, the Q24D, which is the same radar with Doppler. The plotter
//! finds the emulated radar the way it finds a real one, and its range, gain,
//! sea, rain, Doppler and transmit controls are translated into mayara
//! control changes on the source radar.
//!
//! Four tasks run concurrently:
//!
//! | Task      | Direction | Endpoint            | Contents                     |
//! |-----------|-----------|---------------------|------------------------------|
//! | `beacon`  | out       | `224.0.0.1:5800`    | who and where the radar is   |
//! | `report`  | out       | `232.1.<n>.1:2574`  | features, attributes, status |
//! | spokes    | out       | `232.1.<n>.1:2574`  | one spoke a packet           |
//! | `command` | in        | own address, `2575` | control changes from plotter |
//!
//! `<n>` is the last number of the address mayara poses from, as on a real
//! Quantum.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::net::UdpSocket;
use tokio::sync::Notify;
use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle};

use crate::network;
use crate::output::{PendingRange, PlotterWatch, Running, multicast_send, stream};
use crate::radar::settings::{ControlId, SharedControls};
use crate::radar::{RadarError, RadarInfo, SharedRadars};

mod beacon;
mod command;
mod report;
mod spokes;

/// The network Raymarine plotters number themselves on, `198.18.0.0/21`.
const RAYNET: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 0);
const RAYNET_MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 248, 0);

const REPORT_PORT: u16 = 2574;
const COMMAND_PORT: u16 = 2575;

/// The ranges a Quantum offers, in thousandths of a nautical mile, as its
/// status report lists them. The plotter names a range by its place here.
const RANGES_MILLI_NM: [u32; 20] = [
    31, 63, 125, 250, 375, 500, 750, 1000, 1500, 2000, 3000, 4000, 6000, 8000, 12000, 16000, 24000,
    32000, 48000, 64000,
];
const METERS_PER_MILLI_NM: f64 = 1.852;

/// What a place in the range table stands for, in meters.
fn range_index_to_meters(index: u8) -> Option<u32> {
    RANGES_MILLI_NM
        .get(index as usize)
        .map(|&milli_nm| (milli_nm as f64 * METERS_PER_MILLI_NM).round() as u32)
}

/// The place in the range table nearest to `meters`.
fn range_index(meters: u32) -> u8 {
    let milli_nm = meters as f64 / METERS_PER_MILLI_NM;
    RANGES_MILLI_NM
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (**a as f64 - milli_nm)
                .abs()
                .total_cmp(&(**b as f64 - milli_nm).abs())
        })
        .map(|(index, _)| index as u8)
        .unwrap_or_default()
}

/// The Quantum the emulated radar says it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Model {
    Q24c,
    Q24d,
}

impl Model {
    /// The Quantum for what `info` says the radar can do: a plotter offers
    /// Doppler on a Q24D and not on a Q24C.
    fn for_radar(info: &RadarInfo) -> Self {
        if info.get_legend().doppler_approaching.is_some() {
            Self::Q24d
        } else {
            Self::Q24c
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Q24c => "Quantum",
            Self::Q24d => "Quantum 2 Doppler",
        }
    }
}

/// The serial number of the emulated radar, as Raymarine builds one: the
/// month and the last digit of the year it was made in, and a number counted
/// up from there. The number is taken from the address posed from, so two
/// computers on one network pose as two radars.
struct Serial {
    month: u32,
    year: u32,
    sequence: u32,
}

const SERIAL_MONTH: u32 = 1;
const SERIAL_YEAR: u32 = 0;
/// A serial number has four digits of sequence.
const SERIAL_SEQUENCES: u32 = 10_000;

impl Serial {
    fn new(local_addr: Ipv4Addr) -> Self {
        let [_, _, c, d] = local_addr.octets();
        Self {
            month: SERIAL_MONTH,
            year: SERIAL_YEAR,
            sequence: u16::from_be_bytes([c, d]) as u32 % SERIAL_SEQUENCES,
        }
    }

    /// The seven digits printed on a unit and sent in its attributes.
    fn digits(&self) -> String {
        format!("{:02}{}{:04}", self.month, self.year, self.sequence)
    }

    /// The serial number of a unit of product `product` as its beacons
    /// carry it, where it identifies the unit on the network. A plotter
    /// reads the model and the serial number back out of it, and lists no
    /// radar whose id is not a serial number.
    ///
    /// ```text
    ///   bit 31: set   30..22: product   21..8: sequence   7..4: month
    ///   3..0: year
    /// ```
    fn link_id(&self, product: u32) -> [u8; 4] {
        (1 << 31 | product << 22 | self.sequence << 8 | self.month << 4 | self.year).to_le_bytes()
    }
}

/// The multicast group a Quantum at `local_addr` reports and sends spokes on.
fn report_address(local_addr: Ipv4Addr) -> SocketAddrV4 {
    SocketAddrV4::new(
        Ipv4Addr::new(232, 1, local_addr.octets()[3], 1),
        REPORT_PORT,
    )
}

/// State the outgoing tasks share with the command listener.
struct Shared {
    controls: SharedControls,
    /// Whether the radar is shown as a Q24D, see [`Shared::settle_model`].
    q24d: AtomicBool,
    /// Fed by everything a plotter sends the emulated radar.
    plotter: Arc<PlotterWatch>,
    pending_range: PendingRange,
    /// Wakes the report task, so a plotter sees its command confirmed at
    /// once and not at the next periodic report.
    report_now: Notify,
}

impl Shared {
    fn new(controls: SharedControls, model: Model) -> Self {
        Self {
            controls,
            q24d: AtomicBool::new(model == Model::Q24d),
            plotter: Arc::default(),
            pending_range: PendingRange::default(),
            report_now: Notify::new(),
        }
    }

    fn model(&self) -> Model {
        if self.q24d.load(Ordering::Relaxed) {
            Model::Q24d
        } else {
            Model::Q24c
        }
    }

    /// Take the model the source radar turns out to be shown as. Some radars
    /// say only after they were found, once they report what they are, that
    /// they have Doppler. A plotter reads the model from the beacons and
    /// lists the radar anew when it changes.
    fn settle_model(&self, key: &str, model: Model) {
        let was = self.model();
        self.q24d.store(model == Model::Q24d, Ordering::Relaxed);
        if was != model {
            log::info!(
                "{key}: shown to Raymarine chartplotters as a {} now, not a {}",
                model.name(),
                was.name()
            );
        }
    }

    /// Whether the source radar marks moving targets right now.
    fn doppler_on(&self) -> bool {
        self.control(ControlId::Doppler)
            .is_some_and(|mode| mode >= 1.)
    }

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

    /// The range to show on the plotter, as a place in the range table.
    /// `None` until the source radar has reported a range.
    fn range_index(&self) -> Option<u8> {
        // A radar that has not reported a range yet leaves the control at
        // zero, which is not a range.
        let radar_range = self
            .control(ControlId::Range)
            .filter(|&meters| meters > 0.0)
            .map(|meters| meters as u32);
        self.pending_range.resolve(radar_range).map(range_index)
    }
}

/// Local address to pose as the radar from: the one this host has on the
/// plotters' network, on the interface given with `--interface` when there
/// is one. A plotter sends its commands straight to the radar's address, so
/// one it has no route to will not do.
fn local_addr(interface: Option<&str>) -> Option<Ipv4Addr> {
    match interface {
        Some(name) => choose_addr(
            network::interface_networks(name)
                .into_iter()
                .map(|(own, _mask)| own),
        ),
        None => choose_addr(network::host_ipv4_addresses()?),
    }
}

/// [`local_addr`], given the addresses of this host.
fn choose_addr(addresses: impl IntoIterator<Item = Ipv4Addr>) -> Option<Ipv4Addr> {
    addresses
        .into_iter()
        .filter(|ip| network::match_ipv4(ip, &RAYNET, &RAYNET_MASK))
        .min()
}

/// The socket reports and spokes leave from, twice: the two are sent by
/// separate tasks, and a Quantum sends both from the one port.
fn report_sockets(local_addr: Ipv4Addr) -> std::io::Result<(UdpSocket, UdpSocket)> {
    let socket = multicast_send(&SocketAddr::V4(report_address(local_addr)), local_addr)?;
    let socket = socket.into_std()?;
    Ok((
        UdpSocket::from_std(socket.try_clone()?)?,
        UdpSocket::from_std(socket)?,
    ))
}

/// Start posing as a Quantum that shows `info`.
pub(super) fn spawn(
    info: &RadarInfo,
    radars: &SharedRadars,
    subsys: &SubsystemHandle,
) -> Option<Running> {
    let key = info.key();

    let Some(local_addr) = local_addr(info.interface.as_deref()) else {
        log::error!(
            "{key}: --emulate raymarine: no address on the Raymarine network; give the \
             interface the chartplotter is on one from 198.18.0.2 to 198.18.0.19, \
             netmask 255.255.248.0"
        );
        return None;
    };
    // Every socket is opened before anything is announced: a radar the
    // plotter can command but that cannot report back, or the reverse, is
    // worse than none.
    let sockets = report_sockets(local_addr).and_then(|(report, spokes)| {
        Ok((
            report,
            spokes,
            command::listen(local_addr)?,
            beacon::open(local_addr)?,
        ))
    });
    let (report_socket, spoke_socket, command_socket, beacon_socket) = match sockets {
        Ok(sockets) => sockets,
        Err(e) => {
            log::error!("{key}: --emulate raymarine: cannot open its sockets on {local_addr}: {e}");
            return None;
        }
    };

    let model = Model::for_radar(info);
    log::info!(
        "{key}: shown to Raymarine chartplotters as a {} on {local_addr}",
        model.name()
    );

    let shared = Arc::new(Shared::new(info.controls.clone(), model));
    let encoder = spokes::Encoder::new(info.picture_spokes(), &info.get_legend(), shared.clone());
    let radars = radars.clone();

    let tasks = subsys.start(SubsystemBuilder::new(
        format!("{key}/Quantum"),
        async move |s: &mut SubsystemHandle| {
            let beacon_shared = shared.clone();
            let beacon_radars = (radars.clone(), key.clone());
            s.start(SubsystemBuilder::new(
                "Beacon",
                async move |s: &mut SubsystemHandle| {
                    beacon::run(local_addr, beacon_socket, beacon_shared, beacon_radars, s).await
                },
            ));

            let report_shared = shared.clone();
            s.start(SubsystemBuilder::new(
                "Report",
                async move |s: &mut SubsystemHandle| {
                    report::run(local_addr, report_socket, report_shared, s).await
                },
            ));

            let plotter = shared.plotter.clone();
            s.start(SubsystemBuilder::new(
                "Spokes",
                async move |s: &mut SubsystemHandle| {
                    stream::run(spoke_socket, key, radars, plotter, encoder, s).await
                },
            ));

            s.start(SubsystemBuilder::new(
                "Command",
                async move |s: &mut SubsystemHandle| command::run(command_socket, shared, s).await,
            ));

            s.on_shutdown_requested().await;
            Ok::<(), RadarError>(())
        },
    ));

    Some(Running::new(tasks, local_addr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;
    use clap::Parser as _;
    use std::collections::HashMap;

    fn shared_controls(
        controls: HashMap<ControlId, crate::radar::settings::Control>,
    ) -> SharedControls {
        SharedControls::new(
            "test".to_string(),
            tokio::sync::broadcast::Sender::new(1),
            &Cli::parse_from(["mayara"]),
            controls,
        )
    }

    /// Controls of a radar that offers everything the emulation translates,
    /// with rain as a level only, as a Navico has it.
    pub(super) fn controls() -> SharedControls {
        use crate::radar::settings::{HAS_AUTO_NOT_ADJUSTABLE, new_auto, new_numeric};

        let mut controls = HashMap::new();
        new_numeric(ControlId::Range, 0., 100_000.).build(&mut controls);
        for id in [ControlId::Gain, ControlId::Sea] {
            new_auto(id, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
        }
        new_numeric(ControlId::Rain, 0., 100.).build(&mut controls);
        shared_controls(controls)
    }

    /// The same for a radar that marks moving targets.
    pub(super) fn controls_with_doppler() -> SharedControls {
        use crate::radar::settings::{new_list, new_numeric};

        let mut controls = HashMap::new();
        new_numeric(ControlId::Range, 0., 100_000.).build(&mut controls);
        new_list(ControlId::Doppler, &["Off", "Normal", "Approaching"]).build(&mut controls);
        shared_controls(controls)
    }

    /// Controls of a radar that switches rain filtering on and off apart from
    /// its level, as a Quantum itself does.
    pub(super) fn controls_with_rain_switch() -> SharedControls {
        use crate::radar::settings::new_numeric;

        let mut controls = HashMap::new();
        new_numeric(ControlId::Rain, 0., 100.)
            .has_enabled()
            .build(&mut controls);
        shared_controls(controls)
    }

    pub(super) fn hex(s: &str) -> Vec<u8> {
        let digits: Vec<u8> = s.bytes().filter(u8::is_ascii_hexdigit).collect();
        digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn a_radar_whose_picture_marks_moving_targets_is_shown_as_a_q24d() {
        use crate::radar::SharedRadars;
        use crate::radar::tests::test_helpers::radar_info;

        let mut info = radar_info(&SharedRadars::new(), "0001", None);
        assert_eq!(Model::for_radar(&info), Model::Q24c);

        info.set_doppler(true);
        assert_eq!(Model::for_radar(&info), Model::Q24d);
    }

    #[test]
    fn a_range_is_named_by_its_place_in_the_quantum_table() {
        assert_eq!(range_index_to_meters(6), Some(1389));
        assert_eq!(range_index_to_meters(16), Some(44448));
        assert_eq!(range_index_to_meters(20), None);

        assert_eq!(range_index(1389), 6);
        // A metric 1500 m is nearer to 3/4 NM than to 1 NM.
        assert_eq!(range_index(1500), 6);
        assert_eq!(range_index(10), 0);
        assert_eq!(range_index(200_000), 19);
    }

    #[test]
    fn no_range_is_reported_until_the_radar_has_one() {
        let shared = Shared::new(controls(), Model::Q24c);
        assert_eq!(shared.range_index(), None);

        shared.controls.set(&ControlId::Range, 1852., None).unwrap();
        assert_eq!(shared.range_index(), Some(7));
    }

    #[test]
    fn the_address_on_the_raymarine_network_is_posed_from() {
        let addresses = [
            Ipv4Addr::new(192, 168, 1, 4),
            Ipv4Addr::new(198, 18, 0, 2),
            Ipv4Addr::new(198, 18, 8, 2),
        ];
        assert_eq!(choose_addr(addresses), Some(Ipv4Addr::new(198, 18, 0, 2)));
        assert_eq!(choose_addr([Ipv4Addr::new(10, 0, 0, 1)]), None);
    }

    #[test]
    fn a_named_interface_limits_where_the_address_is_looked_for() {
        assert_eq!(local_addr(Some("no such interface")), None);
    }

    #[test]
    fn a_serial_number_is_packed_as_a_real_quantums() {
        // The Q24C of `raymarine-quantum1.pcap.gz`: E70210 0370569.
        let real = Serial {
            month: 3,
            year: 7,
            sequence: 569,
        };
        assert_eq!(real.digits(), "0370569");
        assert_eq!(real.link_id(302), [0x37, 0x39, 0x82, 0xcb]);
        assert_eq!(real.link_id(303), [0x37, 0x39, 0xc2, 0xcb]);
    }

    #[test]
    fn the_serial_number_follows_the_address() {
        let serial = Serial::new(Ipv4Addr::new(198, 18, 0, 2));
        assert_eq!(serial.digits(), "0100002");
        assert_eq!(
            Serial::new(Ipv4Addr::new(198, 18, 7, 254)).digits(),
            "0102046"
        );
    }

    #[test]
    fn reports_go_to_the_group_named_after_the_address() {
        assert_eq!(
            report_address(Ipv4Addr::new(192, 168, 0, 155)),
            SocketAddrV4::new(Ipv4Addr::new(232, 1, 155, 1), 2574)
        );
    }
}
