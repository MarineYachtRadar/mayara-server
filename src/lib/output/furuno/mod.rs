//! Posing as a Furuno DRS radome.
//!
//! Emulates a DRS radome so TimeZero and a Furuno NavNet display can show the
//! picture of any radar mayara supports. A display offers Target Analyzer and
//! a second range by the model of the radar, and the two come together: a
//! radar that has neither is shown as a DRS4DL+, the plainest radar that
//! software knows, and one that has either as a DRS4D-NXT. The display finds
//! the emulated radar the way it finds a real one, and its range, gain, sea,
//! rain, transmit and Target Analyzer controls are translated into mayara
//! control changes on the source radar.
//!
//! Unlike the other brands a Furuno display works its radar over TCP:
//!
//! | Task      | Direction | Endpoint                 | Contents                  |
//! |-----------|-----------|--------------------------|---------------------------|
//! | `beacon`  | in/out    | `172.31.255.255:10010`   | name and model of radar   |
//! | `login`   | in        | own address, TCP `10010` | says where commands go    |
//! | `command` | in/out    | own address, TCP `10100` | `$S`/`$R` in, `$N` out    |
//! | spokes    | out       | `239.255.0.2:10024`      | frames of several spokes  |

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle};

use crate::brand::furuno::protocol::{
    WIRE_UNIT_NM, meters_to_wire_index_for_unit, wire_index_to_meters_for_unit,
};
use crate::network;
use crate::output::{
    MoreRanges, PendingRange, PlotterWatch, Running, SecondRangeFollows, multicast_send, stream,
};
use crate::radar::settings::{ControlId, SharedControls};
use crate::radar::{Power, RadarError, RadarInfo, SharedRadars};

mod beacon;
mod command;
mod spokes;

/// The network Furuno equipment numbers itself on, `172.31.0.0/16`.
const NAVNET: Ipv4Addr = Ipv4Addr::new(172, 31, 0, 0);
const NAVNET_MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 0, 0);

/// A range as a Furuno names it: a place in the range table of a unit.
#[derive(Clone, Copy, Debug, PartialEq)]
struct WireRange {
    index: i32,
    unit: i32,
}

impl WireRange {
    fn meters(self) -> Option<u32> {
        wire_index_to_meters_for_unit(self.index, self.unit).map(|meters| meters as u32)
    }
}

/// The radome the emulated radar says it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Model {
    Drs4dl,
    Drs4dNxt,
}

impl Model {
    /// The radome for what `info` says the radar can do: a display offers
    /// Target Analyzer and the second range on an NXT, and neither on a
    /// DRS4DL+.
    fn for_radar(info: &RadarInfo) -> Self {
        if info.dual.is_some() || info.get_legend().doppler_approaching.is_some() {
            Self::Drs4dNxt
        } else {
            Self::Drs4dl
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Drs4dl => "DRS4DL+",
            Self::Drs4dNxt => "DRS4D-NXT",
        }
    }
}

/// What a Furuno calls the two ranges of a dual range radar, in every line
/// and frame that is about one of them.
const FIRST_RANGE: u8 = 0;
const SECOND_RANGE: u8 = 1;

/// One range of the emulated radar: the controls of that range of the source
/// radar, and what the display was last told of its range.
struct Range {
    id: u8,
    controls: SharedControls,
    pending_range: PendingRange,
    /// The unit the display last named a range in; ranges are reported back
    /// in it.
    range_unit: AtomicI32,
}

impl Range {
    fn new(id: u8, controls: SharedControls) -> Self {
        Self {
            id,
            controls,
            pending_range: PendingRange::default(),
            range_unit: AtomicI32::new(WIRE_UNIT_NM),
        }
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

    /// Whether the source radar can mark moving targets, which a Furuno
    /// display offers as Target Analyzer.
    fn has_doppler(&self) -> bool {
        self.controls.contains_key(&ControlId::Doppler)
    }

    /// Whether the source radar marks moving targets right now. A radar with
    /// several Doppler modes has it on in any of them.
    fn doppler_on(&self) -> bool {
        self.control(ControlId::Doppler)
            .is_some_and(|mode| mode > 0.0)
    }

    fn transmits(&self) -> bool {
        self.control(ControlId::Power) == Some(Power::Transmit as u32 as f64)
    }

    /// The range to show on the display. `None` until the source radar has
    /// reported a range.
    fn range(&self) -> Option<WireRange> {
        // A radar that has not reported a range yet leaves the control at
        // zero, which is not a range.
        let radar_range = self
            .control(ControlId::Range)
            .filter(|&meters| meters > 0.0)
            .map(|meters| meters as u32);
        let meters = self.pending_range.resolve(radar_range)?;
        let unit = self.range_unit.load(Ordering::Relaxed);
        Some(WireRange {
            index: meters_to_wire_index_for_unit(meters as i32, unit),
            unit,
        })
    }
}

/// State the outgoing tasks share with the command connections.
struct Shared {
    first: Range,
    /// The second range of a dual range radar, once it is found.
    second: OnceLock<Range>,
    /// A display asked for the second range. A Furuno radar has no switch
    /// for it: it sends the second range from the moment a display sets its
    /// range.
    second_shown: AtomicBool,
    /// Takes the second range to transmit and standby with the first.
    second_follows: SecondRangeFollows,
    /// Whether the radar is shown as an NXT. It can change: a radar is found
    /// before it has said what it can do.
    nxt: AtomicBool,
    /// Fed by every display that holds a command connection.
    plotter: Arc<PlotterWatch>,
}

impl Shared {
    fn new(controls: SharedControls, model: Model) -> Self {
        Self {
            first: Range::new(FIRST_RANGE, controls),
            second: OnceLock::new(),
            second_shown: AtomicBool::new(false),
            second_follows: SecondRangeFollows::default(),
            nxt: AtomicBool::new(model == Model::Drs4dNxt),
            plotter: Arc::default(),
        }
    }

