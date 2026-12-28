//! The connections a display works the emulated DRS4DL+ over.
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

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::furuno::protocol::{
    BASE_PORT, BEACON_PORT, KEEP_ALIVE, LOGIN_EXPECTED_HEADER, LOGIN_MESSAGE,
};
use crate::output::{Replies, next_reply, supersede};
use crate::radar::settings::{ControlId, ControlValue};
use crate::radar::{Power, RadarError};

use super::{Shared, WireRange};

/// The port commands are taken on, as the login reply gives it: an offset
/// from [`BASE_PORT`]. A DRS gives this one.
const COMMAND_PORT_OFFSET: u16 = 100;

/// How often a connection looks whether the radar's state changed.
const STATE_INTERVAL: Duration = Duration::from_secs(1);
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

/// `$N69` states. A radar that is warming up reports 0.
const POWER_WARMING_UP: u8 = 0;
const POWER_STANDBY: u8 = 1;
const POWER_TRANSMIT: u8 = 2;

/// The part number and firmware version of a DRS4DL+. A display takes the
/// model from the part number.
const MODULES_DRS4DL: &str = "$N96,0359367-01.03,,,,,,";

/// No sector is blanked. A display that gets no answer keeps drawing the
/// sectors of the radar it showed before. Those of the source radar are not
/// passed on: its own displays set them.
const NO_BLIND_SECTOR: &str = "$N77,0,0,0,0,0";

/// The second of a dual range radar's two ranges. A DRS4DL+ has one range,
/// and what a display asks of a second is left alone.
const RANGE_B: &str = "1";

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
                log::info!("DRS4DL: display {} connected", peer.ip());
                let shared = shared.clone();
                connections.spawn(async move {
                    let ended = Connection::new(shared).serve(stream).await;
                    log::info!("DRS4DL: display {} disconnected: {ended}", peer.ip());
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
}

impl Reported {
    fn of(shared: &Shared) -> Self {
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
            power: format!("$N{POWER},{power},0,0,0,0,0"),
            range: shared.range().map(range_line),
            gain: format!(
                "$N{GAIN},{},{},0,80,0",
                auto(ControlId::Gain),
                level(ControlId::Gain)
            ),
            sea: format!(
                "$N{SEA},{},{},50,0,0,0",
                auto(ControlId::Sea),
                level(ControlId::Sea)
            ),
            rain: format!("$N{RAIN},{},{rain},0,0,0,0", auto(ControlId::Rain)),
        }
    }

    fn lines(&self) -> impl Iterator<Item = &String> {
        [&self.power, &self.gain, &self.sea, &self.rain]
            .into_iter()
            .chain(&self.range)
    }

    /// The line about `what`, if there is one.
    fn line(&self, what: &str) -> Option<&String> {
        match what {
            POWER => Some(&self.power),
            RANGE => self.range.as_ref(),
            GAIN => Some(&self.gain),
            SEA => Some(&self.sea),
            RAIN => Some(&self.rain),
            _ => None,
        }
    }
}

fn range_line(range: WireRange) -> String {
    format!("$N{RANGE},{},{},0", range.index, range.unit)
}

/// One display's command connection.
struct Connection {
    shared: Arc<Shared>,
    /// What this display was last told.
    told: Reported,
    reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
    reply_rx: tokio::sync::mpsc::Receiver<ControlValue>,
    range_reply: Option<Replies>,
}

