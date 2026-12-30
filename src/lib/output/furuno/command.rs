//! The connections a display works the emulated DRS radome over.
//!
//! A display first connects to TCP port 10010 and quotes Furuno's copyright
//! line; the radar answers with the port its commands are taken on. On that
//! port the two exchange lines of text: the display sets (`$S`) and asks
//! (`$R`), the radar reports (`$N`). The number after the letter says what,
//! the same for all three.
//!
//! A radar reports a setting when it is asked, when it is set, and when it
//! changes by itself. Here every connection compares the source radar's
//! state with what it last told its display once a second, which covers a
//! change made from anywhere.
//!
//! A line about one of a dual range radar's ranges says which in a field of
//! its own, 0 or 1; where that field sits differs by what the line is about.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::furuno::protocol::{
    BASE_PORT, BEACON_PORT, KEEP_ALIVE, LOGIN_EXPECTED_HEADER, LOGIN_MESSAGE,
};
use crate::output::{Replies, next_reply, supersede};
use crate::radar::settings::{ControlId, ControlValue};
use crate::radar::{Power, RadarError};

use super::{FIRST_RANGE, Model, Range, SECOND_RANGE, Shared, WireRange};

/// The port commands are taken on, as the login reply gives it: an offset
/// from [`BASE_PORT`]. A DRS gives this one.
const COMMAND_PORT_OFFSET: u16 = 100;

/// How often a connection looks whether the radar's state changed.
const STATE_INTERVAL: Duration = Duration::from_secs(1);
/// How long after a set the display is told what the radar made of it. The
/// second range takes a few seconds to follow the first.
const SETTLE_TIME: Duration = Duration::from_secs(5);
/// How often the radar says it is still there. A display does the same.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);
/// Replies to forwarded commands that may queue up before they are read.
const REPLY_CHANNEL_DEPTH: usize = 16;

/// How long a display gets to send its login. One sends it at once.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest line a display is read up to. Its lines are a few dozen
/// bytes; a peer that sends more without ending the line is not a display.
const MAX_LINE_LENGTH: usize = 1024;

/// What a line is about.
const RANGE: &str = "62";
const GAIN: &str = "63";
const SEA: &str = "64";
const RAIN: &str = "65";
const POWER: &str = "69";
const MODULES: &str = "96";
const BLIND_SECTOR: &str = "77";
const ON_TIME: &str = "8E";
const TRANSMIT_TIME: &str = "8F";
const TARGET_ANALYZER: &str = "EF";

/// `$N69` states. A radar that is warming up reports 0.
const POWER_WARMING_UP: u8 = 0;
const POWER_STANDBY: u8 = 1;
const POWER_TRANSMIT: u8 = 2;

impl Model {
    /// The part numbers and firmware versions of the radome's parts. A
    /// display takes the model from the first part number.
    fn modules(self) -> &'static str {
        match self {
            Self::Drs4dl => "$N96,0359367-01.03,,,,,,",
            Self::Drs4dNxt => "$N96,0359360-01.05,0359358-01.01,0359359-01.01,0359361-01.05,,,",
        }
    }
}

/// No sector is blanked. A display that gets no answer keeps drawing the
/// sectors of the radar it showed before. Those of the source radar are not
/// passed on: its own displays set them.
const NO_BLIND_SECTOR: &str = "$N77,0,0,0,0,0";

/// The listeners for the login and for commands.
pub(super) fn listen(
    local_addr: Ipv4Addr,
) -> std::io::Result<(std::net::TcpListener, std::net::TcpListener)> {
    let bind = |port| {
        let listener = std::net::TcpListener::bind(SocketAddrV4::new(local_addr, port))?;
        listener.set_nonblocking(true)?;
        Ok::<_, std::io::Error>(listener)
    };
    Ok((bind(BEACON_PORT)?, bind(BASE_PORT + COMMAND_PORT_OFFSET)?))
}

pub(super) async fn run(
    (login, commands): (std::net::TcpListener, std::net::TcpListener),
    shared: Arc<Shared>,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let login = TcpListener::from_std(login)?;
    let commands = TcpListener::from_std(commands)?;
    // Dropped with this task, which ends the connections with it.
    let mut connections = JoinSet::new();

    loop {
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            Ok((stream, _)) = login.accept() => {
                connections.spawn(answer_login(stream));
            }
            Ok((stream, peer)) = commands.accept() => {
                log::info!("DRS: display {} connected", peer.ip());
                let shared = shared.clone();
                connections.spawn(async move {
                    let ended = Connection::new(shared).serve(stream).await;
                    log::info!("DRS: display {} disconnected: {ended}", peer.ip());
                });
            }
            Some(_) = connections.join_next() => {}
        }
    }
}

/// What the radar answers a login with: the port commands are taken on.
fn login_reply() -> Vec<u8> {
    let mut reply = LOGIN_EXPECTED_HEADER.to_vec();
    reply.extend_from_slice(&COMMAND_PORT_OFFSET.to_be_bytes());
    reply.extend_from_slice(&[0, 0]);
    reply
}

/// Answer a login. A peer that does not send one in time is dropped, so it
/// does not hold its connection for good.
async fn answer_login<S: AsyncReadExt + AsyncWriteExt + Unpin>(mut stream: S) {
    let mut message = vec![0; LOGIN_MESSAGE.len()];
    let read = tokio::time::timeout(LOGIN_TIMEOUT, stream.read_exact(&mut message)).await;
    if matches!(read, Ok(Ok(_))) && message == *LOGIN_MESSAGE {
        let _ = stream.write_all(&login_reply()).await;
    }
}