    fn model(&self) -> Model {
        match self.nxt.load(Ordering::Relaxed) {
            true => Model::Drs4dNxt,
            false => Model::Drs4dl,
        }
    }

    /// Take `model` as the radome to pose as, and say so when it changed.
    ///
    /// A radar is shown from the moment it is found, and some say only later
    /// that they have Doppler (a Raymarine Quantum). A display reads the
    /// model when it connects, so one that was there before sees the change
    /// when it connects again.
    fn settle_model(&self, key: &str, model: Model) {
        let was = self.model();
        self.nxt.store(model == Model::Drs4dNxt, Ordering::Relaxed);
        if was != model {
            log::info!(
                "{key}: shown to Furuno displays as a {} now, not a {}",
                model.name(),
                was.name()
            );
        }
    }

    /// The second range of the source radar was found.
    fn add_second(&self, controls: SharedControls) {
        let _ = self.second.set(Range::new(SECOND_RANGE, controls));
    }

    /// The range a Furuno calls `id`, if the radar has it.
    fn range(&self, id: u8) -> Option<&Range> {
        match id {
            FIRST_RANGE => Some(&self.first),
            SECOND_RANGE => self.second.get(),
            _ => None,
        }
    }

    /// The second range, while a display shows it.
    fn second_shown(&self) -> Option<&Range> {
        self.second
            .get()
            .filter(|_| self.second_shown.load(Ordering::Relaxed))
    }
}

/// Local address to pose as the radar from: the one this host has on the
/// Furuno network, on the interface given with `--interface` when there is
/// one. A display connects to the radar's address, so one it has no route to
/// will not do.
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
        .filter(|ip| network::match_ipv4(ip, &NAVNET, &NAVNET_MASK))
        .min()
}