impl Connection {
    fn new(shared: Arc<Shared>) -> Self {
        let (reply_tx, reply_rx) = tokio::sync::mpsc::channel(REPLY_CHANNEL_DEPTH);
        Self {
            shared,
            told: Reported::default(),
            reply_tx,
            reply_rx,
            range_reply: None,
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
        let mut out = vec![MODULES_DRS4DL.to_string()];
        loop {
            for line in out.drain(..) {
                log::trace!("DRS4DL: > {line}");
                if let Err(e) = write.write_all(format!("{line}\r\n").as_bytes()).await {
                    return e;
                }
            }
            tokio::select! {
                Some(reply) = self.reply_rx.recv() => self.answered(&reply),
                reply = next_reply(&mut self.range_reply) => match reply {
                    Some(reply) => {
                        self.answered(&reply);
                        if reply.error.is_some() {
                            self.shared.pending_range.clear();
                        }
                    }
                    None => self.range_reply = None,
                },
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
            self.told = Reported::default();
        }
    }

    /// The lines for what changed since this display was last told.
    fn changes(&mut self) -> Vec<String> {
        let now = Reported::of(&self.shared);
        let changed = now
            .lines()
            .filter(|line| !self.told.lines().any(|told| told == *line))
            .cloned()
            .collect();
        self.told = now;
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
        log::trace!("DRS4DL: < {line}");
        let (Some(kind), Some(rest)) = (line.get(1..2), line.get(2..)) else {
            return Vec::new();
        };
        let mut fields = rest.split(',');
        let what = fields.next().unwrap_or_default();
        let fields: Vec<&str> = fields.collect();

        match kind {
            "R" if what == MODULES => vec![MODULES_DRS4DL.to_string()],
            "R" if what == BLIND_SECTOR => vec![NO_BLIND_SECTOR.to_string()],
            // Unanswered, a display keeps showing the hours of the radar it
            // showed before. A radar that does not count them has none.
            "R" if what == ON_TIME => vec![self.seconds(ON_TIME, ControlId::OperatingTime)],
            "R" if what == TRANSMIT_TIME => {
                vec![self.seconds(TRANSMIT_TIME, ControlId::TransmitTime)]
            }
            "R" if is_range_b(what, &fields) => Vec::new(),
            "R" => Reported::of(&self.shared)
                .line(what)
                .cloned()
                .into_iter()
                .collect(),
            "S" if is_range_b(what, &fields) => Vec::new(),
            "S" => self.set(what, &fields, line),
            _ => Vec::new(),
        }
    }

    /// The report of a time the source radar counts in seconds.
    fn seconds(&self, what: &str, id: ControlId) -> String {
        let seconds = self.shared.control(id).unwrap_or_default().max(0.) as u64;
        format!("$N{what},{seconds}")
    }

    /// Pass a `$S` on to the radar. A radar answers a set with the same
    /// line as a report; what the radar makes of it follows as a change.
    fn set(&mut self, what: &str, fields: &[&str], line: &str) -> Vec<String> {
        let Some(control) = decode(what, fields, &self.shared) else {
            log::debug!("DRS4DL command: {line} is not passed on");
            return Vec::new();
        };
        log::debug!("DRS4DL command: {line} -> {control:?}");

        let range_m = (control.id == ControlId::Range)
            .then(|| control.as_f64().ok())
            .flatten();
        let reply_tx = match range_m {
            Some(_) => {
                let (tx, rx) = tokio::sync::mpsc::channel(1);
                supersede(&mut self.range_reply, rx, log_rejection);
                tx
            }
            None => self.reply_tx.clone(),
        };
        match self
            .shared
            .controls
            .process_plotter_request(control, reply_tx)
        {
            // The range is reported as wanted until the radar acts on it,
            // see `PendingRange`.
            Ok(()) => {
                if let Some(meters) = range_m {
                    self.shared.pending_range.set(meters as u32);
                }
            }
            Err(e) => {
                log::warn!("DRS4DL command: {line} cannot be forwarded: {e}");
                return Vec::new();
            }
        }
        vec![line.replacen("$S", "$N", 1)]
    }
}

fn log_rejection(reply: &ControlValue) {
    if let Some(error) = &reply.error {
        log::warn!("DRS4DL command: {:?} rejected: {error}", reply.id);
    }
}

/// Whether a line is about the second range of a dual range radar. Which
/// field says so differs by what the line is about.
fn is_range_b(what: &str, fields: &[&str]) -> bool {
    let at = match what {
        POWER => 1,
        RANGE | GAIN => 2,
        SEA | RAIN => 3,
        _ => return false,
    };
    fields.get(at) == Some(&RANGE_B)
}

/// The control change a `$S` asks for, if it is one the emulation passes
/// on.
fn decode(what: &str, fields: &[&str], shared: &Shared) -> Option<ControlValue> {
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
        _ => None,
    }
}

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
    use crate::output::furuno::tests::controls;

    fn connection() -> Connection {
        Connection::new(Arc::new(Shared::new(controls())))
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
        let mut updates = connection.shared.controls.control_update_subscribe();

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
        let _updates = connection.shared.controls.control_update_subscribe();
        let line = format!("{KEEP_ALIVE}$S63,0,42,0,80,0\r\n");
        assert_eq!(connection.handle(&line), ["$N63,0,42,0,80,0"]);
        assert!(connection.handle(KEEP_ALIVE).is_empty());
    }

    #[tokio::test]
    async fn a_range_is_taken_in_the_displays_unit_and_reported_in_it() {
        let mut connection = connection();
        let mut updates = connection.shared.controls.control_update_subscribe();

        assert_eq!(connection.handle("$S62,12,0,0\r\n"), ["$N62,12,0,0"]);
        let control = updates.try_recv().unwrap().control_value;
        assert_eq!(control.as_f64().unwrap(), 29632.0, "16 NM");
        assert_eq!(
            connection.shared.range(),
            Some(WireRange { index: 12, unit: 0 }),
            "reported before the radar acts"
        );

        connection.handle(&format!("$S62,4,{WIRE_UNIT_KM},0\r\n"));
        assert_eq!(
            updates.try_recv().unwrap().control_value.as_f64().unwrap(),
            1000.0
        );
        assert_eq!(connection.shared.range().unwrap().unit, WIRE_UNIT_KM);
    }

    #[tokio::test]
    async fn a_range_that_cannot_be_forwarded_is_not_echoed() {
        // Nobody takes commands for the radar: its receiver is gone.
        let mut connection = connection();
        assert!(connection.handle("$S62,12,0,0\r\n").is_empty());
        assert_eq!(connection.shared.range(), None);
    }

    #[test]
    fn gain_and_sea_take_a_level_or_automatic() {
        let shared = Shared::new(controls());
        let gain = decode(GAIN, &["0", "42", "0", "80", "0"], &shared).unwrap();
        assert_eq!((gain.auto, gain.value), (Some(false), Some(json!(42.))));

        let sea = decode(SEA, &["1", "30", "50", "0", "0", "0"], &shared).unwrap();
        assert_eq!(
            (sea.id, sea.auto, sea.value),
            (ControlId::Sea, Some(true), None)
        );
    }

    #[tokio::test]
    async fn the_second_range_is_left_alone() {
        let mut connection = connection();
        let mut updates = connection.shared.controls.control_update_subscribe();
        assert!(connection.handle("$S62,12,0,1\r\n").is_empty());
        assert!(connection.handle("$S63,0,42,1,80,0\r\n").is_empty());
        assert!(updates.try_recv().is_err());
    }
}