/// Read on to the end of a line, into what `line` already holds of it. An
/// error for a line that grows beyond [`MAX_LINE_LENGTH`].
async fn read_line<R: AsyncBufReadExt + Unpin>(
    read: &mut R,
    line: &mut Vec<u8>,
) -> std::io::Result<()> {
    let room = (MAX_LINE_LENGTH - line.len()) as u64;
    match read.take(room).read_until(b'\n', line).await? {
        0 => Err(std::io::ErrorKind::UnexpectedEof.into()),
        _ if line.ends_with(b"\n") => Ok(()),
        _ if line.len() >= MAX_LINE_LENGTH => Err(std::io::ErrorKind::InvalidData.into()),
        // The peer closed in the middle of a line.
        _ => Err(std::io::ErrorKind::UnexpectedEof.into()),
    }
}

/// The settings a display is told of, as the lines that tell it.
#[derive(Default, PartialEq)]
struct Reported {
    power: String,
    range: Option<String>,
    gain: String,
    sea: String,
    rain: String,
    /// Only an NXT has Target Analyzer to report.
    target_analyzer: Option<String>,
}

impl Reported {
    fn of(shared: &Shared, range: &Range) -> Self {
        let id = range.id;
        let shared_model = shared.model();
        let shared = range;
        let power = shared
            .control(ControlId::Power)
            .and_then(|v| Power::from_value(&json!(v as i64)).ok())
            .unwrap_or(Power::Standby);
        let power = match power {
            Power::Transmit => POWER_TRANSMIT,
            Power::Preparing => POWER_WARMING_UP,
            // A radar that is off or faulted cannot be reached through the
            // display either way; the picture stopping says the rest.
            _ => POWER_STANDBY,
        };
        let level = |id| shared.control(id).unwrap_or_default().clamp(0., 100.) as u8;
        let auto = |id| u8::from(shared.control_auto(id));
        // Rain filtering switched off is level 0 to a DRS.
        let rain = match shared.control_enabled(ControlId::Rain) {
            Some(false) => 0,
            _ => level(ControlId::Rain),
        };
        Self {
            power: format!("$N{POWER},{power},{id},0,0,0,0"),
            range: shared.range().map(|range| range_line(range, id)),
            gain: format!(
                "$N{GAIN},{},{},{id},80,0",
                auto(ControlId::Gain),
                level(ControlId::Gain)
            ),
            sea: format!(
                "$N{SEA},{},{},50,{id},0,0",
                auto(ControlId::Sea),
                level(ControlId::Sea)
            ),
            rain: format!("$N{RAIN},{},{rain},0,{id},0,0", auto(ControlId::Rain)),
            // The mode is Target, the one every radar with Doppler has.
            target_analyzer: (shared_model == Model::Drs4dNxt).then(|| {
                format!(
                    "$N{TARGET_ANALYZER},{},0,{id}",
                    u8::from(shared.doppler_on())
                )
            }),
        }
    }

    /// The second range of an NXT that shows a radar with one range. A
    /// display asks after it whatever the radar is used for, and takes the
    /// radar for lost when it gets no answer; this range is in standby, and
    /// stays there.
    fn of_idle_second(shared: &Shared) -> Self {
        let id = SECOND_RANGE;
        Self {
            power: format!("$N{POWER},{POWER_STANDBY},{id},0,0,0,0"),
            range: shared.first.range().map(|range| range_line(range, id)),
            gain: format!("$N{GAIN},0,0,{id},80,0"),
            sea: format!("$N{SEA},0,0,50,{id},0,0"),
            rain: format!("$N{RAIN},0,0,0,{id},0,0"),
            target_analyzer: Some(format!("$N{TARGET_ANALYZER},0,0,{id}")),
        }
    }

    /// What a display is told of the range a Furuno calls `id`, if the
    /// emulated radar has it.
    fn of_id(shared: &Shared, id: u8) -> Option<Self> {
        match shared.range(id) {
            Some(range) => Some(Self::of(shared, range)),
            None if id == SECOND_RANGE && shared.model() == Model::Drs4dNxt => {
                Some(Self::of_idle_second(shared))
            }
            None => None,
        }
    }

    fn lines(&self) -> impl Iterator<Item = &String> {
        [&self.power, &self.gain, &self.sea, &self.rain]
            .into_iter()
            .chain(&self.range)
            .chain(&self.target_analyzer)
    }

    /// The line about `what`, if there is one.
    fn line(&self, what: &str) -> Option<&String> {
        match what {
            POWER => Some(&self.power),
            RANGE => self.range.as_ref(),
            GAIN => Some(&self.gain),
            SEA => Some(&self.sea),
            RAIN => Some(&self.rain),
            TARGET_ANALYZER => self.target_analyzer.as_ref(),
            _ => None,
        }
    }
}

fn range_line(range: WireRange, id: u8) -> String {
    format!("$N{RANGE},{},{},{id}", range.index, range.unit)
}

/// A set that the display was told is done, before the radar had done it.
struct Echoed {
    range: u8,
    what: String,
    at: Instant,
}

/// One display's command connection.
struct Connection {
    shared: Arc<Shared>,
    /// What this display was last told of each range.
    told: [Reported; 2],
    /// The sets whose outcome the display is still to be told.
    echoed: Vec<Echoed>,
    reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
    reply_rx: tokio::sync::mpsc::Receiver<ControlValue>,
    /// The answer awaited to the last range asked for, of each range.
    range_replies: [Option<Replies>; 2],
}

impl Connection {
    fn new(shared: Arc<Shared>) -> Self {
        let (reply_tx, reply_rx) = tokio::sync::mpsc::channel(REPLY_CHANNEL_DEPTH);
        Self {
            shared,
            told: Default::default(),
            echoed: Vec::new(),
            reply_tx,
            reply_rx,
            range_replies: Default::default(),
        }
    }

