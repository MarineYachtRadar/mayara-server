//! Showing a radar on another brand's chartplotter (`--emulate`).
//!
//! mayara poses as a radar of the plotter's brand: it announces itself the
//! way that brand's radars do, sends the picture of one of the radars it has
//! found in that brand's format, and turns what the plotter's radar controls
//! send into control changes on the real radar.
//!
//! This module holds what every brand shares: choosing the radar to show,
//! knowing whether a plotter is listening, mapping samples and pacing spokes.
//! Each brand's module below adds only its own wire format.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_atomic::AtomicU64;
use tokio::net::UdpSocket;
use tokio_graceful_shutdown::{
    NestedSubsystem, SubsystemBuilder, SubsystemFinishedFuture, SubsystemHandle,
};

use crate::radar::settings::{ControlId, ControlValue, SharedControls};
use crate::radar::{Power, RadarError, RadarInfo, SharedRadars};
use crate::{Brand, network};

#[cfg(feature = "furuno")]
mod furuno;
#[cfg(feature = "garmin")]
mod garmin_xhd;
#[cfg(feature = "navico")]
mod navico;
#[cfg(feature = "raymarine")]
mod raymarine;
mod samples;
mod stream;

/// The chartplotter brands mayara can pose as a radar for.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmulateBrand {
    /// A Garmin GMR xHD on the Garmin Marine Network
    Garmin,
    /// A Navico HALO, for Simrad, B&G and Lowrance plotters
    Navico,
    /// A Raymarine Quantum, for Axiom plotters
    Raymarine,
    /// A Furuno DRS4DL+, for TimeZero and NavNet displays
    Furuno,
}

impl EmulateBrand {
    /// The brand of the radar posed as. A radar of that brand needs no
    /// emulation: its own plotters show it already.
    fn brand(self) -> Brand {
        match self {
            Self::Garmin => Brand::Garmin,
            Self::Navico => Brand::Navico,
            Self::Raymarine => Brand::Raymarine,
            Self::Furuno => Brand::Furuno,
        }
    }

    /// Whether the radar posed as has two ranges, so that both ranges of a
    /// dual range radar are shown and count as one radar.
    pub(crate) fn shows_both_ranges(self) -> bool {
        matches!(self, Self::Furuno | Self::Garmin | Self::Navico)
    }
}

/// What a radar with `key` is chosen by and what `named` asks for.
///
/// Where both ranges of a dual range radar are shown, they are one choice:
/// the antenna, which is `key` without what tells the two ranges apart.
/// Naming either range, or the antenna, asks for it.
fn choice_keys<'a>(
    both_ranges: bool,
    key: &'a str,
    antenna: &'a str,
    named: Option<&'a str>,
) -> (&'a str, Option<&'a str>) {
    if !both_ranges || key == antenna {
        return (key, named);
    }
    let named = named.map(|named| {
        let names_a_range = named
            .strip_prefix(antenna)
            .is_some_and(|range| DUAL_RANGES.contains(&range));
        if names_a_range { antenna } else { named }
    });
    (antenna, named)
}

/// What to do with a range of the radar to show.
#[derive(Debug, PartialEq)]
enum Step {
    /// Start the emulation with it.
    Launch,
    /// Hand it to the emulation that runs.
    Join,
    /// Keep it until the emulation runs.
    Wait,
}

/// What to do with a range that is `second_range` of its radar or not, as
/// the radar is `chosen_now` or was chosen before, while its emulation is
/// `running` or not and its `other_waits` or not.
///
/// The emulation is always started with the first range, so a brand's
/// emulation can count on having that one: the second range waits for it
/// when it is found first.
fn step(second_range: bool, chosen_now: bool, running: bool, other_waits: bool) -> Step {
    match (chosen_now, running) {
        (true, _) if second_range => Step::Wait,
        (true, _) => Step::Launch,
        (false, true) => Step::Join,
        (false, false) if !second_range && other_waits => Step::Launch,
        (false, false) => Step::Wait,
    }
}

/// What the two ranges of a dual range radar end their key with.
const DUAL_RANGES: [&str; 2] = ["A", "B"];

/// How long after its last packet a plotter still counts as listening.
/// Plotters ask or announce something every few seconds; this spans several
/// of those, so one lost packet does not stop the picture.
const PLOTTER_TIMEOUT: Duration = Duration::from_secs(20);

