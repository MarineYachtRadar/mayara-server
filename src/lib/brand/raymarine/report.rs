use anyhow::{Error, bail};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_graceful_shutdown::SubsystemHandle;

use crate::Brand;
use crate::Cli;
use crate::brand::CommandSender;
use crate::brand::raymarine::{RaymarineModel, hd_to_pixel_values};
use crate::network;
use crate::radar::range::Ranges;
use crate::radar::settings::{ControlError, ControlId, ControlUpdate, ControlValue};
use crate::radar::{
    BYTE_LOOKUP_LENGTH, CommandOutcome, CommonRadar, Legend, Power, RadarError, RadarInfo,
    SharedRadars, requested_power,
};
use crate::replay::RadarSocket;

// use super::command::Command;
use super::command::Command;
use super::protocol::{
    CYCLONE_SPOKES_PER_REVOLUTION, MSG_CYCLONE_STATUS, MSG_QUANTUM_MODE, MSG_QUANTUM_TARGET_STATUS,
    QUANTUM_TARGET_STATUS_LENGTH,
};
use super::{BaseModel, DualRangeRadars, ExternalControllerWitness, settings};

mod quantum;
mod rd;

// The radar drops the connection after ~60 seconds without a heartbeat.
// Send the 1-second keep-alive every second, and the 5-second extended
// keep-alive every 5th cycle.
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);

// WiFi wake nudge (`10 00 28 00 00 00 00 00`, == Power::Standby) — see
// research/raymarine/radar-wakeup-analysis.md path A. Sent unicast to the
// radar's command socket while we have a Quantum discovered but no status
// report has arrived yet, on WAKE_INTERVAL cadence. Three gates keep us
// from fighting another controller: base_model == Quantum (only family that
// uses this id), state == Initial (closes the instant the first status
// report arrives, so we never push a transmitting radar to standby), and
// external_seen quiet for EXTERNAL_QUIET_WINDOW (closes the instant an MFD
// / another mayara announces itself on the beacon group). The initial
// OBSERVATION_WINDOW delay gives external controllers a chance to be heard
// before our first nudge.
const WAKE_INTERVAL: Duration = Duration::from_secs(3);
const OBSERVATION_WINDOW: Duration = Duration::from_secs(5);
const EXTERNAL_QUIET_WINDOW: Duration = Duration::from_secs(60);

/// How many status reports of a Quantum or an HD radar to let past while
/// waiting for its features report (0x280007, 0x010007) before showing the
/// radar anyway. They arrive about once a second.
const MAX_STATUS_REPORTS_WITHOUT_FEATURES: u8 = 3;

/// How long to wait for the features report regardless of how many status
/// reports have arrived. Counting reports alone would wait indefinitely on a
/// radar whose reports trickle in.
const MAX_WAIT_FOR_FEATURES: Duration = Duration::from_secs(5);

/// Length of the RD (0x010007) features report: the id and one u32.
const RD_FEATURES_REPORT_LENGTH: usize = 8;

/// Whether a radar's ranges — and so the radar itself — should be withheld for
/// now, waiting on the features report.
///
/// Only a radar whose features decide how it is shown waits at all, a Quantum
/// for its controls and an HD radar for whether it has two ranges, and only
/// until either enough status reports or enough time has passed: no radar may
/// become undiscoverable over a report we only assume it sends.
fn should_hold_for_features(
    waits_for_features: bool,
    features_seen: bool,
    status_reports_without_features: u8,
    waited: Duration,
) -> bool {
    waits_for_features
        && !features_seen
        && status_reports_without_features <= MAX_STATUS_REPORTS_WITHOUT_FEATURES
        && waited < MAX_WAIT_FOR_FEATURES
}

/// The keep-alives one heartbeat tick sends: the 1 s heartbeat, and every
/// fifth tick the extended 5 s one. Nothing while the radar should stand
/// down: the heartbeat is what holds the radar up for us, and the radar
/// drops a controller it has not heard from for ~60 s. `counter` is the
/// number of heartbeats sent so far.
fn heartbeats_for_tick(stand_down: bool, counter: u32) -> (bool, bool) {
    if stand_down {
        return (false, false);
    }
    (true, (counter + 1).is_multiple_of(5))
}

/// Decide how a Power request affects the "re-apply transmit once the radar
/// reaches standby" flag, given the radar's last reported power state.
/// Returns `Some(new_flag)` when the request changes it, `None` to leave it.
///
/// A cold Quantum drops a transmit command while it boots (~25-30 s), so a
/// transmit requested while it is off/unknown must be re-applied once it
/// reports standby. Standby->transmit is honoured immediately (no deferral);
/// a standby/off request cancels any pending transmit.
fn transmit_should_defer(requested: Power, reported: Option<Power>) -> Option<bool> {
    match requested {
        Power::Transmit => {
            let awake = matches!(reported, Some(Power::Standby) | Some(Power::Transmit));
            Some(!awake)
        }
        Power::Standby | Power::Off => Some(false),
        _ => None,
    }
}

/// Whether to re-send the transmit command now: only when a transmit is
/// pending and the radar has just reported it reached Standby (i.e. it has
/// finished booting and will now accept the mode change).
fn should_reapply_transmit(pending: bool, reported: Option<Power>) -> bool {
    pending && reported == Some(Power::Standby)
}

// The LookupSpokeEnum is an index into an array, really. `process_frame`
// picks the row based on whether the radar currently reports Doppler on
// (see `process_doppler_report`).
pub(super) enum LookupDoppler {
    Normal = 0,
    Doppler = 1,
}
const LOOKUP_DOPPLER_LENGTH: usize = (LookupDoppler::Doppler as usize) + 1;

type WireToLegendTable = [[u8; BYTE_LOOKUP_LENGTH]; LOOKUP_DOPPLER_LENGTH];

pub(super) fn wire_to_legend(legend: &Legend) -> WireToLegendTable {
    let mut lookup: [[u8; BYTE_LOOKUP_LENGTH]; LOOKUP_DOPPLER_LENGTH] =
        [[0; BYTE_LOOKUP_LENGTH]; LOOKUP_DOPPLER_LENGTH];

    let doppler_approaching = legend.doppler_approaching.map(|(s, _)| s).unwrap_or(0);
    let doppler_receding = legend.doppler_receding.map(|(s, _)| s).unwrap_or(0);

    // `LOOKUP_DOPPLER_LENGTH == 2`, so the array splits cleanly into the
    // two parallel sub-tables (Normal | Doppler) we want to populate.
    let [normal, doppler] = &mut lookup;
    if legend.pixel_colors >= 128 {
        for (j, (n, d)) in normal.iter_mut().zip(doppler.iter_mut()).enumerate() {
            *n = j as u8 / 2;
            *d = match j {
                0xff => doppler_approaching,
                0xfe => doppler_receding,
                _ => j as u8 / 2,
            };
        }
    } else {
        for (j, (n, d)) in normal.iter_mut().zip(doppler.iter_mut()).enumerate() {
            *n = j as u8;
            *d = match j {
                0xff => doppler_approaching,
                0xfe => doppler_receding,
                _ => j as u8,
            };
        }
    }
    log::debug!("Created wire_to_legend from legend {:?}", legend);
    lookup
}

#[derive(PartialEq, PartialOrd, Debug)]
enum ReceiverState {
    Initial,
    InfoRequestReceived,
    FixedRequestReceived,
    StatusRequestReceived,
}

/// Feature flags from the Features message, 0x280007 on a Quantum and
/// 0x010007 on an RD. The radar repeats it about once a second; it tells us
/// what the hardware actually supports.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FeatureFlags {
    pub(super) raw: u32,
}

#[allow(dead_code)]
impl FeatureFlags {
    fn has_flag(&self, mask: u32) -> bool {
        (self.raw & mask) != 0
    }
    pub(crate) fn is_quantum(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_QUANTUM)
    }
    /// Whether the two ranges of a dual range radar may be set freely. If
    /// not, the short range may not pass the long one.
    pub(crate) fn has_no_dual_range_restrictions(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_NO_DUAL_RANGE_RESTRICTIONS)
    }
    pub(crate) fn is_dual_range_scanner(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_DUAL_RANGE_SCANNER)
    }
    pub(crate) fn has_48_rpm(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_48_RPM_SCANNER)
    }
    pub(crate) fn is_seahawk(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_SEAHAWK_SCANNER)
    }
    pub(crate) fn has_sector_blanking(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_SECTOR_BLANKING)
    }
    pub(crate) fn has_marpa_beyond_12nm(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_MARPA_BEYOND_12NM)
    }
    pub(crate) fn has_96nm_range(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_96NM_RANGE)
    }
    pub(crate) fn has_parameters_message(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_PARAMETERS_MESSAGE)
    }
    pub(crate) fn is_cyclone(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_CYCLONE)
    }
    pub(crate) fn has_doppler(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_DOPPLER)
    }
    pub(crate) fn has_doppler_auto_acquire(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_DOPPLER_AUTO_ACQUIRE)
    }
    pub(crate) fn has_doppler_bird_mode(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_DOPPLER_BIRD_MODE)
    }
    pub(crate) fn has_bird_mode(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_BIRD_MODE)
    }
    pub(crate) fn has_auto_rain(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_AUTO_RAIN)
    }
    pub(crate) fn has_marpa(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_MARPA)
    }
    pub(crate) fn has_dual_range_marpa(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_DUAL_RANGE_MARPA)
    }
    pub(crate) fn is_analogue(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_ANALOGUE)
    }
    pub(crate) fn is_digital(&self) -> bool {
        self.has_flag(super::protocol::FEATURE_DIGITAL)
    }
}

/// The second range of an HD radar or a Cyclone in dual range: the short
/// range. It shares the radar's one stream of reports and
/// spokes with the first, which is why it lives in the first one's receiver.
///
/// Built from what the plotters' software does (research/raymarine/
/// dual-range.md). No capture shows a radar in dual range and none has been
/// run in it by mayara; of a Cyclone there is no capture at all.
pub(super) struct RangeB {
    pub(super) common: CommonRadar,
    pub(super) command_sender: Option<Command>,
    pub(super) range_meters: u32,
    /// The range that was asked for and the radar has not reported yet.
    pub(super) asked_range_meters: Option<Asked<u32>>,
    /// The sea clutter curve asked for while the radar did not transmit; see
    /// `RaymarineReportReceiver::pending_sea_clutter_curve`.
    pub(super) pending_sea_clutter_curve: Option<f64>,
}

/// What a status report tells of range B, in the form of the radar family
/// that sent it.
#[derive(Clone, Copy, Debug)]
enum RangeBSettings {
    Rd(rd::Settings),
    Quantum(quantum::RangeSettings),
}

/// Take what the status report tells of range B.
fn apply_range_b_report(
    range_b: &mut RangeB,
    settings: &RangeBSettings,
    radar: Power,
    dual_range: bool,
) {
    range_b.range_meters = match settings {
        RangeBSettings::Rd(settings) => rd::apply_range_settings(&mut range_b.common, settings),
        RangeBSettings::Quantum(settings) => {
            let pending = range_b.pending_sea_clutter_curve;
            quantum::apply_range_settings(&mut range_b.common, settings, pending)
        }
    };
    settle(&mut range_b.asked_range_meters, range_b.range_meters);
    let power = range_b_power(radar, dual_range);
    range_b
        .common
        .set_value(&ControlId::Power, power as i32 as f64);
}