    /// Serve the display until it or mayara ends the connection. Returns
    /// why it ended.
    async fn serve(mut self, stream: TcpStream) -> std::io::Error {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let mut line = Vec::new();
        let mut state = tokio::time::interval(STATE_INTERVAL);
        let mut keep_alive = tokio::time::interval(KEEP_ALIVE_INTERVAL);

        // A radar speaks first, and a display waits for it.
        let mut out = vec![self.shared.model().modules().to_string()];
        loop {
            let [first_reply, second_reply] = &mut self.range_replies;
            for line in out.drain(..) {
                log::trace!("DRS: > {line}");
                if let Err(e) = write.write_all(format!("{line}\r\n").as_bytes()).await {
                    return e;
                }
            }
            tokio::select! {
                Some(reply) = self.reply_rx.recv() => self.answered(&reply),
                reply = next_reply(first_reply) => self.range_answered(FIRST_RANGE, reply),
                reply = next_reply(second_reply) => self.range_answered(SECOND_RANGE, reply),
                _ = state.tick() => {
                    // A display stays silent for longer than a plotter is
                    // taken to be gone after; its connection says it is
                    // there.
                    self.shared.plotter.heard();
                    out = self.changes();
                }
                _ = keep_alive.tick() => {
                    if let Err(e) = write.write_all(KEEP_ALIVE.as_bytes()).await {
                        return e;
                    }
                }
                received = read_line(&mut read, &mut line) => {
                    if let Err(e) = received {
                        return e;
                    }
                    out = self.handle(&String::from_utf8_lossy(&line));
                    line.clear();
                }
            }
        }
    }

    /// Take the radar's answer to a command. The display was told the
    /// setting it asked for when it asked; if the radar refused, it is told
    /// the whole state again, which puts that right.
    fn answered(&mut self, reply: &ControlValue) {
        log_rejection(reply);
        if reply.error.is_some() {
            self.told = Default::default();
        }
    }

    /// The lines for what changed since this display was last told, and for
    /// what became of the settings it asked for a while ago. Those are told
    /// changed or not: when the radar did not act on one, nothing changed,
    /// but the display took the echo for its answer.
    fn changes(&mut self) -> Vec<String> {
        let mut changed = Vec::new();
        let (settled, waiting) = std::mem::take(&mut self.echoed)
            .into_iter()
            .partition(|echoed| echoed.at.elapsed() >= SETTLE_TIME);
        self.echoed = waiting;
        let settled: Vec<Echoed> = settled;
        for id in [FIRST_RANGE, SECOND_RANGE] {
            let Some(now) = Reported::of_id(&self.shared, id) else {
                continue;
            };
            let told = &mut self.told[id as usize];
            let echoed = |line: &String| {
                settled
                    .iter()
                    .any(|echoed| echoed.range == id && now.line(&echoed.what) == Some(line))
            };
            changed.extend(
                now.lines()
                    .filter(|line| echoed(line) || !told.lines().any(|told| told == *line))
                    .cloned(),
            );
            *told = now;
        }
        changed
    }

    /// Act on one line from the display, and return the lines to answer
    /// with.
    fn handle(&mut self, line: &str) -> Vec<String> {
        // A keep-alive has no line ending, so it sits in front of the line
        // that follows it.
        let Some(start) = line.find('$') else {
            return Vec::new();
        };
        let line = line[start..].trim_end();
        log::trace!("DRS: < {line}");
        let (Some(kind), Some(rest)) = (line.get(1..2), line.get(2..)) else {
            return Vec::new();
        };
        let mut fields = rest.split(',');
        let what = fields.next().unwrap_or_default();
        let fields: Vec<&str> = fields.collect();

        match kind {
            "R" if what == MODULES => vec![self.shared.model().modules().to_string()],
            "R" if what == BLIND_SECTOR => vec![NO_BLIND_SECTOR.to_string()],
            // Unanswered, a display keeps showing the hours of the radar it
            // showed before. A radar that does not count them has none.
            "R" if what == ON_TIME => vec![self.seconds(ON_TIME, ControlId::OperatingTime)],
            "R" if what == TRANSMIT_TIME => {
                vec![self.seconds(TRANSMIT_TIME, ControlId::TransmitTime)]
            }
            // What is asked of a range the radar does not have is left
            // alone.
            "R" => Reported::of_id(&self.shared, range_id(what, &fields))
                .and_then(|reported| reported.line(what).cloned())
                .into_iter()
                .collect(),
            "S" => self.set(what, &fields, line),
            _ => Vec::new(),
        }
    }

    /// The radar answered the range asked for on range `id`, or is done with
    /// the request.
    fn range_answered(&mut self, id: u8, reply: Option<ControlValue>) {
        let Some(reply) = reply else {
            self.range_replies[id as usize] = None;
            return;
        };
        self.answered(&reply);
        if reply.error.is_some()
            && let Some(range) = self.shared.range(id)
        {
            range.pending_range.clear();
        }
    }

    /// The report of a time the source radar counts in seconds.
    fn seconds(&self, what: &str, id: ControlId) -> String {
        let seconds = self.shared.first.control(id).unwrap_or_default().max(0.) as u64;
        format!("$N{what},{seconds}")
    }

