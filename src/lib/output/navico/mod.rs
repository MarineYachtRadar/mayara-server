//! Posing as a Navico HALO.
//!
//! Emulates a HALO radar so a Simrad, B&G or Lowrance chartplotter can
//! display the picture of any radar mayara supports. Which HALO depends on
//! the radar shown: a HALO 20 for one without Doppler, and for one with
//! Doppler the smallest of the HALO 20+, HALO 24 and HALO 3000 that reaches
//! as far as it does. The plotter finds the emulated radar the way it finds
//! a real one, and its range, gain, sea, rain, Doppler and transmit controls
//! are translated into mayara control changes on the source radar.
//!
//! Four tasks run concurrently, on the multicast groups a real HALO uses:
//!
//! | Task      | Direction | Endpoint          | Contents                       |
//! |-----------|-----------|-------------------|--------------------------------|
//! | `beacon`  | in/out    | `236.6.7.5:6878`  | answers `0xB101` with `0xB201` |
//! | `report`  | out       | `236.6.7.9:6679`  | state reports `0xC4xx`         |
//! | spokes    | out       | `236.6.7.8:6678`  | frames of 32 spokes            |
//! | `command` | in        | `236.6.7.10:6680` | control changes from plotter   |

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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

/// The multicast groups of range A of a HALO 20+, as its beacon lists them.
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

const METERS_PER_NAUTICAL_MILE: u32 = 1852;

/// The HALO the emulated radar says it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Model {
    Halo20,
    Halo20Plus,
    Halo24,
    Halo3000,
}

impl Model {
    /// The HALO for a radar with or without Doppler that reaches `max_range_m`.
    ///
    /// A plotter offers Doppler by model, and of the HALOs only the HALO 20
    /// has none. The others differ in how far they reach, so the smallest
    /// that reaches as far as the radar is taken: the plotter then offers no
    /// range the radar lacks, as far as a HALO's own limit allows.
    fn choose(doppler: bool, max_range_m: Option<u32>) -> Self {
        if !doppler {
            return Self::Halo20;
        }
        let reaches = |model: Self| {
            max_range_m
                .is_none_or(|meters| meters <= model.max_range_nm() * METERS_PER_NAUTICAL_MILE)
        };
        [Self::Halo20Plus, Self::Halo24]
            .into_iter()
            .find(|model| reaches(*model))
            .unwrap_or(Self::Halo3000)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Halo20 => "HALO 20",
            Self::Halo20Plus => "HALO 20+",
            Self::Halo24 => "HALO 24",
            Self::Halo3000 => "HALO 3000",
        }
    }

    /// The scanner type in `0xC403`, by which a plotter knows the model.
    fn scanner_type(self) -> u32 {
        match self {
            Self::Halo20 => 17,
            Self::Halo20Plus => 18,
            Self::Halo24 => 16,
            Self::Halo3000 => 20,
        }
    }

    fn max_range_nm(self) -> u32 {
        match self {
            Self::Halo20 => 24,
            Self::Halo20Plus => 36,
            Self::Halo24 => 48,
            Self::Halo3000 => 96,
        }
    }

    fn has_doppler(self) -> bool {
        self != Self::Halo20
    }

    const ALL: [Self; 4] = [Self::Halo20, Self::Halo20Plus, Self::Halo24, Self::Halo3000];

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|model| *model == self)
            .expect("every model is listed")
    }

    /// The HALO for what `info` says the radar can do.
    fn for_radar(info: &RadarInfo) -> Self {
        let max_range_m = info
            .ranges
            .all
            .iter()
            .map(|range| range.distance() as u32)
            .max();
        Self::choose(info.get_legend().doppler_approaching.is_some(), max_range_m)
    }
}

/// State the outgoing tasks share with the command listener.
struct Shared {
    controls: SharedControls,
    /// Which HALO the radar is shown as, as a place in [`Model::ALL`]. It
    /// can change: a radar is found before it has said what it can do.
    model: AtomicUsize,
    /// Fed by everything a plotter sends the emulated radar.
    plotter: Arc<PlotterWatch>,
    pending_range: PendingRange,
    /// The plotter asked for approaching targets only. Few radars can do
    /// that themselves, so the receding ones are taken out here.
    approaching_only: AtomicBool,
    /// Wakes the report task, so a plotter sees its command confirmed at
    /// once and not at the next periodic report.
    report_now: Notify,
}

/// How the emulated radar marks moving targets, as a HALO reports it in
/// `0xC408` and takes it in `0xC123`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Doppler {
    Off = 0,
    Both = 1,
    Approaching = 2,
}

impl Shared {
    fn new(controls: SharedControls, model: Model) -> Self {
        Self {
            controls,
            model: AtomicUsize::new(model.index()),
            plotter: Arc::default(),
            pending_range: PendingRange::default(),
            approaching_only: AtomicBool::new(false),
            report_now: Notify::new(),
        }
    }

    fn model(&self) -> Model {
        Model::ALL[self.model.load(Ordering::Relaxed)]
    }