pub(crate) struct RaymarineReportReceiver {
    common: CommonRadar,
    args: Cli,
    radars: SharedRadars,
    pub(super) range_b: Option<RangeB>,
    /// What the last status report told of range B, and the state the radar
    /// was in.
    range_b_report: Option<(RangeBSettings, Power)>,
    pub(super) dual_range_radars: Arc<DualRangeRadars>,
    /// The radar was forgotten, to be found again with two ranges, and this
    /// receiver has nothing left to do.
    pub(super) found_anew: bool,
    /// Whether the radar reports that it runs two ranges.
    pub(super) dual_range: bool,
    /// Whether mayara switched the radar to dual range, and so has to switch
    /// it back when range A stops. A plotter's dual range is left alone,
    /// unless a client stops range B itself.
    dual_range_is_ours: bool,
    /// The dual range, on or off, that mayara asked for and the radar has
    /// not reported yet. `dual_range` is what was asked until then.
    asked_dual_range: Option<Asked<bool>>,
    /// Whether the command that ends our dual range, with range A, could
    /// not be sent. It is tried again on every status report until it goes
    /// out, a client starts range B again, or the radar reports a single
    /// range by itself.
    single_range_owed: bool,
    /// The range that was asked for range A and the radar has not reported
    /// yet. The order of the two ranges is checked against what was asked,
    /// so that a second request cannot pass on an old report.
    pub(super) asked_range_meters: Option<Asked<u32>>,
    unicast_mode: bool,
    report_socket: Option<RadarSocket>,
    // When the radar streams unicast back to the command source port (MFD
    // acting as WiFi AP, report address unspecified), this is the single
    // connected socket shared with the command sender. The report loop
    // listens on it; `None` for the normal multicast topology.
    unicast_socket: Option<Arc<UdpSocket>>,
    state: ReceiverState,
    model: Option<RaymarineModel>,
    base_model: BaseModel,
    command_sender: Option<Command>,
    heartbeat_deadline: Instant,
    heartbeat_counter: u32,
    /// Whether the last heartbeat tick left the keep-alives out, so the
    /// transition is logged once rather than every second.
    stood_down: bool,
    wake_deadline: Instant,
    external_seen: Arc<ExternalControllerWitness>,
    reported_unknown: HashMap<u32, bool>,
    features: FeatureFlags,
    features_seen: bool,
    /// Whether this is a Cyclone, which its features report says and the
    /// status report it sends shows.
    pub(super) cyclone: bool,
    /// Whether the control set has been decided from the radar's
    /// capabilities. Decided once, after the wait for the features report;
    /// from then on the capability is frozen so the two cannot disagree.
    /// Not the same as the radar having ranges: those can be restored from
    /// saved settings before the radar has said a word (#775).
    pub(super) capabilities_settled: bool,
    status_reports_without_features: u8,
    first_status_without_features: Option<Instant>,
    /// True while the radar's last status report indicated a self-test fault
    /// (Quantum status byte 0x0A). Used to edge-trigger the Signal K alarm
    /// so it raises once on entry and clears once on exit.
    pub(super) self_test_fault: bool,
    /// Most recent per-item Quantum self-test results (24 items, wire
    /// id `0x28080a`). `None` until the first packet arrives — captured
    /// so transitions can be edge-logged instead of spamming once per
    /// broadcast.
    pub(super) self_test_results: Option<[u8; quantum::SELF_TEST_ITEM_COUNT]>,

    /// True when the user asked for Transmit while the radar was not yet
    /// awake/transmitting. A cold Quantum takes ~25-30 s to boot to Standby
    /// before it accepts a mode change, so the transmit command sent alongside
    /// the wake is lost. We re-send it once the radar reports Standby, then
    /// clear this — so off->transmit is a single user action. Cleared if the
    /// user asks for Standby/Off in the meantime.
    pub(super) pending_transmit: bool,
    /// Whether that transmit is one that starts range B, which a client
    /// that stops range B again takes back.
    pending_transmit_of_range_b: bool,

    /// The sea clutter curve asked for while the radar was not transmitting. A
    /// Quantum ignores that command in standby, where it does take the others,
    /// so it is sent once the radar transmits. Until then the control shows
    /// this value rather than the one the radar still reports.
    pub(super) pending_sea_clutter_curve: Option<f64>,

    // For data (spokes)
    pub(super) range_meters: u32,
    wire_to_legend: WireToLegendTable,
    // Tracks the radar's current Doppler state, fed by `process_doppler_report`.
    // Selects the row in `wire_to_legend`: when off, byte 0xFE/0xFF stay raw;
    // when on, they are remapped to the doppler-receding / -approaching markers.
    doppler: bool,
}

impl RaymarineReportReceiver {
    pub(crate) fn new(
        args: &Cli,
        info: RadarInfo, // Quick access to our own RadarInfo
        radars: SharedRadars,
        base_model: BaseModel,
        external_seen: Arc<ExternalControllerWitness>,
        dual_range_radars: Arc<DualRangeRadars>,
    ) -> RaymarineReportReceiver {
        let key = info.key();

        let replay = args.is_replay();
        log::debug!(
            "{}: Creating RaymarineReportReceiver with args {:?}",
            key,
            args
        );

        // Quantum WiFi:
        // When the radar advertised no report multicast group, the locator
        // set report_addr to an unspecified unicast address (MFD-as-WiFi-AP
        // topology). The radar streams reports/spokes unicast back to the
        // command source port, so a single connected socket must both send
        // commands and receive replies — otherwise a separate connected
        // command socket wins delivery of the replies and starves the listen
        // socket (same host:port). start_report_socket() creates that shared
        // socket (with retry) and hands it to the command sender.
        let unicast_mode = !replay && !info.report_addr.ip().is_multicast();

        // Quantum wired radars (and some RD variants) won't send the
        // 0x280001 info-report until they have received a host keep-alive
        // first — see issue #228. Create the command_sender now with the
        // base model the locator already determined, so the heartbeat loop
        // starts priming the radar immediately. process_info_report() will
        // not overwrite this once the radar replies.
        //
        // In the unicast topology the command sender must never open its own
        // socket (that is the collision this fixes); it stays socketless until
        // start_report_socket() supplies the shared one. The normal multicast
        // topology lets it open its own socket as usual.
        // A radar that its beacon told to be a Cyclone is one from the
        // start, and is sent the commands of one before it has said so.
        let cyclone = located_as_cyclone(base_model, &info);
        let command_sender = if !replay {
            let mut sender = Command::new(info.clone(), base_model, unicast_mode);
            if cyclone {
                sender.set_cyclone();
            }
            Some(sender)
        } else {
            None
        };

        let control_update_rx = info.control_update_subscribe();
        let arpa_tx = radars.get_arpa_tx();

        let wire_to_legend = wire_to_legend(&info.get_legend());

        let mut common = CommonRadar::new(
            args,
            key,
            info,
            radars.clone(),
            control_update_rx,
            replay,
            arpa_tx,
        );

        // Coalesce roughly 1/32 of a revolution of spokes into each
        // broadcast — Quantum (250 spokes/rev) → batches of 8, RD/HD
        // (2048 spokes/rev) → batches of 64. Both brands emit one or a
        // handful of spokes per UDP frame, so without batching every
        // spoke pays a full compression / WebSocket-framing cycle.
        // `add_spoke` force-flushes on revolution wrap or range change,
        // so trailing partial batches still ship as-is.
        let target = common.info.spokes_per_revolution.div_ceil(32) as usize;
        common.set_spoke_batch_threshold(target);

        let now = Instant::now();
        RaymarineReportReceiver {
            common,
            args: args.clone(),
            radars,
            range_b: None,
            dual_range_radars,
            found_anew: false,
            range_b_report: None,
            asked_dual_range: None,
            single_range_owed: false,
            asked_range_meters: None,
            dual_range: false,
            dual_range_is_ours: false,
            unicast_mode,
            report_socket: None,
            unicast_socket: None,
            state: ReceiverState::Initial,
            model: None, // We don't know this yet, it will be set when we receive the first info report
            base_model,
            command_sender,
            heartbeat_deadline: now + HEARTBEAT_INTERVAL,
            heartbeat_counter: 0,
            stood_down: false,
            wake_deadline: now + OBSERVATION_WINDOW,
            external_seen,
            reported_unknown: HashMap::new(),
            features: FeatureFlags::default(),
            features_seen: false,
            cyclone,
            capabilities_settled: false,
            status_reports_without_features: 0,
            first_status_without_features: None,
            self_test_fault: false,
            self_test_results: None,
            pending_transmit: false,
            pending_transmit_of_range_b: false,
            pending_sea_clutter_curve: None,
            range_meters: 0,
            wire_to_legend,
            doppler: false,
        }
    }

    async fn start_report_socket(&mut self) {
        // Unicast topology (report address non-multicast): the report loop and
        // the command sender share one connected socket. Create it on demand
        // here — this is the receiver's retry point — and hand a clone to the
        // command sender so it stops dropping commands.
        if self.unicast_mode {
            if self.unicast_socket.is_none() {
                match network::create_connected_unicast(
                    &self.common.info.nic_addr,
                    self.common.info.report_addr.port(),
                    &self.common.info.send_command_addr,
                ) {
                    Ok(sock) => {
                        // Commands/replies on this socket may cross an Axiom
                        // relay to a WiFi radar, which drops TTL-1 packets
                        // (issue #160). Match the wake burst's TTL.
                        if let Err(e) = sock.set_ttl(super::RAYMARINE_RELAY_TTL) {
                            log::warn!("{}: unicast socket TTL: {}", self.common.key, e);
                        }
                        let sock = Arc::new(sock);
                        if let Some(cs) = &mut self.command_sender {
                            cs.set_shared_socket(sock.clone());
                        }
                        if let Some(cs) = self
                            .range_b
                            .as_mut()
                            .and_then(|range_b| range_b.command_sender.as_mut())
                        {
                            cs.set_shared_socket(sock.clone());
                        }
                        self.unicast_socket = Some(sock);
                    }
                    Err(e) => {
                        // Leave report_socket None so run() retries (it
                        // owns the back-off and observes shutdown while
                        // sleeping); never fall back to a separate command
                        // socket (collision).
                        log::debug!(
                            "{}: {} via {}: unicast report socket failed: {}",
                            self.common.key,
                            self.common.info.report_addr,
                            self.common.info.nic_addr,
                            e
                        );
                        return;
                    }
                }
            }
            let sock = self.unicast_socket.as_ref().unwrap().clone();
            self.report_socket = Some(RadarSocket::SharedUdp(sock));
            log::debug!(
                "{}: {} via {}: listening for unicast reports",
                self.common.key,
                self.common.info.report_addr,
                self.common.info.nic_addr
            );
        } else {
            // Multicast mode
            match network::create_udp_listen(
                &self.common.info.report_addr,
                &self.common.info.nic_addr,
                network::SocketType::Any,
            ) {
                Ok(socket) => {
                    self.report_socket = Some(socket);
                    log::debug!(
                        "{}: {} via {}: listening for reports",
                        self.common.key,
                        self.common.info.report_addr,
                        self.common.info.nic_addr
                    );
                }
                Err(e) => {
                    // Back-off and shutdown observation live in run().
                    log::debug!(
                        "{}: {} via {}: create UDP listen socket failed: {}",
                        self.common.key,
                        self.common.info.report_addr,
                        self.common.info.nic_addr,
                        e
                    );
                }
            }
        }
    }

    //
    // Process reports coming in from the radar on self.sock and commands from the
    // controller (= user) on self.common.info.command_tx.
    //
    async fn socket_loop(&mut self, subsys: &SubsystemHandle) -> Result<(), RadarError> {
        log::debug!("{}: listening for reports", self.common.key);
        let mut buf = Vec::with_capacity(10000);

        loop {
            let heartbeat_deadline = self.heartbeat_deadline;
            let wake_deadline = self.wake_deadline;
            tokio::select! {
                _ = subsys.on_shutdown_requested() => {
                    log::debug!("{}: shutdown", self.common.key);
                    return Err(RadarError::Shutdown);
                },
                _ = sleep_until(heartbeat_deadline) => {
                    // A heartbeat send failure must not tear down the report
                    // loop. With the unicast (MFD-as-AP) topology the command
                    // socket is connected to the radar, so a send can fail with
                    // a routing error (e.g. the radar briefly unreachable);
                    // killing the loop here would drop the report socket and
                    // busy-respin once per second, never recovering. Log and
                    // keep listening; the next heartbeat retries.
                    if let Err(e) = self.send_heartbeat().await {
                        log::debug!("{}: heartbeat send failed: {}", self.common.key, e);
                    }
                },
                _ = sleep_until(wake_deadline) => {
                    self.maybe_send_wake_nudge().await?;
                },

                r = self.report_socket.as_mut().unwrap().recv_buf_from(&mut buf)  => {
                    match r {
                        Ok((_len, _addr)) => {
                            self.common.info.mark_input();
                            if let Some(range_b) = &self.range_b {
                                range_b.common.info.mark_input();
                            }
                            if buf.len() == buf.capacity() {
                                let old = buf.capacity();
                                buf.reserve(1024);
                                log::warn!("{}: UDP report buffer full, increasing size {} -> {}", self.common.key, old, buf.capacity()   );
                            }
                            else if let Err(e) = self.process_datagram(&buf).await {
                                log::error!("{}: {}", self.common.key, e);
                            }
                            buf.clear();
                            if self.found_anew {
                                return Err(RadarError::Shutdown);
                            }
                            if add_range_b(self)
                                && let Some(range_b) = &self.range_b
                            {
                                range_b.common.info.start_outputs(&self.radars, subsys);
                            }
                        }
                        Err(e) => {
                            log::error!("{}: receive error: {}", self.common.key, e);
                            return Err(RadarError::Io(e));
                        }
                    }
                },
                r = self.common.control_update_rx.recv() => {
                    match r {
                        Err(_) => {},
                        Ok(cv) => self.process_range_a_request(cv).await,
                    }
                },
                Some(r) = range_b_request(&mut self.range_b) => {
                    match r {
                        Err(_) => {},
                        Ok(cv) => self.process_range_b_request(cv).await,
                    }
                }
            }
        }
    }

