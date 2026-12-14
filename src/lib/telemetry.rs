//! Anonymous "it works" reports.
//!
//! Mayara sends at most two small reports per run: one when a radar first
//! delivers spoke data, and one when the first control change the user made is
//! accepted. Together they answer the only question the reports exist for --
//! "does this build, on this platform, actually drive this radar?"
//!
//! Nothing is sent until the user says yes. The GUI asks once, and the answer
//! is kept in the settings file -- which means a run that cannot store its
//! settings never asks and never reports, because it could not remember the
//! answer and would ask again on every start. `--no-telemetry` and
//! `MAYARA_TELEMETRY=false` keep the question from being asked at all;
//! `MAYARA_TELEMETRY=true` answers it, so a packager that owns the
//! deployment can decide for its users.
//!
//! No position, no serial number, no network address and no vessel data is
//! ever included: the only identifier is a random UUID created when consent is
//! given, so repeat runs of one install are not counted as many.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use log::{debug, info};
use serde::Serialize;

use crate::config::Consent;
use crate::radar::settings::{ControlId, SharedControls};
use crate::radar::{RadarInfo, SharedRadars};
use crate::{BUILD, Brand, Cli, VERSION};

/// Collector that receives the reports. Set `MAYARA_TELEMETRY_URL` to send a
/// run's reports somewhere else; setting it empty stops them entirely.
const DEFAULT_ENDPOINT: &str = "https://telemetry.keversoft.com/mayara/v1/event";

const ENV_URL: &str = "MAYARA_TELEMETRY_URL";
/// `false` keeps reporting off and the question unasked; `true` answers the
/// question on the user's behalf, so the GUI never puts it to them. Unset
/// leaves it to the user. This is how a packager that owns the deployment --
/// the Signal K plugin, a container image -- decides for its users.
const ENV_TELEMETRY: &str = "MAYARA_TELEMETRY";
/// How mayara was installed, set by whoever packaged it. The values mayara
/// itself ships with are `container`, `signalk-server-plugin` and
/// `mayara_pi`; anything else is passed through, so a packager can label
/// itself without waiting for a mayara release.
const ENV_DEPLOYMENT: &str = "MAYARA_DEPLOYMENT";

/// A report is a courtesy, never a reason to keep a socket open; one attempt,
/// then give up until the next run.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest accepted `MAYARA_DEPLOYMENT` value, so a stray environment
/// variable cannot turn a report into a payload of arbitrary size.
const MAX_DEPLOYMENT_LEN: usize = 32;

/// Control values are held in SI units, so the radar's lifetime transmit
/// counter arrives here as seconds however the radar spells it on the wire.
const SECS_PER_HOUR: f64 = 3600.;

const EVENT_SPOKES: &str = "spokes";
const EVENT_CONTROL: &str = "control";

/// What kind of radar the report is about. Cheap to build, so a caller can
/// snapshot it while it holds a `RadarInfo` and report later.
#[derive(Debug, Clone, PartialEq)]
pub struct RadarIdentity {
    brand: Brand,
    model: Option<String>,
    dual_range: bool,
    /// Lifetime transmit hours, for radars that keep such a counter and have
    /// reported it by the time the snapshot is taken.
    transmit_hours: Option<u64>,
}

impl From<&RadarInfo> for RadarIdentity {
    fn from(info: &RadarInfo) -> Self {
        RadarIdentity {
            brand: info.brand,
            model: info.controls.model_name(),
            dual_range: info.dual_range,
            transmit_hours: transmit_hours(&info.controls),
        }
    }
}

/// Emulated and recorded radars say nothing about real hardware working.
fn is_real_radar(brand: Brand) -> bool {
    !matches!(brand, Brand::Emulator | Brand::Playback)
}