    /// Show the radar `key` as `model`, the HALO that fits what it says it
    /// can do now.
    ///
    /// A radar is shown from the moment it is found, and some say only later
    /// that they have Doppler (a Raymarine Quantum) or how far they reach.
    fn settle_model(&self, key: &str, model: Model) {
        let was = Model::ALL[self.model.swap(model.index(), Ordering::Relaxed)];
        if was != model {
            log::info!(
                "{key}: shown to Navico chartplotters as a {} now, not a {}",
                model.name(),
                was.name()
            );
        }
    }

    /// What moving targets the picture marks now.
    fn doppler(&self) -> Doppler {
        let on = self.model().has_doppler()
            && self
                .control(ControlId::Doppler)
                .is_some_and(|mode| mode > 0.);
        match (on, self.approaching_only.load(Ordering::Relaxed)) {
            (false, _) => Doppler::Off,
            (true, false) => Doppler::Both,
            (true, true) => Doppler::Approaching,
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

/// Start posing as a HALO that shows `info`.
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

    let model = Model::for_radar(info);
    log::info!(
        "{key}: shown to Navico chartplotters as a {} on {local_addr}",
        model.name()
    );

    let shared = Arc::new(Shared::new(info.controls.clone(), model));
    let encoder = spokes::Encoder::new(info.picture_spokes(), &info.get_legend(), shared.clone());
    let radars = radars.clone();

    let tasks = subsys.start(SubsystemBuilder::new(
        format!("{key}/NavicoHalo"),
        async move |s: &mut SubsystemHandle| {
            s.start(SubsystemBuilder::new(
                "Beacon",
                async move |s: &mut SubsystemHandle| {
                    beacon::run(local_addr, beacon_sockets, s).await
                },
            ));

            let report_shared = shared.clone();
            let report_radars = radars.clone();
            let report_key = key.clone();
            s.start(SubsystemBuilder::new(
                "Report",
                async move |s: &mut SubsystemHandle| {
                    report::run(report_socket, report_shared, report_radars, report_key, s).await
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
        use crate::radar::settings::{HAS_AUTO_NOT_ADJUSTABLE, new_auto, new_list, new_numeric};

        let mut controls = HashMap::new();
        new_numeric(ControlId::Range, 0., 100_000.).build(&mut controls);
        new_numeric(ControlId::WarmupTime, 0., 255.).build(&mut controls);
        for id in [ControlId::Gain, ControlId::Sea, ControlId::Rain] {
            new_auto(id, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).build(&mut controls);
        }
        new_list(ControlId::Doppler, &["Off", "On"]).build(&mut controls);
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
    fn a_radar_without_doppler_is_a_halo_20_however_far_it_reaches() {
        assert_eq!(Model::choose(false, None), Model::Halo20);
        assert_eq!(Model::choose(false, Some(96 * 1852)), Model::Halo20);
    }

    #[test]
    fn a_radar_with_doppler_is_the_smallest_halo_that_reaches_as_far() {
        let choose = |nm: u32| Model::choose(true, Some(nm * METERS_PER_NAUTICAL_MILE));
        assert_eq!(choose(24), Model::Halo20Plus);
        assert_eq!(choose(36), Model::Halo20Plus);
        assert_eq!(choose(48), Model::Halo24);
        assert_eq!(choose(72), Model::Halo3000);
        assert_eq!(choose(120), Model::Halo3000);
        assert_eq!(Model::choose(true, None), Model::Halo20Plus);
    }

    /// A Raymarine Quantum is found, and shown, before it has said that it
    /// has Doppler.
    #[test]
    fn a_radar_that_says_later_what_it_can_do_becomes_another_halo() {
        let shared = Shared::new(controls(), Model::Halo20);
        shared.controls.set(&ControlId::Doppler, 1., None).unwrap();
        assert_eq!(shared.doppler(), Doppler::Off, "a HALO 20 has none");

        shared.settle_model("ray1", Model::Halo24);
        assert_eq!(shared.model(), Model::Halo24);
        assert_eq!(shared.doppler(), Doppler::Both);
    }

    #[test]
    fn moving_targets_are_marked_when_the_radar_marks_them() {
        let shared = Shared::new(controls(), Model::Halo20Plus);
        assert_eq!(shared.doppler(), Doppler::Off);

        shared.controls.set(&ControlId::Doppler, 1., None).unwrap();
        assert_eq!(shared.doppler(), Doppler::Both);
        shared.approaching_only.store(true, Ordering::Relaxed);
        assert_eq!(shared.doppler(), Doppler::Approaching);

        let plain = Shared::new(shared.controls.clone(), Model::Halo20);
        assert_eq!(plain.doppler(), Doppler::Off);
    }

    #[test]
    fn no_range_is_reported_until_the_radar_has_one() {
        let shared = Shared::new(controls(), Model::Halo20Plus);
        assert_eq!(shared.range_m(), None);

        shared.controls.set(&ControlId::Range, 5000., None).unwrap();
        assert_eq!(shared.range_m(), Some(5000));
    }
}