    /// Whether the radar said it has a second range. A Quantum sets the bit
    /// for it only as a Cyclone: Axiom v4.09.167 libSystemFunctions
    /// `CLNetQuantumRadarSource::SetDualRange`@0x1cc5694 sends nothing to one
    /// that is not. A Cyclone is one by its beacon or its status report
    /// too, whether or not its features say so.
    pub(super) fn has_two_ranges(&self) -> bool {
        self.features_seen
            && self.features.is_dual_range_scanner()
            && (self.base_model == BaseModel::RD || self.cyclone)
    }

    /// Whether the short range may not pass the long one right now. Until
    /// the radar has said it has no such restriction, it has.
    fn dual_range_is_restricted(&self) -> bool {
        !(self.features_seen && self.features.has_no_dual_range_restrictions())
    }

    /// Tell the client that its range request is refused, if it is one that
    /// would take the short range past the long one. Returns whether it was.
    async fn refuse_range_request(&self, range_b: bool, request: &ControlUpdate) -> bool {
        let cv = &request.control_value;
        let Some(b) = &self.range_b else {
            return false;
        };
        if cv.id != ControlId::Range || !self.dual_range || !self.dual_range_is_restricted() {
            return false;
        }
        let Ok(value) = cv.as_f64() else {
            return false;
        };
        let requested = range_request_meters(&self.common.info.ranges, value);
        let other = if range_b {
            self.range_a_meters()
        } else {
            b.meters()
        };
        let Some(e) = dual_range_refusal(range_b, requested, other) else {
            return false;
        };
        let common = if range_b { &b.common } else { &self.common };
        log::info!("{}: range request refused: {}", common.key, e);
        if let Err(e) = common
            .info
            .controls
            .send_error_to_client(request.reply_tx.clone(), cv, &e.into())
            .await
        {
            log::warn!("{}: cannot tell the client: {}", common.key, e);
        }
        true
    }

    /// The range of range A as far as mayara knows: the one it asked for
    /// last, or else the one the radar reported.
    fn range_a_meters(&self) -> u32 {
        self.asked_range_meters
            .map_or(self.range_meters, |asked| asked.value)
    }

    /// The range a range request asks for, if it is one.
    fn asked_range(&self, cv: &ControlValue) -> Option<u32> {
        if cv.id != ControlId::Range {
            return None;
        }
        let value = cv.as_f64().ok()?;
        Some(range_request_meters(&self.common.info.ranges, value))
    }

    async fn process_range_a_request(&mut self, request: ControlUpdate) {
        if self.refuse_range_request(false, &request).await {
            return;
        }
        let power = requested_power(&request.control_value);
        let asked_range = self.asked_range(&request.control_value);
        let outcome = self.handle_control_update(request).await;
        if !matches!(outcome, Ok(CommandOutcome::Done)) {
            return;
        }
        if let Some(range) = asked_range {
            self.asked_range_meters = Some(Asked::new(range));
        }
        if power.is_some_and(|p| p != Power::Transmit) {
            self.end_our_dual_range().await;
        }
    }

    async fn process_range_b_request(&mut self, request: ControlUpdate) {
        if self.refuse_range_request(true, &request).await {
            return;
        }
        let restricted = self.dual_range_is_restricted();
        let range_a = self.range_a_meters();
        let asked_range = self.asked_range(&request.control_value);
        let Some(range_b) = &mut self.range_b else {
            return;
        };
        let power = requested_power(&request.control_value);
        // A plotter leaves the ranges as they are when it switches dual range
        // on. Range B is brought within range A first here, so that the
        // radar is never asked for two ranges it may not combine. If that
        // fails, dual range stays off.
        if power == Some(Power::Transmit)
            && !self.dual_range
            && restricted
            && range_a > 0
            && range_b.meters() > range_a
            && let Some(sender) = &mut range_b.command_sender
        {
            let within = ControlValue::new(ControlId::Range, serde_json::json!(range_a));
            let controls = &range_b.common.info.controls;
            if let Err(e) = sender.set_control(&within, controls).await {
                log::warn!("{}: range request failed: {}", range_b.common.key, e);
                if let Err(e) = controls
                    .send_error_to_client(request.reply_tx.clone(), &request.control_value, &e)
                    .await
                {
                    log::warn!("{}: cannot tell the client: {}", range_b.common.key, e);
                }
                return;
            }
            range_b.asked_range_meters = Some(Asked::new(range_a));
        }
        // A Cyclone that does not transmit ignores a sea clutter curve, for
        // either range: it is held as range A's is.
        let id = request.control_value.id;
        let held_before = range_b.pending_sea_clutter_curve;
        if id == ControlId::SeaClutterCurve {
            let held = sea_clutter_curve_is_held(&self.common.info.controls);
            range_b.pending_sea_clutter_curve =
                request.control_value.as_f64().ok().filter(|_| held);
        }
        let outcome = range_b
            .common
            .process_control_update(request, &mut range_b.command_sender)
            .await;
        let done = matches!(outcome, Ok(CommandOutcome::Done));
        // The client was told that it failed, so it must not happen later;
        // what it asked before, and was told went well, still must.
        if id == ControlId::SeaClutterCurve && !done {
            range_b.pending_sea_clutter_curve = held_before;
        }
        // Even of a request that failed, the dual range command may have
        // gone out: it is the first of the two that start range B.
        let sent = range_b
            .command_sender
            .as_mut()
            .and_then(|sender| sender.sent_dual_range.take());
        if matches!(outcome, Ok(CommandOutcome::Done))
            && let Some(range) = asked_range
        {
            range_b.asked_range_meters = Some(Asked::new(range));
        }
        if let Some(on) = sent {
            self.note_dual_range_request(on);
        }
        // A radar that is waking ignores the transmit command that starts
        // range B as it does one for range A, and is sent it again once it
        // stands by. Not for a start the client was told failed, and not
        // after the client has stopped range B again.
        // A transmit that range A is waiting for stays range A's: stopping
        // range B does not take that back. Nor does a stop that failed.
        match power {
            Some(Power::Transmit) if done => {
                let reported = self.common.info.controls.get_status();
                if !self.pending_transmit
                    && transmit_should_defer(Power::Transmit, reported) == Some(true)
                {
                    self.pending_transmit = true;
                    self.pending_transmit_of_range_b = true;
                }
            }
            Some(Power::Transmit) | None => {}
            Some(_) => {
                if done && self.pending_transmit_of_range_b {
                    self.pending_transmit = false;
                    self.pending_transmit_of_range_b = false;
                }
            }
        }
    }

    /// The radar was sent a dual range command, on or off. Starting range B
    /// makes the dual range ours unless the radar ran two ranges already,
    /// for a plotter; switching it off ended it.
    ///
    /// Until the radar reports otherwise it is taken to run what was asked:
    /// the order of the two ranges is kept from the moment dual range is
    /// asked for, and a range B started again right away is ours.
    fn note_dual_range_request(&mut self, on: bool) {
        self.dual_range_is_ours =
            dual_range_is_ours_after_request(self.dual_range_is_ours, self.dual_range, on);
        self.dual_range = on;
        self.asked_dual_range = Some(Asked::new(on));
        self.single_range_owed = false;
    }

    /// Put the radar back in single range if mayara took it out.
    async fn end_our_dual_range(&mut self) {
        if !self.dual_range_is_ours {
            return;
        }
        let Some(sender) = &mut self.command_sender else {
            return;
        };
        match sender.set_dual_range(false).await {
            Ok(()) => self.note_dual_range_request(false),
            Err(e) => {
                log::warn!("{}: single range request failed: {}", self.common.key, e);
                self.single_range_owed = true;
            }
        }
    }

    /// Send the command that ends our dual range, if it could not be sent
    /// when range A stopped. Not for a dual range that is merely ours: that
    /// one runs until range A or range B is stopped.
    async fn end_owed_dual_range(&mut self) {
        if self.single_range_owed {
            self.end_our_dual_range().await;
        }
    }

    /// The radar reported whether it runs two ranges. A dual range that
    /// ended is nobody's any more.
    ///
    /// A report that contradicts what mayara asked for a moment ago may be
    /// one from before that command; see [`Asked`].
    fn note_dual_range(&mut self, reported: bool) {
        let dual_range = settle(&mut self.asked_dual_range, reported);
        if self.dual_range && !dual_range {
            self.dual_range_is_ours = false;
        }
        if !dual_range {
            self.single_range_owed = false;
        }
        self.dual_range = dual_range;
    }

    /// Observe a Power control request so a Transmit asked for while the radar
    /// is not yet transmitting can be re-applied once it reports Standby (see
    /// `pending_transmit`). A Standby/Off request clears any pending transmit.
    fn note_power_request(&mut self, cv: &ControlValue) {
        if cv.id != ControlId::Power {
            return;
        }
        let Some(power) = cv.value.as_ref().and_then(|v| Power::from_value(v).ok()) else {
            return;
        };
        if let Some(pending) = transmit_should_defer(power, self.common.info.controls.get_status())
        {
            self.pending_transmit = pending;
            self.pending_transmit_of_range_b = false;
        }
    }

    /// If the user asked for Transmit while the radar was waking, re-send the
    /// transmit command once it reports Standby (it ignored the first one while
    /// booting). One shot: the flag is cleared whether or not this send
    /// succeeds — if it is lost too, the user can ask again.
    async fn maybe_reapply_transmit(&mut self) {
        if !should_reapply_transmit(
            self.pending_transmit,
            self.common.info.controls.get_status(),
        ) {
            return;
        }
        self.pending_transmit = false;
        self.pending_transmit_of_range_b = false;
        if let Some(ref mut cs) = self.command_sender {
            log::info!(
                "{}: radar reached standby, re-applying transmit",
                self.common.key
            );
            let _ = cs.send(&super::protocol::SET_TRANSMIT_QUANTUM).await;
        }
    }

    async fn handle_control_update(
        &mut self,
        cv: ControlUpdate,
    ) -> Result<CommandOutcome, RadarError> {
        let id = cv.control_value.id;
        let pending_transmit = (self.pending_transmit, self.pending_transmit_of_range_b);
        self.note_power_request(&cv.control_value);
        self.note_sea_clutter_curve_request(&cv.control_value);
        let outcome = self
            .common
            .process_control_update(cv, &mut self.command_sender)
            .await;
        // A power request that was refused changes nothing in what is still
        // to be sent, whichever range asked for that
        if id == ControlId::Power && !matches!(outcome, Ok(CommandOutcome::Done)) {
            (self.pending_transmit, self.pending_transmit_of_range_b) = pending_transmit;
        }
        // The client was told that it failed, so it must not happen later
        if id == ControlId::SeaClutterCurve && !matches!(outcome, Ok(CommandOutcome::Done)) {
            self.pending_sea_clutter_curve = None;
        }
        // A factory reset that the radar was sent resets both ranges
        if id == ControlId::RestoreDefaults
            && matches!(outcome, Ok(CommandOutcome::Done))
            && let Some(range_b) = &mut self.range_b
        {
            range_b.pending_sea_clutter_curve = None;
        }
        outcome
    }

    /// Observe a request for the sea clutter curve that the radar will ignore
    /// (see `pending_sea_clutter_curve`). A factory reset drops it: what was
    /// asked for before the reset must not survive it.
    fn note_sea_clutter_curve_request(&mut self, cv: &ControlValue) {
        let controls = &self.common.info.controls;
        match cv.id {
            ControlId::SeaClutterCurve => {
                let held = sea_clutter_curve_is_held(controls);
                self.pending_sea_clutter_curve = cv.as_f64().ok().filter(|_| held);
            }
            ControlId::RestoreDefaults => self.pending_sea_clutter_curve = None,
            _ => {}
        }
    }

    /// Send the sea clutter curve asked for in standby, now that the radar
    /// transmits. One shot, as for `maybe_reapply_transmit`: the next status
    /// report shows what the radar made of it.
    async fn maybe_apply_sea_clutter_curve(&mut self) {
        if self.common.info.controls.get_status() != Some(Power::Transmit) {
            return;
        }
        if let Some(curve) = self.pending_sea_clutter_curve.take() {
            send_held_sea_clutter_curve(&self.common, &mut self.command_sender, curve).await;
        }
        if let Some(range_b) = &mut self.range_b
            && let Some(curve) = range_b.pending_sea_clutter_curve.take()
        {
            send_held_sea_clutter_curve(&range_b.common, &mut range_b.command_sender, curve).await;
        }
    }