/// Start posing as a DRS radome that shows `info`. Also returns where the
/// second range of a dual range radar is to be sent when it is found.
pub(super) fn spawn(
    info: &RadarInfo,
    radars: &SharedRadars,
    subsys: &SubsystemHandle,
) -> Option<(Running, Option<MoreRanges>)> {
    let key = info.key();

    let Some(local_addr) = local_addr(info.interface.as_deref()) else {
        log::error!(
            "{key}: --emulate furuno: no address on the Furuno network; give the \
             interface the display is on one in 172.31.x.x, netmask 255.255.0.0"
        );
        return None;
    };
    // Every socket is opened before anything is announced: a radar the
    // display finds and cannot log in to is worse than none.
    let sockets = multicast_send(&spokes::ADDRESS.into(), local_addr).and_then(|spokes| {
        Ok((
            spokes,
            beacon::open(local_addr)?,
            command::listen(local_addr)?,
        ))
    });
    let (spoke_socket, beacon_sockets, listeners) = match sockets {
        Ok(sockets) => sockets,
        Err(e) => {
            log::error!("{key}: --emulate furuno: cannot open its sockets on {local_addr}: {e}");
            return None;
        }
    };

    let model = Model::for_radar(info);
    log::info!(
        "{key}: shown to Furuno displays as a {} on {local_addr}",
        model.name()
    );

    let shared = Arc::new(Shared::new(info.controls.clone(), model));
    let encoder = spokes::Encoder::new(
        FIRST_RANGE,
        info.picture_spokes(),
        &info.get_legend(),
        shared.clone(),
    );
    let radars = radars.clone();
    let spoke_socket = Arc::new(spoke_socket);
    let dual_range = info.dual.is_some();
    let (more_ranges, mut second_range) = tokio::sync::mpsc::unbounded_channel::<RadarInfo>();

    let tasks = subsys.start(SubsystemBuilder::new(
        format!("{key}/DRS"),
        async move |s: &mut SubsystemHandle| {
            let beacon_shared = shared.clone();
            let beacon_radars = radars.clone();
            let beacon_key = key.clone();
            s.start(SubsystemBuilder::new(
                "Beacon",
                async move |s: &mut SubsystemHandle| {
                    let source = (beacon_radars, beacon_key);
                    beacon::run(local_addr, beacon_sockets, beacon_shared, source, s).await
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
                    command::run(listeners, command_shared, s).await
                },
            ));

            // The second range of a radar that has two: it is commanded over
            // the same connections, and sends its picture next to the first.
            loop {
                tokio::select! {
                    biased;
                    _ = s.on_shutdown_requested() => break,
                    Some(second) = second_range.recv() => {
                        shared.add_second(second.controls.clone());
                        let encoder = spokes::Encoder::new(
                            SECOND_RANGE,
                            second.picture_spokes(),
                            &second.get_legend(),
                            shared.clone(),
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

    /// Controls of a radar that offers everything the emulation translates
    /// but Doppler.
    pub(super) fn controls() -> SharedControls {
        shared_controls(false)
    }

    /// The same for a radar that marks moving targets.
    pub(super) fn controls_with_doppler() -> SharedControls {
        shared_controls(true)
    }

    /// A DRS4D-NXT shown for a radar with two ranges, and the controls of
    /// its second.
    pub(super) fn nxt_with_two_ranges() -> (Arc<Shared>, SharedControls) {
        let shared = Arc::new(Shared::new(controls_with_doppler(), Model::Drs4dNxt));
        let second = controls_with_doppler();
        shared.add_second(second.clone());
        (shared, second)
    }

    fn shared_controls(doppler: bool) -> SharedControls {
        use crate::radar::settings::{HAS_AUTO_NOT_ADJUSTABLE, new_auto, new_list, new_numeric};

        let mut controls = HashMap::new();
        new_numeric(ControlId::Range, 0., 200_000.).build(&mut controls);
        for id in [ControlId::Gain, ControlId::Sea] {
            new_auto(id, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
        }
        new_numeric(ControlId::Rain, 0., 100.).build(&mut controls);
        if doppler {
            new_list(ControlId::Doppler, &["Off", "Normal", "Approaching"]).build(&mut controls);
        }
        SharedControls::new(
            "test".to_string(),
            tokio::sync::broadcast::Sender::new(1),
            &Cli::parse_from(["mayara"]),
            controls,
        )
    }

    pub(super) fn hex(s: &str) -> Vec<u8> {
        let digits: Vec<u8> = s.bytes().filter(u8::is_ascii_hexdigit).collect();
        digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    /// A radar with one range, or with two when `dual` names this one.
    fn radar(dual: Option<&str>) -> RadarInfo {
        use std::net::SocketAddrV4;

        const ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 10000);
        let args = Cli::parse_from(["mayara"]);
        RadarInfo::new(
            &SharedRadars::new(),
            &args,
            crate::Brand::Navico,
            Some("TEST0001"),
            None,
            dual,
            16,
            2048,
            1024,
            ADDR,
            *ADDR.ip(),
            ADDR,
            ADDR,
            ADDR,
            |_, _| controls(),
            false,
            false,
        )
    }

    #[test]
    fn a_radar_with_doppler_or_two_ranges_is_shown_as_an_nxt() {
        for (dual, doppler, model) in [
            (None, false, Model::Drs4dl),
            (None, true, Model::Drs4dNxt),
            (Some("A"), false, Model::Drs4dNxt),
            (Some("A"), true, Model::Drs4dNxt),
        ] {
            let mut info = radar(dual);
            info.set_doppler(doppler);
            assert_eq!(Model::for_radar(&info), model, "{dual:?} {doppler}");
        }
    }

    /// Some radars say only after they are found that they have Doppler.
    #[test]
    fn a_radar_found_to_have_doppler_later_becomes_an_nxt() {
        let mut info = radar(None);
        let shared = Shared::new(controls(), Model::for_radar(&info));
        assert_eq!(shared.model(), Model::Drs4dl);

        info.set_doppler(true);
        shared.settle_model("test", Model::for_radar(&info));
        assert_eq!(shared.model(), Model::Drs4dNxt);
    }

    #[test]
    fn a_named_interface_limits_where_the_address_is_looked_for() {
        assert_eq!(local_addr(Some("no such interface")), None);
    }

    #[test]
    fn no_range_is_reported_until_the_radar_has_one() {
        let shared = Shared::new(controls(), Model::Drs4dl);
        assert_eq!(shared.first.range(), None);

        shared
            .first
            .controls
            .set(&ControlId::Range, 1389., None)
            .unwrap();
        let range = shared.first.range().unwrap();
        assert_eq!((range.index, range.unit), (3, WIRE_UNIT_NM));
        assert_eq!(range.meters(), Some(1389));
    }

    #[test]
    fn the_address_on_the_furuno_network_is_posed_from() {
        let addresses = [Ipv4Addr::new(172, 16, 1, 2), Ipv4Addr::new(172, 31, 3, 150)];
        assert_eq!(choose_addr(addresses), Some(Ipv4Addr::new(172, 31, 3, 150)));
        assert_eq!(choose_addr([Ipv4Addr::new(10, 0, 0, 1)]), None);
    }
}