/// Whether this caller gets to send the milestone `flag` stands for. Consent
/// is checked before the flag is spent, so a milestone that passes while the
/// user has not answered yet still reports once they say yes.
fn claim_with(consent: Consent, flag: &AtomicBool, brand: Brand) -> bool {
    consent == Consent::Granted && claim_once(flag, brand)
}

/// Claim a milestone for the one caller that gets to report it.
fn claim_once(flag: &AtomicBool, brand: Brand) -> bool {
    !flag.load(Ordering::Relaxed) && is_real_radar(brand) && !flag.swap(true, Ordering::Relaxed)
}

#[derive(Serialize, Debug, PartialEq)]
struct Report<'a> {
    install: &'a str,
    version: &'static str,
    os: &'static str,
    arch: &'static str,
    deployment: &'a str,
    event: &'static str,
    brand: Brand,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    radars: usize,
    dual_range: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    transmit_hours: Option<u64>,
    build: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    secs_to_first_spoke: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    control: Option<&'a str>,
}

struct Telemetry {
    endpoint: String,
    /// Cheap to clone (an `Arc` inside), and the only route to the settings
    /// file where the user's answer and the install id live.
    radars: SharedRadars,
    deployment: String,
    /// A packager answered through the environment: report, and never ask.
    forced: bool,
    start: Instant,
    radar_count: AtomicUsize,
    spokes_reported: AtomicBool,
    control_reported: AtomicBool,
}

static TELEMETRY: OnceLock<Telemetry> = OnceLock::new();

fn active() -> Option<&'static Telemetry> {
    TELEMETRY.get()
}

/// Decide whether this run may report at all, and whether the user still has
/// to be asked. Everything else in this module is inert until this has run.
pub fn init(args: &Cli, radars: &SharedRadars) {
    let forced = match env_telemetry() {
        Some(false) => {
            info!("Usage stats are off ({ENV_TELEMETRY}=false); the GUI will not ask");
            return;
        }
        Some(true) => true,
        None => false,
    };
    if args.no_telemetry {
        info!("Usage stats are off (--no-telemetry); the GUI will not ask");
        return;
    }
    if args.is_replay() {
        debug!("Usage stats are off in replay mode");
        return;
    }

    let endpoint = std::env::var(ENV_URL).unwrap_or_else(|_| DEFAULT_ENDPOINT.to_string());
    if endpoint.is_empty() {
        debug!("Usage stats have no collector configured");
        return;
    }

    // Without a settings file there is nowhere to keep the answer, so the
    // question would come back on every start and the install would be
    // counted afresh every time. Say nothing and report nothing.
    if radars.telemetry_consent() == Consent::Unavailable {
        info!("Usage stats are off: this run cannot store an answer to the question");
        return;
    }

    let _ = TELEMETRY.set(Telemetry {
        endpoint,
        radars: radars.clone(),
        deployment: deployment(args),
        forced,
        start: Instant::now(),
        radar_count: AtomicUsize::new(0),
        spokes_reported: AtomicBool::new(false),
        control_reported: AtomicBool::new(false),
    });

    match consent() {
        Consent::Granted if forced => {
            info!("Usage stats are on ({ENV_TELEMETRY}=true); the GUI will not ask")
        }
        Consent::Granted => info!("Usage stats are on; the user agreed"),
        Consent::Denied => info!("Usage stats are off; the user declined"),
        _ => info!("Usage stats: the GUI will ask once whether to report that this works"),
    }
}

/// `MAYARA_TELEMETRY` as a decision, ignoring anything that is not a plain
/// yes or no.
fn env_telemetry() -> Option<bool> {
    parse_telemetry_setting(&std::env::var(ENV_TELEMETRY).ok()?)
}

fn parse_telemetry_setting(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        other => {
            info!("Ignoring {ENV_TELEMETRY}='{other}': expected true or false");
            None
        }
    }
}

/// What the GUI should do about the question. `Unavailable` when this run may
/// not report at all, in which case the question is never put to the user.
pub fn consent() -> Consent {
    match active() {
        None => Consent::Unavailable,
        Some(t) if t.forced => Consent::Granted,
        Some(t) => t.radars.telemetry_consent(),
    }
}