    /// Fire of the wake-nudge timer. Sends the WiFi wake (`10 00 28 00 00…`)
    /// unicast to the radar's command socket only if:
    ///   - this is a Quantum (the RD family does not use this command id),
    ///   - no status report has ever been received (state == Initial),
    ///   - no external Raymarine controller has been observed within
    ///     EXTERNAL_QUIET_WINDOW — see [`ExternalControllerWitness`].
    ///
    /// Both base_model and the receiver state are monotonic, so once either
    /// disqualifies us we silence the arm for the receiver's lifetime; the
    /// witness gate can re-open and stays on the WAKE_INTERVAL cadence.
    async fn maybe_send_wake_nudge(&mut self) -> Result<(), RadarError> {
        if self.base_model != BaseModel::Quantum || self.state != ReceiverState::Initial {
            self.wake_deadline = Instant::now() + Duration::from_secs(3600);
            return Ok(());
        }
        self.wake_deadline += WAKE_INTERVAL;
        if !self.external_seen.quiet_for(EXTERNAL_QUIET_WINDOW) {
            log::debug!(
                "{}: WiFi wake nudge suppressed — external controller seen recently",
                self.common.key
            );
            return Ok(());
        }
        if let Some(ref mut cs) = self.command_sender {
            log::info!("{}: sending WiFi wake nudge", self.common.key);
            cs.send(&super::protocol::WAKE_WIFI).await?;
        }
        Ok(())
    }

    async fn send_heartbeat(&mut self) -> Result<(), RadarError> {
        // Advance the deadline first so a send failure below can't leave it in
        // the past — otherwise the caller's sleep_until fires immediately and
        // busy-loops. The next tick retries the heartbeat a second later.
        self.heartbeat_deadline += HEARTBEAT_INTERVAL;
        if let Some(ref mut cs) = self.command_sender {
            // An MFD using the radar keeps it up with its own heartbeat, so
            // standing down needs no "am I the only controller" check.
            let stand_down = self.common.info.stand_down();
            if stand_down != self.stood_down {
                self.stood_down = stand_down;
                if stand_down {
                    log::info!(
                        "{}: nobody watching, dropping heartbeat so the radar can stand down",
                        self.common.key
                    );
                } else {
                    log::info!("{}: client connected, resuming heartbeat", self.common.key);
                }
            }
            let (heartbeat, extended) = heartbeats_for_tick(stand_down, self.heartbeat_counter);
            if heartbeat {
                cs.send_heartbeat().await?;
                self.heartbeat_counter += 1;
            }
            if extended {
                cs.send_heartbeat_5s().await?;
            }
        }
        Ok(())
    }

    pub(super) async fn run(mut self, subsys: &mut SubsystemHandle) -> Result<(), RadarError> {
        loop {
            self.start_report_socket().await;
            if self.report_socket.is_none() {
                // Bind keeps failing: back off, but race the sleep against
                // a shutdown request so a graceful shutdown can't hang on
                // a long network outage.
                tokio::select! {
                    _ = sleep(Duration::from_millis(1000)) => continue,
                    _ = subsys.on_shutdown_requested() => return Ok(()),
                }
            }
            match self.socket_loop(subsys).await {
                Err(RadarError::Shutdown) => return Ok(()),
                _ => self.report_socket = None,
            }
        }
    }

    async fn process_datagram(&mut self, data: &[u8]) -> Result<(), Error> {
        let (mut message, mut rest) = split_first_message(data);
        while !rest.is_empty() {
            self.process_report(message).await?;
            (message, rest) = split_first_message(rest);
        }
        self.process_report(message).await
    }

    async fn process_report(&mut self, data: &[u8]) -> Result<(), Error> {
        if data.len() < 4 {
            bail!("UDP report len {} dropped", data.len());
        }
        log::trace!("{}: UDP report {:02X?}", self.common.key, data);

        let id = u32::from_le_bytes(data[0..4].try_into().unwrap());
        match id {
            // RD (magnetron) messages
            0x010001 | 0x018801 => {
                rd::process_status_report(self, data);
                self.end_owed_dual_range().await;
            }
            0x010002 => {
                rd::process_fixed_report(self, data);
            }
            0x010003 => {
                rd::process_frame(self, data);
            }
            0x010006 => {
                rd::process_info_report(self, data);
            }
            0x010007 => {
                self.process_rd_features(data);
            }
            0x018701 => {
                rd::process_hd_info_report(self, data);
            }
            0x018942 => {
                // The RD's own target table, laid out as the Quantum's
                // 0x288942: up to 25 numbered slots, repeated in standby too.
                // From Axiom LightHouse v5.0.20 (arm64) libSystemFunctions
                // CLNetRadarSource::ProcessMarpaTargetStatusMessage@0x2e611e0.
                // No capture shows one in use. Ignore.
                log::trace!("{}: RD target status len={}", self.common.key, data.len());
            }
            // Quantum messages
            0x280001 => {
                quantum::process_info_report(self, data);
            }
            0x280002 => {
                quantum::process_status_report(self, data);
                self.maybe_reapply_transmit().await;
                self.maybe_apply_sea_clutter_curve().await;
            }
            MSG_CYCLONE_STATUS => {
                quantum::process_cyclone_status_report(self, data);
                self.maybe_reapply_transmit().await;
                self.maybe_apply_sea_clutter_curve().await;
                self.end_owed_dual_range().await;
            }
            0x280003 => {
                quantum::process_frame(self, data);
            }
            MSG_QUANTUM_TARGET_STATUS => {
                quantum::process_target_status(self, data);
            }
            MSG_QUANTUM_MODE => {
                quantum::process_mode_report(self, data);
            }
            0x280006 => {
                log::trace!("{}: Quantum signal strength report", self.common.key);
            }
            0x280007 => {
                self.process_features(data);
            }
            0x280008 => {
                log::trace!("{}: Quantum parameters report", self.common.key);
            }
            0x280030 => {
                quantum::process_doppler_report(self, data);
            }
            // SelfTestResults — radar pushes 24 per-item results unsolicited;
            // see research/raymarine/radar-error-reporting.md.
            quantum::SELF_TEST_RESULTS_ID => {
                quantum::process_self_test_results(self, data);
            }
            // Guard zone, alarm, MARPA, etc. — logged but not acted on
            id if (id & 0xFFFF0000 == 0x00280000 || id & 0xFFFF0000 == 0x00010000) => {
                if !self.reported_unknown.contains_key(&id) {
                    log::debug!(
                        "{}: Unhandled report ID 0x{:08X} len={}",
                        self.common.key,
                        id,
                        data.len()
                    );
                    self.reported_unknown.insert(id, true);
                }
            }
            _ => {
                if !self.reported_unknown.contains_key(&id) {
                    log::debug!("{}: Unknown report ID 0x{:08X}", self.common.key, id);
                    self.reported_unknown.insert(id, true);
                }
            }
        }
        Ok(())
    }

    fn process_features(&mut self, data: &[u8]) {
        if data.len() < 8 {
            return;
        }
        let flags = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let features = FeatureFlags { raw: flags };

        if !self.features_seen {
            log::info!(
                "{}: Features: quantum={} cyclone={} dual_range={} doppler={} \
                 bird_mode={} marpa={} auto_rain={} sector_blanking={} \
                 range_96nm={} (raw=0x{:08x})",
                self.common.key,
                features.is_quantum(),
                features.is_cyclone(),
                features.is_dual_range_scanner(),
                features.has_doppler(),
                features.has_bird_mode(),
                features.has_marpa(),
                features.has_auto_rain(),
                features.has_sector_blanking(),
                features.has_96nm_range(),
                flags,
            );

            // The radar's own word on Doppler beats the part-number table,
            // and process_info_report() honours that rather than overwriting
            // it afterwards (#709).
            //
            // Unless the control set has already been decided, which only
            // happens when the wait for this very report was given up on. It
            // was decided from the table at that point, and changing the
            // capability now would leave the two disagreeing — a Doppler switch
            // on a radar that says it has none, or the reverse. So the table's
            // answer stands for the session and this report is noted, not
            // applied.
            if self.capabilities_settled && features.has_doppler() != self.common.info.doppler {
                log::warn!(
                    "{}: features report arrived after the controls were settled; \
                     keeping doppler={} from the part number rather than {} from \
                     the radar, so the capability and the controls agree",
                    self.common.key,
                    self.common.info.doppler,
                    features.has_doppler(),
                );
            } else if features.has_doppler() != self.common.info.doppler {
                self.common.info.set_doppler(features.has_doppler());
                self.wire_to_legend = wire_to_legend(&self.common.info.get_legend());
                log::info!(
                    "{}: Doppler capability updated to {}",
                    self.common.key,
                    features.has_doppler(),
                );
            }
            // The control set is not touched here. It is decided once, where
            // the radar stops being held back for this very report, so by then
            // the capability is settled and nothing needs taking back.

            self.features = features;
            self.features_seen = true;
            if features.is_cyclone() {
                self.note_cyclone();
            }
            if self.capabilities_settled
                && !self.found_anew
                && self.has_two_ranges()
                && self.common.info.dual.is_none()
            {
                log::warn!(
                    "{}: features report arrived after the radar was shown; it has a \
                     second range, which is offered only once mayara is restarted",
                    self.common.key,
                );
            }
        }
    }

    /// The radar turned out to be a Cyclone: from here on it is sent the
    /// commands of one. Its controls follow where the control set is
    /// decided, or here if that is past.
    pub(super) fn note_cyclone(&mut self) {
        if self.cyclone {
            return;
        }
        log::info!("{}: radar is a Cyclone", self.common.key);
        self.cyclone = true;
        if let Some(sender) = &mut self.command_sender {
            sender.set_cyclone();
        }
        if let Some(sender) = self
            .range_b
            .as_mut()
            .and_then(|range_b| range_b.command_sender.as_mut())
        {
            sender.set_cyclone();
        }
        if self.capabilities_settled {
            settings::offer_cyclone_controls(&mut self.common.info.controls);
            // Too late to wait for what else it has to say
            if self.has_the_picture_of_a_quantum() {
                self.find_anew_if_needed();
            }
        }
    }

    /// Whether this Cyclone was found as a Quantum, by a unit type in its
    /// beacon that is not one of a Cyclone: it then has the picture of a
    /// Quantum, in which no spoke of a Cyclone fits.
    fn has_the_picture_of_a_quantum(&self) -> bool {
        self.cyclone
            && self.base_model == BaseModel::Quantum
            && self.common.info.spokes_per_revolution != CYCLONE_SPOKES_PER_REVOLUTION
    }

    /// Forget this radar if its next beacon has to find it as something else
    /// than it was found as: as range A of a radar with two ranges, as a
    /// Cyclone, or both at once. Returns whether it was forgotten.
    pub(super) fn find_anew_if_needed(&mut self) -> bool {
        let two_ranges = self.common.info.dual.is_none() && self.has_two_ranges();
        let cyclone = self.has_the_picture_of_a_quantum();
        if !two_ranges && !cyclone {
            return false;
        }
        self.find_anew(two_ranges, cyclone);
        self.found_anew
    }

    /// The feature word of an RD, HD or analogue radar. From Axiom v4.09.167
    /// libSystemFunctions `CLNetRadarSource::ProcessFeaturesMessage`@0x1cc4d70:
    /// eight bytes, the id and the same u32 a Quantum sends in 0x280007.
    fn process_rd_features(&mut self, data: &[u8]) {
        if data.len() != RD_FEATURES_REPORT_LENGTH {
            return;
        }
        let flags = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let features = FeatureFlags { raw: flags };

        if self.features_seen {
            return;
        }
        log::info!(
            "{}: Features: analogue={} digital={} dual_range={} rpm_48={} \
             seahawk={} marpa={} sector_blanking={} (raw=0x{:08x})",
            self.common.key,
            features.is_analogue(),
            features.is_digital(),
            features.is_dual_range_scanner(),
            features.has_48_rpm(),
            features.is_seahawk(),
            features.has_marpa(),
            features.has_sector_blanking(),
            flags,
        );
        settings::offer_scan_speed_control(&mut self.common.info.controls, features.has_48_rpm());
        if self.capabilities_settled
            && features.is_dual_range_scanner()
            && self.common.info.dual.is_none()
        {
            log::warn!(
                "{}: features report arrived after the radar was shown; it has a \
                 second range, which is offered only once mayara is restarted",
                self.common.key,
            );
        }
        self.features = features;
        self.features_seen = true;
    }