/// Whether a chartplotter is listening to the emulated radar.
///
/// The picture is sent only while one is. That keeps mayara's auto standby
/// honest: a radar nobody looks at, on any display, still stands down.
#[derive(Default)]
pub(crate) struct PlotterWatch {
    last_heard: Mutex<Option<Instant>>,
}

impl PlotterWatch {
    /// A packet from a plotter arrived.
    pub(crate) fn heard(&self) {
        *self.last_heard.lock().unwrap() = Some(Instant::now());
    }

    pub(crate) fn is_listening(&self) -> bool {
        self.listening_at(Instant::now())
    }

    fn listening_at(&self, now: Instant) -> bool {
        self.last_heard
            .lock()
            .unwrap()
            .is_some_and(|heard| now.saturating_duration_since(heard) < PLOTTER_TIMEOUT)
    }
}

/// How long the range the plotter asked for overrides the range the radar
/// reports. Long enough for a radar to act on the command and report back,
/// short enough that a command the radar ignored does not stick.
const RANGE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the first range is looked at while it is on its way to
/// transmit or standby, and for how long.
const FIRST_RANGE_POLL: Duration = Duration::from_millis(500);
const FIRST_RANGE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a radar gets to take its second range to standby with its first.
const SECOND_RANGE_FOLLOWS: Duration = Duration::from_secs(2);
/// How long the ranges are watched once the first is seen to transmit. A
/// standby just before may still have to show in what the radar reports.
const TRANSMIT_SETTLES: Duration = Duration::from_secs(5);

/// Has the second range of a radar follow its first into transmit or
/// standby, after the first was asked to go there.
///
/// Radars differ. One ignores a transmit for its second range while it is
/// still starting up for the first, so the second is asked once the first
/// transmits. On one the first range takes the second to standby with it,
/// and a standby of the second alone switches the first back on; on another
/// each range has its own. So the second is stood down only if it is found
/// still transmitting a moment after the first stopped.
///
/// Following takes a while, and the plotter may ask for the opposite
/// meanwhile. Only the latest request is followed: the radar may not have
/// reported yet that it acted on it, so its state alone does not tell.
#[derive(Default)]
pub(crate) struct SecondRangeFollows {
    /// Counts the requests, so one that was overtaken knows.
    latest: Arc<AtomicU64>,
    /// Whether the latest request was to transmit.
    to_transmit: AtomicBool,
}

