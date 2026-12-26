//! Posing as a Furuno DRS4DL+.
//!
//! Emulates a DRS4DL+ radome so TimeZero and a Furuno NavNet display can show
//! the picture of any radar mayara supports. A DRS4DL+ is the plainest radar
//! that software knows: one range, no Target Analyzer. The display finds the
//! emulated radar the way it finds a real one, and its range, gain, sea, rain
//! and transmit controls are translated into mayara control changes on the
//! source radar.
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
use std::sync::atomic::{AtomicI32, Ordering};

use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle};

use crate::brand::furuno::protocol::{
    WIRE_UNIT_NM, meters_to_wire_index_for_unit, wire_index_to_meters_for_unit,
};
use crate::network;
use crate::output::{PendingRange, PlotterWatch, Running, multicast_send, stream};
use crate::radar::settings::{ControlId, SharedControls};
use crate::radar::{RadarError, RadarInfo, SharedRadars};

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

/// State the outgoing tasks share with the command connections.
struct Shared {
    controls: SharedControls,
    /// Fed by every display that holds a command connection.
    plotter: Arc<PlotterWatch>,
    pending_range: PendingRange,
    /// The unit the display last named a range in; ranges are reported back
    /// in it.
    range_unit: AtomicI32,
}

impl Shared {
    fn new(controls: SharedControls) -> Self {
        Self {
            controls,
            plotter: Arc::default(),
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

/// Start posing as a DRS4DL+ that shows `info`.
pub(super) fn spawn(
    info: &RadarInfo,
    radars: &SharedRadars,
    subsys: &SubsystemHandle,
) -> Option<Running> {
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

    log::info!("{key}: shown to Furuno displays as a DRS4DL+ on {local_addr}");

    let shared = Arc::new(Shared::new(info.controls.clone()));
    let encoder = spokes::Encoder::new(info.picture_spokes(), &info.get_legend(), shared.clone());
    let radars = radars.clone();

    let tasks = subsys.start(SubsystemBuilder::new(
        format!("{key}/DRS4DL"),
        async move |s: &mut SubsystemHandle| {
            s.start(SubsystemBuilder::new(
                "Beacon",
                async move |s: &mut SubsystemHandle| {
                    beacon::run(local_addr, beacon_sockets, s).await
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
                async move |s: &mut SubsystemHandle| command::run(listeners, shared, s).await,
            ));

            s.on_shutdown_requested().await;
            Ok::<(), RadarError>(())
        },
    ));

    Some(Running {
        tasks,
        source: local_addr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;
    use clap::Parser as _;
    use std::collections::HashMap;

    /// Controls of a radar that offers everything the emulation translates.
    pub(super) fn controls() -> SharedControls {
        use crate::radar::settings::{HAS_AUTO_NOT_ADJUSTABLE, new_auto, new_numeric};

        let mut controls = HashMap::new();
        new_numeric(ControlId::Range, 0., 200_000.).build(&mut controls);
        for id in [ControlId::Gain, ControlId::Sea] {
            new_auto(id, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
        }
        new_numeric(ControlId::Rain, 0., 100.).build(&mut controls);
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

    #[test]
    fn a_named_interface_limits_where_the_address_is_looked_for() {
        assert_eq!(local_addr(Some("no such interface")), None);
    }

    #[test]
    fn no_range_is_reported_until_the_radar_has_one() {
        let shared = Shared::new(controls());
        assert_eq!(shared.range(), None);

        shared.controls.set(&ControlId::Range, 1389., None).unwrap();
        let range = shared.range().unwrap();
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