    /// Forget this radar, so that its next beacon finds it as one with two
    /// ranges, as a Cyclone, or both. A radar with two ranges only while it
    /// is held back, when nobody has been shown it yet. A Cyclone at any
    /// time: as a Quantum it has no picture to lose, and a client that was
    /// shown it from the ranges saved for it sees it go and come back.
    pub(super) fn find_anew(&mut self, two_ranges: bool, cyclone: bool) {
        let Some(hardware_id) = self.common.info.hardware_id.as_deref() else {
            if cyclone {
                log::warn!(
                    "{}: radar is a Cyclone that was found as a Quantum and cannot \
                     be found anew; it will show no picture",
                    self.common.key
                );
            }
            return;
        };
        log::info!(
            "{}: locating the radar anew{}{}",
            self.common.key,
            if two_ranges { ", with two ranges" } else { "" },
            if cyclone { ", as a Cyclone" } else { "" },
        );
        if two_ranges {
            self.dual_range_radars.note(hardware_id);
        }
        if cyclone {
            self.dual_range_radars.note_cyclone(hardware_id);
        }
        if let Some(range_b) = &self.range_b {
            self.radars.remove(&range_b.common.key);
        }
        self.radars.remove(&self.common.key);
        // The locator may have stopped listening when it found this radar
        self.radars.wake_locator();
        self.found_anew = true;
    }

    /// Whether to keep this radar out of sight a little longer.
    ///
    /// A radar becomes visible to clients as soon as it has ranges, so setting
    /// them before the 0x280007 features report has arrived shows a control set
    /// that is about to change — a Q24D sends its first status report 18 ms
    /// before its features. Holding back costs at most one status report, since
    /// those repeat about once a second and carry the ranges every time.
    ///
    /// An HD radar is held back the same way for its 0x010007: whether it
    /// has a second range decides the key it is known by, which cannot change
    /// once it is shown. That goes for a Cyclone too, which is a Quantum
    /// here and so waits anyway. The other RD radars never wait, as their features
    /// report only adds a control. Nor does a radar that simply stays quiet:
    /// no radar may become undiscoverable over a report we only assume it
    /// sends, which is the failure both #701 and #713 were about.
    ///
    /// `waits` is whether this radar is one that waits for its features.
    fn hold_for_features(&mut self, waits: bool) -> bool {
        self.status_reports_without_features =
            self.status_reports_without_features.saturating_add(1);

        let waited = self
            .first_status_without_features
            .get_or_insert_with(Instant::now)
            .elapsed();

        let hold = should_hold_for_features(
            waits,
            self.features_seen,
            self.status_reports_without_features,
            waited,
        );
        if !hold && !self.features_seen && waits {
            log::warn!(
                "{}: no features report after {} status reports and {:?}; \
                 showing the radar with what is known without it",
                self.common.key,
                self.status_reports_without_features,
                waited,
            );
        }
        hold
    }

    fn set_ranges(&mut self, ranges: Ranges) {
        if let Some(command_sender) = &mut self.command_sender {
            command_sender.set_ranges(ranges.clone());
        }
        self.common.set_ranges(ranges);
    }
}

/// Whether the locator found this radar as a Cyclone, by the unit type in
/// its beacon: it then gave it a picture that is sent as the radar gives
/// it, with fewer spokes to a turn than it has angles, where a Quantum's is
/// resampled.
fn located_as_cyclone(base_model: BaseModel, info: &RadarInfo) -> bool {
    base_model == BaseModel::Quantum && info.sparse_spokes && !info.has_picture()
}

/// Whether a sea clutter curve asked for now has to wait: the radar can be
/// commanded and does not transmit, and so would ignore it.
fn sea_clutter_curve_is_held(controls: &crate::radar::settings::SharedControls) -> bool {
    controls.command_reachable() && controls.get_status() != Some(Power::Transmit)
}

/// Send the sea clutter curve that was held for one of the ranges.
async fn send_held_sea_clutter_curve(
    common: &CommonRadar,
    command_sender: &mut Option<Command>,
    curve: f64,
) {
    if let Some(sender) = command_sender {
        log::info!(
            "{}: radar transmits, applying sea clutter curve {curve}",
            common.key
        );
        let cv = ControlValue::new(ControlId::SeaClutterCurve, curve.into());
        if let Err(e) = sender.set_control(&cv, &common.info.controls).await {
            log::warn!("{}: sea clutter curve not sent: {e}", common.key);
        }
    }
}

/// Range B has no transmitter of its own: it transmits while the radar does
/// so in dual range, and is otherwise in the state the radar is in.
fn range_b_power(radar: Power, dual_range: bool) -> Power {
    if radar == Power::Transmit && !dual_range {
        Power::Standby
    } else {
        radar
    }
}

/// Add range B of a dual range radar, once everything its controls are
/// built from is known: the model and the ranges, which the beacon that
/// found range A does not tell. That is also when range A gets its ranges
/// and is shown, so the two appear together. Returns whether it was added
/// just now.
pub(super) fn add_range_b(receiver: &mut RaymarineReportReceiver) -> bool {
    // The ranges can be the ones saved for the radar, known before it has
    // said a word. Range B waits for the status report all the same: that
    // tells where both ranges are, which a request for range B is judged by.
    if receiver.range_b.is_some()
        || receiver.common.info.dual.as_deref() != Some("A")
        || receiver.common.info.ranges.is_empty()
        || receiver.range_b_report.is_none()
    {
        return false;
    }
    // An HD radar, or a Cyclone: the radars this is built for.
    let base_model = receiver.base_model;
    let has_two_ranges = |model: &RaymarineModel| match base_model {
        BaseModel::RD => model.hd,
        BaseModel::Quantum => receiver.cyclone,
    };
    let Some(model) = receiver.model.clone().filter(has_two_ranges) else {
        return false;
    };

    let a = &receiver.common.info;
    // No serial number here: the key of range A was made before the radar
    // told its own, and that of range B must differ in the "B" alone.
    let mut info = RadarInfo::new(
        &receiver.radars,
        &receiver.args,
        Brand::Raymarine,
        None,
        a.hardware_id.as_deref(),
        Some("B"),
        hd_to_pixel_values(model.hd),
        a.spokes_per_revolution as usize,
        model.max_spoke_len,
        a.addr,
        a.nic_addr,
        a.spoke_data_addr,
        a.report_addr,
        a.send_command_addr,
        |id, tx| settings::new_range_b(id, tx, &receiver.args, base_model, a.has_picture()),
        // Both ranges come from one transmitter, with the same echoes
        a.doppler,
        // and are as coarse or as fine as each other
        a.sparse_spokes && !a.has_picture(),
    );
    if a.has_picture() {
        info.set_picture(super::protocol::QUANTUM_PICTURE);
    }
    info.legacy_addr = a.legacy_addr;
    info.serial_no = a.serial_no.clone();
    info.dual_range = true;
    info.shares_transmitter = true;
    info.controls
        .set_string(&ControlId::UserName, info.key())
        .unwrap();
    // A range B left behind by a receiver that is gone serves nobody.
    receiver.radars.remove(&info.key());
    let identity = info.clone();
    settings::update_when_model_known(&mut info.controls, &model, &identity);
    info.set_ranges(a.ranges.clone());

    let Some(info) = receiver.radars.add(info) else {
        return false;
    };
    log::info!(
        "{}: dual range radar, range B is {}",
        receiver.common.key,
        info.key()
    );

    let command_sender = receiver.command_sender.is_some().then(|| {
        let mut sender = Command::new_range_b(info.clone(), base_model, receiver.unicast_mode);
        if let Some(socket) = &receiver.unicast_socket {
            sender.set_shared_socket(socket.clone());
        }
        sender
    });
    let key = info.key();
    let control_update_rx = info.control_update_subscribe();
    let mut common = CommonRadar::new(
        &receiver.args,
        key,
        info,
        receiver.radars.clone(),
        control_update_rx,
        receiver.common.replay,
        receiver.radars.get_arpa_tx(),
    );
    common.set_spoke_batch_threshold(common.info.spokes_per_revolution.div_ceil(32) as usize);
    if base_model == BaseModel::RD {
        rd::map_levels(&mut common);
    }
    common.update();
    let mut range_b = RangeB {
        common,
        command_sender,
        range_meters: 0,
        asked_range_meters: None,
        pending_sea_clutter_curve: None,
    };
    // The status report that gave range A its ranges tells of range B too.
    // Without it range B would have no range until the next one, and a
    // request for it in between would be judged without.
    if let Some((settings_b, status)) = &receiver.range_b_report {
        apply_range_b_report(&mut range_b, settings_b, *status, receiver.dual_range);
    }
    receiver.range_b = Some(range_b);

    receiver.common.info.dual_range = true;
    receiver.common.update();
    true
}

/// A control request for range B, once there is one.
async fn range_b_request(
    range_b: &mut Option<RangeB>,
) -> Option<Result<ControlUpdate, tokio::sync::broadcast::error::RecvError>> {
    match range_b {
        Some(range_b) => Some(range_b.common.control_update_rx.recv().await),
        None => std::future::pending().await,
    }
}

/// Whether the radar's dual range is mayara's to end, after a power request
/// for range B reached the radar. Starting range B makes it ours unless the
/// radar ran two ranges already, for a plotter; stopping range B ended it.
fn dual_range_is_ours_after_request(ours: bool, dual_range: bool, on: bool) -> bool {
    on && (ours || !dual_range)
}

/// Something mayara asked the radar for a moment ago. The radar tells its
/// state about once a second, and the next reports can be from before the
/// command, or from between two commands, so for a few reports the radar is
/// taken to be in the state that was asked for, whatever they say. That
/// goes for a report that agrees as well: it may be an old one, with one
/// that disagrees still to come. After that the radar has the last word: a
/// command can be lost, and a plotter can ask for something else.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Asked<T> {
    pub(super) value: T,
    /// How many more reports this stands for.
    reports_left: u8,
}

/// How many status reports what mayara asked for is held against.
const REPORTS_HELD: u8 = 3;

impl<T> Asked<T> {
    pub(super) fn new(value: T) -> Self {
        Asked {
            value,
            reports_left: REPORTS_HELD,
        }
    }
}

/// Take the radar's report of something that may have been asked for.
/// Returns what to take it to be: what was asked, for the first few reports
/// after that, and what the radar reports from then on.
pub(super) fn settle<T: Copy>(asked: &mut Option<Asked<T>>, reported: T) -> T {
    match asked {
        Some(pending) if pending.reports_left > 0 => {
            pending.reports_left -= 1;
            pending.value
        }
        _ => {
            *asked = None;
            reported
        }
    }
}

impl RangeB {
    /// The range of range B as far as mayara knows: the one it asked for
    /// last, or else the one the radar reported.
    pub(super) fn meters(&self) -> u32 {
        self.asked_range_meters
            .map_or(self.range_meters, |asked| asked.value)
    }
}

/// The range a range request asks for, read as the command sender reads it:
/// a number below the count of ranges is the index of one, and any other is
/// a distance, for which the first range that reaches it is taken.
fn range_request_meters(ranges: &Ranges, value: f64) -> u32 {
    let value = value as i32;
    let meters = if value >= 0 && (value as usize) < ranges.len() {
        ranges.get_distance(value as usize)
    } else {
        ranges
            .all
            .iter()
            .map(|r| r.distance())
            .find(|&d| d >= value)
            .unwrap_or_else(|| ranges.all.last().map_or(0, |r| r.distance()))
    };
    meters.max(0) as u32
}

/// Why a range request on a dual range radar with range restrictions is
/// refused, if it is: range B, the short range, may reach range A but not
/// pass it. `other` is the range of the range that is not being set.
///
/// A plotter refuses the step that would break this and moves neither range
/// (Axiom LightHouse v4.09.167 libSystemFunctions
/// `CRadarProxy::IncreaseRange`@0x1e3bccc and `DecreaseRange`@0x1e3bf74: the
/// short range steps out, and the long range steps in, only while the short
/// range index is below the long one).
fn dual_range_refusal(range_b: bool, requested: u32, other: u32) -> Option<ControlError> {
    if other == 0 {
        return None;
    }
    match range_b {
        true if requested > other => Some(ControlError::TooHigh(
            ControlId::Range,
            requested as f64,
            other as f64,
        )),
        false if requested < other => Some(ControlError::TooLow(
            ControlId::Range,
            requested as f64,
            other as f64,
        )),
        _ => None,
    }
}

/// The first message of a datagram, and what follows it. A Quantum 2 Doppler
/// sends some of its spokes only behind a target slot; no other message was
/// captured with one behind it.
fn split_first_message(data: &[u8]) -> (&[u8], &[u8]) {
    if data.starts_with(&MSG_QUANTUM_TARGET_STATUS.to_le_bytes())
        && let Some(split) = data.split_at_checked(QUANTUM_TARGET_STATUS_LENGTH)
    {
        return split;
    }
    (data, &[])
}

#[cfg(test)]
mod tests {
    use super::{
        heartbeats_for_tick, should_reapply_transmit, split_first_message, transmit_should_defer,
    };
    use crate::brand::raymarine::protocol::{
        MSG_QUANTUM_SPOKE, MSG_QUANTUM_TARGET_STATUS, QUANTUM_TARGET_STATUS_LENGTH,
    };
    use crate::radar::Power;
    use crate::radar::settings::ControlId;