impl SecondRangeFollows {
    /// The second range is not to follow into transmit after all. A standby
    /// it is to follow into stands.
    fn forget_transmit(&self) {
        if self.to_transmit.load(Ordering::Relaxed) {
            self.latest.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Have `second` follow `first` to `power`, into transmit only while it
    /// is `wanted`.
    fn follow(
        &self,
        first: SharedControls,
        second: SharedControls,
        power: Power,
        wanted: impl Fn() -> bool + Send + 'static,
        reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
    ) {
        self.to_transmit
            .store(power == Power::Transmit, Ordering::Relaxed);
        let latest = self.latest.clone();
        let request = latest.fetch_add(1, Ordering::Relaxed) + 1;
        let overtaken = move || latest.load(Ordering::Relaxed) != request;
        tokio::spawn(async move {
            let ask_second = || {
                let control = ControlValue::new(ControlId::Power, (power as u32).into());
                if let Err(e) = second.process_plotter_request(control, reply_tx.clone()) {
                    log::warn!("{power:?} of the second range cannot be forwarded: {e}");
                }
            };
            let deadline = tokio::time::Instant::now() + FIRST_RANGE_TIMEOUT;
            // Since when the first range is seen to transmit, and whether the
            // second was asked to in that time.
            let mut transmits_since = None;
            let mut asked = false;
            loop {
                let now = tokio::time::Instant::now();
                if overtaken() {
                    return;
                }
                if first.get_status() != Some(power) {
                    if now >= deadline {
                        return;
                    }
                    transmits_since = None;
                    asked = false;
                } else if power == Power::Transmit {
                    if !asked && wanted() && second.get_status() != Some(Power::Transmit) {
                        ask_second();
                        asked = true;
                    }
                    if now - *transmits_since.get_or_insert(now) >= TRANSMIT_SETTLES {
                        return;
                    }
                } else {
                    break;
                }
                tokio::time::sleep(FIRST_RANGE_POLL).await;
            }
            tokio::time::sleep(SECOND_RANGE_FOLLOWS).await;
            if !overtaken()
                && first.get_status() == Some(Power::Standby)
                && second.get_status() == Some(Power::Transmit)
            {
                ask_second();
            }
        });
    }
}

/// The range the plotter last asked for, reported back to it until the radar
/// acts on it.
///
/// Without this the reports would keep announcing the old range for as long
/// as the radar needs to act on the command, and the plotter would snap its
/// range ring back to where it was.
#[derive(Default)]
pub(crate) struct PendingRange {
    state: Mutex<PendingState>,
}

#[derive(Default)]
struct PendingState {
    /// What the plotter asked for, and until when that is reported.
    wanted: Option<Wanted>,
    /// What the radar last reported.
    radar_range: Option<u32>,
}

struct Wanted {
    range_m: u32,
    /// What the radar reported when the plotter asked.
    radar_range: Option<u32>,
    until: Instant,
}

impl PendingRange {
    /// The plotter asked for `range_m`.
    pub(crate) fn set(&self, range_m: u32) {
        let mut state = self.state.lock().unwrap();
        state.wanted = Some(Wanted {
            range_m,
            radar_range: state.radar_range,
            until: Instant::now() + RANGE_CONFIRM_TIMEOUT,
        });
    }

    /// The range to report, given what the radar reports now.
    ///
    /// A radar takes the range it has that is nearest to the one asked for,
    /// so any change of its range since the plotter asked is its answer, not
    /// only a change to the range asked for.
    pub(crate) fn resolve(&self, radar_range: Option<u32>) -> Option<u32> {
        let mut state = self.state.lock().unwrap();
        state.radar_range = radar_range;
        if let Some(wanted) = &state.wanted {
            // Without a range from before the request there is no change
            // to see, only the range asked for itself.
            let changed = wanted.radar_range.is_some() && radar_range != wanted.radar_range;
            let acted = radar_range == Some(wanted.range_m) || changed;
            if acted || Instant::now() >= wanted.until {
                state.wanted = None;
            } else {
                return Some(wanted.range_m);
            }
        }
        radar_range
    }

    /// The radar refused the range: report its own again.
    pub(crate) fn clear(&self) {
        self.state.lock().unwrap().wanted = None;
    }

    #[cfg(test)]
    pub(crate) fn expire(&self) {
        if let Some(wanted) = self.state.lock().unwrap().wanted.as_mut() {
            wanted.until = Instant::now();
        }
    }
}

/// The channel the answer to a plotter's range request comes on. Each request
/// has one of its own: an answer does not say which request it is to, so
/// this is how a refusal is known to be of the range being reported.
pub(crate) type Replies = tokio::sync::mpsc::Receiver<ControlValue>;

/// The next reply on `replies`, or never while there is no such channel.
pub(crate) async fn next_reply(replies: &mut Option<Replies>) -> Option<ControlValue> {
    match replies {
        Some(replies) => replies.recv().await,
        None => std::future::pending().await,
    }
}

/// Wait for the answer on `replies` from now on. The request before it may
/// still be answered, and the radar's receiver takes a reply nobody is there
/// for as mayara shutting down, so that channel is listened to until the
/// radar is done with it. What it says only goes to `log`: it is not about
/// the range the plotter is being told now.
pub(crate) fn supersede(
    range_reply: &mut Option<Replies>,
    replies: Replies,
    log: fn(&ControlValue),
) {
    if let Some(mut superseded) = range_reply.replace(replies) {
        tokio::spawn(async move {
            while let Some(reply) = superseded.recv().await {
                log(&reply);
            }
        });
    }
}

/// Create a socket the emulated radar sends one of its multicast streams from.
///
/// The socket binds the well-known port it also sends to: a plotter may
/// identify the stream by its source port, and a Garmin one ignores traffic
/// from an ephemeral port. The outgoing interface is pinned rather than left
/// to the routing table, which would send the traffic out of the default
/// route on a host whose plotter network is not the one it reaches the world
/// by. The TTL keeps the traffic on this segment.
///
/// Multicast loopback is left on, so a display on the same host, such as an
/// OpenCPN with radar_pi, sees the emulated radar just as one across the
/// network does.
pub(crate) fn multicast_send(dest: &SocketAddr, local_addr: Ipv4Addr) -> io::Result<UdpSocket> {
    let SocketAddr::V4(dest) = dest else {
        unreachable!("radar multicast addresses are IPv4");
    };
    let socket = network::create_connected_send(dest, &local_addr)?;
    let options = socket2::SockRef::from(&socket);
    options.set_multicast_if_v4(&local_addr)?;
    options.set_multicast_ttl_v4(1)?;
    Ok(socket)
}

/// What to do with a radar that was just found.
#[derive(Debug, PartialEq)]
enum Verdict {
    /// Show this radar on the plotter.
    Show,
    /// Not the radar to show: another was named, or this one is shown already.
    Pass,
    /// More than one radar and none was named: show none of these.
    Ambiguous(Vec<String>),
}

/// Chooses the one radar the plotter gets to see.
///
/// A plotter brand's network has room for one emulated radar: its multicast
/// groups and ports are fixed. With a single radar the choice is obvious.
/// With several, picking whichever was found first would differ from one
/// start to the next, so the user has to name one.
#[derive(Default)]
struct Selection {
    found: Vec<String>,
    shown: Option<String>,
    /// Counts the times a radar was chosen. A radar found again has the same
    /// key but new controls, and this tells the two apart.
    choice: u64,
}

impl Selection {
    fn offer(&mut self, key: &str, named: Option<&str>) -> Verdict {
        if let Some(named) = named {
            if named != key || self.shown.is_some() {
                return Verdict::Pass;
            }
            return self.choose(key);
        }

        if !self.found.iter().any(|k| k == key) {
            self.found.push(key.to_string());
        }
        if self.found.len() > 1 {
            self.shown = None;
            return Verdict::Ambiguous(self.found.clone());
        }
        if self.shown.is_some() {
            return Verdict::Pass;
        }
        self.choose(key)
    }

    fn choose(&mut self, key: &str) -> Verdict {
        self.shown = Some(key.to_string());
        self.choice += 1;
        Verdict::Show
    }

    /// Whether the radar chosen as number `choice` is still the one to show.
    fn is_choice(&self, choice: u64) -> bool {
        self.shown.is_some() && self.choice == choice
    }

    /// The radar is gone. Returns whether it was the one shown.
    fn forget(&mut self, key: &str) -> bool {
        self.found.retain(|k| k != key);
        let was_shown = self.shown.as_deref() == Some(key);
        if was_shown {
            self.shown = None;
        }
        was_shown
    }
}

/// How a running emulation is handed the second range of its radar.
pub(crate) type MoreRanges = tokio::sync::mpsc::UnboundedSender<RadarInfo>;

/// A running emulation: its tasks and the address it sends from.
struct Running {
    tasks: NestedSubsystem,
    source: Ipv4Addr,
    /// The ranges it shows, by their radar key.
    ranges: Vec<String>,
    /// Takes the other range of a dual range radar, where both are shown.
    more_ranges: Option<MoreRanges>,
}

impl Running {
    fn new(tasks: NestedSubsystem, source: Ipv4Addr) -> Self {
        Self {
            tasks,
            source,
            ranges: Vec::new(),
            more_ranges: None,
        }
    }

    /// Show `info` as well: the other range of the radar being shown.
    fn join(&mut self, info: &RadarInfo) {
        let key = info.key();
        if self.ranges.contains(&key) {
            return;
        }
        if let Some(more_ranges) = &self.more_ranges
            && more_ranges.send(info.clone()).is_ok()
        {
            self.ranges.push(key);
        }
    }
}

#[derive(Default)]
struct State {
    selection: Selection,
    running: Option<Running>,
    /// Emulations told to stop that may still hold their sockets. They stay
    /// here until they have ended, so every replacement finds them.
    retired: Vec<NestedSubsystem>,
    /// The other range of the radar to show, found while its emulation was
    /// not running yet.
    waiting: Option<RadarInfo>,
}

impl State {
    /// Stop the running emulation, if any.
    fn retire(&mut self) -> bool {
        let Some(running) = self.running.take() else {
            return false;
        };
        running.tasks.initiate_shutdown();
        self.retired.push(running.tasks);
        true
    }

    /// One future for each retired emulation that has not ended yet and so
    /// may still hold its sockets: the ports are fixed, and not every system
    /// lets a second socket bind one that is still open.
    fn winding_down(&mut self) -> Vec<SubsystemFinishedFuture> {
        self.retired.retain(|tasks| !tasks.is_finished());
        self.retired.iter().map(NestedSubsystem::finished).collect()
    }

    fn launch(
        &mut self,
        brand: EmulateBrand,
        info: &RadarInfo,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) {
        self.running = spawn(brand, info, radars, subsys);
        let waiting = self.waiting.take();
        match &mut self.running {
            Some(running) => {
                running.ranges.push(info.key());
                if let Some(other) =
                    waiting.filter(|other| other.antenna_key() == info.antenna_key())
                {
                    running.join(&other);
                }
            }
            // Not shown after all, so it is tried again when the radar
            // is next found rather than passed over as already shown.
            None => self.selection.shown = None,
        }
    }

    /// A range that waits for its emulation is of a radar that is gone: a
    /// radar found again comes with new controls.
    fn forget_waiting(&mut self, antenna: &str) {
        if self
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.antenna_key() == antenna)
        {
            self.waiting = None;
        }
    }

    /// `info` is the other range of the radar being shown: show it too.
    fn join(&mut self, info: &RadarInfo) {
        if let Some(running) = &mut self.running {
            running.join(info);
        }
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Whether `addr` is the address this mayara's emulated radar sends from. See
/// `locator::is_own_emulated_radar`, the only caller.
pub(crate) fn is_emulated_source(addr: &Ipv4Addr) -> bool {
    STATE
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|state| state.running.as_ref())
        .is_some_and(|running| running.source == *addr)
}

/// Show `info` on the plotter if `--emulate` asks for it and it is the radar
/// to show. Called for every radar as it is found.
pub(crate) fn start(info: &RadarInfo, radars: &SharedRadars, subsys: &SubsystemHandle) {
    let Some(brand) = info.emulate else {
        return;
    };
    let key = info.key();
    if info.brand == brand.brand() {
        log::info!("{key}: not emulated, a {brand:?} chartplotter shows it as it is");
        return;
    }

    let mut state = STATE.lock().unwrap();
    let state = state.get_or_insert_with(State::default);
    let (chosen_by, named) = choice_keys(
        brand.shows_both_ranges(),
        &key,
        info.antenna_key(),
        info.emulate_radar.as_deref(),
    );
    let verdict = state.selection.offer(chosen_by, named);
    let chosen_now = verdict == Verdict::Show;
    let is_range_of_shown = chosen_by != key && state.selection.shown.as_deref() == Some(chosen_by);
    match verdict {
        Verdict::Pass if !is_range_of_shown => {}
        Verdict::Pass | Verdict::Show => {
            let second_range =
                brand.shows_both_ranges() && info.dual.as_deref() == Some(DUAL_RANGES[1]);
            let step = step(
                second_range,
                chosen_now,
                state.running.is_some(),
                state.waiting.is_some(),
            );
            match step {
                Step::Join => state.join(info),
                Step::Wait => state.waiting = Some(info.clone()),
                Step::Launch if state.winding_down().is_empty() => {
                    state.launch(brand, info, radars, subsys);
                }
                Step::Launch => {
                    let choice = state.selection.choice;
                    restart(brand, info.clone(), radars.clone(), choice, subsys);
                }
            }
        }
        Verdict::Ambiguous(found) => {
            state.retire();
            log::error!(
                "--emulate: found several radars ({}), showing none of them; \
                 say which with --emulate-radar <id>",
                found.join(", ")
            );
        }
    }
}

/// Show `info`, chosen as number `choice`, once the retired emulations have
/// ended, unless it stopped being the radar to show while they did. That
/// includes the same radar found again: `info` then holds controls nothing
/// listens to any more.
fn restart(
    brand: EmulateBrand,
    info: RadarInfo,
    radars: SharedRadars,
    choice: u64,
    subsys: &SubsystemHandle,
) {
    let key = info.key();
    subsys.start(SubsystemBuilder::new(
        format!("{key}/Emulate"),
        async move |s: &mut SubsystemHandle| {
            loop {
                let winding_down = {
                    let mut state = STATE.lock().unwrap();
                    let Some(state) = state.as_mut() else {
                        break;
                    };
                    let winding_down = state.winding_down();
                    if winding_down.is_empty() {
                        if state.selection.is_choice(choice) && state.running.is_none() {
                            state.launch(brand, &info, &radars, s);
                        }
                        break;
                    }
                    winding_down
                };
                for ended in winding_down {
                    ended.await;
                }
            }
            // The emulation runs under this task, so it stays for as long.
            s.on_shutdown_requested().await;
            Ok::<(), RadarError>(())
        },
    ));
}

/// `key` is no longer a radar mayara knows. Its emulation stops with it, so
/// the radar starts a fresh one, on its new controls, when it is found again.
///
/// `antenna` is what its ranges share of their key: where both ranges of a
/// dual range radar are shown, the two are chosen as one by that.
pub(crate) fn forget(key: &str, antenna: &str) {
    let mut state = STATE.lock().unwrap();
    let Some(state) = state.as_mut() else {
        return;
    };
    let was_shown = state.selection.forget(key) | state.selection.forget(antenna);
    state.forget_waiting(antenna);
    if was_shown && state.retire() {
        log::info!("{key}: gone, no longer shown to chartplotters");
    }
}

fn spawn(
    brand: EmulateBrand,
    info: &RadarInfo,
    radars: &SharedRadars,
    subsys: &SubsystemHandle,
) -> Option<Running> {
    match brand {
        #[cfg(feature = "garmin")]
        EmulateBrand::Garmin => {
            garmin_xhd::spawn(info, radars, subsys).map(|(running, more_ranges)| Running {
                more_ranges,
                ..running
            })
        }
        #[cfg(not(feature = "garmin"))]
        EmulateBrand::Garmin => {
            let _ = (info, radars, subsys);
            log::error!("--emulate garmin: this build has no Garmin support");
            None
        }
        #[cfg(feature = "navico")]
        EmulateBrand::Navico => {
            navico::spawn(info, radars, subsys).map(|(running, more_ranges)| Running {
                more_ranges,
                ..running
            })
        }
        #[cfg(not(feature = "navico"))]
        EmulateBrand::Navico => {
            let _ = (info, radars, subsys);
            log::error!("--emulate navico: this build has no Navico support");
            None
        }
        #[cfg(feature = "raymarine")]
        EmulateBrand::Raymarine => raymarine::spawn(info, radars, subsys),
        #[cfg(not(feature = "raymarine"))]
        EmulateBrand::Raymarine => {
            let _ = (info, radars, subsys);
            log::error!("--emulate raymarine: this build has no Raymarine support");
            None
        }
        #[cfg(feature = "furuno")]
        EmulateBrand::Furuno => {
            furuno::spawn(info, radars, subsys).map(|(running, more_ranges)| Running {
                more_ranges,
                ..running
            })
        }
        #[cfg(not(feature = "furuno"))]
        EmulateBrand::Furuno => {
            let _ = (info, radars, subsys);
            log::error!("--emulate furuno: this build has no Furuno support");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A replacement emulation binds the ports the old one had, so it must
    /// not start while the old one is still winding down.
    #[tokio::test]
    async fn a_retired_emulation_is_waited_for() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio_graceful_shutdown::Toplevel;

        const WIND_DOWN: Duration = Duration::from_millis(50);

        Toplevel::new(async |subsys: &mut SubsystemHandle| {
            let ended = Arc::new(AtomicBool::new(false));
            let flag = ended.clone();
            let tasks = subsys.start(SubsystemBuilder::new(
                "old",
                async move |s: &mut SubsystemHandle| {
                    s.on_shutdown_requested().await;
                    tokio::time::sleep(WIND_DOWN).await;
                    flag.store(true, Ordering::Relaxed);
                    Ok::<(), RadarError>(())
                },
            ));
            let mut state = State {
                running: Some(Running::new(tasks, Ipv4Addr::LOCALHOST)),
                ..State::default()
            };

            assert!(state.retire());
            assert!(!ended.load(Ordering::Relaxed));
            // Asking does not lift the wait: a radar that goes and comes back
            // meanwhile is a second replacement, and it has to wait as well.
            assert_eq!(state.winding_down().len(), 1);
            for old in state.winding_down() {
                old.await;
            }
            assert!(ended.load(Ordering::Relaxed));
            assert!(state.winding_down().is_empty());

            subsys.request_shutdown();
        })
        .handle_shutdown_requests(Duration::from_secs(1))
        .await
        .unwrap();
    }

    /// A range found before its emulation runs is kept for it. Once its
    /// radar is gone, an emulation started for that radar found again must
    /// not take it: its controls are the old radar's.
    #[test]
    fn a_waiting_range_goes_with_its_radar() {
        use crate::radar::SharedRadars;
        use crate::radar::tests::test_helpers::radar_info;

        let radars = SharedRadars::new();
        let range_b = radar_info(&radars, "0001", Some("B"));
        let antenna = range_b.antenna_key().to_string();
        let mut state = State {
            waiting: Some(range_b),
            ..State::default()
        };

        state.forget_waiting("another");
        assert!(state.waiting.is_some());

        state.forget_waiting(&antenna);
        assert!(state.waiting.is_none());
    }

    /// A restart waiting for the old emulation holds the radar as it was
    /// found then. Found again meanwhile, only the newer one may start.
    #[test]
    fn a_radar_found_again_is_another_choice() {
        let mut selection = Selection::default();
        assert_eq!(selection.offer("nav1", None), Verdict::Show);
        let first = selection.choice;
        assert!(selection.is_choice(first));

        assert!(selection.forget("nav1"));
        assert!(!selection.is_choice(first), "none is shown");

        assert_eq!(selection.offer("nav1", None), Verdict::Show);
        assert!(!selection.is_choice(first));
        assert!(selection.is_choice(selection.choice));
    }

    #[test]
    fn a_single_radar_is_shown_without_being_named() {
        let mut selection = Selection::default();
        assert_eq!(selection.offer("nav1", None), Verdict::Show);
    }

    #[test]
    fn the_two_ranges_of_a_radar_are_one_choice_where_both_are_shown() {
        let mut selection = Selection::default();
        let (range_a, _) = choice_keys(true, "fur1A", "fur1", None);
        let (range_b, _) = choice_keys(true, "fur1B", "fur1", None);
        assert_eq!((range_a, range_b), ("fur1", "fur1"));

        assert_eq!(selection.offer(range_a, None), Verdict::Show);
        assert_eq!(selection.offer(range_b, None), Verdict::Pass);
        assert_eq!(selection.shown.as_deref(), Some("fur1"));
    }

    /// A brand's emulation is built around the first range, whichever of
    /// the two the radar's own brand reports first.
    #[test]
    fn the_first_range_starts_the_emulation_and_the_second_joins_it() {
        let (first, second) = (false, true);
        let (chosen_now, chosen_before) = (true, false);
        let (running, not_running) = (true, false);
        let (other_waits, none_waits) = (true, false);

        // Found in order.
        assert_eq!(
            step(first, chosen_now, not_running, none_waits),
            Step::Launch
        );
        assert_eq!(step(second, chosen_before, running, none_waits), Step::Join);

        // The second range found first waits for the first.
        assert_eq!(
            step(second, chosen_now, not_running, none_waits),
            Step::Wait
        );
        assert_eq!(
            step(first, chosen_before, not_running, other_waits),
            Step::Launch
        );

        // While an earlier emulation winds down the first range is not
        // running yet, and the second waits for it.
        assert_eq!(
            step(second, chosen_before, not_running, none_waits),
            Step::Wait
        );
    }

    #[test]
    fn the_two_ranges_of_a_radar_are_two_radars_where_one_is_shown() {
        assert_eq!(choice_keys(false, "fur1A", "fur1", None), ("fur1A", None));
        assert_eq!(
            choice_keys(false, "fur1B", "fur1", Some("fur1B")),
            ("fur1B", Some("fur1B"))
        );
    }

    #[test]
    fn naming_either_range_or_the_antenna_asks_for_the_radar() {
        for named in ["fur1A", "fur1B", "fur1"] {
            assert_eq!(
                choice_keys(true, "fur1A", "fur1", Some(named)),
                ("fur1", Some("fur1")),
                "{named}"
            );
        }
        // Another radar's name stays what it is.
        assert_eq!(
            choice_keys(true, "fur1A", "fur1", Some("fur12A")),
            ("fur1", Some("fur12A"))
        );
        // A radar with one range is its own antenna.
        assert_eq!(
            choice_keys(true, "ray2", "ray2", Some("ray2")),
            ("ray2", Some("ray2"))
        );
    }

    #[test]
    fn several_radars_and_no_name_shows_none() {
        let mut selection = Selection::default();
        assert_eq!(selection.offer("nav1", None), Verdict::Show);
        assert_eq!(
            selection.offer("fur2", None),
            Verdict::Ambiguous(vec!["nav1".to_string(), "fur2".to_string()])
        );
        // A third does not bring the first back.
        assert!(matches!(
            selection.offer("ray3", None),
            Verdict::Ambiguous(_)
        ));
    }

    #[test]
    fn the_named_radar_is_shown_whenever_it_is_found() {
        let mut selection = Selection::default();
        assert_eq!(selection.offer("nav1", Some("fur2")), Verdict::Pass);
        assert_eq!(selection.offer("fur2", Some("fur2")), Verdict::Show);
        assert_eq!(selection.offer("ray3", Some("fur2")), Verdict::Pass);
    }

    #[test]
    fn a_radar_that_went_away_is_shown_again_when_it_comes_back() {
        let mut selection = Selection::default();
        assert_eq!(selection.offer("nav1", None), Verdict::Show);
        assert_eq!(selection.offer("nav1", None), Verdict::Pass);

        assert!(selection.forget("nav1"));
        assert_eq!(selection.offer("nav1", None), Verdict::Show);

        let mut named = Selection::default();
        assert_eq!(named.offer("fur2", Some("fur2")), Verdict::Show);
        assert!(!named.forget("nav1"), "not the radar shown");
        assert_eq!(named.offer("fur2", Some("fur2")), Verdict::Pass);
        assert!(named.forget("fur2"));
        assert_eq!(named.offer("fur2", Some("fur2")), Verdict::Show);
    }

    #[test]
    fn a_radar_whose_emulation_did_not_start_is_tried_again() {
        let mut selection = Selection::default();
        assert_eq!(selection.offer("nav1", None), Verdict::Show);
        selection.shown = None;
        assert_eq!(selection.offer("nav1", None), Verdict::Show);
        // It still counts as a radar found: a second one is a choice to make.
        selection.shown = None;
        assert!(matches!(
            selection.offer("fur2", None),
            Verdict::Ambiguous(_)
        ));
    }

    #[test]
    fn the_range_the_plotter_asked_for_holds_until_the_radar_confirms() {
        let pending = PendingRange::default();
        assert_eq!(pending.resolve(Some(3704)), Some(3704));

        pending.set(11112);
        assert_eq!(pending.resolve(Some(3704)), Some(11112), "not acted on yet");
        assert_eq!(pending.resolve(Some(11112)), Some(11112));

        // Once confirmed, the radar is back in charge of what is reported.
        assert_eq!(pending.resolve(Some(3704)), Some(3704));
    }

    /// A radar set to metric ranges answers a request for 6 NM with 12 km.
    /// Holding out for the range asked for kept the plotter on 11112 m for
    /// five seconds while the spokes already covered 12 km.
    #[test]
    fn the_radars_nearest_range_is_its_answer() {
        let pending = PendingRange::default();
        assert_eq!(pending.resolve(Some(4000)), Some(4000));

        pending.set(11112);
        assert_eq!(pending.resolve(Some(4000)), Some(11112), "not acted on yet");
        assert_eq!(pending.resolve(Some(12000)), Some(12000));
    }

    /// A radar whose nearest range is the one it already has reports nothing
    /// new, which looks the same as a radar that has not acted yet: only the
    /// timeout ends that.
    #[test]
    fn a_range_the_radar_never_takes_stops_being_reported() {
        let pending = PendingRange::default();
        pending.resolve(Some(3704));
        pending.set(3800);
        assert_eq!(pending.resolve(Some(3704)), Some(3800));
        pending.expire();
        assert_eq!(pending.resolve(Some(3704)), Some(3704));
    }

    #[test]
    fn a_plotter_counts_as_listening_for_a_while_after_its_last_packet() {
        let watch = PlotterWatch::default();
        assert!(!watch.is_listening(), "nothing heard yet");

        watch.heard();
        let now = Instant::now();
        assert!(watch.listening_at(now));
        assert!(watch.listening_at(now + PLOTTER_TIMEOUT / 2));
        assert!(!watch.listening_at(now + PLOTTER_TIMEOUT * 2));
    }
}