    /// Pass a `$S` on to the radar. A radar answers a set with the same
    /// line as a report; what the radar makes of it follows as a change.
    fn set(&mut self, what: &str, fields: &[&str], line: &str) -> Vec<String> {
        let shared = self.shared.clone();
        let id = range_id(what, fields);
        let Some(asked) = shared.range(id) else {
            log::debug!("DRS command: {line} is of a range the radar does not have");
            return Vec::new();
        };
        // The two ranges share a transmitter: power is passed to the first
        // range, and from there to the second.
        let range = if what == POWER { &shared.first } else { asked };
        let Some(control) = decode(what, fields, range) else {
            log::debug!("DRS command: {line} is not passed on");
            return Vec::new();
        };
        log::debug!("DRS command: {line} -> {control:?}");
        let range_m = (control.id == ControlId::Range)
            .then(|| control.as_f64().ok())
            .flatten();
        let reply_tx = match range_m {
            Some(_) => {
                let (tx, rx) = tokio::sync::mpsc::channel(1);
                supersede(&mut self.range_replies[id as usize], rx, log_rejection);
                tx
            }
            None => self.reply_tx.clone(),
        };
        if let Err(e) = range
            .controls
            .process_plotter_request(control.clone(), reply_tx)
        {
            log::warn!("DRS command: {line} cannot be forwarded: {e}");
            return Vec::new();
        }
        // The range is reported as wanted until the radar acts on it, see
        // `PendingRange`.
        if let Some(meters) = range_m {
            range.pending_range.set(meters as u32);
        }
        self.follow_on_second(id, &control);
        self.echoed
            .retain(|echoed| (echoed.range, echoed.what.as_str()) != (id, what));
        self.echoed.push(Echoed {
            range: id,
            what: what.to_string(),
            at: Instant::now(),
        });
        vec![line.replacen("$S", "$N", 1)]
    }

    /// What a set means for the second range, beyond what was passed on.
    fn follow_on_second(&self, id: u8, control: &ControlValue) {
        let shared = &self.shared;
        let transmit = ControlValue::new(ControlId::Power, json!(Power::Transmit as u32));
        let transmits = is_transmit(control);
        // A radar has no switch for its second range: it sends it from the
        // moment a display sets its range or has it transmit.
        if id == SECOND_RANGE && (control.id == ControlId::Range || transmits) {
            shared.second_shown.store(true, Ordering::Relaxed);
        }
        match control.id {
            // The two ranges share a transmitter: the second transmits when
            // the first does, once it is shown. While the first is still on
            // its way there, what follows it sees that the second is shown.
            ControlId::Range if id == SECOND_RANGE && shared.first.transmits() => {
                self.pass_to_second(shared, transmit);
            }
            // And to standby with it, shown or not.
            ControlId::Power => {
                if let Some(second) = shared.range(SECOND_RANGE) {
                    let power = if transmits {
                        Power::Transmit
                    } else {
                        Power::Standby
                    };
                    let displays = shared.clone();
                    shared.second_follows.follow(
                        shared.first.controls.clone(),
                        second.controls.clone(),
                        power,
                        move || displays.second_shown().is_some(),
                        self.reply_tx.clone(),
                    );
                }
            }
            _ => {}
        }
    }

    fn pass_to_second(&self, shared: &Shared, control: ControlValue) {
        let Some(second) = shared.range(SECOND_RANGE) else {
            return;
        };
        let what = control.id;
        if let Err(e) = second
            .controls
            .process_plotter_request(control, self.reply_tx.clone())
        {
            log::warn!("DRS command: {what:?} of the second range cannot be forwarded: {e}");
        }
    }
}

fn is_transmit(control: &ControlValue) -> bool {
    control.id == ControlId::Power && control.value == Some(json!(Power::Transmit as u32))
}

fn log_rejection(reply: &ControlValue) {
    if let Some(error) = &reply.error {
        log::warn!("DRS command: {:?} rejected: {error}", reply.id);
    }
}

/// The range a line is about. Which field says so differs by what the line
/// is about; a line that does not say is about the first.
fn range_id(what: &str, fields: &[&str]) -> u8 {
    let at = match what {
        POWER => 1,
        RANGE | GAIN | TARGET_ANALYZER => 2,
        SEA | RAIN => 3,
        _ => return FIRST_RANGE,
    };
    fields
        .get(at)
        .and_then(|id| id.parse().ok())
        .unwrap_or(FIRST_RANGE)
}

/// The control change a `$S` asks for, if it is one the emulation passes
/// on.
fn decode(what: &str, fields: &[&str], shared: &Range) -> Option<ControlValue> {
    let number = |at: usize| fields.get(at)?.parse::<i32>().ok();
    match what {
        POWER => {
            let power = match number(0)? as u8 {
                POWER_STANDBY => Power::Standby,
                POWER_TRANSMIT => Power::Transmit,
                _ => return None,
            };
            Some(ControlValue::new(ControlId::Power, json!(power as u32)))
        }
        RANGE => {
            let range = WireRange {
                index: number(0)?,
                unit: number(1)?,
            };
            let meters = range.meters()?;
            shared.range_unit.store(range.unit, Ordering::Relaxed);
            Some(ControlValue::new(ControlId::Range, json!(meters)))
        }
        GAIN => Some(level(ControlId::Gain, number(0)? != 0, number(1)?)),
        SEA => Some(level(ControlId::Sea, number(0)? != 0, number(1)?)),
        // A DRS has no rain switch: no rain filtering is level 0.
        RAIN => Some(ControlValue {
            enabled: shared
                .control_enabled(ControlId::Rain)
                .map(|_| number(1) != Some(0)),
            ..level(ControlId::Rain, false, number(1)?)
        }),
        // `$SEF,{on},{mode},0,1`. A radar with several Doppler modes keeps
        // the one it is in when it is switched on again.
        TARGET_ANALYZER if shared.has_doppler() => {
            let mode = match (number(0)? != 0, shared.control(ControlId::Doppler)) {
                (false, _) => DOPPLER_OFF,
                (true, Some(mode)) if mode > DOPPLER_OFF => mode,
                (true, _) => DOPPLER_FIRST_MODE,
            };
            Some(ControlValue::new(ControlId::Doppler, json!(mode)))
        }
        _ => None,
    }
}