    #[test]
    fn a_message_behind_a_target_slot_is_split_off() {
        let mut slot = MSG_QUANTUM_TARGET_STATUS.to_le_bytes().to_vec();
        slot.resize(QUANTUM_TARGET_STATUS_LENGTH, 0);
        let spoke = MSG_QUANTUM_SPOKE.to_le_bytes();
        let joined = [&slot[..], &spoke].concat();

        assert_eq!(split_first_message(&joined), (&slot[..], &spoke[..]));
        assert_eq!(split_first_message(&slot), (&slot[..], &[][..]));
        assert_eq!(split_first_message(&slot[..40]), (&slot[..40], &[][..]));
        assert_eq!(split_first_message(&spoke), (&spoke[..], &[][..]));
    }

    // ----- feature bits (0x280007) -----

    /// The two feature words we have seen on the wire must decode to what the
    /// radars actually are. Bit 4 was long read as "is a Quantum", which made
    /// `is_quantum()` false on every Quantum; it is `IsDualRangeScanner`, and
    /// the real flag is bit 12. Bit numbers come from the Axiom's own
    /// accessors — see research/raymarine/quantum-generation-detection.md.
    #[test]
    fn the_captured_feature_words_decode_to_their_radars() {
        use super::FeatureFlags;

        // Quantum Q24C (E70210), firmware v1.62 — MarineYachtRadar#701.
        let q24c = FeatureFlags { raw: 0x0000_1900 };
        assert!(q24c.is_quantum(), "a Q24C is a Quantum scanner");
        assert!(!q24c.has_doppler(), "a Q24C has no Doppler");
        assert!(!q24c.is_dual_range_scanner(), "no Quantum sets this bit");
        assert!(!q24c.is_cyclone());
        assert!(!q24c.has_marpa());
        assert!(!q24c.has_sector_blanking());

        // Quantum 2 Doppler Q24D (E70498) — pelagia captures.
        let q24d = FeatureFlags { raw: 0x004a_7900 };
        assert!(q24d.is_quantum(), "a Q24D is a Quantum scanner too");
        assert!(q24d.has_doppler());
        assert!(q24d.has_marpa());
        assert!(q24d.has_marpa_beyond_12nm());
        assert!(q24d.has_sector_blanking());
        assert!(q24d.has_parameters_message());
        // The radar does not claim the bit. Whether the product supports dual
        // range in some other sense is a separate question — see the constant.
        assert!(!q24d.is_dual_range_scanner(), "no Quantum sets this bit");
        assert!(!q24d.is_cyclone());
        // The Doppler extras are Cyclone-only and must not read as present.
        assert!(!q24d.has_doppler_auto_acquire());
        assert!(!q24d.has_doppler_bird_mode());
    }

    /// The feature words of the radars in testdata/pcap, as each sends it in
    /// its 0x010007 report.
    #[test]
    fn rd_feature_words_are_read_as_an_axiom_reads_them() {
        use super::FeatureFlags;

        let rd418hd = FeatureFlags { raw: 0x0000_8d3c };
        assert!(rd418hd.is_digital());
        assert!(rd418hd.is_dual_range_scanner());
        assert!(rd418hd.has_48_rpm());
        assert!(!rd418hd.is_seahawk(), "that is the SuperHD open array");
        assert!(!rd418hd.is_analogue());
        assert!(!rd418hd.is_quantum());

        let rd418d = FeatureFlags { raw: 0x0000_030b };
        assert!(!rd418d.is_dual_range_scanner());
        assert!(!rd418d.has_48_rpm());

        for analogue in [0x0000_000b, 0x0000_0009] {
            let radome = FeatureFlags { raw: analogue };
            assert!(radome.is_analogue());
            assert!(!radome.is_digital());
            assert!(!radome.is_dual_range_scanner());
            assert!(!radome.has_48_rpm());
        }
    }

    pub(super) fn rd_features_report(features: u32) -> Vec<u8> {
        [0x0001_0007u32.to_le_bytes(), features.to_le_bytes()].concat()
    }

    /// Only a radar that says it can turn at 48 RPM is given the control.
    #[tokio::test]
    async fn an_rd_is_offered_the_scan_speed_its_features_report_tells_of() {
        use crate::brand::raymarine::BaseModel;

        let mut rd418hd = test_receiver_of(BaseModel::RD, false);
        rd418hd
            .process_report(&rd_features_report(0x0000_8d3c))
            .await
            .unwrap();
        let controls = &rd418hd.common.info.controls;
        assert!(controls.get(&ControlId::ScanSpeed).is_some());

        let mut rd418d = test_receiver_of(BaseModel::RD, false);
        rd418d
            .process_report(&rd_features_report(0x0000_030b))
            .await
            .unwrap();
        let controls = &rd418d.common.info.controls;
        assert!(controls.get(&ControlId::ScanSpeed).is_none());
    }

    // ----- a features report that arrives after the radar was published -----

    /// Build a receiver without touching the network. `--replay` keeps the
    /// constructor from creating a command sender, and so from opening sockets.
    fn test_receiver(doppler: bool) -> super::RaymarineReportReceiver {
        test_receiver_of(crate::brand::raymarine::BaseModel::Quantum, doppler)
    }

    /// Have both ranges of a dual range radar commanded over a socket the
    /// test can read.
    pub(super) async fn commanded(
        receiver: &mut super::RaymarineReportReceiver,
    ) -> std::net::UdpSocket {
        use crate::brand::raymarine::BaseModel;
        use crate::brand::raymarine::command::Command;
        use std::net::Ipv4Addr;

        let radar = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        radar
            .set_read_timeout(Some(std::time::Duration::from_millis(100)))
            .unwrap();
        let commands = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        commands.connect(radar.local_addr().unwrap()).await.unwrap();
        let commands = std::sync::Arc::new(commands);

        let model = receiver.base_model;
        let mut sender = Command::new(receiver.common.info.clone(), model, true);
        match model {
            BaseModel::RD => sender.set_hd(),
            BaseModel::Quantum => sender.set_cyclone(),
        }
        sender.set_shared_socket(commands.clone());
        receiver.command_sender = Some(sender);
        let range_b = receiver.range_b.as_mut().unwrap();
        let mut sender = Command::new_range_b(range_b.common.info.clone(), model, true);
        sender.set_shared_socket(commands);
        range_b.command_sender = Some(sender);
        radar
    }

    /// Every command the radar was sent since this was last asked.
    pub(super) fn commands_sent(radar: &std::net::UdpSocket) -> Vec<Vec<u8>> {
        let mut buf = [0u8; 64];
        std::iter::from_fn(|| radar.recv(&mut buf).ok().map(|len| buf[..len].to_vec())).collect()
    }

    /// Ask one of the two ranges for something. Returns whether the client
    /// was told of an error.
    pub(super) async fn ask_range(
        receiver: &mut super::RaymarineReportReceiver,
        range_b: bool,
        id: ControlId,
        value: usize,
    ) -> bool {
        use crate::radar::settings::{ControlUpdate, ControlValue};

        let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel(1);
        let request = ControlUpdate {
            reply_tx,
            control_value: ControlValue::new(id, serde_json::json!(value)),
        };
        if range_b {
            receiver.process_range_b_request(request).await;
        } else {
            receiver.process_range_a_request(request).await;
        }
        reply_rx.try_recv().is_ok_and(|reply| reply.error.is_some())
    }

    pub(super) const TRANSMIT_POWER: usize = Power::Transmit as usize;
    pub(super) const STANDBY_POWER: usize = Power::Standby as usize;

    /// The index of the range that range A is reported to be set to.
    pub(super) fn range_a_index(receiver: &super::RaymarineReportReceiver) -> usize {
        let ranges = &receiver.common.info.ranges;
        (0..ranges.len())
            .find(|&i| ranges.get_distance(i) as u32 == receiver.range_meters)
            .unwrap()
    }

    pub(super) fn test_receiver_of(
        base_model: crate::brand::raymarine::BaseModel,
        doppler: bool,
    ) -> super::RaymarineReportReceiver {
        use crate::Cli;
        use crate::brand::raymarine::{ExternalControllerWitness, settings};
        use crate::radar::SharedRadars;
        use clap::Parser;
        use std::sync::Arc;

        let args = Cli::parse_from(["mayara-server", "--replay"]);
        let mut info =
            crate::radar::ui_strings::radar_info(crate::Brand::Raymarine, &args, |id, tx| {
                settings::new(id, tx, &args, base_model)
            });
        info.doppler = doppler;
        super::RaymarineReportReceiver::new(
            &args,
            info,
            SharedRadars::new(),
            base_model,
            Arc::new(ExternalControllerWitness::default()),
            Arc::new(super::super::DualRangeRadars::default()),
        )
    }

    /// The 0x018701 report of an E92142 RD418HD: its identity block, in
    /// 16-byte slots.
    pub(super) fn rd418hd_identity_report() -> Vec<u8> {
        let mut report = 0x0001_8701u32.to_le_bytes().to_vec();
        for slot in [&b"\xff\x01PPPA"[..], b"\x079137606", b"\x0dE921421220193"] {
            let end = report.len() + 16;
            report.extend_from_slice(slot);
            report.resize(end, 0xff);
        }
        report
    }

    /// Whose dual range it is decides who ends it: mayara ends the one it
    /// started for range B, and leaves a plotter's alone.
    #[test]
    fn a_dual_range_started_for_range_b_is_ours_to_end() {
        use super::dual_range_is_ours_after_request as after;

        assert!(after(false, false, true));
        assert!(!after(false, true, true), "a plotter's");
        assert!(after(true, true, true), "still ours");
        assert!(!after(true, true, false), "ended by us");
    }

    /// An HD radar advertises no limits for its levels and takes the gain in a
    /// message of its own; both follow from the report that identifies it.
    #[tokio::test]
    async fn an_hd_radar_is_commanded_as_one_once_identified() {
        use crate::brand::raymarine::BaseModel;
        use crate::brand::raymarine::command::Command;

        let report = rd418hd_identity_report();
        let mut receiver = test_receiver_of(BaseModel::RD, false);
        let info = receiver.common.info.clone();
        receiver.command_sender = Some(Command::new(info, BaseModel::RD, false));

        receiver.process_report(&report).await.unwrap();

        assert!(receiver.command_sender.as_ref().unwrap().hd);
        for level in [
            ControlId::Gain,
            ControlId::Sea,
            ControlId::Rain,
            ControlId::Ftc,
        ] {
            let sent = receiver.common.info.controls.wire_value(&level, 65.);
            assert_eq!(sent, Some(65.), "{level}");
        }
    }

