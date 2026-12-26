//! Posing as a Navico Broadband 3G.
//!
//! Emulates a Broadband 3G radar so a Simrad, B&G or Lowrance chartplotter
//! can display the picture of any radar mayara supports. A 3G is the plainest
//! Navico radar a current plotter knows: one range, no Doppler. The plotter
//! finds the emulated radar the way it finds a real one, and its range, gain,
//! sea, rain and transmit controls are translated into mayara control changes
//! on the source radar.
//!
//! Four tasks run concurrently, on the multicast groups a real 3G uses:
//!
//! | Task      | Direction | Endpoint          | Contents                       |
//! |-----------|-----------|-------------------|--------------------------------|
//! | `beacon`  | in/out    | `236.6.7.5:6878`  | answers `0xB101` with `0xB201` |
//! | `report`  | out       | `236.6.7.9:6679`  | state reports `0xC4xx`         |
//! | spokes    | out       | `236.6.7.8:6678`  | frames of 32 spokes            |
//! | `command` | in        | `236.6.7.10:6680` | control changes from plotter   |

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;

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

/// The multicast groups of scanner A of a 3G or 4G, as its beacon lists them.
const SPOKE_ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(236, 6, 7, 8), 6678);
const REPORT_ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(236, 6, 7, 9), 6679);
const COMMAND_ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(236, 6, 7, 10), 6680);

/// Percent, as mayara holds gain, sea and rain, against the byte a Navico
/// radar reports and takes them as.
const WIRE_PER_PERCENT: f64 = 2.55;

fn percent_to_wire(percent: f64) -> u8 {
    (percent * WIRE_PER_PERCENT).round().clamp(0.0, 255.0) as u8
}

fn wire_to_percent(wire: u8) -> f64 {
    (wire as f64 / WIRE_PER_PERCENT).round()
}

/// State the outgoing tasks share with the command listener.
struct Shared {
    controls: SharedControls,
    /// Fed by everything a plotter sends the emulated radar.
    plotter: Arc<PlotterWatch>,
    pending_range: PendingRange,
    /// Wakes the report task, so a plotter sees its command confirmed at
    /// once and not at the next periodic report.
    report_now: Notify,
}

impl Shared {
    fn new(controls: SharedControls) -> Self {
        Self {
            controls,
            plotter: Arc::default(),
            pending_range: PendingRange::default(),
            report_now: Notify::new(),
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

    /// Range to report to the plotter, in meters. A Navico radar takes any
    /// range, so unlike on other brands there is no table to snap to.
    fn range_m(&self) -> Option<u32> {
        // A radar that has not reported a range yet leaves the control at
        // zero, which is not a range.
        let radar_range = self
            .control(ControlId::Range)
            .filter(|&meters| meters > 0.0)
            .map(|meters| meters as u32);
        self.pending_range.resolve(radar_range)
    }
}

/// Local address to pose as the radar from: on the interface given with
/// `--interface`, or else the one the source radar is on.
///
/// A Navico network has no address range of its own, and a plotter talks to
/// its radar by multicast only, so any address on the right interface will do.
fn local_addr(info: &RadarInfo) -> Option<Ipv4Addr> {
    if let Some(interface) = &info.interface {
        let networks = network::interface_networks(interface);
        return networks
            .iter()
            .map(|(own, _mask)| *own)
            .find(|own| *own == info.nic_addr)
            .or_else(|| networks.first().map(|(own, _mask)| *own));
    }
    (!info.nic_addr.is_loopback()).then_some(info.nic_addr)
}

/// Start posing as a Broadband 3G that shows `info`.
pub(super) fn spawn(
    info: &RadarInfo,
    radars: &SharedRadars,
    subsys: &SubsystemHandle,
) -> Option<Running> {
    let key = info.key();

    let Some(local_addr) = local_addr(info) else {
        log::error!(
            "{key}: --emulate navico: no network to reach the chartplotter on; \
             name its interface with --interface"
        );
        return None;
    };
    // Every socket is opened before anything is announced: a radar the
    // plotter can command but that cannot report back, or the reverse, is
    // worse than none.
    let sockets = multicast_send(&SocketAddr::V4(SPOKE_ADDRESS), local_addr).and_then(|spokes| {
        Ok((
            spokes,
            multicast_send(&SocketAddr::V4(REPORT_ADDRESS), local_addr)?,
            command::listen(local_addr)?,
            beacon::open(local_addr)?,
        ))
    });
    let (spoke_socket, report_socket, command_socket, beacon_sockets) = match sockets {
        Ok(sockets) => sockets,
        Err(e) => {
            log::error!("{key}: --emulate navico: cannot open its sockets on {local_addr}: {e}");
            return None;
        }
    };

    log::info!("{key}: shown to Navico chartplotters as a Broadband 3G on {local_addr}");

    let shared = Arc::new(Shared::new(info.controls.clone()));
    let encoder = spokes::Encoder::new(info.picture_spokes(), &info.get_legend());
    let radars = radars.clone();

    let tasks = subsys.start(SubsystemBuilder::new(
        format!("{key}/Navico3G"),
        async move |s: &mut SubsystemHandle| {
            s.start(SubsystemBuilder::new(
                "Beacon",
                async move |s: &mut SubsystemHandle| {
                    beacon::run(local_addr, beacon_sockets, s).await
                },
            ));

            let report_shared = shared.clone();
            s.start(SubsystemBuilder::new(
                "Report",
                async move |s: &mut SubsystemHandle| {
                    report::run(report_socket, report_shared, s).await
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

    pub(super) fn controls() -> SharedControls {
        use crate::radar::settings::{HAS_AUTO_NOT_ADJUSTABLE, new_auto, new_numeric};

        let mut controls = HashMap::new();
        new_numeric(ControlId::Range, 0., 100_000.).build(&mut controls);
        new_numeric(ControlId::WarmupTime, 0., 255.).build(&mut controls);
        for id in [ControlId::Gain, ControlId::Sea, ControlId::Rain] {
            new_auto(id, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
        }
        SharedControls::new(
            "test".to_string(),
            tokio::sync::broadcast::Sender::new(1),
            &Cli::parse_from(["mayara"]),
            controls,
        )
    }

    #[test]
    fn percent_and_wire_values_convert_both_ways() {
        assert_eq!(percent_to_wire(0.), 0);
        assert_eq!(percent_to_wire(100.), 255);
        assert_eq!(percent_to_wire(50.), 127);
        assert_eq!(wire_to_percent(255), 100.);
        assert_eq!(wire_to_percent(127), 50.);
    }

    #[test]
    fn no_range_is_reported_until_the_radar_has_one() {
        let shared = Shared::new(controls());
        assert_eq!(shared.range_m(), None);

        shared.controls.set(&ControlId::Range, 5000., None).unwrap();
        assert_eq!(shared.range_m(), Some(5000));
    }
}