/// Values of mayara's Doppler control: off, and the first of a radar's modes.
const DOPPLER_OFF: f64 = 0.;
const DOPPLER_FIRST_MODE: f64 = 1.;

/// A control switched to automatic, or set to a level by hand.
fn level(id: ControlId, automatic: bool, percent: i32) -> ControlValue {
    if automatic {
        ControlValue {
            auto: Some(true),
            value: None,
            ..ControlValue::new(id, serde_json::Value::Null)
        }
    } else {
        ControlValue {
            auto: Some(false),
            ..ControlValue::new(id, json!(percent as f64))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brand::furuno::protocol::WIRE_UNIT_KM;
    use crate::output::furuno::tests::{controls, nxt_with_two_ranges};
    use crate::radar::settings::{ControlUpdate, SharedControls};

    type Updates = tokio::sync::broadcast::Receiver<ControlUpdate>;

    fn connection() -> Connection {
        Connection::new(Arc::new(Shared::new(controls(), Model::Drs4dl)))
    }

    #[test]
    fn a_login_is_answered_with_the_command_port() {
        // What a DRS radome answers, and mayara's own Furuno client reads.
        assert_eq!(
            login_reply(),
            [
                0x09, 0x01, 0x00, 0x0c, 0x01, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00
            ]
        );
    }

    #[test]
    fn a_new_display_is_told_the_whole_state() {
        let mut connection = connection();
        connection
            .shared
            .first
            .controls
            .set(&ControlId::Range, 1389., None)
            .unwrap();

        let mut lines = connection.changes();
        lines.sort();
        assert_eq!(
            lines,
            [
                "$N62,3,0,0",
                "$N63,0,0,0,80,0",
                "$N64,0,0,50,0,0,0",
                "$N65,0,0,0,0,0,0",
                "$N69,1,0,0,0,0,0",
            ]
        );
        assert!(connection.changes().is_empty(), "told once");
    }

    #[test]
    fn a_change_made_elsewhere_is_reported() {
        let mut connection = connection();
        connection.changes();

        connection
            .shared
            .first
            .controls
            .set(&ControlId::Gain, 42., None)
            .unwrap();
        assert_eq!(connection.changes(), ["$N63,0,42,0,80,0"]);
    }

    #[test]
    fn a_question_is_answered_with_the_setting() {
        let mut connection = connection();
        assert_eq!(connection.handle("$R69,0\r\n"), ["$N69,1,0,0,0,0,0"]);
        assert_eq!(
            connection.handle("$R96\n"),
            ["$N96,0359367-01.03,,,,,,"],
            "TimeZero ends this one with a line feed only"
        );
        assert!(connection.handle("$R7E,0,0\r\n").is_empty());
        assert_eq!(connection.handle("$R77,0,0,0,0,0\r\n"), ["$N77,0,0,0,0,0"]);
        assert_eq!(
            connection.handle("$R8F,0\r\n"),
            ["$N8F,0"],
            "a radar that does not count its hours"
        );
        assert!(
            connection.handle("$R62,0,0,1\r\n").is_empty(),
            "a DRS4DL has no second range"
        );
    }

    #[test]
    fn a_set_is_passed_on_and_echoed() {
        let mut connection = connection();
        let mut updates = connection.shared.first.controls.control_update_subscribe();

        // As TimeZero sent it to a DRS radome.
        assert_eq!(
            connection.handle("$S69,2,0,0,0,0,0\r\n"),
            ["$N69,2,0,0,0,0,0"]
        );
        let control = updates.try_recv().unwrap().control_value;
        assert_eq!(control.id, ControlId::Power);
        assert_eq!(control.as_f64().unwrap(), Power::Transmit as u32 as f64);
    }

    #[test]
    fn a_refused_command_has_the_display_told_the_state_again() {
        let mut connection = connection();
        let told = connection.changes();
        assert!(connection.changes().is_empty());

        let mut refused = ControlValue::new(ControlId::Gain, json!(50));
        refused.error = Some("no automatic gain".to_string());
        connection.answered(&refused);
        assert_eq!(connection.changes(), told);
    }

    #[test]
    fn an_accepted_command_changes_nothing_the_display_was_told() {
        let mut connection = connection();
        connection.changes();

        connection.answered(&ControlValue::new(ControlId::Gain, json!(50)));
        assert!(connection.changes().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_does_not_log_in_is_dropped() {
        let (ours, mut theirs) = tokio::io::duplex(64);
        let login = tokio::spawn(answer_login(ours));

        tokio::time::sleep(LOGIN_TIMEOUT + Duration::from_secs(1)).await;
        assert!(login.is_finished());
        let mut answer = Vec::new();
        theirs.read_to_end(&mut answer).await.unwrap();
        assert!(answer.is_empty());
    }

    #[tokio::test]
    async fn a_login_is_answered() {
        let (ours, mut theirs) = tokio::io::duplex(64);
        theirs.write_all(&LOGIN_MESSAGE).await.unwrap();
        answer_login(ours).await;

        let mut answer = Vec::new();
        theirs.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, login_reply());
    }

    #[tokio::test]
    async fn a_line_is_read_whole_however_it_arrives() {
        let mut line = Vec::new();
        let mut first: &[u8] = b"$S69,2";
        // The peer has more to send: the line is not over.
        let partial = read_line(&mut first, &mut line).await;
        assert_eq!(
            partial.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );

        let mut rest: &[u8] = b",0,0\r\n$S62";
        read_line(&mut rest, &mut line).await.unwrap();
        assert_eq!(line, b"$S69,2,0,0\r\n");
    }

    #[tokio::test]
    async fn a_line_without_an_end_is_not_read_for_ever() {
        let endless = vec![b'x'; 4 * MAX_LINE_LENGTH];
        let mut read: &[u8] = &endless;
        let mut line = Vec::new();

        let ended = read_line(&mut read, &mut line).await;
        assert_eq!(ended.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(line.len(), MAX_LINE_LENGTH);
    }

    #[test]
    fn a_keep_alive_before_a_line_is_skipped() {
        let mut connection = connection();
        let _updates = connection.shared.first.controls.control_update_subscribe();
        let line = format!("{KEEP_ALIVE}$S63,0,42,0,80,0\r\n");
        assert_eq!(connection.handle(&line), ["$N63,0,42,0,80,0"]);
        assert!(connection.handle(KEEP_ALIVE).is_empty());
    }

    #[tokio::test]
    async fn a_range_is_taken_in_the_displays_unit_and_reported_in_it() {
        let mut connection = connection();
        let mut updates = connection.shared.first.controls.control_update_subscribe();

        assert_eq!(connection.handle("$S62,12,0,0\r\n"), ["$N62,12,0,0"]);
        let control = updates.try_recv().unwrap().control_value;
        assert_eq!(control.as_f64().unwrap(), 29632.0, "16 NM");
        assert_eq!(
            connection.shared.first.range(),
            Some(WireRange { index: 12, unit: 0 }),
            "reported before the radar acts"
        );

        connection.handle(&format!("$S62,4,{WIRE_UNIT_KM},0\r\n"));
        assert_eq!(
            updates.try_recv().unwrap().control_value.as_f64().unwrap(),
            1000.0
        );
        assert_eq!(connection.shared.first.range().unwrap().unit, WIRE_UNIT_KM);
    }

    #[tokio::test]
    async fn a_range_that_cannot_be_forwarded_is_not_echoed() {
        // Nobody takes commands for the radar: its receiver is gone.
        let mut connection = connection();
        assert!(connection.handle("$S62,12,0,0\r\n").is_empty());
        assert_eq!(connection.shared.first.range(), None);
    }

    #[test]
    fn gain_and_sea_take_a_level_or_automatic() {
        let shared = Shared::new(controls(), Model::Drs4dl);
        let shared = &shared.first;
        let gain = decode(GAIN, &["0", "42", "0", "80", "0"], shared).unwrap();
        assert_eq!((gain.auto, gain.value), (Some(false), Some(json!(42.))));

        let sea = decode(SEA, &["1", "30", "50", "0", "0", "0"], shared).unwrap();
        assert_eq!(
            (sea.id, sea.auto, sea.value),
            (ControlId::Sea, Some(true), None)
        );
    }

    #[tokio::test]
    async fn the_second_range_of_a_radar_with_one_is_left_alone() {
        let mut connection = connection();
        let mut updates = connection.shared.first.controls.control_update_subscribe();
        assert!(connection.handle("$S62,12,0,1\r\n").is_empty());
        assert!(connection.handle("$S63,0,42,1,80,0\r\n").is_empty());
        assert!(
            connection.handle("$SEF,1,0,0,1\r\n").is_empty(),
            "no Doppler"
        );
        assert!(updates.try_recv().is_err());
    }

    fn nxt_connection() -> (Connection, SharedControls) {
        let (shared, second) = nxt_with_two_ranges();
        (Connection::new(shared), second)
    }

    #[test]
    fn an_nxt_says_it_is_one_and_reports_both_ranges() {
        let (mut connection, second) = nxt_connection();
        assert_eq!(
            connection.handle("$R96\r\n"),
            ["$N96,0359360-01.05,0359358-01.01,0359359-01.01,0359361-01.05,,,"]
        );
        second.set(&ControlId::Gain, 42., None).unwrap();

        let lines = connection.changes();
        assert!(lines.contains(&"$N63,0,0,0,80,0".to_string()));
        assert!(lines.contains(&"$N63,0,42,1,80,0".to_string()));
        assert!(lines.contains(&"$N69,1,1,0,0,0,0".to_string()));
        assert!(lines.contains(&"$NEF,0,0,0".to_string()));
        assert_eq!(connection.handle("$R63,0,0,1\r\n"), ["$N63,0,42,1,80,0"]);
    }

    #[tokio::test]
    async fn a_setting_of_the_second_range_reaches_that_range() {
        let (mut connection, second) = nxt_connection();
        let mut first_updates = connection.shared.first.controls.control_update_subscribe();
        let mut second_updates = second.control_update_subscribe();

        assert_eq!(
            connection.handle("$S63,0,42,1,80,0\r\n"),
            ["$N63,0,42,1,80,0"]
        );
        let control = second_updates.try_recv().unwrap().control_value;
        assert_eq!(
            (control.id, control.as_f64().ok()),
            (ControlId::Gain, Some(42.))
        );
        assert!(first_updates.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn the_second_range_transmits_with_the_first_once_a_display_shows_it() {
        let (mut connection, second) = nxt_connection();
        let mut first_updates = connection.shared.first.controls.control_update_subscribe();
        let mut second_updates = second.control_update_subscribe();
        let asked = |updates: &mut Updates| {
            let mut asked = Vec::new();
            while let Ok(update) = updates.try_recv() {
                let control = update.control_value;
                asked.push((control.id, control.as_f64().ok()));
            }
            asked
        };
        let transmit = (ControlId::Power, Some(Power::Transmit as u32 as f64));
        let standby = (ControlId::Power, Some(Power::Standby as u32 as f64));

        // Not shown yet: the first range transmits alone.
        connection.handle("$S69,2,0,0,60,300,0\r\n");
        assert_eq!(asked(&mut first_updates), [transmit]);
        assert!(asked(&mut second_updates).is_empty());

        // Its range is set while the first transmits.
        connection
            .shared
            .first
            .controls
            .set(&ControlId::Power, Power::Transmit as u32 as f64, None)
            .unwrap();
        connection.handle("$S62,3,0,1\r\n");
        assert_eq!(
            asked(&mut second_updates),
            [(ControlId::Range, Some(1389.)), transmit]
        );
        assert!(connection.shared.second_shown().is_some());

        // Standby is the first range's to pass on, whichever range the
        // display names.
        connection.handle("$S69,1,1,0,60,300,0\r\n");
        assert_eq!(asked(&mut first_updates), [standby]);
        assert!(asked(&mut second_updates).is_empty());

        // The second range is asked to transmit once the first does: a
        // radar that is still starting up ignores it.
        let first = connection.shared.first.controls.clone();
        let set = |power: Power| first.set(&ControlId::Power, power as u32 as f64, None);
        set(Power::Standby).unwrap();
        connection.handle("$S69,2,0,0,60,300,0\r\n");
        assert_eq!(asked(&mut first_updates), [transmit]);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(asked(&mut second_updates).is_empty());
        set(Power::Transmit).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(asked(&mut second_updates), [transmit]);
    }

    fn set_power(controls: &SharedControls, power: Power) {
        controls
            .set(&ControlId::Power, power as u32 as f64, None)
            .unwrap();
    }

    fn powers_asked(updates: &mut Updates) -> Vec<Option<f64>> {
        std::iter::from_fn(|| updates.try_recv().ok())
            .map(|update| update.control_value)
            .filter(|control| control.id == ControlId::Power)
            .map(|control| control.as_f64().ok())
            .collect()
    }

    /// The display switches its second picture on while the radar still
    /// starts up for the first.
    #[tokio::test(start_paused = true)]
    async fn a_second_range_shown_during_start_up_transmits_with_the_first() {
        let (mut connection, second) = nxt_connection();
        let _first_updates = connection.shared.first.controls.control_update_subscribe();
        let mut second_updates = second.control_update_subscribe();
        let first = connection.shared.first.controls.clone();
        set_power(&first, Power::Standby);
        set_power(&second, Power::Standby);

        connection.handle("$S69,2,0,0,60,300,0\r\n");
        connection.handle("$S62,3,0,1\r\n");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(powers_asked(&mut second_updates).is_empty(), "too early");

        set_power(&first, Power::Transmit);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            powers_asked(&mut second_updates),
            [Some(Power::Transmit as u32 as f64)]
        );
    }

    /// Standby and transmit right after each other, on a radar whose first
    /// range takes the second to standby with it. What it reported last says
    /// that both transmit until it has caught up.
    #[tokio::test(start_paused = true)]
    async fn a_second_range_taken_down_by_a_short_standby_transmits_again() {
        let (mut connection, second) = nxt_connection();
        let _first_updates = connection.shared.first.controls.control_update_subscribe();
        let mut second_updates = second.control_update_subscribe();
        let first = connection.shared.first.controls.clone();
        connection
            .shared
            .second_shown
            .store(true, Ordering::Relaxed);
        set_power(&first, Power::Transmit);
        set_power(&second, Power::Transmit);

        connection.handle("$S69,1,0,0,60,300,0\r\n");
        connection.handle("$S69,2,0,0,60,300,0\r\n");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(powers_asked(&mut second_updates).is_empty());

        // The second range is reported first: asked now, the radar ignores
        // it, so it is asked again once the first is back.
        set_power(&second, Power::Standby);
        tokio::time::sleep(Duration::from_secs(1)).await;
        powers_asked(&mut second_updates);
        set_power(&first, Power::Standby);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(powers_asked(&mut second_updates).is_empty());

        set_power(&first, Power::Transmit);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            powers_asked(&mut second_updates),
            [Some(Power::Transmit as u32 as f64)]
        );
    }

    /// Each range has a request of its own waiting: one for the second must
    /// not end what a refusal of the first does.
    #[tokio::test]
    async fn a_refused_range_is_the_one_no_longer_reported() {
        let (mut connection, second) = nxt_connection();
        let mut first_updates = connection.shared.first.controls.control_update_subscribe();
        let _second_updates = second.control_update_subscribe();

        connection.handle("$S62,12,0,0\r\n");
        connection.handle("$S62,3,0,1\r\n");
        let request = first_updates.try_recv().unwrap();
        let mut refused = request.control_value;
        refused.error = Some("no such range".to_string());
        request.reply_tx.send(refused).await.unwrap();

        let reply = next_reply(&mut connection.range_replies[FIRST_RANGE as usize]).await;
        connection.range_answered(FIRST_RANGE, reply);

        assert_eq!(connection.shared.first.range(), None);
        assert!(
            connection
                .shared
                .range(SECOND_RANGE)
                .unwrap()
                .range()
                .is_some()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_range_left_transmitting_is_stood_down() {
        let (mut connection, second) = nxt_connection();
        let _first_updates = connection.shared.first.controls.control_update_subscribe();
        let mut second_updates = second.control_update_subscribe();
        second
            .set(&ControlId::Power, Power::Transmit as u32 as f64, None)
            .unwrap();

        connection.handle("$S69,1,0,0,60,300,0\r\n");
        assert!(second_updates.try_recv().is_err());
        let first = &connection.shared.first.controls;
        first
            .set(&ControlId::Power, Power::Standby as u32 as f64, None)
            .unwrap();

        // The radar did not take its second range down with the first.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let control = second_updates.try_recv().unwrap().control_value;
        assert_eq!(
            (control.id, control.as_f64().ok()),
            (ControlId::Power, Some(Power::Standby as u32 as f64))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_range_that_went_to_standby_is_left_alone() {
        let (mut connection, second) = nxt_connection();
        let _first_updates = connection.shared.first.controls.control_update_subscribe();
        let mut second_updates = second.control_update_subscribe();

        connection.handle("$S69,1,0,0,60,300,0\r\n");
        for controls in [&connection.shared.first.controls, &second] {
            let standby = Power::Standby as u32 as f64;
            controls.set(&ControlId::Power, standby, None).unwrap();
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(second_updates.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn transmit_on_the_second_range_shows_it_and_has_both_transmit() {
        let (mut connection, second) = nxt_connection();
        let mut first_updates = connection.shared.first.controls.control_update_subscribe();
        let mut second_updates = second.control_update_subscribe();

        // The TX button of a display's second radar picture.
        assert_eq!(
            connection.handle("$S69,2,1,0,60,300,0\r\n"),
            ["$N69,2,1,0,60,300,0"]
        );
        let first = &connection.shared.first.controls;
        first
            .set(&ControlId::Power, Power::Transmit as u32 as f64, None)
            .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        for updates in [&mut first_updates, &mut second_updates] {
            let control = updates.try_recv().unwrap().control_value;
            assert_eq!(
                (control.id, control.as_f64().ok()),
                (ControlId::Power, Some(Power::Transmit as u32 as f64))
            );
        }
        assert!(connection.shared.second_shown().is_some());
    }

    /// Standby from a TZMAP9 names both ranges, transmit only the first.
    /// Pressed right after each other, the second range never stops, so the
    /// echo that it had left the display showing standby over its picture.
    #[tokio::test(start_paused = true)]
    async fn a_standby_that_did_not_happen_is_put_right_on_the_display() {
        let (mut connection, second) = nxt_connection();
        let _first_updates = connection.shared.first.controls.control_update_subscribe();
        let _second_updates = second.control_update_subscribe();
        connection
            .shared
            .second_shown
            .store(true, Ordering::Relaxed);
        for controls in [&connection.shared.first.controls, &second] {
            let transmit = Power::Transmit as u32 as f64;
            controls.set(&ControlId::Power, transmit, None).unwrap();
        }
        connection.changes();

        connection.handle("$S69,1,0,0,0,0,0\r\n");
        assert_eq!(
            connection.handle("$S69,1,1,0,0,0,0\r\n"),
            ["$N69,1,1,0,0,0,0"]
        );
        connection.handle("$S69,2,0,0,0,0,0\r\n");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            connection.changes().is_empty(),
            "the radar gets time to act"
        );

        tokio::time::sleep(SETTLE_TIME).await;
        assert_eq!(
            connection.changes(),
            ["$N69,2,0,0,0,0,0", "$N69,2,1,0,0,0,0"]
        );
        assert!(connection.changes().is_empty(), "told once");
    }

    #[tokio::test]
    async fn target_analyzer_switches_doppler_on_the_range_it_names() {
        let (mut connection, second) = nxt_connection();
        let mut first_updates = connection.shared.first.controls.control_update_subscribe();
        let mut second_updates = second.control_update_subscribe();
        let doppler = |updates: &mut Updates| {
            let control = updates.try_recv().ok()?.control_value;
            assert_eq!(control.id, ControlId::Doppler);
            control.as_f64().ok()
        };

        assert_eq!(connection.handle("$SEF,1,0,1,1\r\n"), ["$NEF,1,0,1,1"]);
        assert_eq!(doppler(&mut second_updates), Some(1.));
        assert_eq!(doppler(&mut first_updates), None);

        assert_eq!(connection.handle("$SEF,1,0,0,1\r\n"), ["$NEF,1,0,0,1"]);
        assert_eq!(doppler(&mut first_updates), Some(1.));
        assert_eq!(doppler(&mut second_updates), None);

        // Switched on again while on, the mode the radar is in is kept.
        let first = connection.shared.first.controls.clone();
        first.set(&ControlId::Doppler, 2., None).unwrap();
        connection.handle("$SEF,1,0,0,1\r\n");
        assert_eq!(doppler(&mut first_updates), Some(2.));

        let lines = connection.changes();
        assert!(lines.contains(&"$NEF,1,0,0".to_string()), "{lines:?}");
        assert!(lines.contains(&"$NEF,0,0,1".to_string()), "{lines:?}");

        connection.handle("$SEF,0,0,0,1\r\n");
        assert_eq!(doppler(&mut first_updates), Some(0.));
    }

    #[test]
    fn an_nxt_for_a_radar_with_one_range_has_a_second_in_standby() {
        use crate::output::furuno::tests::controls_with_doppler;

        let shared = Arc::new(Shared::new(controls_with_doppler(), Model::Drs4dNxt));
        shared
            .first
            .controls
            .set(&ControlId::Range, 1389., None)
            .unwrap();
        let mut connection = Connection::new(shared);
        let mut updates = connection.shared.first.controls.control_update_subscribe();

        let lines = connection.changes();
        assert!(lines.contains(&"$N69,1,1,0,0,0,0".to_string()));
        assert!(lines.contains(&"$N62,3,0,1".to_string()));
        assert_eq!(connection.handle("$R69,0,1\r\n"), ["$N69,1,1,0,0,0,0"]);
        assert_eq!(connection.handle("$REF,0,0,1\r\n"), ["$NEF,0,0,1"]);

        // What is set on it goes nowhere.
        assert!(connection.handle("$S62,5,0,1\r\n").is_empty());
        assert!(updates.try_recv().is_err());
    }
}