    /// A sleeping Quantum sends no status report, only its mode, so that
    /// report must show it as Off. It used to count as a sign of life and
    /// kept the radar at Standby.
    #[tokio::test]
    async fn a_sleeping_quantum_is_shown_as_off() {
        // From pelagia-radar-off-then-on.pcap.gz, sent once a second while
        // the radar slept.
        const ASLEEP: [u8; 18] = [
            0x05, 0x00, 0x28, 0x00, 0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let mut receiver = test_receiver(false);
        let standby = Power::Standby as i32 as f64;
        receiver.common.set_value(&ControlId::Power, standby);

        receiver.process_report(&ASLEEP).await.unwrap();

        assert_eq!(receiver.common.info.controls.get_status(), Some(Power::Off));
    }

    #[tokio::test]
    async fn another_quantum_mode_leaves_the_power_state_alone() {
        const OTHER_MODE: [u8; 8] = [0x05, 0x00, 0x28, 0x00, 0x01, 0, 0, 0];
        let mut receiver = test_receiver(false);
        let standby = Power::Standby as i32 as f64;
        receiver.common.set_value(&ControlId::Power, standby);

        receiver.process_report(&OTHER_MODE).await.unwrap();

        assert_eq!(
            receiver.common.info.controls.get_status(),
            Some(Power::Standby)
        );
    }

    fn features_report(doppler: bool) -> [u8; 8] {
        let flags: u32 = if doppler {
            crate::brand::raymarine::protocol::FEATURE_DOPPLER
        } else {
            0
        };
        let mut data = [0u8; 8];
        data[0..4].copy_from_slice(&0x0028_0007u32.to_le_bytes());
        data[4..8].copy_from_slice(&flags.to_le_bytes());
        data
    }

    /// Before the radar is published the radar's own word wins, table or no
    /// table — the path every radar we have captured takes.
    #[test]
    fn a_features_report_before_publication_decides_the_capability() {
        let mut receiver = test_receiver(/*doppler=*/ true);
        assert!(receiver.common.info.ranges.is_empty(), "not published yet");

        receiver.process_features(&features_report(false));

        assert!(
            !receiver.common.info.doppler,
            "the radar says it has no Doppler and is believed over the part number"
        );
    }

    /// Once the control set is settled the part number's answer is frozen,
    /// because the control set was built from it and the two must not
    /// disagree. Only reachable when the wait for the features report was given
    /// up on.
    #[test]
    fn a_features_report_after_publication_does_not_move_the_capability() {
        use crate::radar::range::{Range, Ranges};

        use crate::brand::raymarine::{BaseModel, settings};
        use crate::radar::settings::ControlId;

        let mut receiver = test_receiver(/*doppler=*/ true);
        // Publishing a radar means settling its controls and giving it ranges,
        // which is what process_status_report does at the release point.
        settings::offer_doppler_control(
            &mut receiver.common.info.controls,
            BaseModel::Quantum,
            true,
        );
        receiver.capabilities_settled = true;
        receiver
            .common
            .set_ranges(Ranges::new(vec![Range::new(1852, 0)]));
        assert!(!receiver.common.info.ranges.is_empty(), "published");
        assert!(
            receiver
                .common
                .info
                .controls
                .get(&ControlId::Doppler)
                .is_some()
        );

        receiver.process_features(&features_report(false));

        // The point of freezing: the two cannot end up disagreeing.
        assert!(
            receiver.common.info.doppler,
            "a late features report must not move the capability"
        );
        assert!(
            receiver
                .common
                .info
                .controls
                .get(&ControlId::Doppler)
                .is_some(),
            "...nor leave the control set it was built from without its control"
        );
    }

    /// An RD424D sold as E92131 sends that part number with its serial
    /// appended, and must still be recognised once the whole info report has
    /// been taken apart (#867).
    #[test]
    fn an_rd_info_report_with_the_other_part_number_names_the_radome() {
        let mut receiver = test_receiver_of(crate::brand::raymarine::BaseModel::RD, false);
        let mut data = vec![0u8; 36];
        data[0..4].copy_from_slice(&0x0001_0006u32.to_le_bytes());
        data[4..11].copy_from_slice(b"1280022");
        data[20..33].copy_from_slice(b"E921311280022");

        super::rd::process_info_report(&mut receiver, &data);

        assert_eq!(receiver.model.as_ref().map(|m| m.name), Some("RD424D"));
    }

    pub(super) fn info_report(part: &str) -> Vec<u8> {
        let mut data = vec![0u8; 17];
        data[0..4].copy_from_slice(&0x0028_0001u32.to_le_bytes());
        data[4..10].copy_from_slice(part.as_bytes());
        data[10..17].copy_from_slice(b"1140360");
        data
    }

    /// A features report and the part-number table that disagree, driven all the
    /// way through the receiver rather than through `effective_doppler` alone.
    /// Both replay fixtures have the two agreeing, so only this can show which
    /// one survives the whole path — capability and legend together. See #709.
    #[test]
    fn a_conflicting_features_report_still_beats_the_part_number() {
        for (part, table_says, radar_says) in [
            // E70498 is a Q24D: the table claims Doppler, the radar denies it.
            ("E70498", true, false),
            // E70210 is a Q24C: the table denies it, the radar claims it.
            ("E70210", false, true),
        ] {
            let mut receiver = test_receiver(/*doppler=*/ false);
            receiver.process_features(&features_report(radar_says));
            assert_eq!(
                receiver.common.info.doppler, radar_says,
                "{part}: from the radar"
            );

            super::quantum::process_info_report(&mut receiver, &info_report(part));

            assert_eq!(
                receiver.common.info.doppler, radar_says,
                "{part}: the table says {table_says}, the radar says {radar_says}, \
                 and the radar wins"
            );
            let legend = receiver.common.info.get_legend();
            assert_eq!(
                legend.doppler_approaching.is_some(),
                radar_says,
                "{part}: the legend must follow the capability the radar reported"
            );
        }
    }

    /// A real 0x280002 status report from `raymarine-quantum.pcap.gz`, which
    /// carries a usable range table so that processing it publishes the radar.
    const STATUS_REPORT: [u8; 260] = [
        0x02, 0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x64, 0x01, 0x01, 0x01, 0x07, 0x03, 0x01, 0x41, 0x01, 0x28, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x41, 0x01, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0x01, 0x28, 0x01, 0x22, 0x01,
        0x49, 0x01, 0x5A, 0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x01, 0x01, 0x86, 0x00, 0x00, 0x01,
        0x09, 0x00, 0x01, 0x41, 0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x01, 0x4B, 0x01, 0x32, 0x01,
        0x00, 0x00, 0x00, 0x01, 0x4B, 0x01, 0x32, 0x01, 0x00, 0x00, 0x00, 0x01, 0x5A, 0x01, 0x32,
        0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0xA4, 0x00, 0x00, 0x01, 0xFD, 0x01, 0x00, 0x00, 0x24,
        0x06, 0x00, 0x00, 0xB2, 0x07, 0x48, 0x04, 0x00, 0x00, 0x00, 0x00, 0xD0, 0x07, 0x00, 0x00,
        0xC4, 0x09, 0x00, 0x00, 0x96, 0x00, 0xD2, 0x00, 0x00, 0x00, 0x00, 0x00, 0xA4, 0x06, 0x80,
        0x07, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x1F, 0x00,
        0x00, 0x00, 0x3F, 0x00, 0x00, 0x00, 0x7D, 0x00, 0x00, 0x00, 0xFA, 0x00, 0x00, 0x00, 0x77,
        0x01, 0x00, 0x00, 0xF4, 0x01, 0x00, 0x00, 0xEE, 0x02, 0x00, 0x00, 0xE8, 0x03, 0x00, 0x00,
        0xDC, 0x05, 0x00, 0x00, 0xD0, 0x07, 0x00, 0x00, 0xB8, 0x0B, 0x00, 0x00, 0xA0, 0x0F, 0x00,
        0x00, 0x70, 0x17, 0x00, 0x00, 0x40, 0x1F, 0x00, 0x00, 0xE0, 0x2E, 0x00, 0x00, 0x80, 0x3E,
        0x00, 0x00, 0xC0, 0x5D, 0x00, 0x00, 0x00, 0x7D, 0x00, 0x00, 0x80, 0xBB, 0x00, 0x00, 0x00,
        0xFA, 0x00, 0x00, 0xFD, 0x01, 0x00, 0x00, 0x24, 0x06, 0x00, 0x00, 0xB2, 0x07, 0x48, 0x04,
        0x00, 0x00, 0x00, 0x00, 0x32, 0x00, 0x00, 0x00, 0xAF, 0x00, 0x00, 0x00, 0x08, 0x07, 0x08,
        0x07, 0x00, 0x00, 0x00, 0x00,
    ];

    /// `STATUS_REPORT` from a radar that transmits or not, with a curve.
    fn curve_status_report(transmits: bool, curve: u8) -> [u8; 260] {
        let mut report = STATUS_REPORT;
        report[4] = transmits as u8;
        report[55] = curve - 1;
        report
    }

    /// A Quantum 2 in standby that reports curve 2, commanded over a socket
    /// the test can read.
    async fn commanded_quantum() -> (super::RaymarineReportReceiver, std::net::UdpSocket) {
        use crate::brand::raymarine::BaseModel;
        use crate::brand::raymarine::command::Command;
        use std::net::{Ipv4Addr, UdpSocket};

        let radar = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        radar.set_read_timeout(Some(RADAR_LISTENS)).unwrap();
        let mut receiver = test_receiver(false);
        receiver.process_features(&features_report(false));
        super::quantum::process_info_report(&mut receiver, &info_report("E70498"));
        // Its own socket would take the radar's port, which is taken here
        let commands = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        commands.connect(radar.local_addr().unwrap()).await.unwrap();
        let info = receiver.common.info.clone();
        let mut sender = Command::new(info, BaseModel::Quantum, true);
        sender.set_shared_socket(std::sync::Arc::new(commands));
        receiver.command_sender = Some(sender);
        receiver
            .process_report(&curve_status_report(false, 2))
            .await
            .unwrap();
        (receiver, radar)
    }

    fn shown_curve(receiver: &super::RaymarineReportReceiver) -> Option<f64> {
        receiver
            .common
            .info
            .controls
            .get(&ControlId::SeaClutterCurve)
            .and_then(|c| c.value)
    }

    fn ask(receiver: &mut super::RaymarineReportReceiver, id: ControlId, value: i32) {
        receiver.note_sea_clutter_curve_request(&super::ControlValue::new(id, value.into()));
    }

    /// Ample for a datagram that was sent over loopback to arrive.
    const RADAR_LISTENS: std::time::Duration = std::time::Duration::from_millis(300);

    /// What the radar received, or `None`.
    fn received(radar: &std::net::UdpSocket) -> Option<Vec<u8>> {
        let mut buf = [0u8; 64];
        radar.recv(&mut buf).ok().map(|len| buf[..len].to_vec())
    }

    const CURVE_1: [u8; 8] = [0x12, 0x03, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00];

    /// Seen on a Q24D: in standby it keeps the curve it had, whatever it is
    /// sent, and takes one within half a second of being sent it in transmit.
    #[tokio::test]
    async fn a_sea_clutter_curve_asked_for_in_standby_is_sent_on_transmit() {
        let (mut receiver, radar) = commanded_quantum().await;
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);
        let _ = receiver
            .handle_control_update(super::ControlUpdate {
                reply_tx,
                control_value: super::ControlValue::new(ControlId::SeaClutterCurve, 1.into()),
            })
            .await;
        received(&radar).expect("sent at once as well, which the radar ignores");

        let standby = curve_status_report(false, 2);
        receiver.process_report(&standby).await.unwrap();
        assert_eq!(shown_curve(&receiver), Some(1.), "the request stays shown");
        assert_eq!(received(&radar), None);

        let transmits = curve_status_report(true, 2);
        receiver.process_report(&transmits).await.unwrap();
        assert_eq!(shown_curve(&receiver), Some(1.));
        assert_eq!(received(&radar).as_deref(), Some(&CURVE_1[..]));

        // Sent once; from here on the radar's own word counts
        receiver.process_report(&transmits).await.unwrap();
        assert_eq!(shown_curve(&receiver), Some(2.));
        assert_eq!(received(&radar), None);
    }

    #[tokio::test]
    async fn a_sea_clutter_curve_asked_for_in_transmit_is_not_held() {
        let (mut receiver, radar) = commanded_quantum().await;
        ask(&mut receiver, ControlId::SeaClutterCurve, 1);
        let transmits = curve_status_report(true, 2);
        receiver.process_report(&transmits).await.unwrap();
        received(&radar).unwrap();

        ask(&mut receiver, ControlId::SeaClutterCurve, 1);
        receiver.process_report(&transmits).await.unwrap();

        assert_eq!(shown_curve(&receiver), Some(2.));
        assert_eq!(received(&radar), None);
    }

    /// Whoever asked got an error, so the curve must not change later on.
    #[tokio::test]
    async fn a_refused_sea_clutter_curve_is_not_held() {
        let (mut receiver, radar) = commanded_quantum().await;
        let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel(1);
        let sender = receiver.command_sender.take();
        let _ = receiver
            .handle_control_update(super::ControlUpdate {
                reply_tx,
                control_value: super::ControlValue::new(ControlId::SeaClutterCurve, 1.into()),
            })
            .await;
        assert!(reply_rx.try_recv().unwrap().error.is_some());

        receiver.command_sender = sender;
        receiver
            .process_report(&curve_status_report(true, 2))
            .await
            .unwrap();
        assert_eq!(shown_curve(&receiver), Some(2.));
        assert_eq!(received(&radar), None);
    }

    #[tokio::test]
    async fn a_factory_reset_drops_the_held_sea_clutter_curve() {
        let (mut receiver, radar) = commanded_quantum().await;
        ask(&mut receiver, ControlId::SeaClutterCurve, 1);
        ask(&mut receiver, ControlId::RestoreDefaults, 1);

        receiver
            .process_report(&curve_status_report(true, 2))
            .await
            .unwrap();

        assert_eq!(shown_curve(&receiver), Some(2.));
        assert_eq!(received(&radar), None);
    }

    fn doppler_status_report(on: bool) -> [u8; 5] {
        let mut data = [0u8; 5];
        data[0..4].copy_from_slice(&0x0028_0030u32.to_le_bytes());
        data[4] = if on { 0x03 } else { 0x00 };
        data
    }