/// Record the user's answer. Refused when this run may not report, or when a
/// packager already answered through the environment.
pub fn set_consent(granted: bool) -> Consent {
    match active() {
        None => Consent::Unavailable,
        Some(t) if t.forced => Consent::Granted,
        Some(t) => t.radars.set_telemetry_consent(granted),
    }
}

/// A radar was discovered. Only the count is reported.
pub fn note_radar_found() {
    if let Some(t) = active() {
        t.radar_count.fetch_add(1, Ordering::Relaxed);
    }
}

/// A radar delivered spoke data. Called per broadcast frame, so the common
/// path is a single relaxed load.
pub fn note_spokes(info: &RadarInfo) {
    if let Some(t) = active()
        && t.claim(&t.spokes_reported, info.brand)
    {
        let secs = t.start.elapsed().as_secs();
        t.send(EVENT_SPOKES, RadarIdentity::from(info), Some(secs), None);
    }
}

/// A radar accepted a control change made by the user.
pub fn note_control_ok(control_id: &str, identity: RadarIdentity) {
    if let Some(t) = active()
        && t.claim(&t.control_reported, identity.brand)
    {
        t.send(EVENT_CONTROL, identity, None, Some(control_id.to_owned()));
    }
}

impl Telemetry {
    /// Whether this caller is the one that gets to send `flag`'s report.
    /// Consent is checked first, so a milestone that passes while the user
    /// has not answered yet is not spent: it reports on the next one after
    /// they say yes.
    fn claim(&self, flag: &AtomicBool, brand: Brand) -> bool {
        claim_with(consent(), flag, brand)
    }

    fn report<'a>(
        &'a self,
        install: &'a str,
        event: &'static str,
        identity: &'a RadarIdentity,
        secs_to_first_spoke: Option<u64>,
        control: Option<&'a str>,
    ) -> Report<'a> {
        Report {
            install,
            version: VERSION,
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            deployment: &self.deployment,
            event,
            brand: identity.brand,
            model: identity.model.as_deref(),
            radars: self.radar_count.load(Ordering::Relaxed).max(1),
            dual_range: identity.dual_range,
            transmit_hours: identity.transmit_hours,
            build: BUILD,
            secs_to_first_spoke,
            control,
        }
    }

    fn send(
        &'static self,
        event: &'static str,
        identity: RadarIdentity,
        secs_to_first_spoke: Option<u64>,
        control: Option<String>,
    ) {
        let Some(install) = self.radars.telemetry_install_id() else {
            return;
        };
        let body = serde_json::to_string(&self.report(
            &install,
            event,
            &identity,
            secs_to_first_spoke,
            control.as_deref(),
        ))
        .expect("Cannot serialize telemetry report");
        let endpoint = self.endpoint.clone();

        tokio::spawn(async move {
            let client = match crate::util::http_client().build() {
                Ok(client) => client,
                Err(e) => {
                    debug!("Usage stats '{}' not sent: {}", event, e);
                    return;
                }
            };
            let result = client
                .post(&endpoint)
                .timeout(SEND_TIMEOUT)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await;
            match result {
                Ok(response) => debug!("Usage stats '{}' sent: {}", event, response.status()),
                Err(e) => debug!("Usage stats '{}' not sent: {}", event, e),
            }
        });
    }
}

/// A radar's lifetime counter in whole hours, which is the unit the radars
/// that keep one count in. Transmit time where the radar counts that; failing
/// that its operating time, which is what a Raymarine RD keeps (its magnetron
/// heater hours, standby and transmit summed). Either one tells how worn the
/// radar is, which is what the report wants. `None` when the radar keeps no
/// such counter, or has not reported it yet.
fn transmit_hours(controls: &SharedControls) -> Option<u64> {
    let seconds = [ControlId::TransmitTime, ControlId::OperatingTime]
        .iter()
        .find_map(|id| controls.get(id)?.value)?;
    Some((seconds / SECS_PER_HOUR) as u64)
}

