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

use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio_graceful_shutdown::{
    NestedSubsystem, SubsystemBuilder, SubsystemFinishedFuture, SubsystemHandle,
};

use crate::Brand;
use crate::radar::{RadarError, RadarInfo, SharedRadars};

#[cfg(feature = "garmin")]
mod garmin_xhd;
#[cfg(feature = "garmin")]
mod samples;
#[cfg(feature = "garmin")]
mod stream;

/// The chartplotter brands mayara can pose as a radar for.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmulateBrand {
    /// A Garmin GMR xHD on the Garmin Marine Network
    Garmin,
}

impl EmulateBrand {
    /// The brand of the radar posed as. A radar of that brand needs no
    /// emulation: its own plotters show it already.
    fn brand(self) -> Brand {
        match self {
            Self::Garmin => Brand::Garmin,
        }
    }
}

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

/// A running emulation: its tasks and the address it sends from.
struct Running {
    tasks: NestedSubsystem,
    source: Ipv4Addr,
}

#[derive(Default)]
struct State {
    selection: Selection,
    running: Option<Running>,
    /// Emulations told to stop that may still hold their sockets. They stay
    /// here until they have ended, so every replacement finds them.
    retired: Vec<NestedSubsystem>,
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
        if self.running.is_none() {
            // Not shown after all, so it is tried again when the radar
            // is next found rather than passed over as already shown.
            self.selection.shown = None;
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
    match state.selection.offer(&key, info.emulate_radar.as_deref()) {
        Verdict::Pass => {}
        Verdict::Show => {
            if state.winding_down().is_empty() {
                state.launch(brand, info, radars, subsys);
            } else {
                let choice = state.selection.choice;
                restart(brand, info.clone(), radars.clone(), choice, subsys);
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
pub(crate) fn forget(key: &str) {
    let mut state = STATE.lock().unwrap();
    let Some(state) = state.as_mut() else {
        return;
    };
    if state.selection.forget(key) && state.retire() {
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
        EmulateBrand::Garmin => garmin_xhd::spawn(info, radars, subsys),
        #[cfg(not(feature = "garmin"))]
        EmulateBrand::Garmin => {
            let _ = (info, radars, subsys);
            log::error!("--emulate garmin: this build has no Garmin support");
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
                running: Some(Running {
                    tasks,
                    source: Ipv4Addr::LOCALHOST,
                }),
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