    /// A Doppler status report can arrive while the radar is held back, when
    /// there is no control for it to land on. The state must still reach the
    /// control when one is created, rather than the radar appearing with
    /// Doppler reading Off until the next report.
    ///
    /// The replay fixtures cannot show this: `set_instant_timing()` collapses
    /// the gap, so a later 0x280030 sets the control either way.
    #[test]
    fn a_doppler_report_during_the_hold_reaches_the_control() {
        use crate::radar::settings::ControlId;

        let mut receiver = test_receiver(/*doppler=*/ false);
        // The radar has Doppler and says it is on, both while still held back.
        receiver.process_features(&features_report(true));
        super::quantum::process_info_report(&mut receiver, &info_report("E70498"));
        super::quantum::process_doppler_report(&mut receiver, &doppler_status_report(true));
        assert!(
            receiver
                .common
                .info
                .controls
                .get(&ControlId::Doppler)
                .is_none(),
            "no control yet: the radar has not been published"
        );

        // Publishing it is what creates the control.
        super::quantum::process_status_report(&mut receiver, &STATUS_REPORT);

        assert_eq!(
            receiver
                .common
                .info
                .controls
                .get(&ControlId::Doppler)
                .and_then(|c| c.value())
                .and_then(|v| v.as_f64()),
            Some(1.0),
            "the Doppler state reported during the hold must reach the control"
        );
    }

    /// An MFD can have the radar mark only approaching or only receding
    /// echoes. Doppler is on then too, and the radar's marked pixels must be
    /// read as such rather than as its strongest echo.
    #[test]
    fn doppler_marking_one_direction_is_on() {
        use crate::radar::settings::ControlId;

        let mut receiver = test_receiver(/*doppler=*/ true);
        crate::brand::raymarine::settings::offer_doppler_control(
            &mut receiver.common.info.controls,
            crate::brand::raymarine::BaseModel::Quantum,
            true,
        );

        for (mode, on) in [(0x00, false), (0x01, true), (0x02, true), (0x03, true)] {
            let mut report = doppler_status_report(false);
            report[4] = mode;
            super::quantum::process_doppler_report(&mut receiver, &report);
            assert_eq!(receiver.doppler, on, "pixels, mode {mode}");
            assert_eq!(
                receiver
                    .common
                    .info
                    .controls
                    .get(&ControlId::Doppler)
                    .and_then(|c| c.value())
                    .and_then(|v| v.as_f64()),
                Some(f64::from(on)),
                "control, mode {mode}"
            );
        }
    }

    /// After a restart a Quantum's ranges come from saved settings, so it is
    /// visible before it has said what it can do. Its control set must still
    /// wait for the features report, and get the Doppler control the radar
    /// says it has (#775).
    #[test]
    fn a_quantum_with_saved_ranges_still_gets_its_doppler_control() {
        use crate::radar::range::{Range, Ranges};
        use crate::radar::settings::ControlId;

        let mut receiver = test_receiver(/*doppler=*/ false);
        receiver
            .common
            .set_ranges(Ranges::new(vec![Range::new(1852, 0)]));
        receiver.process_features(&features_report(true));
        super::quantum::process_info_report(&mut receiver, &info_report("E70498"));
        super::quantum::process_doppler_report(&mut receiver, &doppler_status_report(true));

        super::quantum::process_status_report(&mut receiver, &STATUS_REPORT);

        assert!(receiver.common.info.doppler);
        assert_eq!(
            receiver
                .common
                .info
                .controls
                .get(&ControlId::Doppler)
                .and_then(|c| c.value())
                .and_then(|v| v.as_f64()),
            Some(1.0),
            "the Doppler control is offered, with the state the radar reported"
        );
    }

    /// The radar's own features report decides, not the part-number table,
    /// for a radar whose ranges were restored too.
    #[test]
    fn a_quantum_with_saved_ranges_that_reports_no_doppler_gets_no_control() {
        use crate::radar::range::{Range, Ranges};
        use crate::radar::settings::ControlId;

        let mut receiver = test_receiver(/*doppler=*/ false);
        receiver
            .common
            .set_ranges(Ranges::new(vec![Range::new(1852, 0)]));
        receiver.process_features(&features_report(false));
        super::quantum::process_info_report(&mut receiver, &info_report("E70498"));

        super::quantum::process_status_report(&mut receiver, &STATUS_REPORT);

        assert!(!receiver.common.info.doppler);
        assert!(
            receiver
                .common
                .info
                .controls
                .get(&ControlId::Doppler)
                .is_none()
        );
    }

    /// A status report that comes before the features report does not decide
    /// the control set; the first one after it does.
    #[test]
    fn the_doppler_control_waits_for_the_features_report() {
        use crate::radar::settings::ControlId;

        let mut receiver = test_receiver(/*doppler=*/ false);
        super::quantum::process_info_report(&mut receiver, &info_report("E70498"));
        let has_doppler = |r: &super::RaymarineReportReceiver| {
            r.common.info.controls.get(&ControlId::Doppler).is_some()
        };

        super::quantum::process_status_report(&mut receiver, &STATUS_REPORT);
        assert!(!has_doppler(&receiver), "not before the features report");

        receiver.process_features(&features_report(true));
        assert!(
            !has_doppler(&receiver),
            "the features report only records it"
        );

        super::quantum::process_status_report(&mut receiver, &STATUS_REPORT);
        assert!(has_doppler(&receiver));
    }

    // ----- the ranges of a dual range radar with range restrictions -----

    /// Range B, the short range, may reach range A but not pass it, and
    /// range A may come down to range B but not below. The request that
    /// would break this is refused, and the other range is left alone.
    #[test]
    fn the_short_range_may_reach_the_long_range_but_not_pass_it() {
        use super::dual_range_refusal as refusal;
        use crate::radar::settings::ControlError;

        const A: bool = false;
        const B: bool = true;

        assert!(refusal(B, 926, 1852).is_none(), "below");
        assert!(refusal(B, 1852, 1852).is_none(), "equal");
        assert!(matches!(
            refusal(B, 2778, 1852),
            Some(ControlError::TooHigh(ControlId::Range, ..))
        ));

        assert!(refusal(A, 2778, 1852).is_none(), "above");
        assert!(refusal(A, 1852, 1852).is_none(), "equal");
        assert!(matches!(
            refusal(A, 926, 1852),
            Some(ControlError::TooLow(ControlId::Range, ..))
        ));

        // A range not reported yet restricts nothing
        assert!(refusal(B, 2778, 0).is_none());
    }

    /// A range request names a range by its index or by a distance.
    #[test]
    fn a_range_request_is_read_as_the_command_sender_reads_it() {
        use super::range_request_meters as meters;
        use crate::radar::range::{Range, Ranges};

        let ranges = Ranges::new(vec![
            Range::new(231, 0),
            Range::new(463, 1),
            Range::new(926, 2),
            Range::new(1852, 3),
        ]);
        assert_eq!(meters(&ranges, 2.), 926, "an index");
        assert_eq!(meters(&ranges, 926.), 926, "a distance");
        assert_eq!(meters(&ranges, 1000.), 1852, "the first range to reach it");
        assert_eq!(meters(&ranges, 99999.), 1852, "the longest at most");
    }

    // ----- holding a radar back until it says what it can do -----

    /// A radar is visible to clients once it has ranges, so a Quantum or an
    /// HD radar waits for its features report before getting any — but never
    /// for ever, and the other RD radars never wait at all.
    #[test]
    fn a_radar_waits_for_its_features_report_only_if_they_matter_and_not_indefinitely() {
        use super::MAX_WAIT_FOR_FEATURES;
        use super::{MAX_STATUS_REPORTS_WITHOUT_FEATURES as MAX, should_hold_for_features};
        use std::time::Duration;
        const SOON: Duration = Duration::ZERO;

        // A radar that waits and has not reported yet is held back...
        for n in 1..=MAX {
            assert!(
                should_hold_for_features(true, false, n, SOON),
                "status report {n} of {MAX} should still wait"
            );
        }
        // ...but only so long: an unobserved variant must not become
        // undiscoverable over a report we only assume it sends.
        assert!(
            !should_hold_for_features(true, false, MAX + 1, SOON),
            "past the report limit the radar is shown anyway"
        );
        // Nor may a radar whose reports trickle in wait for ever, so the
        // deadline releases it however few reports have arrived.
        assert!(
            !should_hold_for_features(true, false, 1, MAX_WAIT_FOR_FEATURES),
            "past the deadline the radar is shown however few reports came"
        );

        // Once the report is in there is nothing to wait for.
        assert!(!should_hold_for_features(true, true, 1, SOON));

        // A radar whose features only add a control is never held back.
        for n in 1..=MAX + 1 {
            assert!(!should_hold_for_features(false, false, n, SOON));
        }
    }

    // ----- heartbeat ticks (stand-down, issue #664) -----

    #[test]
    fn every_fifth_heartbeat_carries_the_extended_keep_alive() {
        let sent: Vec<(bool, bool)> = (0..10).map(|n| heartbeats_for_tick(false, n)).collect();
        assert!(sent.iter().all(|(heartbeat, _)| *heartbeat));
        let extended: Vec<u32> = (0..10u32)
            .filter(|n| heartbeats_for_tick(false, *n).1)
            .collect();
        assert_eq!(extended, vec![4, 9]);
    }

    #[test]
    fn standing_down_sends_no_keep_alive_at_all() {
        for n in 0..10 {
            assert_eq!(heartbeats_for_tick(true, n), (false, false));
        }
    }

    #[test]
    fn resuming_picks_the_cadence_up_where_it_left_off() {
        // Four heartbeats sent, then a stand-down; the first tick after
        // resuming is the fifth and carries the extended keep-alive.
        assert_eq!(heartbeats_for_tick(true, 4), (false, false));
        assert_eq!(heartbeats_for_tick(false, 4), (true, true));
    }

    /// Drive a `pending_transmit` flag through the same two decisions the
    /// receiver applies — arm on a Power request (`note_power_request`), and
    /// re-send on a status report (`maybe_reapply_transmit`, which clears the
    /// flag once it fires). Returns (final pending flag, number of transmit
    /// re-sends) for a sequence of (power request, reported status) steps.
    fn run_flow(steps: &[(Option<Power>, Option<Power>)]) -> (bool, u32) {
        let mut pending = false;
        let mut resends = 0;
        for &(request, reported) in steps {
            if let Some(req) = request
                && let Some(p) = transmit_should_defer(req, reported)
            {
                pending = p;
            }
            if should_reapply_transmit(pending, reported) {
                pending = false;
                resends += 1;
            }
        }
        (pending, resends)
    }

    #[test]
    fn off_to_transmit_reapplies_once_at_standby() {
        // Ask for transmit while off, radar stays off/preparing for a while,
        // then reports standby -> exactly one re-send, flag cleared.
        let (pending, resends) = run_flow(&[
            (Some(Power::Transmit), Some(Power::Off)),
            (None, Some(Power::Off)),
            (None, Some(Power::Preparing)),
            (None, Some(Power::Standby)),
            (None, Some(Power::Standby)),
        ]);
        assert!(!pending);
        assert_eq!(resends, 1);
    }

    #[test]
    fn standby_request_cancels_pending_reapply() {
        // Transmit-from-off arms it, but the user then asks for standby before
        // the radar boots -> no re-send when standby finally arrives.
        let (pending, resends) = run_flow(&[
            (Some(Power::Transmit), Some(Power::Off)),
            (Some(Power::Standby), Some(Power::Off)),
            (None, Some(Power::Standby)),
        ]);
        assert!(!pending);
        assert_eq!(resends, 0);
    }

    #[test]
    fn standby_to_transmit_does_not_reapply() {
        // Standby -> transmit is honoured immediately; nothing is deferred.
        let (pending, resends) = run_flow(&[
            (Some(Power::Transmit), Some(Power::Standby)),
            (None, Some(Power::Standby)),
        ]);
        assert!(!pending);
        assert_eq!(resends, 0);
    }

    #[test]
    fn transmit_from_off_or_unknown_defers() {
        // Off or not-yet-reported: the radar is booting, so a transmit
        // request must be re-applied once it reaches standby.
        assert_eq!(transmit_should_defer(Power::Transmit, None), Some(true));
        assert_eq!(
            transmit_should_defer(Power::Transmit, Some(Power::Off)),
            Some(true)
        );
    }

    #[test]
    fn transmit_while_awake_is_not_deferred() {
        // Standby -> transmit is honoured immediately; transmit while already
        // transmitting is a no-op — neither should arm the pending flag.
        assert_eq!(
            transmit_should_defer(Power::Transmit, Some(Power::Standby)),
            Some(false)
        );
        assert_eq!(
            transmit_should_defer(Power::Transmit, Some(Power::Transmit)),
            Some(false)
        );
    }

    #[test]
    fn standby_or_off_cancels_pending_transmit() {
        assert_eq!(transmit_should_defer(Power::Standby, None), Some(false));
        assert_eq!(transmit_should_defer(Power::Off, None), Some(false));
    }

    #[test]
    fn other_states_leave_pending_unchanged() {
        assert_eq!(transmit_should_defer(Power::Preparing, None), None);
        assert_eq!(transmit_should_defer(Power::Fault, None), None);
    }
}