/// How mayara was installed, for telling a container apart from a Signal K
/// plugin or an OpenCPN one. Only the packager really knows, so it says so
/// through `MAYARA_DEPLOYMENT`; failing that, all mayara can tell is whether
/// some parent process is supervising it.
fn deployment(args: &Cli) -> String {
    deployment_from(std::env::var(ENV_DEPLOYMENT).ok().as_deref(), args)
}

fn deployment_from(label: Option<&str>, args: &Cli) -> String {
    // A label that sanitizes away to nothing -- `!!!` -- is no label, and
    // must not be reported as an empty deployment.
    match label.map(sanitized_deployment).filter(|l| !l.is_empty()) {
        Some(label) => label,
        None if args.parent.is_some() => "embedded".to_string(),
        None => "standalone".to_string(),
    }
}

/// Keep the reported value to something that groups cleanly in the
/// collector: one short word, no whitespace or punctuation to normalise
/// away later.
fn sanitized_deployment(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(MAX_DEPLOYMENT_LEN)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::radar::settings::{Control, new_numeric};
    use crate::radar::units::Units;

    fn cli(args: &[&str]) -> Cli {
        use clap::Parser;
        Cli::parse_from(std::iter::once("mayara").chain(args.iter().copied()))
    }

    /// The controls of a radar that keeps a transmit counter, spelled the way
    /// the brands that have one spell it: hours on the wire, seconds once the
    /// control layer has stored them.
    fn with_transmit_time() -> SharedControls {
        let mut controls = HashMap::new();
        new_numeric(ControlId::TransmitTime, 0., 999999.)
            .read_only(true)
            .wire_units(Units::Hours)
            .build(&mut controls);
        shared(controls)
    }

    fn without_transmit_time() -> SharedControls {
        shared(HashMap::new())
    }

    /// The controls of a Raymarine RD: no transmit counter, but an operating
    /// one, in tenths of an hour on the wire.
    fn with_operating_time() -> SharedControls {
        let mut controls = HashMap::new();
        new_numeric(ControlId::OperatingTime, 0., 6553.5)
            .read_only(true)
            .wire_scale_step(0.1)
            .wire_units(Units::Hours)
            .build(&mut controls);
        shared(controls)
    }

    fn shared(controls: HashMap<ControlId, Control>) -> SharedControls {
        let (sk_client_tx, _receiver) = tokio::sync::broadcast::channel(1);
        SharedControls::new("test".to_string(), sk_client_tx, &cli(&[]), controls)
    }

    /// As a radar reports it: in hours, over the wire.
    fn set_transmit_hours(controls: &SharedControls, hours: f64) {
        controls
            .set_value_auto_enabled(&ControlId::TransmitTime, hours, None, None)
            .unwrap();
    }

    fn identity() -> RadarIdentity {
        RadarIdentity {
            brand: Brand::Navico,
            model: Some("HALO".to_string()),
            dual_range: true,
            transmit_hours: Some(1234),
        }
    }

    /// The report builder, without the `SharedRadars` a live `Telemetry`
    /// carries -- these are the fields that go on the wire.
    fn report<'a>(
        install: &'a str,
        identity: &'a RadarIdentity,
        event: &'static str,
        secs_to_first_spoke: Option<u64>,
        control: Option<&'a str>,
    ) -> Report<'a> {
        Report {
            install,
            version: VERSION,
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            deployment: "standalone",
            event,
            brand: identity.brand,
            model: identity.model.as_deref(),
            radars: 2,
            dual_range: identity.dual_range,
            transmit_hours: identity.transmit_hours,
            build: BUILD,
            secs_to_first_spoke,
            control,
        }
    }

    const INSTALL: &str = "11111111-2222-3333-4444-555555555555";

    #[test]
    fn report_holds_only_the_announced_fields() {
        let identity = identity();
        let json =
            serde_json::to_value(report(INSTALL, &identity, EVENT_SPOKES, Some(12), None)).unwrap();

        assert_eq!(json["install"], INSTALL);
        assert_eq!(json["version"], VERSION);
        assert_eq!(json["brand"], "Navico");
        assert_eq!(json["model"], "HALO");
        assert_eq!(json["dual_range"], true);
        assert_eq!(json["transmit_hours"], 1234);
        assert_eq!(json["event"], "spokes");
        assert_eq!(json["build"], BUILD);
        assert_eq!(json["secs_to_first_spoke"], 12);

        // Nothing beyond the fields the question promises.
        let fields: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            fields,
            vec![
                "arch",
                "brand",
                "build",
                "deployment",
                "dual_range",
                "event",
                "install",
                "model",
                "os",
                "radars",
                "secs_to_first_spoke",
                "transmit_hours",
                "version"
            ]
        );
    }

    /// Claiming to be an artifact this project published takes a build
    /// feature that only the publishing workflows pass. An ordinary build --
    /// a contributor's laptop, a fork, a distribution rebuild, this test run
    /// -- cannot arrive at it by accident.
    #[cfg(not(feature = "official-build"))]
    #[test]
    fn a_build_that_does_not_claim_to_be_official_is_local() {
        assert_eq!(BUILD, "local");
    }

    #[cfg(feature = "official-build")]
    #[test]
    fn a_build_made_by_a_publishing_workflow_is_official() {
        assert_eq!(BUILD, "official");
    }

    #[test]
    fn control_report_names_the_control_and_omits_spoke_timing() {
        let identity = identity();
        let json = serde_json::to_value(report(
            INSTALL,
            &identity,
            EVENT_CONTROL,
            None,
            Some("range"),
        ))
        .unwrap();

        assert_eq!(json["event"], "control");
        assert_eq!(json["control"], "range");
        assert!(json.get("secs_to_first_spoke").is_none());
    }

    #[test]
    fn model_is_omitted_while_the_radar_has_not_reported_one() {
        let identity = RadarIdentity {
            brand: Brand::Furuno,
            model: None,
            dual_range: false,
            transmit_hours: None,
        };
        let json =
            serde_json::to_value(report(INSTALL, &identity, EVENT_SPOKES, Some(3), None)).unwrap();

        assert!(json.get("model").is_none());
    }

    /// The counter is read from the control the brands populate, and comes
    /// back in hours -- the unit those radars count in -- however the control
    /// layer stores it.
    #[test]
    fn transmit_time_is_read_from_the_control_and_reported_in_whole_hours() {
        let controls = with_transmit_time();

        set_transmit_hours(&controls, 1234.);
        assert_eq!(transmit_hours(&controls), Some(1234));

        set_transmit_hours(&controls, 0.);
        assert_eq!(transmit_hours(&controls), Some(0));
    }

    /// A radar that keeps no such counter has no control to read, and one
    /// that has not reported its counter yet has a control with no value.
    #[test]
    fn a_radar_that_has_not_reported_a_transmit_counter_has_no_hours() {
        assert_eq!(transmit_hours(&with_transmit_time()), None);
        assert_eq!(transmit_hours(&with_operating_time()), None);
        assert_eq!(transmit_hours(&without_transmit_time()), None);
    }

    /// A radar that counts operating rather than transmit time still reports
    /// its hours, at the scale the wire value carries: an RD reporting 27923
    /// (tenths of an hour) is 2792 whole hours, not 27923.
    #[test]
    fn operating_time_stands_in_for_a_missing_transmit_counter() {
        let controls = with_operating_time();
        controls
            .set_value_auto_enabled(&ControlId::OperatingTime, 27923., None, None)
            .unwrap();
        assert_eq!(transmit_hours(&controls), Some(2792));
    }

    #[test]
    fn a_radar_without_a_transmit_counter_omits_it_from_the_report() {
        let identity = RadarIdentity {
            brand: Brand::Furuno,
            model: Some("DRS4W".to_string()),
            dual_range: false,
            transmit_hours: None,
        };
        let json =
            serde_json::to_value(report(INSTALL, &identity, EVENT_SPOKES, Some(3), None)).unwrap();

        assert!(json.get("transmit_hours").is_none());
    }

    /// Regression: a milestone reached before the user answers must not be
    /// spent, or a yes would be followed by silence for the rest of the run --
    /// and nothing may be sent while the question is still open.
    #[test]
    fn a_milestone_reached_before_the_answer_is_not_spent() {
        let spokes = AtomicBool::new(false);

        assert!(!claim_with(Consent::Unasked, &spokes, Brand::Navico));
        assert!(!claim_with(Consent::Denied, &spokes, Brand::Navico));
        assert!(!claim_with(Consent::Unavailable, &spokes, Brand::Navico));

        assert!(
            claim_with(Consent::Granted, &spokes, Brand::Navico),
            "saying yes must still report the milestone that already passed"
        );
        assert!(!claim_with(Consent::Granted, &spokes, Brand::Navico));
    }

    #[test]
    fn each_milestone_is_claimed_once() {
        let spokes = AtomicBool::new(false);

        assert!(claim_once(&spokes, Brand::Navico));
        assert!(!claim_once(&spokes, Brand::Navico));
    }

    #[test]
    fn emulated_and_recorded_radars_are_never_reported() {
        let spokes = AtomicBool::new(false);

        assert!(!claim_once(&spokes, Brand::Emulator));
        assert!(!claim_once(&spokes, Brand::Playback));
        // A real radar in the same run can still report.
        assert!(claim_once(&spokes, Brand::Navico));
    }

    /// A packager answers for its users through the environment; anything
    /// that is not a plain yes or no leaves the question to the user.
    #[test]
    fn the_environment_answers_only_when_it_says_so_plainly() {
        assert_eq!(parse_telemetry_setting("true"), Some(true));
        assert_eq!(parse_telemetry_setting(" TRUE "), Some(true));
        assert_eq!(parse_telemetry_setting("false"), Some(false));
        assert_eq!(parse_telemetry_setting("0"), Some(false));
        assert_eq!(parse_telemetry_setting("maybe"), None);
        assert_eq!(parse_telemetry_setting(""), None);
    }

    /// Without a packager saying so, all mayara knows is whether something
    /// is supervising it.
    #[test]
    fn deployment_falls_back_to_what_mayara_can_see_for_itself() {
        assert_eq!(deployment_from(None, &cli(&[])), "standalone");
        assert_eq!(deployment_from(None, &cli(&["--parent", "42"])), "embedded");
    }

    /// A label that survives nothing of itself must not be reported as an
    /// empty deployment.
    #[test]
    fn a_label_that_sanitizes_away_is_no_label() {
        assert_eq!(deployment_from(Some("!!!"), &cli(&[])), "standalone");
        assert_eq!(
            deployment_from(Some("  "), &cli(&["--parent", "42"])),
            "embedded"
        );
        assert_eq!(deployment_from(Some("container"), &cli(&[])), "container");
    }

    #[test]
    fn a_deployment_label_is_reduced_to_one_groupable_word() {
        assert_eq!(sanitized_deployment("container"), "container");
        assert_eq!(
            sanitized_deployment(" signalk-server-plugin\n"),
            "signalk-server-plugin"
        );
        assert_eq!(sanitized_deployment("mayara_pi"), "mayara_pi");
        assert_eq!(sanitized_deployment("home brew!"), "homebrew");
        assert_eq!(sanitized_deployment("!!!"), "");
        assert_eq!(sanitized_deployment(&"x".repeat(64)).len(), 32);
    }
}
