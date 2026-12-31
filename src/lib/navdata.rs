use futures_util::{SinkExt, StreamExt, future::select_ok};
use mdns_sd::{Error, IfKind, ServiceDaemon, ServiceEvent};
use portable_atomic::AtomicF64;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{io::AsyncBufReadExt, net::UdpSocket, time::sleep};
use tokio::{io::AsyncWriteExt, net::TcpStream};
use tokio::{io::BufReader, sync::broadcast::Receiver};
use tokio_graceful_shutdown::SubsystemHandle;
use tokio_tungstenite::tungstenite::Message;

use crate::{
    Cli,
    ais::AisVesselStore,
    course,
    nmea0183::{self, AisParticulars, AisPosition, Rmc, Sentence, Vtg},
    radar::{GeoPosition, RadarError},
    stream::SignalKDelta,
};

static HEADING_TRUE: AtomicF64 = AtomicF64::new(f64::NAN);
static HEADING_MAGNETIC: AtomicF64 = AtomicF64::new(f64::NAN);
/// When the magnetic heading last came in: a true heading derived from it
/// is no newer than that, however often the variation is renewed.
static HEADING_MAGNETIC_SEEN: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);
static MAGNETIC_VARIATION: AtomicF64 = AtomicF64::new(f64::NAN);
/// Set once a real true-heading source delivers a value, after which derived
/// magnetic+variation headings are ignored so a real true heading always wins.
static TRUE_HEADING_AUTHORITATIVE: AtomicBool = AtomicBool::new(false);
static POSITION_VALID: AtomicBool = AtomicBool::new(false);
static POSITION_LAT: AtomicF64 = AtomicF64::new(f64::NAN);
static POSITION_LON: AtomicF64 = AtomicF64::new(f64::NAN);
static COG: AtomicF64 = AtomicF64::new(f64::NAN);
static SOG: AtomicF64 = AtomicF64::new(f64::NAN);
/// Set once `--static-position` has seeded own-ship nav, after which nothing
/// else may move the vessel. See [`set_static_nav`].
static STATIC_NAV: AtomicBool = AtomicBool::new(false);

/// Broadcast sender for navigation updates to GUI clients
static NAV_BROADCAST_TX: OnceLock<tokio::sync::broadcast::Sender<SignalKDelta>> = OnceLock::new();

/// Wall-clock-ish timestamp (a process `Instant`) of the last own-ship
/// navigation update (heading or position) received from the upstream. Used
/// to report freshness on `/signalk` so a GUI can tell a live heading from a
/// frozen last-known value left behind when the upstream connection dropped
/// (e.g. a revoked token). `None` until the first own-ship nav arrives.
static LAST_OWN_SHIP_NAV: OnceLock<std::sync::Mutex<Option<std::time::Instant>>> = OnceLock::new();

/// The source name the emulator writes its own boat's navigation under.
pub(crate) const EMULATOR_SOURCE: &str = "emulator";

/// The source name navigation from the chart plotter that started mayara
/// (`--parent`) is written under.
const PARENT_SOURCE: &str = "parent";

/// Set when mayara runs as a chart plotter's helper (`--parent`), which is
/// the only case in which it takes navigation sent to it by a client.
static PARENT_FEED: AtomicBool = AtomicBool::new(false);

/// When a source mayara found itself last gave own-ship position or heading,
/// and AIS: while recent, what the chart plotter sends is not used.
static LAST_OWN_NAV: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
static LAST_OWN_AIS: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Which own-ship values the chart plotter wrote last. A source of mayara's
/// own that goes away or goes quiet withdraws only what it wrote, not these.
static POSITION_FROM_PARENT: AtomicBool = AtomicBool::new(false);
static HEADING_FROM_PARENT: AtomicBool = AtomicBool::new(false);
static HEADING_MAGNETIC_FROM_PARENT: AtomicBool = AtomicBool::new(false);
static COG_FROM_PARENT: AtomicBool = AtomicBool::new(false);
static SOG_FROM_PARENT: AtomicBool = AtomicBool::new(false);

/// Whether a write of no value would take away a value the chart plotter
/// wrote, which only the chart plotter itself may do.
fn keeps_parents(written_by_parent: &AtomicBool) -> bool {
    written_by_parent.load(Ordering::Acquire) && !from_parent()
}

/// Whether the magnetic heading came from a source mayara found itself, so a
/// true heading derived from it counts as one too.
static HEADING_MAGNETIC_OWN: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Set while a delta from the chart plotter is applied. What arrives this
    /// way is told apart by how it came in, not by its source label: a
    /// Signal K server mayara found may well call a source "parent".
    static FROM_PARENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn from_parent() -> bool {
    FROM_PARENT.with(std::cell::Cell::get)
}

/// Marks what is applied as the chart plotter's while it lives; holds what
/// was marked before.
struct FromParent(bool);

impl FromParent {
    fn enter() -> Self {
        FromParent(FROM_PARENT.with(|f| f.replace(true)))
    }
}

impl Drop for FromParent {
    fn drop(&mut self) {
        FROM_PARENT.with(|f| f.set(self.0));
    }
}

/// Own-ship navigation as the sources other than the emulator last reported
/// it. While one reports a position, the emulator sits where that source puts
/// the vessel instead of moving a boat of its own. Kept apart from the shared
/// values, which the emulator itself writes while it sails its own boat.
struct ExternalNav {
    /// Latitude, longitude and when they arrived
    position: Option<(f64, f64, std::time::Instant)>,
    /// True heading in radians and when it arrived
    heading_true: Option<(f64, std::time::Instant)>,
    /// COG in radians and when it arrived
    cog: Option<(f64, std::time::Instant)>,
    /// SOG in m/s and when it arrived
    sog: Option<(f64, std::time::Instant)>,
}

static EXTERNAL_NAV: std::sync::Mutex<ExternalNav> = std::sync::Mutex::new(ExternalNav {
    position: None,
    heading_true: None,
    cog: None,
    sog: None,
});

fn update_external_nav(update: impl FnOnce(&mut ExternalNav)) {
    if let Ok(mut nav) = EXTERNAL_NAV.lock() {
        update(&mut nav);
    }
}

/// Whether the shared true heading, and the shared COG and SOG, were last
/// written by the emulator, so it can take back what it wrote, and nothing
/// else, when another source takes over.
static HEADING_FROM_EMULATOR: AtomicBool = AtomicBool::new(false);
static COG_FROM_EMULATOR: AtomicBool = AtomicBool::new(false);
static SOG_FROM_EMULATOR: AtomicBool = AtomicBool::new(false);

fn mark_own_ship_nav_fresh() {
    let lock = LAST_OWN_SHIP_NAV.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(std::time::Instant::now());
    }
}

/// Seconds since the last own-ship nav update, or `None` if none has ever
/// arrived. A large value means the upstream stopped delivering (frozen nav).
pub fn own_ship_nav_age_secs() -> Option<u64> {
    LAST_OWN_SHIP_NAV
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|guard| guard.map(|t| t.elapsed().as_secs()))
}

/// Initialize the navigation broadcast sender (called once at startup)
pub fn init_nav_broadcast(tx: tokio::sync::broadcast::Sender<SignalKDelta>) {
    let _ = NAV_BROADCAST_TX.set(tx);
}

/// Broadcast a navigation update to subscribed clients
fn broadcast_nav_update(path: &str, value: f64, source: &str) {
    if let Some(tx) = NAV_BROADCAST_TX.get() {
        let mut delta = SignalKDelta::new();
        delta.add_navigation_update(path, value, source);
        // Ignore send errors (no subscribers)
        let _ = tx.send(delta);
    }
}

/// Broadcast a `navigation.position` update to subscribed clients. Position
/// is structured (`{latitude, longitude}`) so it needs its own broadcaster
/// distinct from the scalar `broadcast_nav_update` above.
fn broadcast_position_update(lat: f64, lon: f64, source: &str) {
    if let Some(tx) = NAV_BROADCAST_TX.get() {
        let mut delta = SignalKDelta::new();
        delta.add_position_update(lat, lon, source);
        let _ = tx.send(delta);
    }
}

/// Broadcast a Course API value (or its withdrawal, as `null`) to subscribed
/// clients.
fn broadcast_course_update(path: &str, value: Value) {
    if let Some(tx) = NAV_BROADCAST_TX.get() {
        let mut delta = SignalKDelta::new();
        delta.add_course_update(path, value, "signalk");
        let _ = tx.send(delta);
    }
}

/// Own-ship context detected from the upstream Signal K server
static OWN_SHIP_CONTEXT: OnceLock<RwLock<Option<String>>> = OnceLock::new();

/// AIS vessel store, populated from `vessels.*` upstream Signal K deltas.
static AIS_STORE: OnceLock<std::sync::Arc<AisVesselStore>> = OnceLock::new();

/// Get the own-ship context if detected
pub fn get_own_ship_context() -> Option<String> {
    OWN_SHIP_CONTEXT
        .get()
        .and_then(|lock| lock.read().ok())
        .and_then(|guard| guard.clone())
}

///// Set the own-ship context (detected from first message after vessels.self subscription)
fn set_own_ship_context(context: &str) {
    let lock = OWN_SHIP_CONTEXT.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        // Set on first sight, OR upgrade from the "vessels.self" placeholder
        // to a concrete `vessels.urn:mrn:signalk:uuid:...` once one arrives.
        // Constrain the upgrade target so an AIS-vessel context (e.g.
        // `vessels.urn:mrn:imo:mmsi:...`) cannot latch as own-ship and
        // misroute later own-ship URN deltas into the AIS store.
        let should_set = match guard.as_deref() {
            None => true,
            Some("vessels.self") if context.starts_with("vessels.urn:mrn:signalk:uuid:") => true,
            _ => false,
        };
        if should_set {
            log::info!("Own-ship context set to: {}", context);
            *guard = Some(context.to_string());
            // Drop the write guard before calling into AIS_STORE so the
            // store's own locks can be taken without holding ours.
            drop(guard);
            // If the REST seed already loaded our own ship as an AIS
            // target (the seed runs in parallel with this latch — see the
            // AIS Seed subsystem in lib/mod.rs), remove it now so the GUI
            // overlay doesn't render the operator's own boat as a target.
            if let Some(store) = AIS_STORE.get() {
                store.evict(context);
            }
        }
    }
}

/// Clear the own-ship context. Called on every Signal K reconnection so a
/// roam to a different server (with a different vessel URN) cannot silently
/// misroute AIS traffic to the stale context.
fn reset_own_ship_context() {
    if let Some(lock) = OWN_SHIP_CONTEXT.get()
        && let Ok(mut guard) = lock.write()
        && guard.is_some()
    {
        log::debug!("Clearing own-ship context on reconnect");
        *guard = None;
    }
}

/// Initialize the AIS vessel store (called once at startup)
pub fn init_ais_store(tx: tokio::sync::broadcast::Sender<SignalKDelta>) {
    let store = AisVesselStore::new(tx);
    let _ = AIS_STORE.set(store);
}

/// Get a reference to the AIS vessel store
pub fn get_ais_store() -> Option<&'static std::sync::Arc<AisVesselStore>> {
    AIS_STORE.get()
}

/// Health of mayara's upstream navigation source, surfaced on `/signalk` so a
/// GUI can tell the operator why own-ship position / AIS may be missing
/// (most often: an unapproved Signal K device token, so the authenticated
/// AIS REST seed never runs and the overlay stays empty).
#[derive(serde::Serialize)]
pub struct NavStatus {
    /// Configured upstream transport: `mdns`, `tcp`, `udp`, `ws`, `wss`,
    /// `nmea0183`, or `static`. Mirrors how the navigation address is parsed.
    pub transport: &'static str,
    /// A Signal K bearer token is configured (so the AIS REST snapshot can be
    /// fetched). Only meaningful for `ws`/`wss`/`mdns` transports.
    pub token_present: bool,
    /// Own-ship position is currently known. Cleared when the upstream
    /// disconnects, so this reflects live state, not "ever seen".
    pub have_position: bool,
    /// Seconds since the last own-ship nav update, or `null` if none has
    /// arrived (or it was cleared on disconnect). A large value paired with
    /// `have_position: false` is the signature of a dropped/revoked upstream.
    pub nav_age_seconds: Option<u64>,
    /// Whether own-ship nav is considered live (fresh within
    /// `NAV_STALE_AFTER_SECS`). `false` means the GUI is showing — or has
    /// dropped — a frozen value because the upstream stopped delivering.
    pub nav_live: bool,
    /// Number of AIS targets currently held in the store.
    pub ais_count: usize,
}

/// Own-ship nav older than this is considered stale. Upstream nav normally
/// arrives every 0.2–1 s; a multi-second gap means the source stopped.
const NAV_STALE_AFTER_SECS: u64 = 10;

/// Assemble the current navigation status from process-wide state. Lives in
/// the library so it can read the crate-private token accessor; the binary
/// only serializes the result.
pub fn nav_status(args: &Cli) -> NavStatus {
    let transport = if args.nmea0183 {
        "nmea0183"
    } else if args.static_position.is_some() {
        "static"
    } else {
        match &args.navigation_address {
            None => "mdns",
            // Same scheme set ConnectionType::parse accepts, matched the same
            // way it matches them; an interface name (no scheme) restricts
            // mDNS, so it's still discovery.
            Some(addr) => match addr
                .split_once(':')
                .map(|(scheme, rest)| (scheme.to_ascii_lowercase(), rest))
            {
                Some((scheme, _)) if scheme == "tcp" => "tcp",
                Some((scheme, _)) if scheme == "udp" => "udp",
                Some((scheme, _)) if scheme == "ws" => "ws",
                Some((scheme, _)) if scheme == "wss" => "wss",
                _ => "mdns",
            },
        }
    };

    let (lat, lon) = get_position();
    let nav_age_seconds = own_ship_nav_age_secs();
    NavStatus {
        transport,
        token_present: crate::signalk::get_signalk_token().is_some(),
        have_position: lat.is_some() && lon.is_some(),
        nav_age_seconds,
        nav_live: nav_age_seconds.is_some_and(|age| age < NAV_STALE_AFTER_SECS),
        ais_count: get_ais_store()
            .map(|s| s.get_all_active().len())
            .unwrap_or(0),
    }
}

/// Update AIS vessel data from Signal K message
fn update_ais_vessel(context: &str, updates: &Value) {
    if let Some(store) = AIS_STORE.get() {
        // Only a vessel the store takes is AIS of mayara's own: another
        // context (a Signal K uuid, say) has no MMSI and is dropped there.
        if AisVesselStore::extract_mmsi(context).is_some() {
            mark_now(&LAST_OWN_AIS);
        }
        store.update(context, updates);
    }
}

fn mark_now(at: &std::sync::Mutex<Option<std::time::Instant>>) {
    mark_at(at, std::time::Instant::now());
}

/// Records `when`, unless a later time is recorded already: a heading
/// recomputed from an old observation must not make a newer position look old.
fn mark_at(at: &std::sync::Mutex<Option<std::time::Instant>>, when: std::time::Instant) {
    if let Ok(mut at) = at.lock() {
        *at = Some(at.map_or(when, |at| at.max(when)));
    }
}

fn is_recent(at: &std::sync::Mutex<Option<std::time::Instant>>) -> bool {
    at.lock()
        .ok()
        .and_then(|at| *at)
        .is_some_and(|at| at.elapsed() < Duration::from_secs(NAV_STALE_AFTER_SECS))
}

/// Whether `source` is one mayara found itself, rather than its own emulator
/// or the chart plotter that started it.
fn is_own_source(source: &str) -> bool {
    source != EMULATOR_SOURCE && !from_parent()
}

/// Take navigation from the chart plotter that started mayara (`--parent`).
pub fn enable_parent_feed() {
    PARENT_FEED.store(true, Ordering::Release);
}

/// What became of a Signal K delta sent by a client.
#[derive(Debug, PartialEq, Eq)]
pub enum ParentDelta {
    /// Used: mayara has no source of its own for what it carries
    Applied,
    /// Not used: a source mayara found itself gives the same data
    Deferred,
    /// Not used: mayara was not started by a chart plotter (`--parent`)
    Refused,
}

/// Use a Signal K delta from the chart plotter that started mayara: own-ship
/// navigation under `vessels.self` (or no context), AIS under the vessel's
/// own context. Each is a fallback, used only while no source mayara found
/// itself gives the same, so a boat with its own Signal K server or NMEA feed
/// works as it would without a chart plotter.
///
/// The check and the write are not one step: a source of mayara's own that
/// writes in between is overwritten by this delta, and puts its value back
/// with its next update, which also defers the chart plotter again.
pub fn apply_parent_delta(delta: &Value) -> ParentDelta {
    if !PARENT_FEED.load(Ordering::Acquire) {
        return ParentDelta::Refused;
    }
    let context = delta["context"].as_str().unwrap_or("vessels.self");
    let updates = &delta["updates"];
    if context == "vessels.self" {
        if is_recent(&LAST_OWN_NAV) {
            return ParentDelta::Deferred;
        }
        let _from_parent = FromParent::enter();
        for values in updates
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|update| update["values"].as_array())
            .flatten()
        {
            apply_signalk_value(values, PARENT_SOURCE);
        }
    } else {
        if is_recent(&LAST_OWN_AIS) {
            return ParentDelta::Deferred;
        }
        if let Some(store) = AIS_STORE.get() {
            store.update(context, updates);
        }
    }
    ParentDelta::Applied
}

/// Pull the full `vessels/` REST snapshot from the upstream Signal K server
/// and seed the AIS store with everything it knows. Without this, the store
/// only fills as upstream pushes per-vessel deltas (~5-60s per vessel) and
/// a freshly-connected GUI sees the overlay trickle in over minutes.
/// Best-effort: any failure (unreachable, malformed JSON)
/// is logged at debug and ignored; per-vessel WS deltas will fill the gap.
pub(crate) async fn seed_ais_from_upstream(base: &str, accept_invalid_certs: bool) {
    let Some(store) = get_ais_store() else {
        return;
    };
    let url = if base.ends_with('/') {
        format!("{}vessels/", base)
    } else {
        format!("{}/vessels/", base)
    };
    log::info!("Seeding AIS store from {}", url);

    let client = match crate::util::http_client()
        .danger_accept_invalid_certs(accept_invalid_certs)
        .timeout(std::time::Duration::from_secs(20))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            log::debug!("AIS seed: client build failed: {}", e);
            return;
        }
    };
    let mut req = client.get(&url);
    if let Some(token) = crate::signalk::get_signalk_token() {
        req = req.bearer_auth(token);
    }
    let tree: Value = match req.send().await {
        Ok(r) if r.status().is_success() => match r.json().await {
            Ok(v) => v,
            Err(e) => {
                log::debug!("AIS seed: JSON parse failed: {}", e);
                return;
            }
        },
        Ok(r) => {
            log::debug!("AIS seed: HTTP {}", r.status());
            return;
        }
        Err(e) => {
            log::debug!("AIS seed: GET failed: {}", e);
            return;
        }
    };

    let Some(tree_obj) = tree.as_object() else {
        return;
    };
    // Skip own-ship's MMSI context — it shows up in the REST tree just like
    // any other vessel, and without this guard the GUI would render the
    // operator's own boat as a moving AIS target on the PPI.
    let own_ship = get_own_ship_context();
    let mut seeded = 0;
    let mut skipped_own_ship = false;
    for (ctx_key, vessel) in tree_obj {
        // Skip `urn:mrn:signalk:uuid:*` entries — those are own-ship or
        // local-without-MMSI vessels; the GUI filters them too.
        if !ctx_key.starts_with("urn:mrn:imo:mmsi:") {
            continue;
        }
        let context = format!("vessels.{}", ctx_key);
        if own_ship.as_deref() == Some(context.as_str()) {
            skipped_own_ship = true;
            continue;
        }
        let Some(updates) = build_seed_updates(vessel) else {
            continue;
        };
        mark_now(&LAST_OWN_AIS);
        if store.update(&context, &updates) {
            seeded += 1;
        }
    }
    log::info!(
        "Seeded {} AIS vessels from upstream snapshot{}",
        seeded,
        if skipped_own_ship {
            " (own ship skipped)"
        } else {
            ""
        }
    );
}

/// Flatten a Signal K vessel REST node `{ navigation: { position: {value: ...},
/// ...}, name: "...", design: {...} }` into a delta-shaped
/// `[{ values: [{path, value}, ...]}]` array that `AisVesselStore::update`
/// already knows how to consume.
fn build_seed_updates(vessel: &Value) -> Option<Value> {
    use serde_json::json;
    let mut values: Vec<Value> = Vec::new();

    // Top-level `name` is an empty-path metadata value in delta form.
    if let Some(name) = vessel.get("name").and_then(|v| v.as_str()) {
        values.push(json!({ "path": "", "value": { "name": name } }));
    }

    let push_value = |values: &mut Vec<Value>, path: &str, v: &Value| {
        if let Some(inner) = v.get("value") {
            values.push(json!({ "path": path, "value": inner.clone() }));
        }
    };

    if let Some(nav) = vessel.get("navigation") {
        for path in [
            "position",
            "headingTrue",
            "courseOverGroundTrue",
            "speedOverGround",
        ] {
            if let Some(node) = nav.get(path) {
                push_value(&mut values, &format!("navigation.{}", path), node);
            }
        }
    }
    if let Some(design) = vessel.get("design") {
        if let Some(node) = design.get("length") {
            push_value(&mut values, "design.length", node);
        }
        if let Some(node) = design.get("beam") {
            push_value(&mut values, "design.beam", node);
        }
    }
    if let Some(sensors) = vessel.get("sensors").and_then(|s| s.get("ais")) {
        for path in ["fromBow", "fromCenter"] {
            if let Some(node) = sensors.get(path) {
                push_value(&mut values, &format!("sensors.ais.{}", path), node);
            }
        }
    }

    if values.is_empty() {
        return None;
    }
    Some(json!([{ "values": values }]))
}

/// Source label used when a true heading is derived from magnetic heading and
/// variation. `set_heading_true` keys off this to decide whether the caller is
/// a real (authoritative) true source or the derivation path.
const DERIVED_SOURCE: &str = "magnetic+variation";

/// The source name the `--static-position` seeding writes under.
const STATIC_SOURCE: &str = "static";

/// Whether a write from `source` has to be refused because the installation
/// was given a fixed position. A shore station or a radar on a pier knows
/// where it is and which way it points; an upstream that disagrees is wrong,
/// and an upstream that disconnects must not be able to take the position
/// away with it.
fn static_nav_refuses(static_nav: bool, source: &str) -> bool {
    static_nav && source != STATIC_SOURCE
}

fn static_nav_holds() -> bool {
    STATIC_NAV.load(Ordering::Acquire)
}

/// Re-assert a fixed position and publish it, whether or not it changed.
///
/// A fixed installation's values never change, so the change-gated broadcasts
/// in the setters would only ever fire once, and a GUI client connecting later
/// would never be told where the radar is or which way it points. Called on a
/// timer, this both keeps own-ship nav fresh and answers late joiners.
pub fn refresh_static_nav(lat: f64, lon: f64, heading_rad: f64) {
    set_static_nav(lat, lon, heading_rad);
    broadcast_position_update(lat, lon, STATIC_SOURCE);
    broadcast_heading(STATIC_SOURCE);
}

/// Seed own-ship nav from `--static-position` and make it authoritative.
/// Idempotent: the periodic refresh calls it to keep the values fresh, so a
/// fixed installation never ages into "no navigation data".
pub fn set_static_nav(lat: f64, lon: f64, heading_rad: f64) {
    STATIC_NAV.store(true, Ordering::Release);
    // Position and heading carry the source the guard recognises; COG and SOG
    // have no source, so they are stored past the guard rather than through it.
    set_position(Some(lat), Some(lon), STATIC_SOURCE);
    set_heading_true(Some(heading_rad), STATIC_SOURCE);
    store_cog(Some(heading_rad));
    store_sog(Some(0.0));
    // Kept fresh by the periodic refresh, so the Furuno own-ship relay
    // reports a fixed installation lying still, heading its way
    update_external_nav(|nav| {
        let now = std::time::Instant::now();
        nav.cog = Some((heading_rad.rem_euclid(std::f64::consts::TAU), now));
        nav.sog = Some((0.0, now));
    });
}

///
/// Get the heading in radians [0..2*PI>
///
pub fn get_heading_true() -> Option<f64> {
    let heading = HEADING_TRUE.load(Ordering::Acquire);
    if !heading.is_nan() {
        return Some(heading);
    }
    None
}

/// Get the magnetic heading in radians [0..2*PI>, if known. Forwarded to the
/// GUI for the true/magnetic readout toggle; never used for radar geometry.
pub fn get_heading_magnetic() -> Option<f64> {
    let heading = HEADING_MAGNETIC.load(Ordering::Acquire);
    if !heading.is_nan() {
        return Some(heading);
    }
    None
}

/// Whether an angle in radians is one the heading and course setters take:
/// they normalise anything within a turn either side of [0, 2π) and assert
/// on the rest, so a value from the network must be checked against this
/// first.
fn is_storable_angle(radians: f64) -> bool {
    use std::f64::consts::TAU;

    radians > -TAU && radians < 2.0 * TAU
}

///
/// Set the heading in radians [0..2*PI>
///
pub(crate) fn set_heading_true(heading: Option<f64>, source: &str) {
    set_heading_true_seen(heading, source, std::time::Instant::now());
}

/// As [`set_heading_true`], for a heading that came in at `seen`.
fn set_heading_true_seen(heading: Option<f64>, source: &str, seen: std::time::Instant) {
    set_heading_true_from(heading, source, seen, is_own_source(source));
}

/// As [`set_heading_true_seen`]; `own` says whether it counts as navigation
/// from a source mayara found itself.
fn set_heading_true_from(heading: Option<f64>, source: &str, seen: std::time::Instant, own: bool) {
    use std::f64::consts::TAU;

    if static_nav_refuses(static_nav_holds(), source) {
        return;
    }

    if let Some(h) = heading {
        assert!(
            is_storable_angle(h),
            "set_heading_true: heading {h} rad ({} deg) from '{source}' is out of range",
            h.to_degrees()
        );
        // Any real true-heading source (SignalK headingTrue, NMEA0183 HDT,
        // static config) takes permanent precedence over a value derived
        // from magnetic heading + variation. The emulator and the chart
        // plotter do not: a source mayara finds later may only send magnetic
        // heading and variation.
        if source != DERIVED_SOURCE && source != EMULATOR_SOURCE && !from_parent() {
            TRUE_HEADING_AUTHORITATIVE.store(true, Ordering::Release);
        }
        let h = h.rem_euclid(TAU);

        HEADING_FROM_PARENT.store(from_parent(), Ordering::Release);
        mark_own_ship_nav_fresh();
        if own {
            // When the heading was seen, not now: a variation update that
            // recomputes an old derived heading must not make it fresh.
            mark_at(&LAST_OWN_NAV, seen);
        }
        HEADING_FROM_EMULATOR.store(source == EMULATOR_SOURCE, Ordering::Release);
        if source != EMULATOR_SOURCE {
            update_external_nav(|nav| nav.heading_true = Some((h, seen)));
        }
        let old = HEADING_TRUE.swap(h, Ordering::AcqRel);
        // Only broadcast if value changed significantly (> 0.001 rad ~ 0.06 deg)
        if (old - h).abs() > 0.001 || old.is_nan() {
            broadcast_nav_update("navigation.headingTrue", h, source);
        }
    } else if !keeps_parents(&HEADING_FROM_PARENT) {
        HEADING_FROM_PARENT.store(false, Ordering::Release);
        HEADING_TRUE.store(f64::NAN, Ordering::Release);
        if source != EMULATOR_SOURCE {
            update_external_nav(|nav| nav.heading_true = None);
        }
    }
}

/// Derive a true heading from magnetic heading and variation, both in radians.
/// Signal K convention: `true = magnetic + variation`. Returns `None` unless
/// both inputs are present.
pub(crate) fn derive_true_heading(magnetic: Option<f64>, variation: Option<f64>) -> Option<f64> {
    match (magnetic, variation) {
        (Some(m), Some(v)) => Some((m + v).rem_euclid(std::f64::consts::TAU)),
        _ => None,
    }
}

/// Whether the magnetic+variation derivation should run. It must not when a
/// real true-heading source is authoritative.
fn should_derive(true_authoritative: bool) -> bool {
    !true_authoritative
}

/// Set the magnetic heading in radians. Broadcast to the GUI (for the readout
/// toggle) and feed the magnetic→true derivation.
pub(crate) fn set_heading_magnetic(heading: Option<f64>, source: &str) {
    set_heading_magnetic_seen(heading, source, std::time::Instant::now());
}

/// As [`set_heading_magnetic`], for a heading that came in at `seen`.
fn set_heading_magnetic_seen(heading: Option<f64>, source: &str, seen: std::time::Instant) {
    // A fixed installation that reports someone else's magnetic heading
    // contradicts the true heading it is reporting, so this is refused with
    // the rest of own-ship nav.
    if static_nav_refuses(static_nav_holds(), source) {
        return;
    }

    use std::f64::consts::TAU;

    if let Some(h) = heading {
        assert!(
            is_storable_angle(h),
            "set_heading_magnetic: heading {h} rad ({} deg) from '{source}' is out of range",
            h.to_degrees()
        );
        let h = h.rem_euclid(TAU);
        *HEADING_MAGNETIC_SEEN.lock().unwrap() = Some(seen);
        HEADING_MAGNETIC_OWN.store(is_own_source(source), Ordering::Release);
        HEADING_MAGNETIC_FROM_PARENT.store(from_parent(), Ordering::Release);
        let old = HEADING_MAGNETIC.swap(h, Ordering::AcqRel);
        if (old - h).abs() > 0.001 || old.is_nan() {
            broadcast_nav_update("navigation.headingMagnetic", h, source);
        }
    } else if !keeps_parents(&HEADING_MAGNETIC_FROM_PARENT) {
        HEADING_MAGNETIC_FROM_PARENT.store(false, Ordering::Release);
        *HEADING_MAGNETIC_SEEN.lock().unwrap() = None;
        HEADING_MAGNETIC.store(f64::NAN, Ordering::Release);
    }
    recompute_derived_true();
}

/// Set the magnetic variation in radians and feed the magnetic→true derivation.
/// Not displayed, so no GUI broadcast.
pub(crate) fn set_magnetic_variation(variation: Option<f64>) {
    // Variation is a property of where you are, and a fixed installation is
    // not where the upstream vessel is.
    if static_nav_holds() {
        return;
    }

    match variation {
        Some(v) => MAGNETIC_VARIATION.store(v, Ordering::Release),
        None => MAGNETIC_VARIATION.store(f64::NAN, Ordering::Release),
    }
    recompute_derived_true();
}

/// Recompute the canonical true heading from magnetic heading + variation,
/// unless a real true-heading source is already authoritative. Only arms the
/// own-ship-nav probe when a true heading is actually produced, so a
/// magnetic-only feed without variation does not falsely satisfy the probe.
fn recompute_derived_true() {
    if !should_derive(TRUE_HEADING_AUTHORITATIVE.load(Ordering::Acquire)) {
        return;
    }
    let magnetic = {
        let v = HEADING_MAGNETIC.load(Ordering::Acquire);
        (!v.is_nan()).then_some(v)
    };
    let variation = {
        let v = MAGNETIC_VARIATION.load(Ordering::Acquire);
        (!v.is_nan()).then_some(v)
    };
    let seen = *HEADING_MAGNETIC_SEEN.lock().unwrap();
    if let (Some(t), Some(seen)) = (derive_true_heading(magnetic, variation), seen) {
        let magnetic_from_parent = HEADING_MAGNETIC_FROM_PARENT.load(Ordering::Acquire);
        // A magnetic heading that stopped coming in does not replace the
        // chart plotter's current heading when only the variation is renewed.
        if HEADING_FROM_PARENT.load(Ordering::Acquire)
            && !magnetic_from_parent
            && fresh_nav(Some(((), seen)), std::time::Instant::now()).is_none()
        {
            return;
        }
        // Derived from the chart plotter's magnetic heading, it is the chart
        // plotter's too.
        let _from_parent = magnetic_from_parent.then(FromParent::enter);
        let own = HEADING_MAGNETIC_OWN.load(Ordering::Acquire);
        set_heading_true_from(Some(t), DERIVED_SOURCE, seen, own);
        if own {
            mark_signalk_own_ship_nav_seen();
        }
    }
}

/// Force broadcast the current heading value (for emulator to ensure GUI receives heading)
pub(crate) fn broadcast_heading(source: &str) {
    let h = HEADING_TRUE.load(Ordering::Acquire);
    if !h.is_nan() {
        broadcast_nav_update("navigation.headingTrue", h, source);
    }
}

pub fn get_radar_position() -> Option<GeoPosition> {
    if POSITION_VALID.load(Ordering::Acquire) {
        let lat = POSITION_LAT.load(Ordering::Acquire);
        let lon = POSITION_LON.load(Ordering::Acquire);
        return Some(GeoPosition::new(lat, lon));
    }
    None
}

/// Own ship as a live source other than the emulator reports it: the
/// position, and the true heading in radians (or the course over ground when
/// the source sends no heading).
pub(crate) fn external_own_ship() -> Option<(GeoPosition, Option<f64>)> {
    external_own_ship_at(std::time::Instant::now())
}

fn external_own_ship_at(now: std::time::Instant) -> Option<(GeoPosition, Option<f64>)> {
    let nav = EXTERNAL_NAV.lock().ok()?;
    let (lat, lon, at) = nav.position?;
    // A source can keep sending positions after its heading or course has
    // stopped, so each one ages on its own
    let direction = |value| fresh_nav(value, now);
    fresh_nav(Some(((), at)), now).map(|()| {
        (
            GeoPosition::new(lat, lon),
            direction(nav.heading_true).or(direction(nav.cog)),
        )
    })
}

/// Own ship's course over ground in radians and speed over ground in m/s,
/// as a live source other than the emulator reports them, each while it
/// still comes in.
pub(crate) fn external_course_and_speed() -> (Option<f64>, Option<f64>) {
    external_course_and_speed_at(std::time::Instant::now())
}

fn external_course_and_speed_at(now: std::time::Instant) -> (Option<f64>, Option<f64>) {
    EXTERNAL_NAV
        .lock()
        .map(|nav| (fresh_nav(nav.cog, now), fresh_nav(nav.sog, now)))
        .unwrap_or_default()
}

/// Own ship's true heading in radians, as a live source other than the
/// emulator reports it, while it still comes in.
pub(crate) fn external_heading_true() -> Option<f64> {
    external_heading_true_at(std::time::Instant::now())
}

fn external_heading_true_at(now: std::time::Instant) -> Option<f64> {
    fresh_nav(EXTERNAL_NAV.lock().ok()?.heading_true, now)
}

/// A value that arrived less than `NAV_STALE_AFTER_SECS` before `now`.
fn fresh_nav<T>(value: Option<(T, std::time::Instant)>, now: std::time::Instant) -> Option<T> {
    value.and_then(|(v, at)| {
        (now.saturating_duration_since(at).as_secs() < NAV_STALE_AFTER_SECS).then_some(v)
    })
}

/// Take back the heading, COG and SOG the emulator wrote for its own boat
/// when another source takes over, so a source that sends none of them does
/// not leave the emulator's values behind as the vessel's. Values another
/// source wrote since stay.
pub(crate) fn withdraw_emulator_nav() {
    if HEADING_FROM_EMULATOR.swap(false, Ordering::AcqRel) {
        HEADING_TRUE.store(f64::NAN, Ordering::Release);
    }
    if COG_FROM_EMULATOR.swap(false, Ordering::AcqRel) {
        COG.store(f64::NAN, Ordering::Release);
    }
    if SOG_FROM_EMULATOR.swap(false, Ordering::AcqRel) {
        SOG.store(f64::NAN, Ordering::Release);
    }
}

pub fn get_position() -> (Option<f64>, Option<f64>) {
    if POSITION_VALID.load(Ordering::Acquire) {
        let lat = POSITION_LAT.load(Ordering::Acquire);
        let lon = POSITION_LON.load(Ordering::Acquire);
        log::trace!("navdata::get_position() -> lat={}, lon={}", lat, lon);
        return (Some(lat), Some(lon));
    }
    (None, None)
}

pub(crate) fn set_position(lat: Option<f64>, lon: Option<f64>, source: &str) {
    if static_nav_refuses(static_nav_holds(), source) {
        return;
    }
    if let (Some(lat), Some(lon)) = (lat, lon) {
        log::trace!("navdata::set_position(lat={}, lon={})", lat, lon);
        POSITION_FROM_PARENT.store(from_parent(), Ordering::Release);
        mark_own_ship_nav_fresh();
        if is_own_source(source) {
            mark_now(&LAST_OWN_NAV);
        }
        if source != EMULATOR_SOURCE {
            update_external_nav(|nav| {
                nav.position = Some((lat, lon, std::time::Instant::now()));
            });
        }
        let old_lat = POSITION_LAT.swap(lat, Ordering::AcqRel);
        let old_lon = POSITION_LON.swap(lon, Ordering::AcqRel);
        let was_valid = POSITION_VALID.swap(true, Ordering::AcqRel);
        // Only broadcast on meaningful change — ~1m at the equator
        // (1e-5 deg ≈ 1.11 m). Avoids flooding subscribers with sub-meter
        // GPS jitter on a stationary boat.
        let changed = !was_valid || (old_lat - lat).abs() > 1e-5 || (old_lon - lon).abs() > 1e-5;
        if changed {
            broadcast_position_update(lat, lon, source);
        }
    } else if !keeps_parents(&POSITION_FROM_PARENT) {
        POSITION_FROM_PARENT.store(false, Ordering::Release);
        POSITION_VALID.store(false, Ordering::Release);
        if source != EMULATOR_SOURCE {
            update_external_nav(|nav| nav.position = None);
        }
    }
}

/// Drop the last-known own-ship heading and position when the upstream
/// navigation source disconnects, so the GUI shows "no data" rather than a
/// frozen value that silently drifts from reality (e.g. after a revoked
/// token kills the WS). Only own-ship nav is cleared; AIS targets age out on
/// their own timeout. Resets the freshness clock too. Skips the clear when no
/// own-ship nav was ever received, so a transport that never carried nav
/// (e.g. anonymous tcp on a hidden-vessels server) doesn't churn broadcasts.
pub(crate) fn clear_own_ship_nav() {
    for path in course::clear() {
        broadcast_course_update(path, Value::Null);
    }
    // A fixed installation keeps knowing where it is when an upstream goes
    // away: the position came from the command line, not from the peer that
    // just dropped, and clearing it would leave the radar with nothing.
    if static_nav_holds() {
        return;
    }
    if own_ship_nav_age_secs().is_none() {
        return;
    }
    // What the chart plotter wrote stays: it did not come from the upstream
    // that went away. The setters see to that, value by value.
    set_heading_true(None, "disconnect");
    // What a true heading may be derived from goes with it.
    set_heading_magnetic(None, "disconnect");
    set_position(None, None, "disconnect");
    set_cog(None);
    set_sog(None);
    if let Some(lock) = LAST_OWN_SHIP_NAV.get()
        && let Ok(mut guard) = lock.lock()
    {
        *guard = None;
    }
}

pub fn get_cog() -> Option<f64> {
    let cog = COG.load(Ordering::Acquire);
    if !cog.is_nan() {
        return Some(cog);
    }
    None
}

pub(crate) fn set_cog(cog: Option<f64>) {
    if static_nav_holds() {
        return;
    }
    if cog.is_none() && keeps_parents(&COG_FROM_PARENT) {
        return;
    }
    COG_FROM_PARENT.store(cog.is_some() && from_parent(), Ordering::Release);
    COG_FROM_EMULATOR.store(false, Ordering::Release);
    store_cog(cog);
    let cog = cog.map(|c| c.rem_euclid(std::f64::consts::TAU));
    update_external_nav(|nav| nav.cog = cog.map(|c| (c, std::time::Instant::now())));
    if let Some(cog) = get_cog() {
        broadcast_nav_update("navigation.courseOverGroundTrue", cog, "mayara");
    }
}

/// COG in radians and SOG in m/s of the boat the emulator sails itself.
pub(crate) fn set_emulator_course(cog: f64, sog: f64) {
    if static_nav_holds() {
        return;
    }
    COG_FROM_EMULATOR.store(true, Ordering::Release);
    SOG_FROM_EMULATOR.store(true, Ordering::Release);
    COG_FROM_PARENT.store(false, Ordering::Release);
    SOG_FROM_PARENT.store(false, Ordering::Release);
    store_cog(Some(cog));
    store_sog(Some(sog));
    let cog = cog.rem_euclid(std::f64::consts::TAU);
    broadcast_nav_update("navigation.courseOverGroundTrue", cog, EMULATOR_SOURCE);
    broadcast_nav_update("navigation.speedOverGround", sog, EMULATOR_SOURCE);
}

fn store_cog(cog: Option<f64>) {
    use std::f64::consts::TAU;

    if let Some(c) = cog {
        assert!(
            is_storable_angle(c),
            "set_cog: COG {c} rad ({} deg) is out of range",
            c.to_degrees()
        );
        COG.store(c.rem_euclid(TAU), Ordering::Release);
    } else {
        COG.store(f64::NAN, Ordering::Release);
    }
}

pub fn get_sog() -> Option<f64> {
    let sog = SOG.load(Ordering::Acquire);
    if !sog.is_nan() {
        return Some(sog);
    }
    None
}

pub(crate) fn set_sog(sog: Option<f64>) {
    if static_nav_holds() {
        return;
    }
    if sog.is_none() && keeps_parents(&SOG_FROM_PARENT) {
        return;
    }
    SOG_FROM_PARENT.store(sog.is_some() && from_parent(), Ordering::Release);
    SOG_FROM_EMULATOR.store(false, Ordering::Release);
    store_sog(sog);
    update_external_nav(|nav| nav.sog = sog.map(|s| (s, std::time::Instant::now())));
    if let Some(sog) = sog {
        broadcast_nav_update("navigation.speedOverGround", sog, "mayara");
    }
}

fn store_sog(sog: Option<f64>) {
    if let Some(s) = sog {
        SOG.store(s, Ordering::Release);
    } else {
        SOG.store(f64::NAN, Ordering::Release);
    }
}

const NMEA0183_SERVICE_NAME: &str = "_nmea-0183._tcp.local.";
/// The IANA `nmea-0183` port, where gateways, AIS receivers and multiplexers
/// that announce nothing broadcast their sentences.
const NMEA0183_UDP_PORT: u16 = 10110;
/// How long an announced TCP service gets to turn up before a broadcaster is
/// taken instead: a lost connection shows, a broadcast just stops.
const TCP_SERVICE_PREFERENCE: Duration = Duration::from_secs(5);
/// How long a broadcaster may go quiet before discovery starts over.
const BROADCAST_QUIET_LIMIT: Duration = Duration::from_secs(30);

/// Listens on `addr` alongside any other program on this host that does the
/// same, as each of them should get the broadcasts.
fn udp_broadcast_listener(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let socket = crate::network::new_socket_for(&addr)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&addr.into())?;
    UdpSocket::from_std(socket.into())
}

/// `socket` once a sender of navigation data is heard on it from `from` on,
/// on `interface` when discovery is restricted to one, with that sender. The
/// socket is not connected to it: a boat can broadcast its GPS, its heading
/// sensor and its AIS from different boxes, and each of them is heard (#818).
/// Pending forever without a socket, so a select! branch on it never fires.
async fn nmea0183_broadcaster(
    socket: Option<UdpSocket>,
    from: tokio::time::Instant,
    interface: Option<&str>,
) -> std::io::Result<(UdpSocket, SocketAddr)> {
    let Some(socket) = socket else {
        return std::future::pending().await;
    };
    let mut buf = [0; 2000];
    loop {
        let (len, sender) = socket.recv_from(&mut buf).await?;
        if tokio::time::Instant::now() >= from
            && is_on(interface, &sender)
            && carries_navigation(&buf[..len])
        {
            return Ok((socket, sender));
        }
    }
}

/// Whether `sender` is on one of `networks`, or `networks` is `None` as
/// discovery is not restricted to one interface. Looked up once for a run of
/// datagrams, not for each of them.
fn is_on_networks(networks: Option<&[(Ipv4Addr, Ipv4Addr)]>, sender: &SocketAddr) -> bool {
    match (networks, sender) {
        (None, _) => true,
        (Some(networks), SocketAddr::V4(v4)) => networks
            .iter()
            .any(|(own, mask)| crate::network::match_ipv4(v4.ip(), own, mask)),
        (Some(_), SocketAddr::V6(_)) => false,
    }
}

fn is_on(interface: Option<&str>, sender: &SocketAddr) -> bool {
    match (interface, sender) {
        (None, _) => true,
        (Some(name), SocketAddr::V4(v4)) => crate::network::is_on_interface(name, v4.ip()),
        (Some(_), SocketAddr::V6(_)) => false,
    }
}

/// Whether a datagram holds a checksummed sentence with position, heading or
/// motion, which tells a navigation source from AIS or other traffic. A
/// sentence the receiver would reject as corrupt, or one without the
/// position, heading or motion it exists to carry, does not count, so a
/// sender of only those cannot win discovery over one with usable data.
fn carries_navigation(datagram: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(datagram) else {
        return false;
    };
    let mut parser = nmea0183::Parser::new();
    text.lines().map(str::trim).any(|line| {
        nmea0183::has_checksum(line)
            && match parser.parse(line) {
                Ok(Sentence::Rmc(rmc)) => {
                    check_rmc_motion(&rmc).is_ok()
                        && rmc.active != Some(false)
                        && check_nmea_position(rmc.latitude, rmc.longitude).is_ok()
                        && ((rmc.latitude.is_some() && rmc.longitude.is_some())
                            || rmc_gives_motion(&rmc))
                }
                Ok(Sentence::Gll(gll)) => {
                    gll.valid != Some(false)
                        && gll.latitude.is_some()
                        && gll.longitude.is_some()
                        && check_nmea_position(gll.latitude, gll.longitude).is_ok()
                }
                Ok(Sentence::Gga(gga)) => {
                    gga.has_fix
                        && gga.latitude.is_some()
                        && gga.longitude.is_some()
                        && check_nmea_position(gga.latitude, gga.longitude).is_ok()
                }
                Ok(Sentence::Hdt(hdt)) => {
                    matches!(nmea_angle(hdt.heading_true, "heading"), Ok(Some(_)))
                }
                Ok(Sentence::Vtg(vtg)) => {
                    (vtg.cog_true.is_some() || vtg.sog_knots.is_some() || vtg.sog_kph.is_some())
                        && nmea_angle(vtg.cog_true, "course").is_ok()
                        && check_nmea_speed(vtg.sog_knots, "kn").is_ok()
                        && check_nmea_speed(vtg.sog_kph, "km/h").is_ok()
                }
                _ => false,
            }
    })
}

/// Subscription for own-ship navigation data only
const SUBSCRIBE_SELF: &str = "{\"context\":\"vessels.self\",\"subscribe\":[{\"path\":\"navigation.headingTrue\"},{\"path\":\"navigation.headingMagnetic\"},{\"path\":\"navigation.magneticVariation\"},{\"path\":\"navigation.position\"},{\"path\":\"navigation.speedOverGround\"},{\"path\":\"navigation.courseOverGroundTrue\"}]}\r\n";

/// The own ship's active course from the Signal K Course API. Its own
/// `vessels.self` subscription rather than part of `SUBSCRIBE_VESSELS`, so
/// another vessel's course never reaches the AIS store, where a delta carrying
/// only unknown paths would still create a vessel.
const SUBSCRIBE_COURSE: &str = concat!(
    "{\"context\":\"vessels.self\",\"subscribe\":[",
    "{\"path\":\"navigation.course.activeRoute\"},",
    "{\"path\":\"navigation.course.nextPoint\"},",
    "{\"path\":\"navigation.course.previousPoint\"}",
    "]}\r\n"
);

/// Additional subscription for all vessels (sent after own-ship context is known),
/// limited to the paths the AIS store reads. A `*` path makes the server stream
/// every path of every vessel, which on a busy boat is most of its output.
/// The empty path carries the vessel name.
const SUBSCRIBE_ALL: &str = concat!(
    "{\"context\":\"vessels.*\",\"subscribe\":[",
    "{\"path\":\"\"},",
    "{\"path\":\"navigation.position\"},",
    "{\"path\":\"navigation.headingTrue\"},",
    "{\"path\":\"navigation.courseOverGroundTrue\"},",
    "{\"path\":\"navigation.speedOverGround\"},",
    "{\"path\":\"design.length\"},",
    "{\"path\":\"design.beam\"},",
    "{\"path\":\"sensors.ais.fromBow\"},",
    "{\"path\":\"sensors.ais.fromCenter\"}",
    "]}\r\n"
);

/// The own-ship and AIS paths as one `vessels.*` subscription, used when the
/// server's hello names our vessel. `vessels.*` matches our own vessel too, so
/// subscribing to `vessels.self` alongside it would deliver every own-ship
/// delta twice.
const SUBSCRIBE_VESSELS: &str = concat!(
    "{\"context\":\"vessels.*\",\"subscribe\":[",
    "{\"path\":\"\"},",
    "{\"path\":\"navigation.position\"},",
    "{\"path\":\"navigation.headingTrue\"},",
    "{\"path\":\"navigation.headingMagnetic\"},",
    "{\"path\":\"navigation.magneticVariation\"},",
    "{\"path\":\"navigation.courseOverGroundTrue\"},",
    "{\"path\":\"navigation.speedOverGround\"},",
    "{\"path\":\"design.length\"},",
    "{\"path\":\"design.beam\"},",
    "{\"path\":\"sensors.ais.fromBow\"},",
    "{\"path\":\"sensors.ais.fromCenter\"}",
    "]}\r\n"
);

/// A Signal K subscription the transport layer should send in response to an
/// incoming message. Both TCP and WebSocket receive loops share this decision
/// logic via `NavigationData::signalk_actions_for_line`.
#[derive(Clone, Copy, Debug)]
enum SignalKSubscription {
    /// Initial own-ship subscription; sent once we receive the hello message.
    OwnShip,
    /// All-vessels subscription for AIS forwarding; sent once we know the
    /// own-ship context.
    AllVessels,
    /// Own-ship and AIS paths in one subscription; sent instead of the two
    /// above when the hello names our vessel.
    Vessels,
    /// Own-ship active course; sent with the first own-ship subscription.
    Course,
}

impl SignalKSubscription {
    fn payload(self) -> &'static str {
        match self {
            Self::OwnShip => SUBSCRIBE_SELF,
            Self::AllVessels => SUBSCRIBE_ALL,
            Self::Vessels => SUBSCRIBE_VESSELS,
            Self::Course => SUBSCRIBE_COURSE,
        }
    }
}

pub(crate) enum ConnectionType {
    Mdns,
    Udp(String),
    Tcp(String),
    /// WebSocket connection; bool indicates TLS (wss) vs plain (ws)
    Ws(String, bool),
}

/// Check that `<address>:<port>` could name something before the server
/// commits to it. Only the shape: whether the host exists is the network's
/// answer to give, at connect time.
fn validate_target(interface: &str, target: &str) -> Result<(), String> {
    let Some((host, port)) = target.rsplit_once(':') else {
        return Err(format!(
            "navigation address '{interface}' names no port: expected <connection>:<address>:<port>"
        ));
    };
    if host.is_empty() {
        return Err(format!("navigation address '{interface}' names no address"));
    }
    // A bare IPv6 address is all colons, so the port cannot be told from the
    // address unless it is bracketed, as it is everywhere else a host and port
    // appear together.
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        return Err(format!(
            "navigation address '{interface}' needs its IPv6 address in brackets, as in `[::1]:3000`"
        ));
    }
    if port.parse::<u16>().is_err() {
        return Err(format!(
            "navigation address '{interface}' has '{port}' where a port number belongs"
        ));
    }
    Ok(())
}

/// Turn `<address>:<port>` into an address to connect to, accepting a host
/// name as readily as a literal IP. Resolution happens per connect attempt,
/// so a name whose address changed is picked up on the next reconnect rather
/// than needing a restart.
async fn resolve_target(target: &str) -> Result<SocketAddr, RadarError> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(target)
        .await
        .map_err(|e| {
            RadarError::Config(format!("cannot resolve navigation address '{target}': {e}"))
        })?
        .collect();

    // Prefer IPv4: the rest of mayara speaks it, and a marine network that
    // hands out both is far likelier to route it.
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
        .ok_or_else(|| {
            RadarError::Config(format!("navigation address '{target}' resolves to nothing"))
        })
}

impl ConnectionType {
    /// Read `--navigation-address`. The target is kept as written and
    /// resolved at connect time, so a name that moves -- a `.local` host, a
    /// DHCP lease -- is followed across reconnects instead of being pinned to
    /// whatever it meant at startup.
    pub(crate) fn parse(interface: &Option<String>) -> Result<ConnectionType, String> {
        let Some(interface) = interface else {
            return Ok(ConnectionType::Mdns);
        };
        let Some((scheme, target)) = interface.split_once(':') else {
            // No scheme: an interface name, which restricts mDNS discovery.
            return Ok(ConnectionType::Mdns);
        };
        validate_target(interface, target)?;
        match scheme.to_ascii_lowercase().as_str() {
            "udp" => Ok(ConnectionType::Udp(target.to_string())),
            "tcp" => Ok(ConnectionType::Tcp(target.to_string())),
            "ws" => Ok(ConnectionType::Ws(target.to_string(), false)),
            "wss" => Ok(ConnectionType::Ws(target.to_string(), true)),
            other => Err(format!(
                "navigation address '{interface}' has unknown connection '{other}': expected an interface name, or one of `udp`, `tcp`, `ws`, `wss`"
            )),
        }
    }
}

use crate::signalk::WsStream;

#[allow(clippy::large_enum_variant)] // WS stream legitimately carries more state than TCP/UDP; never stored in arrays — only one live at a time per receiver
enum Stream {
    /// Plain TCP. For Signal K connections `peer` carries the upstream we
    /// resolved so the cooldown logic can mark the server silent on close.
    /// For non-Signal K (e.g. raw NMEA 0183) it is `None`.
    Tcp(TcpStream, Option<SocketAddr>),
    /// UDP, with how long it may stay quiet before discovery starts over
    /// (`None` for an address the user gave, which is kept however quiet),
    /// and the interface its senders must be on when that is restricted.
    Udp(UdpSocket, Option<Duration>, Option<String>),
    /// Signal K WebSocket. `peer` carries the discovery-time SocketAddr; the
    /// url string is the WS endpoint URL for logging.
    WebSocket(WsStream, String, SocketAddr),
}

pub(crate) struct NavigationData {
    args: Cli,
    nmea0183_mode: bool,
    what: &'static str,
    nmea_parser: Option<nmea0183::Parser>,
    /// When NMEA 0183 last gave a valid position, a heading, a course and a
    /// speed, so each can be withdrawn once its source stops giving it; see
    /// [`expire_stale_nav`](Self::expire_stale_nav).
    last_fix: Option<std::time::Instant>,
    last_heading: Option<std::time::Instant>,
    last_cog: Option<std::time::Instant>,
    last_sog: Option<std::time::Instant>,
    /// A parser for each device heard on UDP, so the parts of a multipart
    /// AIS message are never paired with another receiver's.
    sender_parsers: HashMap<IpAddr, nmea0183::Parser>,
    position_source: SourceLock,
    heading_source: SourceLock,
    motion_source: SourceLock,
}

/// How much of a line an error about it quotes: a whole sentence as the
/// standard has it, and no more of a longer line.
const MAX_QUOTED_SENTENCE: usize = 82;

/// More devices than a boat has, so the parsers kept for them stay bounded
/// however many addresses send.
const MAX_SENDER_PARSERS: usize = 64;

/// How long the device mayara takes one kind of value from may go without
/// giving one before another device's is used instead. It rides out a lost
/// datagram or two from a device that sends once a second or less often.
const SOURCE_TAKEOVER_AFTER: Duration = Duration::from_secs(10);

/// The device on the network whose position, heading, or course and speed
/// mayara uses. A boat with two GPS units or two compasses would otherwise
/// see the value jump between them with every sentence.
#[derive(Default)]
struct SourceLock {
    /// The device in use, and when it last gave a value.
    held: Option<(IpAddr, std::time::Instant)>,
}

impl SourceLock {
    /// Whether `sender` may set the value: always when the sender is not
    /// known, as on a TCP stream, and otherwise when it is the device in use
    /// or that device has given nothing for [`SOURCE_TAKEOVER_AFTER`].
    fn admits(&self, sender: Option<IpAddr>, now: std::time::Instant) -> bool {
        match (self.held, sender) {
            (Some((held, last)), Some(sender)) => {
                held == sender || now >= last + SOURCE_TAKEOVER_AFTER
            }
            _ => true,
        }
    }

    /// Keep using `sender`, which has just given a value.
    fn hold(&mut self, sender: Option<IpAddr>, now: std::time::Instant) {
        if let Some(sender) = sender {
            self.held = Some((sender, now));
        }
    }

    /// Whether what `sender` says is used: a value it `gives` when it is
    /// admitted, and the lack of one only from the device in use, so another
    /// device cannot blank the value. A device that gives one keeps the lock.
    fn takes(&mut self, sender: Option<IpAddr>, now: std::time::Instant, gives: bool) -> bool {
        let taken = self.admits(sender, now) && (gives || self.is_held_by(sender));
        if taken && gives {
            self.hold(sender, now);
        }
        taken
    }

    /// Whether `sender` is a known device that is not the one in use, which
    /// it also is when no device is in use yet: values set before then came
    /// from a source that was not told apart, such as a TCP stream.
    fn is_new(&self, sender: Option<IpAddr>) -> bool {
        sender.is_some() && self.held.map(|(held, _)| held) != sender
    }

    /// Whether `sender` is the device in use, or no device is told apart.
    fn is_held_by(&self, sender: Option<IpAddr>) -> bool {
        match (self.held, sender) {
            (Some((held, _)), Some(sender)) => held == sender,
            _ => true,
        }
    }
}

/// Set true the first time the current Signal K receive loop sees a real
/// delta. Reset to false in the receive loop's preamble. After the loop
/// returns, the caller uses this to mark an entirely-silent server in the
/// cooldown map.
static SIGNALK_DELIVERED_DATA: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set true the first time the current Signal K receive loop sees an
/// own-ship `navigation.position` or `navigation.headingTrue` delta. This
/// is the tighter "useful" criterion: a server that holds the connection
/// open and even emits some chatter but never publishes own-ship nav
/// data is no good to a radar app, because we can't place AIS targets
/// or rotate the overlay without it. The 30-second probe in each receive
/// loop watches this flag and tears the connection down if it stays
/// false past the deadline.
static SIGNALK_OWN_SHIP_NAV_SEEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// How long a Signal K connection is given to publish at least one
/// own-ship `navigation.position` or `navigation.headingTrue` delta
/// before we consider the server unproductive and cool it down. Healthy
/// Signal K servers publish nav at multi-Hz once a vessel.self GPS is
/// configured, so 5s is plenty; misconfigured servers (no GPS, no auth
/// on a secured stream) miss this window with margin to spare, and
/// the operator gets useful diagnostics in seconds rather than minutes.
///
/// This is the *initial* probe timeout. After consecutive no-own-ship-nav
/// cycles, `probe_timeout_for` grows it (capped at
/// `OWN_SHIP_NAV_PROBE_TIMEOUT_MAX`) so we stop interrogating a peer we've
/// already learned has no GPS every 5 seconds. Resets to this initial
/// value the moment any peer delivers own-ship nav.
const OWN_SHIP_NAV_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Cap for the grown probe timeout. 60s is generous enough that a peer
/// where GPS comes online during a long probe is still reached the same
/// minute; tighter than that and we'd be busy-polling a server we already
/// know is silent.
const OWN_SHIP_NAV_PROBE_TIMEOUT_MAX: Duration = Duration::from_secs(60);

/// Cap for the outer-loop reconnect backoff sleep. Same reasoning as
/// `OWN_SHIP_NAV_PROBE_TIMEOUT_MAX` — once we're in steady-state no-GPS
/// failure, both brakes settle at 60s so a healthy GPS recovery within
/// the next minute is picked up promptly.
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Largest shift amount used by `reconnect_backoff_for`. With `1 << 6 = 64`
/// seconds (clamped to the 60 s `RECONNECT_BACKOFF_MAX`) we already saturate
/// at the cap, so higher counter values can't push the backoff further. The
/// shift would otherwise need to stay safely below 64 to avoid undefined
/// behavior on the u64 shift.
const RECONNECT_BACKOFF_SHIFT_CAP: u32 = 6;

/// Largest shift amount used by `probe_timeout_for`. With `5 * 2^4 = 80`
/// seconds (clamped to the 60 s `OWN_SHIP_NAV_PROBE_TIMEOUT_MAX`) the probe
/// timeout already saturates at the cap; further counter growth has no
/// effect. Smaller than `RECONNECT_BACKOFF_SHIFT_CAP` because the base
/// (5 s) is larger.
const OWN_SHIP_NAV_PROBE_SHIFT_CAP: u32 = 4;

/// Backoff sleep to apply BEFORE the next `find_service` call when the
/// previous receive loop returned without seeing own-ship nav. n=0 is
/// the first failure — no wait; n=1 is the second consecutive failure
/// — 2s wait; doubles each time up to `RECONNECT_BACKOFF_MAX`.
fn reconnect_backoff_for(consecutive_no_nav: u32) -> Duration {
    if consecutive_no_nav == 0 {
        return Duration::ZERO;
    }
    let shift = consecutive_no_nav.min(RECONNECT_BACKOFF_SHIFT_CAP);
    Duration::from_secs(1u64 << shift).min(RECONNECT_BACKOFF_MAX)
}

/// Probe timeout to use for the next receive loop. Grows exponentially
/// from the 5s base on consecutive no-own-ship-nav failures so we don't
/// re-interrogate a known-silent peer every 5s. Capped at
/// `OWN_SHIP_NAV_PROBE_TIMEOUT_MAX`.
fn probe_timeout_for(consecutive_no_nav: u32) -> Duration {
    if consecutive_no_nav == 0 {
        return OWN_SHIP_NAV_PROBE_TIMEOUT;
    }
    let shift = consecutive_no_nav.min(OWN_SHIP_NAV_PROBE_SHIFT_CAP);
    let scaled = OWN_SHIP_NAV_PROBE_TIMEOUT.saturating_mul(1u32 << shift);
    scaled.min(OWN_SHIP_NAV_PROBE_TIMEOUT_MAX)
}

/// Mark the current Signal K receive loop as having delivered at least one
/// real delta. Idempotent; safe to call on every message.
fn mark_signalk_delivered() {
    SIGNALK_DELIVERED_DATA.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Mark that the current Signal K receive loop has seen own-ship
/// position or heading. Called from `apply_signalk_value` when a
/// `navigation.position` / `navigation.headingTrue` delta lands on an
/// own-ship context.
fn mark_signalk_own_ship_nav_seen() {
    SIGNALK_OWN_SHIP_NAV_SEEN.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn own_ship_nav_seen() -> bool {
    SIGNALK_OWN_SHIP_NAV_SEEN.load(std::sync::atomic::Ordering::SeqCst)
}

/// Compute the next value of the consecutive-no-nav counter for the
/// reconnect backoff. Reset to 0 the moment any peer delivers own-ship
/// nav so a recovered upstream is reached promptly. Saturating add so a
/// pathologically long run of failures can't overflow.
fn next_consecutive(current: u32, saw_own_ship_nav: bool) -> u32 {
    if saw_own_ship_nav {
        0
    } else {
        current.saturating_add(1)
    }
}

impl NavigationData {
    pub(crate) fn new(args: Cli) -> Self {
        let nmea0183 = args.nmea0183;
        match nmea0183 {
            true => NavigationData {
                args,
                nmea0183_mode: true,
                what: "NMEA0183",
                nmea_parser: Some(nmea0183::Parser::new()),
                last_fix: None,
                last_heading: None,
                last_cog: None,
                last_sog: None,
                sender_parsers: HashMap::new(),
                position_source: SourceLock::default(),
                heading_source: SourceLock::default(),
                motion_source: SourceLock::default(),
            },
            false => NavigationData {
                args,
                nmea0183_mode: false,
                what: "Signal K",
                nmea_parser: None,
                last_fix: None,
                last_heading: None,
                last_cog: None,
                last_sog: None,
                sender_parsers: HashMap::new(),
                position_source: SourceLock::default(),
                heading_source: SourceLock::default(),
                motion_source: SourceLock::default(),
            },
        }
    }

    /// Called after a Signal K receive loop returns. If a SocketAddr is
    /// present (Signal K paths only), decide which cooldown action to take
    /// based on what arrived during the connection:
    ///
    /// - Own-ship navigation seen → server is fully working; clear any
    ///   prior silent marker so a recovered server is trusted again.
    /// - Some deltas but no own-ship nav → server holds the connection
    ///   open but isn't publishing what mayara needs (no GPS, no auth on
    ///   a secured stream). Mark silent with the no-nav reason.
    /// - No deltas at all → server is completely silent. Mark silent with
    ///   the no-deltas reason.
    fn update_signalk_silent_state(
        signalk_peer: Option<SocketAddr>,
        result: &Result<(), RadarError>,
    ) {
        let Some(addr) = signalk_peer else {
            return;
        };
        // Shutdowns don't reflect server health — leave the cooldown alone.
        if matches!(result, Err(RadarError::Shutdown)) {
            return;
        }
        // The upstream dropped (network drop, server restart, or a revoked
        // token rejected on reconnect). Drop the last-known own-ship heading
        // and position so the GUI shows "no data" instead of a frozen value
        // that keeps drifting from reality until the connection comes back.
        clear_own_ship_nav();
        // The next connection may reach a server without a REST API, or
        // another server; until its discovery says otherwise, there is none.
        crate::signalk::clear_upstream_http_base();
        let delivered = SIGNALK_DELIVERED_DATA.swap(false, std::sync::atomic::Ordering::SeqCst);
        let own_ship = SIGNALK_OWN_SHIP_NAV_SEEN.swap(false, std::sync::atomic::Ordering::SeqCst);
        if own_ship {
            crate::signalk::clear_signalk_server_silent(addr);
        } else if delivered {
            crate::signalk::mark_signalk_server_silent_no_nav(addr);
        } else {
            crate::signalk::mark_signalk_server_silent(addr);
        }
    }

    pub(crate) async fn run(
        &mut self,
        subsys: &mut SubsystemHandle,
        rx_ip_change: Receiver<()>,
    ) -> Result<(), Error> {
        // During a replay, take NMEA sentences from the recording, if it
        // holds any, and never from a live TCP/UDP source.
        #[cfg(feature = "pcap-replay")]
        if crate::replay::is_active()
            && let Some(mut rx) = crate::replay::create_listen(&crate::replay::NMEA_REPLAY_ADDRESS)
        {
            // Ensure we have an NMEA parser even if --nmea0183 wasn't passed
            if self.nmea_parser.is_none() {
                self.nmea_parser = Some(nmea0183::Parser::new());
            }
            log::info!("NavData: listening for NMEA replay packets");
            let mut buf = Vec::with_capacity(1024);
            let mut stale_check = tokio::time::interval(STALE_NAV_CHECK);
            loop {
                tokio::select! { biased;
                    _ = subsys.on_shutdown_requested() => {
                        return Ok(());
                    },
                    _ = stale_check.tick() => {
                        self.expire_stale_nav(std::time::Instant::now());
                    },
                    result = rx.recv_buf_from(&mut buf) => {
                        match result {
                            Ok((len, _from)) => {
                                if let Ok(text) = std::str::from_utf8(&buf[..len]) {
                                    for line in text.lines() {
                                        let trimmed = line.trim();
                                        if (trimmed.starts_with('$') || trimmed.starts_with('!'))
                                            && let Err(e) = self.parse_nmea0183(trimmed) {
                                                log::warn!("NMEA replay: {}", e);
                                            }
                                    }
                                }
                                buf.clear();
                            }
                            Err(_) => return Ok(()),
                        }
                    }
                }
            }
        }

        log::debug!("{} run_loop (re)start", self.what);
        let mut rx_ip_change = rx_ip_change;
        let navigation_address = self.args.navigation_address.clone();

        // Exponential backoff for the no-own-ship-nav storm. When the
        // upstream Signal K has no GPS, every reconnect cycle is a 5 s
        // probe + a tight outer loop, burning ~0.3 cores forever. We grow
        // both the outer wait between reconnects AND the per-cycle probe
        // timeout, so the steady-state cost converges to one cheap
        // attempt per minute. Reset to 0 the instant any peer delivers
        // own-ship nav.
        let mut consecutive_no_nav: u32 = 0;

        loop {
            // Clear per-session state so a reconnect to a different Signal K
            // server cannot inherit a stale own-ship URN from the previous one.
            reset_own_ship_context();

            // Brake A: sleep before the next find_service if we've already
            // been told there's no GPS. First failure is free; subsequent
            // failures wait 2 s, 4 s, 8 s, ... up to RECONNECT_BACKOFF_MAX.
            // Shutdown wins over the sleep so the subsystem can exit
            // promptly even from deep in steady-state backoff.
            let backoff = reconnect_backoff_for(consecutive_no_nav);
            if !backoff.is_zero() {
                log::debug!(
                    "{} reconnect backoff: sleeping {:?} (consecutive no-nav cycles: {})",
                    self.what,
                    backoff,
                    consecutive_no_nav
                );
                tokio::select! { biased;
                    _ = subsys.on_shutdown_requested() => {
                        log::debug!("{} run_loop shutdown during backoff", self.what);
                        return Ok(());
                    },
                    _ = tokio::time::sleep(backoff) => {},
                }
            }

            // Brake B: per-cycle probe timeout. The same n drives this so
            // we don't re-probe a known-silent peer every 5 s. Healthy
            // peers always deliver well inside the initial 5 s, so the
            // growth only kicks in once we're already in the storm path.
            let probe_timeout = probe_timeout_for(consecutive_no_nav);

            match self
                .find_service(subsys, &mut rx_ip_change, &navigation_address)
                .await
            {
                Ok(Stream::Tcp(stream, signalk_peer)) => {
                    log::info!(
                        "Listening to {} data via TCP from {}",
                        self.what,
                        stream
                            .peer_addr()
                            .map(|a| a.to_string())
                            .unwrap_or_else(|_| "<unknown>".to_string())
                    );
                    let result = self.receive_loop(stream, subsys, probe_timeout).await;
                    if self.nmea0183_mode && !matches!(result, Err(RadarError::Shutdown)) {
                        self.forget_nav();
                    }
                    // NMEA0183-over-TCP (signalk_peer is None) doesn't carry
                    // own-ship-nav semantics — the probe never fires and the
                    // counter has nothing to track. Only Signal K TCP
                    // sessions feed the backoff.
                    if signalk_peer.is_some() {
                        let saw_own_ship = own_ship_nav_seen();
                        Self::update_signalk_silent_state(signalk_peer, &result);
                        consecutive_no_nav = next_consecutive(consecutive_no_nav, saw_own_ship);
                    }
                    match result {
                        Err(RadarError::Shutdown) => {
                            log::debug!("{} receive_loop shutdown", self.what);
                            return Ok(());
                        }
                        e => {
                            log::debug!("{} receive_loop restart on result {:?}", self.what, e);
                        }
                    }
                }
                Ok(Stream::Udp(socket, quiet_limit, interface)) => {
                    log::info!(
                        "Listening to {} data via UDP on {}",
                        self.what,
                        socket
                            .local_addr()
                            .map(|a| a.to_string())
                            .unwrap_or_else(|_| "<unknown>".to_string())
                    );
                    // NMEA0183-over-UDP has no Signal K own-ship probe so
                    // it's outside the backoff path: success or failure
                    // here doesn't update consecutive_no_nav.
                    let result = self
                        .receive_udp_loop(socket, quiet_limit, interface.as_deref(), subsys)
                        .await;
                    if !matches!(result, Err(RadarError::Shutdown)) {
                        self.forget_nav();
                    }
                    match result {
                        Err(RadarError::Shutdown) => {
                            log::debug!("{} receive_loop shutdown", self.what);
                            return Ok(());
                        }
                        e => {
                            log::debug!("{} receive_loop restart on result {:?}", self.what, e);
                        }
                    }
                }
                Ok(Stream::WebSocket(ws, url, signalk_peer)) => {
                    log::info!("Listening to {} data via WebSocket from {}", self.what, url);
                    let result = self.receive_ws_loop(ws, subsys, probe_timeout).await;
                    let saw_own_ship = own_ship_nav_seen();
                    Self::update_signalk_silent_state(Some(signalk_peer), &result);
                    consecutive_no_nav = next_consecutive(consecutive_no_nav, saw_own_ship);
                    match result {
                        Err(RadarError::Shutdown) => {
                            log::debug!("{} receive_ws_loop shutdown", self.what);
                            return Ok(());
                        }
                        e => {
                            log::debug!("{} receive_ws_loop restart on result {:?}", self.what, e);
                        }
                    }
                }
                Err(e) => match e {
                    RadarError::Shutdown => {
                        log::debug!("{} run_loop shutdown", self.what);
                        return Ok(());
                    }
                    e => {
                        // A misconfigured or unresolvable address is the
                        // user's to fix and would otherwise be invisible:
                        // nav data simply never arrives. The backoff below
                        // keeps this from becoming a stream of warnings.
                        if matches!(e, RadarError::Config(_)) {
                            log::warn!("{}: {}", self.what, e);
                        }
                        log::debug!("{} find_service restart on result {:?}", self.what, e);
                        // find_service failed before any peer could even be
                        // probed. That's a transient discovery error
                        // (mDNS hiccup, IP change race) — treat as a
                        // no-nav cycle so we don't busy-loop, but a
                        // single bad attempt doesn't blow the counter.
                        consecutive_no_nav = next_consecutive(consecutive_no_nav, false);
                    }
                },
            }
        }
    }

    async fn find_service(
        &self,
        subsys: &SubsystemHandle,
        rx_ip_change: &mut Receiver<()>,
        interface: &Option<String>,
    ) -> Result<Stream, RadarError> {
        // Checked at startup by the argument parser, so anything wrong here
        // is a bug rather than a user's typo.
        let connection_type = ConnectionType::parse(interface).map_err(RadarError::Config)?;
        match connection_type {
            ConnectionType::Mdns => {
                self.find_mdns_service(subsys, rx_ip_change, interface)
                    .await
            }
            ConnectionType::Tcp(target) => {
                let addr = resolve_target(&target).await?;
                self.find_tcp_service(subsys, addr).await
            }
            ConnectionType::Udp(target) => {
                let addr = resolve_target(&target).await?;
                self.find_udp_service(subsys, addr).await
            }
            ConnectionType::Ws(target, tls) => {
                let addr = resolve_target(&target).await?;
                self.find_signalk_ws_service(subsys, addr, tls).await
            }
        }
    }

    async fn find_mdns_service(
        &self,
        subsys: &SubsystemHandle,
        rx_ip_change: &mut Receiver<()>,
        interface: &Option<String>,
    ) -> Result<Stream, RadarError> {
        let mdns = ServiceDaemon::new().expect("Failed to create daemon");

        if interface.is_some() {
            let _ = mdns.disable_interface(IfKind::All);
            let navigation_address = self.args.navigation_address.as_ref().unwrap().to_string();
            let _ = mdns.enable_interface(IfKind::Name(navigation_address));
        }

        if self.nmea0183_mode {
            return self
                .find_mdns_nmea0183(&mdns, subsys, rx_ip_change, interface.as_deref())
                .await;
        }

        let r = crate::signalk::find_mdns_service(
            &mdns,
            subsys,
            rx_ip_change,
            self.args.accept_invalid_certs,
        )
        .await
        .map(signalk_connection_to_stream);

        if let Ok(r3) = mdns.shutdown()
            && let Ok(r3) = r3.recv()
        {
            log::debug!("mdns_shutdown: {:?}", r3);
        }
        r
    }

    /// mDNS discovery for NMEA 0183 services (plain TCP)
    async fn find_mdns_nmea0183(
        &self,
        mdns: &ServiceDaemon,
        subsys: &SubsystemHandle,
        rx_ip_change: &mut Receiver<()>,
        interface: Option<&str>,
    ) -> Result<Stream, RadarError> {
        let mut known_addresses: HashSet<SocketAddr> = HashSet::new();
        let locator = mdns
            .browse(NMEA0183_SERVICE_NAME)
            .expect("Failed to browse for NMEA0183 service");
        let broadcast_addr = SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, NMEA0183_UDP_PORT));
        let broadcast = match udp_broadcast_listener(broadcast_addr) {
            Ok(socket) => Some(socket),
            Err(e) => {
                log::debug!("NMEA0183: cannot listen on UDP port {NMEA0183_UDP_PORT}: {e}");
                None
            }
        };
        let broadcaster = nmea0183_broadcaster(
            broadcast,
            tokio::time::Instant::now() + TCP_SERVICE_PREFERENCE,
            interface,
        );
        tokio::pin!(broadcaster);

        log::debug!("NMEA0183 find_mdns_service (re)start");

        let r: Result<Stream, RadarError>;
        loop {
            let s = &subsys;
            tokio::select! { biased;
                _ = s.on_shutdown_requested() => {
                    r = Err(RadarError::Shutdown);
                    break;
                },
                _ = rx_ip_change.recv() => {
                    log::debug!("rx_ip_change");
                    r = Err(RadarError::IPAddressChanged);
                    break;
                },
                found = &mut broadcaster => {
                    r = found
                        .map(|(socket, sender)| {
                            log::info!(
                                "NMEA0183 heard from {sender}; taking every sender on UDP port {NMEA0183_UDP_PORT}"
                            );
                            Stream::Udp(
                                socket,
                                Some(BROADCAST_QUIET_LIMIT),
                                interface.map(str::to_string),
                            )
                        })
                        .map_err(RadarError::from);
                    break;
                },
                event = locator.recv_async() => {
                    match event {
                        Ok(ServiceEvent::ServiceResolved(info)) => {
                            log::debug!("Resolved NMEA0183 service: {}", info.get_fullname());
                            let port = info.get_port();
                            for a in info.get_addresses() {
                                known_addresses.insert(SocketAddr::new(a.to_ip_addr(), port));
                            }
                        },
                        _ => {
                            continue;
                        }
                    }

                    match connect_first(known_addresses.clone()).await {
                        Ok(stream) => {
                            r = Ok(Stream::Tcp(stream, None));
                            break;
                        }
                        Err(_e) => {}
                    }
                },
            }
        }

        if let Ok(r3) = mdns.shutdown()
            && let Ok(r3) = r3.recv()
        {
            log::debug!("mdns_shutdown: {:?}", r3);
        }
        r
    }

    async fn find_tcp_service(
        &self,
        subsys: &SubsystemHandle,
        addr: SocketAddr,
    ) -> Result<Stream, RadarError> {
        log::debug!("TCP find_service {} (re)start", self.what);

        loop {
            let s = &subsys;

            tokio::select! { biased;
                _ = s.on_shutdown_requested() => {
                    return Err(RadarError::Shutdown);
                },
                stream = connect_to_socket(addr) => {
                    match stream {
                        Ok(stream) => {
                            // `find_tcp_service` covers both Signal K's
                            // explicit `tcp://host:port` and explicit
                            // NMEA0183-over-TCP. NMEA0183 lines don't run
                            // through `signalk_actions_for_line` so they
                            // never call `mark_signalk_delivered` — passing
                            // `Some(addr)` there would falsely mark a busy
                            // NMEA server as silent. Only Signal K mode
                            // participates in silent-server tracking.
                            let peer = if self.nmea0183_mode { None } else { Some(addr) };
                            return Ok(Stream::Tcp(stream, peer));
                        }
                        Err(e) => {
                            log::trace!("Failed to connect {} to {addr}: {e}", self.what);
                            sleep(Duration::from_millis(1000)).await;
                        }
                    }
                }
            }
        }
    }

    async fn find_udp_service(
        &self,
        subsys: &SubsystemHandle,
        addr: SocketAddr,
    ) -> Result<Stream, RadarError> {
        log::debug!("UDP find_service (re)start");

        loop {
            if subsys.is_shutdown_requested() {
                return Err(RadarError::Shutdown);
            }
            match udp_broadcast_listener(addr) {
                Ok(stream) => {
                    return Ok(Stream::Udp(stream, None, None));
                }
                Err(e) => {
                    log::trace!("Failed to bind {} to {addr}: {e}", self.what);
                    tokio::select! { biased;
                        _ = subsys.on_shutdown_requested() => {
                            return Err(RadarError::Shutdown);
                        },
                        _ = sleep(Duration::from_millis(1000)) => {}
                    }
                }
            }
        }
    }

    async fn find_signalk_ws_service(
        &self,
        subsys: &SubsystemHandle,
        addr: SocketAddr,
        use_tls: bool,
    ) -> Result<Stream, RadarError> {
        crate::signalk::find_explicit_service(subsys, addr, use_tls, self.args.accept_invalid_certs)
            .await
            .map(signalk_connection_to_stream)
    }

    // Loop until we get an error, then just return the error
    // or Ok if we are to shutdown.
    async fn receive_loop(
        &mut self,
        mut stream: TcpStream,
        subsys: &SubsystemHandle,
        probe_timeout: Duration,
    ) -> Result<(), RadarError> {
        log::info!(
            "{} receive_loop started for {}",
            self.what,
            stream
                .peer_addr()
                .map(|a| a.to_string())
                .unwrap_or_else(|_| "<unknown>".to_string())
        );
        // Each new connection starts fresh: no deltas seen yet, no own-ship
        // nav seen yet. The own-ship-nav flag is also reset so a previous
        // healthy connection's state doesn't make a new unhealthy one look
        // OK on close.
        SIGNALK_DELIVERED_DATA.store(false, std::sync::atomic::Ordering::SeqCst);
        SIGNALK_OWN_SHIP_NAV_SEEN.store(false, std::sync::atomic::Ordering::SeqCst);
        self.forget_unfinished_sentences();
        let (read_half, mut write_half) = stream.split();
        let mut lines = BufReader::new(read_half).lines();

        // The own-ship-nav probe only applies to Signal K connections;
        // NMEA0183-over-TCP carries its own sentences and isn't expected
        // to produce Signal K navigation deltas.
        let probe_active = !self.nmea0183_mode;
        let probe_deadline = tokio::time::sleep(probe_timeout);
        tokio::pin!(probe_deadline);
        let mut stale_check = tokio::time::interval(STALE_NAV_CHECK);

        loop {
            tokio::select! { biased;
                _ = subsys.on_shutdown_requested() => {
                    log::debug!("{} receive_loop shutdown", self.what);
                    return Ok(());
                },
                _ = stale_check.tick(), if self.nmea0183_mode => {
                    self.expire_stale_nav(std::time::Instant::now());
                },
                _ = &mut probe_deadline, if probe_active && !own_ship_nav_seen() => {
                    log::warn!(
                        "{} no own-ship navigation within {:?}; dropping connection",
                        self.what,
                        probe_timeout,
                    );
                    return Ok(());
                },
                r = lines.next_line() => {
                    match r {
                        Ok(Some(line)) => {
                            log::trace!("{} <- {}", self.what, line);
                            if self.nmea0183_mode {
                                if let Err(e) = self.parse_nmea0183(&line) {
                                    log::warn!("{}", e);
                                }
                            } else {
                                for action in self.signalk_actions_for_line(&line) {
                                    self.send_subscription_tcp(&mut write_half, action).await?;
                                }
                            }
                        }
                        Ok(None) => {
                            log::warn!("{} connection closed by server", self.what);
                            return Ok(());
                        }
                        Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                            continue;
                        }
                        Err(e) => {
                            return Err(e.into());
                        }
                    }
                }
            }
        }
    }

    /// Process an incoming Signal K message and return the subscriptions the
    /// transport layer should send in response. Shared between the TCP and
    /// WebSocket receive loops so hello-detection and AIS-expansion logic
    /// lives in one place. Delta parsing side effects (heading, position,
    /// AIS updates, own-ship context) happen inside `parse_signalk`.
    fn signalk_actions_for_line(&self, line: &str) -> Vec<SignalKSubscription> {
        if line.starts_with("{\"name\":") {
            log::debug!("{} received hello, will subscribe", self.what);
            if let Some(context) = hello_self_context(line) {
                set_own_ship_context(&context);
                return vec![SignalKSubscription::Vessels, SignalKSubscription::Course];
            }
            return vec![SignalKSubscription::OwnShip, SignalKSubscription::Course];
        }

        // Any non-hello line is a real delta. Marking delivered_data here
        // means a connection that produced even one update is treated as
        // healthy; only servers that go silent after handshake get the
        // silent-server cooldown on close.
        mark_signalk_delivered();

        let had_own_ship = get_own_ship_context().is_some();

        if let Err(e) = parse_signalk(line) {
            log::trace!("{} parse error: {}", self.what, e);
        }

        if !had_own_ship && get_own_ship_context().is_some() {
            log::info!("Own-ship context established, expanding subscription to all vessels");
            return vec![SignalKSubscription::AllVessels];
        }

        Vec::new()
    }

    async fn send_subscription_tcp(
        &self,
        stream: &mut tokio::net::tcp::WriteHalf<'_>,
        subscription: SignalKSubscription,
    ) -> Result<(), RadarError> {
        let payload = subscription.payload();
        log::info!("Sending SignalK subscription: {}", payload.trim());
        stream
            .write_all(payload.as_bytes())
            .await
            .map_err(RadarError::Io)
    }

    async fn receive_ws_loop(
        &mut self,
        ws: WsStream,
        subsys: &SubsystemHandle,
        probe_timeout: Duration,
    ) -> Result<(), RadarError> {
        log::info!("{} WebSocket receive_loop started", self.what);

        // Each new connection starts fresh; see receive_loop preamble for
        // the rationale on resetting both flags.
        SIGNALK_DELIVERED_DATA.store(false, std::sync::atomic::Ordering::SeqCst);
        SIGNALK_OWN_SHIP_NAV_SEEN.store(false, std::sync::atomic::Ordering::SeqCst);
        let (mut write, mut read) = ws.split();

        // Probe deadline: if no own-ship navigation arrives within
        // probe_timeout, return Ok so the caller's
        // update_signalk_silent_state cools the server down with the
        // no-nav reason. The select arm is guarded by `if !own_ship_nav_seen()`
        // so it stops firing as soon as we get the data we wanted.
        let probe_deadline = tokio::time::sleep(probe_timeout);
        tokio::pin!(probe_deadline);

        loop {
            tokio::select! { biased;
                _ = subsys.on_shutdown_requested() => {
                    log::debug!("{} receive_ws_loop shutdown", self.what);
                    let _ = write.close().await;
                    return Ok(());
                },
                _ = &mut probe_deadline, if !own_ship_nav_seen() => {
                    log::warn!(
                        "{} no own-ship navigation within {:?}; dropping connection",
                        self.what,
                        probe_timeout,
                    );
                    let _ = write.close().await;
                    return Ok(());
                },
                msg = read.next() => {
                    match msg {
                        Some(Ok(Message::Text(text))) => {
                            log::trace!("{} <- {}", self.what, text);
                            for action in self.signalk_actions_for_line(&text) {
                                let payload = action.payload().trim();
                                log::info!("Sending SignalK subscription: {}", payload);
                                write
                                    .send(Message::Text(payload.into()))
                                    .await
                                    .map_err(|e| RadarError::SignalK(e.to_string()))?;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            log::warn!("{} WebSocket connection closed", self.what);
                            return Ok(());
                        }
                        Some(Ok(_)) => {
                            // Ignore binary, ping, pong frames
                        }
                        Some(Err(e)) => {
                            log::warn!("{} WebSocket error: {}", self.what, e);
                            return Err(RadarError::SignalK(e.to_string()));
                        }
                    }
                }
            }
        }
    }

    // Loop until we get an error, then just return the error
    // or Ok if we are to shutdown.
    /// Take datagrams from every sender on `interface`, or from any sender
    /// when that is not restricted, until `quiet_limit` passes with none.
    async fn receive_udp_loop(
        &mut self,
        socket: UdpSocket,
        quiet_limit: Option<Duration>,
        interface: Option<&str>,
        subsys: &SubsystemHandle,
    ) -> Result<(), RadarError> {
        let mut stale_check = tokio::time::interval(STALE_NAV_CHECK);
        // Only a datagram that is used holds the quiet limit off, so traffic on
        // another interface cannot keep a silent source alive.
        let quiet = tokio::time::sleep(quiet_limit.unwrap_or_default());
        tokio::pin!(quiet);
        let networks = interface.map(crate::network::interface_networks);
        loop {
            tokio::select! { biased;
                _ = subsys.on_shutdown_requested() => {
                    log::debug!("{} receive_loop shutdown", self.what);
                    return Ok(());
                },
                _ = &mut quiet, if quiet_limit.is_some() => {
                    return Err(RadarError::Timeout);
                },
                _ = stale_check.tick() => {
                    self.expire_stale_nav(std::time::Instant::now());
                },
                r = socket.readable() => {
                    r?;
                    let mut buf = [0; 2000];
                    match socket.try_recv_from(&mut buf) {
                        Ok((len, sender)) if is_on_networks(networks.as_deref(), &sender) => {
                            if let Some(limit) = quiet_limit {
                                quiet.as_mut().reset(tokio::time::Instant::now() + limit);
                            }
                            self.process_udp_buf(&buf[..len], sender, std::time::Instant::now());
                        },
                        Ok(_) => {},
                        Err(ref e) if e.kind() == ErrorKind::WouldBlock => {},
                        Err(e) => { log::warn!("{}", e)}
                    }
                }
            }
        }
    }

    fn process_udp_buf(&mut self, buf: &[u8], sender: SocketAddr, now: std::time::Instant) {
        if let Ok(data) = String::from_utf8(buf.to_vec()) {
            for line in data.lines() {
                if let Err(e) = if self.nmea0183_mode {
                    self.parse_nmea0183_at(line, Some(sender.ip()), now)
                } else {
                    parse_signalk(line)
                } {
                    log::warn!("{}", e)
                }
            }
        }
    }

    /// Take the position an RMC, GLL or GGA fix gives the boat. A void fix carries
    /// stale coordinates, if any, so it is never used, and a fix without
    /// coordinates is no better: the last good position stands until
    /// [`FIX_STALE_AFTER`] has passed without a new one.
    fn take_fix(
        &mut self,
        valid: Option<bool>,
        lat: Option<f64>,
        lon: Option<f64>,
        now: std::time::Instant,
    ) -> Result<(), String> {
        if valid != Some(false) {
            check_nmea_position(lat, lon)?;
            if let (Some(_), Some(_)) = (lat, lon) {
                self.last_fix = Some(now);
                set_position(lat, lon, "nmea0183");
                return Ok(());
            }
        }
        Ok(())
    }

    /// Take a fix from `sender` as [`take_fix`](Self::take_fix) does, if the
    /// position is taken from it: see [`SourceLock::takes`].
    fn take_position(
        &mut self,
        sender: Option<IpAddr>,
        valid: Option<bool>,
        lat: Option<f64>,
        lon: Option<f64>,
        now: std::time::Instant,
    ) -> Result<(), String> {
        let gives = valid != Some(false) && lat.is_some() && lon.is_some();
        if gives {
            // Checked before the lock is taken, so a corrupt fix cannot take it.
            check_nmea_position(lat, lon)?;
        }
        if self.position_source.takes(sender, now, gives) {
            self.take_fix(valid, lat, lon, now)?;
        }
        Ok(())
    }

    /// Withdraw what NMEA 0183 gave and has stopped giving: a GPS switched off
    /// or without a fix, or a heading sensor gone quiet, while the connection,
    /// or another device on the same UDP port, keeps going (#861).
    fn expire_stale_nav(&mut self, now: std::time::Instant) {
        let stale = |at: &mut Option<std::time::Instant>, limit: Duration| {
            at.take_if(|at| now.saturating_duration_since(*at) >= limit)
                .is_some()
        };
        if stale(&mut self.last_fix, FIX_STALE_AFTER) {
            set_position(None, None, "nmea0183");
        }
        if stale(&mut self.last_heading, MOTION_STALE_AFTER) {
            set_heading_true(None, "nmea0183");
        }
        if stale(&mut self.last_cog, MOTION_STALE_AFTER) {
            set_cog(None);
        }
        if stale(&mut self.last_sog, MOTION_STALE_AFTER) {
            set_sog(None);
        }
    }

    /// Restart the clock of the course and of the speed, whichever was given.
    fn renew_motion(&mut self, cog: Option<f64>, sog: Option<f64>, now: std::time::Instant) {
        if cog.is_some() {
            self.last_cog = Some(now);
        }
        if sog.is_some() {
            self.last_sog = Some(now);
        }
    }

    /// Withdraw everything a source gave once its connection has ended, as a
    /// lost Signal K connection does.
    fn forget_nav(&mut self) {
        clear_own_ship_nav();
        self.last_fix = None;
        self.last_heading = None;
        self.last_cog = None;
        self.last_sog = None;
    }

    /// Drop the parts of AIS messages that wait for the rest: what a next
    /// connection sends must not complete what the last one began.
    fn forget_unfinished_sentences(&mut self) {
        if let Some(parser) = &mut self.nmea_parser {
            *parser = nmea0183::Parser::new();
        }
    }

    fn parse_nmea0183(&mut self, s: &str) -> Result<(), RadarError> {
        self.parse_nmea0183_at(s, None, std::time::Instant::now())
    }

    /// Use a sentence from the device at `sender`, when known, at `now`.
    /// Position, heading, and course and speed are each taken from one
    /// device; see [`SourceLock`]. A device is known by its address alone,
    /// as some gateways send each datagram from a fresh source port.
    fn parse_nmea0183_at(
        &mut self,
        s: &str,
        sender: Option<IpAddr>,
        now: std::time::Instant,
    ) -> Result<(), RadarError> {
        let parser = match sender {
            Some(sender) => {
                if self.sender_parsers.len() >= MAX_SENDER_PARSERS
                    && !self.sender_parsers.contains_key(&sender)
                {
                    // Only messages still being put together are lost.
                    self.sender_parsers.clear();
                }
                self.sender_parsers.entry(sender).or_default()
            }
            None => self.nmea_parser.as_mut().unwrap(),
        };
        // Only the start of a line is quoted: one that is refused for its
        // length must not fill the log.
        let sentence_error = |e: String| {
            let quoted: String = s.chars().take(MAX_QUOTED_SENTENCE).collect();
            RadarError::ParseNmea0183(format!("{quoted}: {e}"))
        };

        match parser.parse(s) {
            Ok(Sentence::Rmc(rmc)) => {
                check_rmc_motion(&rmc).map_err(sentence_error)?;
                self.take_position(sender, rmc.active, rmc.latitude, rmc.longitude, now)
                    .map_err(sentence_error)?;
                let gives = rmc_gives_motion(&rmc);
                // A course and speed from two devices are never paired.
                let new_source = gives && self.motion_source.is_new(sender);
                if self.motion_source.takes(sender, now, gives) {
                    if new_source {
                        set_cog(None);
                        set_sog(None);
                    }
                    set_rmc_motion(&rmc);
                    if rmc.active == Some(true) {
                        self.renew_motion(rmc.cog_true, rmc.sog_knots, now);
                    }
                }
            }
            Ok(Sentence::Gll(gll)) => {
                self.take_position(sender, gll.valid, gll.latitude, gll.longitude, now)
                    .map_err(sentence_error)?;
            }
            Ok(Sentence::Gga(gga)) => {
                self.take_position(sender, Some(gga.has_fix), gga.latitude, gga.longitude, now)
                    .map_err(sentence_error)?;
            }
            Ok(Sentence::Hdt(hdt)) => {
                let heading = nmea_angle(hdt.heading_true, "heading").map_err(sentence_error)?;
                if self.heading_source.takes(sender, now, heading.is_some()) {
                    set_heading_true(heading, "nmea0183");
                    if heading.is_some() {
                        self.last_heading = Some(now);
                    }
                }
            }
            Ok(Sentence::Vtg(vtg)) => {
                let cog = nmea_angle(vtg.cog_true, "course").map_err(sentence_error)?;
                check_nmea_speed(vtg.sog_knots, "kn").map_err(sentence_error)?;
                check_nmea_speed(vtg.sog_kph, "km/h").map_err(sentence_error)?;
                let sog = vtg_sog(&vtg);
                if self
                    .motion_source
                    .takes(sender, now, cog.is_some() || sog.is_some())
                {
                    set_cog(cog);
                    set_sog(sog);
                    self.renew_motion(cog, sog, now);
                }
            }
            // Our own transponder's reports are VDO, not VDM: never a target.
            Ok(Sentence::Ais(report)) if !report.own_vessel => {
                let context = ais_context(report.mmsi);
                // A report without a position must not keep a vessel alive at
                // the last one it had, so it lets the vessel age out instead.
                if let Some(position) = &report.position {
                    update_ais_vessel(&context, &ais_position_updates(position));
                }
                if let Some(updates) = report.particulars.as_ref().and_then(ais_static_updates) {
                    update_ais_vessel(&context, &updates);
                }
            }

            Err(nmea0183::Error::Unsupported) => {}
            Err(nmea0183::Error::Corrupt(e) | nmea0183::Error::Invalid(e)) => {
                return Err(sentence_error(e));
            }
            _ => {}
        }
        Ok(())
    }
}

/// An MMSI is nine digits; a coast station's or a group's starts with zeros.
fn ais_context(mmsi: u32) -> String {
    format!("vessels.urn:mrn:imo:mmsi:{mmsi:09}")
}

/// A Signal K update, in SI units, from an AIS position.
fn ais_position_updates(position: &AisPosition) -> Value {
    let mut values = vec![serde_json::json!({ "path": "navigation.position",
        "value": { "latitude": position.latitude, "longitude": position.longitude } })];
    if let Some(cog) = position.cog_true {
        values.push(
            serde_json::json!({ "path": "navigation.courseOverGroundTrue",
            "value": cog.to_radians() }),
        );
    }
    // A speed that is not known is said so: the vessel must not keep the
    // speed of an earlier report, which decides how long it is kept.
    values.push(serde_json::json!({ "path": "navigation.speedOverGround",
        "value": position.sog_knots.map(|sog| sog * METERS_PER_SECOND_PER_KNOT) }));
    if let Some(heading) = position.heading_true {
        values.push(serde_json::json!({ "path": "navigation.headingTrue",
            "value": heading.to_radians() }));
    }
    serde_json::json!([{ "values": values }])
}

/// A Signal K update from what an AIS report says a vessel is, or `None`
/// when it says nothing mayara keeps.
fn ais_static_updates(particulars: &AisParticulars) -> Option<Value> {
    let mut values = Vec::new();
    if let Some(name) = &particulars.name {
        values.push(serde_json::json!({ "path": "", "value": { "name": name } }));
    }
    if let Some(length) = particulars.length {
        values.push(serde_json::json!({ "path": "design.length",
            "value": { "overall": length } }));
    }
    if let Some(beam) = particulars.beam {
        values.push(serde_json::json!({ "path": "design.beam", "value": beam }));
    }
    (!values.is_empty()).then(|| serde_json::json!([{ "values": values }]))
}

const KPH_PER_KNOT: f64 = 1.852;
const KPH_PER_METER_PER_SECOND: f64 = 3.6;
// One factor rather than two steps, so no finite speed overflows on the way.
const METERS_PER_SECOND_PER_KNOT: f64 = KPH_PER_KNOT / KPH_PER_METER_PER_SECOND;

const FULL_CIRCLE_DEGREES: f64 = 360.0;
const MAX_LATITUDE_DEGREES: f64 = 90.0;
const MAX_LONGITUDE_DEGREES: f64 = 180.0;

/// A void fix (status `V`) withdraws course and speed, as its motion is not
/// to be trusted, and one without a status changes neither. An active fix
/// sets only the fields it carries, so one that leaves them empty does not
/// erase what VTG reported.
fn set_rmc_motion(rmc: &Rmc) {
    match rmc.active {
        Some(false) => {
            set_cog(None);
            set_sog(None);
        }
        Some(true) => {
            if let Some(cog) = rmc.cog_true {
                set_cog(Some(cog.to_radians()));
            }
            if let Some(knots) = rmc.sog_knots {
                set_sog(Some(knots * METERS_PER_SECOND_PER_KNOT));
            }
        }
        None => {}
    }
}

/// Whether an RMC gives a course or speed to use.
fn rmc_gives_motion(rmc: &Rmc) -> bool {
    rmc.active == Some(true) && (rmc.cog_true.is_some() || rmc.sog_knots.is_some())
}

/// An active fix with an impossible course or speed is a corrupt sentence, so
/// none of it is used.
fn check_rmc_motion(rmc: &Rmc) -> Result<(), String> {
    if rmc.active != Some(true) {
        return Ok(());
    }
    nmea_angle(rmc.cog_true, "course")?;
    check_nmea_speed(rmc.sog_knots, "kn")
}

/// How long the last good position from NMEA 0183 stands without a new fix.
/// A GPS can drop its fix for a moment, under a bridge or in a swell, and the
/// radar picture should not lose its position each time.
const FIX_STALE_AFTER: Duration = Duration::from_secs(60);
/// How long a heading, course or speed from NMEA 0183 stands without a new
/// one, as for a Signal K source ([`NAV_STALE_AFTER_SECS`]): a heading that
/// stops changing while the boat turns misplaces the whole radar picture.
const MOTION_STALE_AFTER: Duration = Duration::from_secs(NAV_STALE_AFTER_SECS);
/// How often the NMEA 0183 receive loops look for values gone stale.
const STALE_NAV_CHECK: Duration = Duration::from_secs(1);

/// A position no GPS gives makes the sentence corrupt.
fn check_nmea_position(lat: Option<f64>, lon: Option<f64>) -> Result<(), String> {
    // `contains` rather than comparisons, so a NaN is rejected too.
    let out_of_range = |v: Option<f64>, max: f64| v.is_some_and(|v| !(-max..=max).contains(&v));
    if out_of_range(lat, MAX_LATITUDE_DEGREES) || out_of_range(lon, MAX_LONGITUDE_DEGREES) {
        return Err(format!("position {lat:?}, {lon:?} is out of range"));
    }
    Ok(())
}

/// A speed no GPS gives makes the sentence corrupt. Every speed field is
/// checked, not just the one used, as a bad one means the rest is suspect.
fn check_nmea_speed(speed: Option<f64>, unit: &str) -> Result<(), String> {
    match speed {
        Some(v) if !(v.is_finite() && v >= 0.0) => Err(format!("speed {v} {unit} is out of range")),
        _ => Ok(()),
    }
}

/// An NMEA 0183 heading or course in degrees, in radians; an error for a
/// value no compass or GPS gives, as the sentence is corrupt.
fn nmea_angle(degrees: Option<f64>, what: &str) -> Result<Option<f64>, String> {
    match degrees {
        // `contains` rather than comparisons, so a NaN is rejected too.
        Some(d) if !(0.0..=FULL_CIRCLE_DEGREES).contains(&d) => {
            Err(format!("{what} {d}° is out of range"))
        }
        d => Ok(d.map(f64::to_radians)),
    }
}

/// A Signal K heading or course in radians: `Some(None)` for a null, which
/// withdraws it, and `None` for a value that is not a number or too far out
/// of range to be an angle, which is dropped with a warning.
fn signalk_angle(path: &str, value: &Value) -> Option<Option<f64>> {
    if value.is_null() {
        return Some(None);
    }
    match value.as_f64() {
        Some(angle) if is_storable_angle(angle) => Some(Some(angle)),
        Some(angle) => {
            log::warn!("Signal K {path} of {angle} rad is out of range; ignored");
            None
        }
        None => {
            log::warn!("Signal K {path} of {value} is not a number; ignored");
            None
        }
    }
}

/// Speed over ground in m/s, the unit Signal K and the rest of mayara use.
fn vtg_sog(vtg: &Vtg) -> Option<f64> {
    vtg.sog_kph
        .map(|kph| kph / KPH_PER_METER_PER_SECOND)
        .or_else(|| vtg.sog_knots.map(|k| k * METERS_PER_SECOND_PER_KNOT))
}

/// Our vessel's context from a Signal K hello, e.g.
/// `{"name":"signalk-server","self":"vessels.urn:mrn:signalk:uuid:..."}`.
/// `None` when the server leaves `self` out or sends the `vessels.self`
/// placeholder, which names no vessel: latching it would route own-ship
/// deltas under an MMSI context into the AIS store.
fn hello_self_context(line: &str) -> Option<String> {
    let hello: Value = serde_json::from_str(line).ok()?;
    hello["self"]
        .as_str()
        .filter(|context| context.starts_with("vessels.") && *context != "vessels.self")
        .map(str::to_string)
}

//  {"context":"vessels.urn:mrn:imo:mmsi:244060807","updates":
//   [{"source":{"sentence":"GLL","talker":"BM","type":"NMEA0183","label":"canboat-merrimac"},
//     "$source":"canboat-merrimac.BM","timestamp":"2024-10-01T09:11:36.000Z",
//     "values":[{"path":"navigation.position","value":{"longitude":5.428445,"latitude":53.180205}}]}]}

fn parse_signalk(s: &str) -> Result<(), RadarError> {
    log::trace!("parse_signalk: parsing '{}'", s);
    let v: Value = serde_json::from_str(s).map_err(|e| {
        log::warn!("Unable to parse SK message '{}'", s);
        RadarError::ParseJson(e.to_string())
    })?;

    let context = v["context"].as_str();
    let updates = &v["updates"];

    // Identify own ship and route non-self deltas to the AIS store.
    if let Some(ctx) = context {
        // Always try to set: first time stores the context, subsequent
        // concrete URN messages upgrade away from the "vessels.self"
        // placeholder if that was first.
        set_own_ship_context(ctx);

        if let Some(own_ship_ctx) = get_own_ship_context() {
            let is_own_ship = own_ship_ctx == ctx || ctx == "vessels.self";
            if !is_own_ship {
                // This delta is for another vessel; route to AIS store.
                update_ais_vessel(ctx, updates);
                return Ok(());
            }
        }
    }

    // Process own-ship navigation data. The Signal K delta format allows
    // multiple updates per message and multiple values per update; process
    // every one rather than just `updates[0].values[0]`.
    let Some(updates_array) = updates.as_array() else {
        return Ok(());
    };

    for update in updates_array {
        // Extract source: prefer $source, then source.label, then source.type.
        let source = update["$source"]
            .as_str()
            .or_else(|| update["source"]["label"].as_str())
            .or_else(|| update["source"]["type"].as_str())
            .unwrap_or("signalk");

        let Some(values_array) = update["values"].as_array() else {
            continue;
        };

        for values_entry in values_array {
            apply_signalk_value(values_entry, source);
        }
    }

    Ok(())
}

/// Apply a single `{path, value}` entry from a Signal K delta to the local
/// navigation state.
fn apply_signalk_value(values_entry: &Value, source: &str) {
    let Some(path) = values_entry["path"].as_str() else {
        return;
    };
    let value = &values_entry["value"];
    log::trace!("parse_signalk: path = '{}', value = {:?}", path, value);
    match path {
        "navigation.position" => {
            let lat = value["latitude"].as_f64();
            let lon = value["longitude"].as_f64();
            set_position(lat, lon, source);
            // Only arm the probe-satisfied flag for a delta that carries a
            // real fix. Signal K servers do publish `value: null` (or a
            // partial position) when the upstream loses GPS — counting
            // those would keep mayara stuck on a server that isn't
            // actually providing nav.
            if lat.is_some() && lon.is_some() && is_own_source(source) {
                mark_signalk_own_ship_nav_seen();
            }
        }
        "navigation.headingTrue" => {
            if let Some(heading) = signalk_angle(path, value) {
                set_heading_true(heading, source);
                if heading.is_some() && is_own_source(source) {
                    mark_signalk_own_ship_nav_seen();
                }
            }
        }
        // Magnetic heading and variation are in radians (Signal K convention),
        // unlike the NMEA0183 HDT path which converts from degrees.
        "navigation.headingMagnetic" => {
            if let Some(heading) = signalk_angle(path, value) {
                set_heading_magnetic(heading, source);
            }
        }
        "navigation.magneticVariation" => {
            set_magnetic_variation(value.as_f64());
        }
        "navigation.speedOverGround" => {
            set_sog(value.as_f64());
        }
        "navigation.courseOverGroundTrue" => {
            if let Some(cog) = signalk_angle(path, value) {
                set_cog(cog);
            }
        }
        _ if course::is_course_path(path) => {
            if course::set(path, value) {
                broadcast_course_update(path, value.clone());
            }
        }
        _ => {
            log::trace!("Ignored path '{}'", path);
        }
    }
}

async fn connect_to_socket(address: SocketAddr) -> Result<TcpStream, RadarError> {
    let stream = TcpStream::connect(address).await.map_err(RadarError::Io)?;
    log::debug!("Connected to {}", address);
    Ok(stream)
}

///
/// Take an interable of SocketAddr and return a TCP stream to the first socket that connects.
///
async fn connect_first<I>(addresses: I) -> Result<TcpStream, RadarError>
where
    I: IntoIterator<Item = SocketAddr>,
{
    // Create a collection of connection futures
    // Since the life time of the stream must outlive this function,
    // and we create async closures on the stack, we must add a lot
    // of syntactic sugar so the compiler doesn't grumble.
    // Future<....> says that it is async, e.g. first call returns a future.
    // It resolves to Output = ... and is Send.
    // Box<> places this on the heap, not stack.
    // Pin<> makes sure it doesn't move or get invalid as an object.
    // Vec<> so we can store a list of these.
    #[allow(clippy::type_complexity)]
    // single-use; the comment block above already explains each layer
    let futures: Vec<Pin<Box<dyn Future<Output = Result<TcpStream, RadarError>> + Send>>> =
        addresses
            .into_iter()
            .map(|address| {
                log::debug!("Connecting to {}", address);
                Box::pin(connect_to_socket(address)) as Pin<Box<dyn Future<Output = _> + Send>>
            })
            .collect();

    // Use select_ok to return the first successful connection
    match select_ok(futures).await {
        Ok((stream, _)) => {
            log::debug!("First successful connection: {:?}", stream);
            Ok(stream)
        }
        Err(e) => {
            log::debug!("All connections failed: {}", e);
            Err(e)
        }
    }
}

fn signalk_connection_to_stream(conn: crate::signalk::Connection) -> Stream {
    use crate::signalk::Connection;
    match conn {
        Connection::Tcp(s, addr) => Stream::Tcp(s, Some(addr)),
        Connection::WebSocket(ws, url, addr) => Stream::WebSocket(ws, url, addr),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn cli(args: &[&str]) -> Cli {
        let mut full = vec!["mayara-server"];
        full.extend_from_slice(args);
        Cli::parse_from(full)
    }

    fn parsed_vtg(sentence: &str) -> Vtg {
        match nmea0183::Parser::new().parse(sentence) {
            Ok(Sentence::Vtg(vtg)) => vtg,
            other => panic!("{sentence} is not a VTG: {other:?}"),
        }
    }

    #[test]
    fn vtg_speed_in_kph_is_stored_in_meters_per_second() {
        let vtg = parsed_vtg("$GPVTG,0.0,T,,M,6.0,N,11.1,K,A*3A");
        let sog = vtg_sog(&vtg).unwrap();
        assert!((sog - 11.1 / 3.6).abs() < 1e-9, "{sog} m/s");
    }

    #[test]
    fn vtg_speed_in_knots_only_is_stored_in_meters_per_second() {
        let vtg = parsed_vtg("$GPVTG,0.0,T,,M,6.0,N,,K,A*25");
        let sog = vtg_sog(&vtg).unwrap();
        assert!((sog - 6.0 * 1852.0 / 3600.0).abs() < 1e-9, "{sog} m/s");
    }

    const NMEA_RMC: &str = "$GPRMC,123519,A,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6A";
    const NMEA_AIS: &str = "!AIVDM,1,1,,B,177KQJ5000G?tO`K>RA1wUbN0TKH,0*5C";

    #[test]
    fn a_checksummed_position_sentence_carries_navigation() {
        assert!(carries_navigation(NMEA_RMC.as_bytes()));
        assert!(carries_navigation(
            format!("{NMEA_AIS}\r\n{NMEA_RMC}\r\n").as_bytes()
        ));
    }

    #[test]
    fn ais_unchecked_or_corrupt_sentences_carry_no_navigation() {
        assert!(!carries_navigation(NMEA_AIS.as_bytes()));
        let unchecked = NMEA_RMC.split('*').next().unwrap();
        assert!(!carries_navigation(unchecked.as_bytes()));
        let corrupt = NMEA_RMC.replace("*6A", "*00");
        assert!(!carries_navigation(corrupt.as_bytes()));
        assert!(!carries_navigation(b"\xff\xfe not text"));
        let tagged_unchecked = format!("\\s:2573535*0B\\{unchecked}");
        assert!(!carries_navigation(tagged_unchecked.as_bytes()));
    }

    /// A sender of only impossible or empty positions, headings, courses or
    /// speeds must not be locked onto ahead of one with usable navigation
    /// data.
    #[test]
    fn a_rejected_or_empty_value_carries_no_navigation() {
        assert!(carries_navigation(b"$GPHDT,224.2,T*33"));
        assert!(carries_navigation(
            b"$GPGLL,4807.038,N,01131.000,E,123519,A*25"
        ));
        assert!(carries_navigation(
            b"$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*47"
        ));
        assert!(carries_navigation(
            b"$PHGGA,123519,4807.038,N,01131.000,E,4,08,0.9,545.4,M,46.9,M,,*4D"
        ));
        // A fix's motion is used even without its position.
        assert!(carries_navigation(
            b"$GPRMC,123519,A,,,,,022.4,084.4,230394,003.1,W*53"
        ));
        for sentence in [
            "$GPHDT,720.0,T*30",
            "$GPHDT,NaN,T*7A",
            "$GPHDT,,T*1B",
            "$GPVTG,720.0,T,,M,6.0,N,11.1,K,A*3F",
            "$GPVTG,90.0,T,,M,-6.0,N,-11.1,K,A*03",
            "$GPVTG,,T,,M,,N,,K,N*2C",
            "$GPRMC,123519,A,4807.038,N,01131.000,E,022.4,720.0,230394,003.1,W*67",
            "$GPRMC,123519,A,4807.038,N,01131.000,E,-1.0,084.4,230394,003.1,W*42",
            "$GPRMC,123519,V,,,,,,,230394,,,N*51",
            "$GPRMC,123519,A,,,,,,,230394,,*24",
            "$GPGLL,,,,,123519,V,N*69",
            "$GPGGA,123519,,,,,0,00,,,M,,M,,*59",
            "$GPGGA,123519,,,,,1,00,,,M,,M,,*58",
            "$GPGGA,123519,4907.038,N,01131.000,E,0,08,0.9,545.4,M,46.9,M,,*47",
            "$GPGGA,123519,9507.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*47",
            "$GPRMC,123519,A,9507.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6A",
            "$GPGLL,4807.038,N,18131.000,E,123519,A*2D",
            "$GPRMC,123519,V,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W*7D",
            "$GPGLL,4807.038,N,01131.000,E,123519,V*32",
        ] {
            assert!(!carries_navigation(sentence.as_bytes()), "{sentence}");
        }
    }

    async fn loopback_socket() -> UdpSocket {
        UdpSocket::bind("127.0.0.1:0").await.unwrap()
    }

    #[tokio::test]
    async fn the_broadcaster_is_the_first_sender_of_navigation_data() {
        let listener = loopback_socket().await;
        let to = listener.local_addr().unwrap();
        let ais_sender = loopback_socket().await;
        let nav_sender = loopback_socket().await;

        ais_sender.send_to(NMEA_AIS.as_bytes(), to).await.unwrap();
        nav_sender.send_to(NMEA_RMC.as_bytes(), to).await.unwrap();

        let (_, found) = nmea0183_broadcaster(Some(listener), tokio::time::Instant::now(), None)
            .await
            .unwrap();
        assert_eq!(found, nav_sender.local_addr().unwrap());
    }

    /// Finding a broadcaster does not shut out the boat's other boxes: an AIS
    /// receiver or heading sensor on another address is still heard (#818).
    #[tokio::test]
    async fn every_sender_is_heard_once_a_broadcaster_is_found() {
        let listener = loopback_socket().await;
        let to = listener.local_addr().unwrap();
        let gps = loopback_socket().await;
        let ais = loopback_socket().await;
        gps.send_to(NMEA_RMC.as_bytes(), to).await.unwrap();
        let (socket, _) = nmea0183_broadcaster(Some(listener), tokio::time::Instant::now(), None)
            .await
            .unwrap();

        ais.send_to(NMEA_AIS.as_bytes(), to).await.unwrap();

        let mut buf = [0; 2000];
        let (len, sender) =
            tokio::time::timeout(Duration::from_secs(1), socket.recv_from(&mut buf))
                .await
                .expect("the AIS receiver is heard")
                .unwrap();
        assert_eq!(sender, ais.local_addr().unwrap());
        assert_eq!(&buf[..len], NMEA_AIS.as_bytes());
    }

    #[tokio::test]
    async fn a_broadcaster_heard_before_tcp_had_its_chance_is_not_taken_yet() {
        let listener = loopback_socket().await;
        let to = listener.local_addr().unwrap();
        let early = loopback_socket().await;
        let late = loopback_socket().await;
        let from = tokio::time::Instant::now() + Duration::from_millis(100);

        early.send_to(NMEA_RMC.as_bytes(), to).await.unwrap();
        let search = nmea0183_broadcaster(Some(listener), from, None);
        let send_late = async {
            tokio::time::sleep_until(from + Duration::from_millis(50)).await;
            late.send_to(NMEA_RMC.as_bytes(), to).await.unwrap();
        };
        let (found, ()) = tokio::join!(search, send_late);
        assert_eq!(found.unwrap().1, late.local_addr().unwrap());
    }

    #[tokio::test]
    async fn a_broadcaster_off_the_named_interface_is_not_taken() {
        let listener = loopback_socket().await;
        let sender = loopback_socket().await;
        sender
            .send_to(NMEA_RMC.as_bytes(), listener.local_addr().unwrap())
            .await
            .unwrap();

        let search = nmea0183_broadcaster(
            Some(listener),
            tokio::time::Instant::now(),
            Some("no-such-interface"),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), search)
                .await
                .is_err()
        );
    }

    /// Datagrams from another interface do not keep a broadcaster that has
    /// fallen silent alive, so discovery gets to look again.
    #[tokio::test]
    async fn traffic_off_the_interface_does_not_hold_off_the_quiet_limit() {
        use tokio_graceful_shutdown::Toplevel;

        let socket = loopback_socket().await;
        let to = socket.local_addr().unwrap();
        let other = loopback_socket().await;
        let chatter = tokio::spawn(async move {
            loop {
                other.send_to(NMEA_RMC.as_bytes(), to).await.unwrap();
                sleep(Duration::from_millis(5)).await;
            }
        });

        Toplevel::new(async move |subsys: &mut SubsystemHandle| {
            let r = tokio::time::timeout(
                Duration::from_secs(1),
                nmea0183_receiver().receive_udp_loop(
                    socket,
                    Some(Duration::from_millis(50)),
                    Some("no-such-interface"),
                    subsys,
                ),
            )
            .await
            .expect("the quiet limit passes");
            assert!(matches!(r, Err(RadarError::Timeout)), "{r:?}");
        })
        .handle_shutdown_requests(Duration::from_secs(1))
        .await
        .unwrap();
        chatter.abort();
    }

    /// Datagrams from the named interface's own subnet are used and hold the
    /// quiet limit off.
    #[tokio::test]
    async fn traffic_on_the_interface_is_used_and_holds_off_the_quiet_limit() {
        use network_interface::{NetworkInterface, NetworkInterfaceConfig};
        use tokio_graceful_shutdown::Toplevel;

        let Some(loopback) = NetworkInterface::show()
            .unwrap_or_default()
            .into_iter()
            .find(|itf| {
                itf.addr.iter().any(|a| {
                    a.ip() == std::net::IpAddr::V4(Ipv4Addr::LOCALHOST) && a.netmask().is_some()
                })
            })
            .map(|itf| itf.name)
        else {
            eprintln!("skipped: no IPv4 loopback interface with a netmask");
            return;
        };
        let _globals = nav_globals();
        set_position(None, None, "test");
        let socket = loopback_socket().await;
        let to = socket.local_addr().unwrap();
        let other = loopback_socket().await;
        let chatter = tokio::spawn(async move {
            loop {
                other.send_to(NMEA_RMC.as_bytes(), to).await.unwrap();
                sleep(Duration::from_millis(5)).await;
            }
        });

        Toplevel::new(async move |subsys: &mut SubsystemHandle| {
            // A loaded CI runner can stall the 5 ms chatter for tens of
            // milliseconds, so the quiet limit leaves room for that.
            let r = tokio::time::timeout(
                Duration::from_secs(1),
                nmea0183_receiver().receive_udp_loop(
                    socket,
                    Some(Duration::from_millis(250)),
                    Some(&loopback),
                    subsys,
                ),
            )
            .await;
            assert!(r.is_err(), "the quiet limit passed: {r:?}");
        })
        .handle_shutdown_requests(Duration::from_secs(1))
        .await
        .unwrap();
        chatter.abort();
        assert!(get_radar_position().is_some());
    }

    /// Two listeners on the same host can bind the same UDP navigation port,
    /// as each of them should get the broadcasts.
    #[tokio::test]
    async fn two_listeners_can_share_a_udp_navigation_port() {
        let first = udp_broadcast_listener("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = first.local_addr().unwrap();
        let second = udp_broadcast_listener(addr).unwrap();
        assert_eq!(second.local_addr().unwrap(), addr);
    }

    /// A configured IPv6 navigation address, such as `udp:[::1]:10110`,
    /// binds rather than retrying forever on an IPv4 socket.
    #[tokio::test]
    async fn a_udp_navigation_listener_binds_an_ipv6_address() {
        if std::net::UdpSocket::bind("[::1]:0").is_err() {
            eprintln!("skipped: this host has no IPv6 loopback");
            return;
        }
        let first = udp_broadcast_listener("[::1]:0".parse().unwrap()).unwrap();
        let addr = first.local_addr().unwrap();
        assert!(addr.is_ipv6());
        let second = udp_broadcast_listener(addr).unwrap();
        assert_eq!(second.local_addr().unwrap(), addr);
    }

    /// A configured UDP endpoint that can be bound stops at shutdown rather
    /// than binding again, so the navigation task ends instead of reopening
    /// its socket over and over.
    #[tokio::test]
    async fn a_udp_navigation_endpoint_stops_at_shutdown() {
        use tokio_graceful_shutdown::Toplevel;

        Toplevel::new(async |subsys: &mut SubsystemHandle| {
            subsys.request_shutdown();
            let r = nmea0183_receiver()
                .find_udp_service(subsys, "127.0.0.1:0".parse().unwrap())
                .await;
            assert!(matches!(r, Err(RadarError::Shutdown)), "{:?}", r.err());
        })
        .handle_shutdown_requests(Duration::from_secs(1))
        .await
        .unwrap();
    }

    const ACTIVE_RMC: &str = "$GPRMC,123519,A,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6A";
    const OTHER_RMC: &str = "$GPRMC,123519,A,4907.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6B";

    fn device(n: u8) -> Option<IpAddr> {
        Some(IpAddr::from([192, 168, 1, n]))
    }

    /// A datagram from `device(n)`, sent from `port`.
    fn udp_from(n: u8, port: u16) -> SocketAddr {
        SocketAddr::new(device(n).unwrap(), port)
    }

    /// A second GPS on the network does not pull the position back and forth;
    /// it is used only once the first has given no fix for a while.
    #[test]
    fn a_second_gps_is_used_only_once_the_first_falls_silent() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        let other_rmc = "$GPRMC,123519,A,4907.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6B";
        receiver
            .parse_nmea0183_at(ACTIVE_RMC, device(1), start)
            .unwrap();
        let first = get_radar_position();

        let soon = start + SOURCE_TAKEOVER_AFTER - Duration::from_secs(1);
        receiver
            .parse_nmea0183_at(other_rmc, device(2), soon)
            .unwrap();
        assert_eq!(get_radar_position(), first);

        receiver
            .parse_nmea0183_at(other_rmc, device(2), start + SOURCE_TAKEOVER_AFTER)
            .unwrap();
        assert_ne!(get_radar_position(), first);
        assert!(get_radar_position().is_some());
    }

    /// The takeover window runs from the device's latest usable fix, not its
    /// first.
    #[test]
    fn each_fix_renews_the_hold_on_the_position() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        let other_rmc = "$GPRMC,123519,A,4907.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6B";
        let renewed = start + Duration::from_secs(8);
        receiver
            .parse_nmea0183_at(ACTIVE_RMC, device(1), start)
            .unwrap();
        receiver
            .parse_nmea0183_at(ACTIVE_RMC, device(1), renewed)
            .unwrap();
        let first = get_radar_position();

        receiver
            .parse_nmea0183_at(other_rmc, device(2), start + SOURCE_TAKEOVER_AFTER)
            .unwrap();
        assert_eq!(get_radar_position(), first);
        receiver
            .parse_nmea0183_at(other_rmc, device(2), renewed + SOURCE_TAKEOVER_AFTER)
            .unwrap();
        assert_ne!(get_radar_position(), first);
    }

    /// A device that is not in use cannot blank a value by sending a sentence
    /// without one, even once the device in use has gone quiet.
    #[test]
    fn an_empty_sentence_from_another_device_keeps_the_value() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        let later = start + SOURCE_TAKEOVER_AFTER;
        receiver
            .parse_nmea0183_at("$GPHDT,224.2,T*33", device(1), start)
            .unwrap();
        receiver
            .parse_nmea0183_at("$GPVTG,90.0,T,,M,6.0,N,11.1,K,A*03", device(1), start)
            .unwrap();
        receiver
            .parse_nmea0183_at("$GPHDT,,T*1B", device(2), later)
            .unwrap();
        receiver
            .parse_nmea0183_at("$GPVTG,,T,,M,,N,,K,N*2C", device(2), later)
            .unwrap();

        assert!(get_heading_true().is_some());
        assert!(get_cog().is_some());
        assert!(get_sog().is_some());
    }

    /// An active fix that leaves its coordinates blank gives no position, so
    /// the last good one is kept as for a void fix.
    #[test]
    fn an_active_fix_without_coordinates_keeps_the_last_position() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver.parse_nmea0183(ACTIVE_RMC).unwrap();
        let position = get_radar_position();
        receiver
            .parse_nmea0183("$GPRMC,123519,A,,,,,022.4,084.4,230394,003.1,W*53")
            .unwrap();

        assert!(position.is_some());
        assert_eq!(get_radar_position(), position);
    }

    /// A void fix from a GPS that is not in use does not start withdrawing
    /// the position the one in use gives.
    #[test]
    fn a_void_fix_from_another_gps_keeps_the_position() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        let void_rmc = "$GPRMC,123519,V,4907.038,N,01131.000,E,022.4,084.4,230394,003.1,W*7C";
        receiver
            .parse_nmea0183_at(ACTIVE_RMC, device(1), start)
            .unwrap();
        let position = get_radar_position();

        receiver
            .parse_nmea0183_at(void_rmc, device(2), start + SOURCE_TAKEOVER_AFTER)
            .unwrap();

        assert!(position.is_some());
        assert_eq!(get_radar_position(), position);
    }

    /// Datagrams are told apart by the device that sent them.
    #[test]
    fn a_second_gps_heard_over_udp_does_not_move_the_position() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        receiver.process_udp_buf(ACTIVE_RMC.as_bytes(), udp_from(1, 10110), start);
        let first = get_radar_position();
        receiver.process_udp_buf(OTHER_RMC.as_bytes(), udp_from(2, 10110), start);

        assert!(first.is_some());
        assert_eq!(get_radar_position(), first);
    }

    #[test]
    fn a_device_sending_from_a_fresh_port_is_still_the_one_in_use() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        receiver.process_udp_buf(ACTIVE_RMC.as_bytes(), udp_from(1, 50001), start);
        let first = get_radar_position();
        receiver.process_udp_buf(OTHER_RMC.as_bytes(), udp_from(1, 50002), start);

        assert!(get_radar_position().is_some());
        assert_ne!(get_radar_position(), first);
    }

    #[test]
    fn a_second_gps_heard_over_udp_takes_over_once_the_first_falls_silent() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        receiver.process_udp_buf(ACTIVE_RMC.as_bytes(), udp_from(1, 10110), start);
        let first = get_radar_position();
        receiver.process_udp_buf(
            OTHER_RMC.as_bytes(),
            udp_from(2, 10110),
            start + SOURCE_TAKEOVER_AFTER,
        );

        assert!(get_radar_position().is_some());
        assert_ne!(get_radar_position(), first);
    }

    /// A VTG from another device takes over the course and speed once the
    /// one in use has gone quiet, and not before.
    #[test]
    fn vtg_from_a_second_device_waits_for_the_first_to_fall_silent() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        let other_vtg = "$GPVTG,180.0,T,,M,3.0,N,5.6,K,A*04";
        receiver
            .parse_nmea0183_at("$GPVTG,90.0,T,,M,6.0,N,11.1,K,A*03", device(1), start)
            .unwrap();

        let soon = start + SOURCE_TAKEOVER_AFTER - Duration::from_secs(1);
        receiver
            .parse_nmea0183_at(other_vtg, device(2), soon)
            .unwrap();
        assert!((get_cog().unwrap() - 90f64.to_radians()).abs() < 1e-9);

        receiver
            .parse_nmea0183_at(other_vtg, device(2), start + SOURCE_TAKEOVER_AFTER)
            .unwrap();
        assert!((get_cog().unwrap() - 180f64.to_radians()).abs() < 1e-9);
        assert!((get_sog().unwrap() - 5.6 / 3.6).abs() < 1e-9);
    }

    /// When another device takes over the course and speed, a value it does
    /// not give is not left over from the first.
    #[test]
    fn a_new_motion_source_is_not_paired_with_the_old_ones_speed() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        receiver
            .parse_nmea0183_at(ACTIVE_RMC, device(1), start)
            .unwrap();
        assert!(get_sog().is_some());

        receiver
            .parse_nmea0183_at(
                "$GPRMC,123519,A,4807.038,N,01131.000,E,,084.4,230394,003.1,W*40",
                device(2),
                start + SOURCE_TAKEOVER_AFTER,
            )
            .unwrap();

        assert!(get_cog().is_some());
        assert_eq!(get_sog(), None);
    }

    /// Nor is the first device heard over UDP paired with the speed a TCP
    /// stream gave before it.
    #[test]
    fn the_first_udp_device_is_not_paired_with_a_tcp_speed() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver.parse_nmea0183(ACTIVE_RMC).unwrap();
        assert!(get_sog().is_some());

        receiver
            .parse_nmea0183_at(
                "$GPRMC,123519,A,4807.038,N,01131.000,E,,084.4,230394,003.1,W*40",
                device(1),
                std::time::Instant::now(),
            )
            .unwrap();

        assert!(get_cog().is_some());
        assert_eq!(get_sog(), None);
    }

    /// Each device's multipart AIS messages are put together on their own:
    /// one receiver's second part does not complete another's first.
    #[test]
    fn multipart_ais_is_assembled_per_device() {
        // A static report of its own, so no other test can have stored it.
        const MMSI: &str = "244008670";
        let first =
            "!AIVDM,2,1,1,A,53`e6oP2;H;s<HtKR20EHE:0@T4@Dn2222222216L961O5Gf0NSQEp6ClRp8,0*60";
        let second = "!AIVDM,2,2,1,A,88888888880,2*25";
        let _globals = nav_globals();
        init_ais_store(tokio::sync::broadcast::channel(16).0);
        let mut receiver = nmea0183_receiver();
        let now = std::time::Instant::now();
        let other_ip = udp_from(11, 10110);
        let stored = || {
            get_ais_store()
                .unwrap()
                .get_all_active()
                .iter()
                .any(|v| v.mmsi == MMSI)
        };

        receiver.process_udp_buf(first.as_bytes(), udp_from(1, 10110), now);
        receiver.process_udp_buf(second.as_bytes(), other_ip, now);
        assert!(!stored(), "another receiver's part completed the message");

        receiver.process_udp_buf(second.as_bytes(), udp_from(1, 10110), now);
        assert!(stored());
    }

    /// Each kind of value keeps to its own device: the heading comes from a
    /// separate sensor while the GPS gives the position, and a second compass
    /// is not mixed in.
    #[test]
    fn heading_and_position_each_keep_to_one_device() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let now = std::time::Instant::now();
        receiver
            .parse_nmea0183_at(ACTIVE_RMC, device(1), now)
            .unwrap();
        receiver
            .parse_nmea0183_at("$GPHDT,224.2,T*33", device(2), now)
            .unwrap();
        receiver
            .parse_nmea0183_at("$GPHDT,230.0,T*34", device(3), now)
            .unwrap();

        assert!(get_radar_position().is_some());
        assert!((get_heading_true().unwrap() - 224.2f64.to_radians()).abs() < 1e-9);
    }

    fn nmea0183_receiver() -> NavigationData {
        NavigationData::new(cli(&["--nmea0183"]))
    }

    #[test]
    fn rmc_sets_course_in_radians_and_speed_in_meters_per_second() {
        let _globals = nav_globals();
        nmea0183_receiver().parse_nmea0183(ACTIVE_RMC).unwrap();

        assert!((get_cog().unwrap() - 84.4f64.to_radians()).abs() < 1e-9);
        assert!((get_sog().unwrap() - 22.4 * 1852.0 / 3600.0).abs() < 1e-9);
    }

    /// A void fix's coordinates are stale, so they are never used. Its
    /// course and speed are withdrawn at once, but the last good position is
    /// kept: a GPS that drops its fix for a moment must not blank it.
    #[test]
    fn a_void_rmc_fix_keeps_the_last_position_but_withdraws_motion() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver.parse_nmea0183(ACTIVE_RMC).unwrap();
        let position = get_radar_position();
        assert!(position.is_some());
        receiver
            .parse_nmea0183("$GPRMC,123519,V,4907.038,N,01131.000,E,022.4,084.4,230394,003.1,W*7C")
            .unwrap();

        assert_eq!(get_radar_position(), position);
        assert_eq!(get_cog(), None);
        assert_eq!(get_sog(), None);
    }

    /// The last good position stands through void fixes, and through silence,
    /// for `FIX_STALE_AFTER`; then it is withdrawn (#861).
    #[test]
    fn the_last_position_is_withdrawn_once_no_fix_has_come_for_a_minute() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let fix = std::time::Instant::now();
        let (lat, lon) = (Some(48.1173), Some(11.5167));
        receiver.take_fix(Some(true), lat, lon, fix).unwrap();
        let position = get_radar_position();
        assert!(position.is_some());

        let just_before = fix + FIX_STALE_AFTER - Duration::from_secs(1);
        receiver
            .take_fix(Some(false), lat, lon, just_before)
            .unwrap();
        receiver.expire_stale_nav(just_before);
        assert_eq!(get_radar_position(), position, "still standing");

        receiver.expire_stale_nav(fix + FIX_STALE_AFTER);
        assert_eq!(get_radar_position(), None);
    }

    /// A heading sensor, or the source of course and speed, that stops while
    /// the receiver goes on hearing others has its values withdrawn after
    /// `MOTION_STALE_AFTER`.
    #[test]
    fn a_heading_or_motion_that_stops_is_withdrawn() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver.parse_nmea0183("$GPHDT,224.2,T*33").unwrap();
        receiver.parse_nmea0183(ACTIVE_RMC).unwrap();
        let start = std::time::Instant::now();
        assert!(get_heading_true().is_some() && get_cog().is_some());

        receiver.expire_stale_nav(start + MOTION_STALE_AFTER - Duration::from_secs(1));
        assert!(get_heading_true().is_some() && get_cog().is_some());

        receiver.expire_stale_nav(start + MOTION_STALE_AFTER + Duration::from_secs(1));
        assert_eq!(get_heading_true(), None);
        assert_eq!(get_cog(), None);
        assert_eq!(get_sog(), None);
        assert!(
            get_radar_position().is_some(),
            "the position has a longer clock"
        );
    }

    /// The heading, the course and the speed each age on their own clock: a
    /// GPS that goes on giving a course does not keep a speed it no longer
    /// sends, nor a compass's heading.
    #[test]
    fn heading_course_and_speed_each_age_on_their_own() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        let later = start + Duration::from_secs(5);
        receiver
            .parse_nmea0183_at("$GPHDT,224.2,T*33", None, start)
            .unwrap();
        receiver.parse_nmea0183_at(ACTIVE_RMC, None, start).unwrap();
        receiver
            .parse_nmea0183_at(
                "$GPRMC,123519,A,4807.038,N,01131.000,E,,084.4,230394,003.1,W*40",
                None,
                later,
            )
            .unwrap();

        receiver.expire_stale_nav(start + MOTION_STALE_AFTER);
        assert_eq!(get_heading_true(), None);
        assert_eq!(get_sog(), None);
        assert!(get_cog().is_some(), "the course was given since");

        receiver.expire_stale_nav(later + MOTION_STALE_AFTER);
        assert_eq!(get_cog(), None);
    }

    /// Each good fix restarts the position's clock.
    #[test]
    fn a_later_fix_keeps_the_position_for_another_minute() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        let start = std::time::Instant::now();
        let second = start + FIX_STALE_AFTER / 2;
        receiver.parse_nmea0183_at(ACTIVE_RMC, None, start).unwrap();
        receiver
            .parse_nmea0183_at(ACTIVE_RMC, None, second)
            .unwrap();

        receiver.expire_stale_nav(start + FIX_STALE_AFTER);
        assert!(get_radar_position().is_some());

        receiver.expire_stale_nav(second + FIX_STALE_AFTER);
        assert_eq!(get_radar_position(), None);
    }

    #[test]
    fn a_gga_fix_sets_position() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver
            .parse_nmea0183("$PHGGA,123519,4807.038,N,01131.000,E,4,08,0.9,545.4,M,46.9,M,,*4D")
            .unwrap();

        let pos = get_radar_position().unwrap();
        assert!((pos.lat() - (48.0 + 7.038 / 60.0)).abs() < 1e-8);
        assert!((pos.lon() - (11.0 + 31.0 / 60.0)).abs() < 1e-8);
    }

    /// A GGA with quality 0 (invalid) carries no usable fix, so the last good
    /// position stands as for a void RMC or GLL.
    #[test]
    fn an_invalid_gga_fix_keeps_the_last_position() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver.parse_nmea0183(ACTIVE_RMC).unwrap();
        let position = get_radar_position();
        receiver
            .parse_nmea0183("$GPGGA,123519,4907.038,N,01131.000,E,0,08,0.9,545.4,M,46.9,M,,*47")
            .unwrap();

        assert_eq!(get_radar_position(), position);
    }

    /// A void GLL is no more a position than a void RMC.
    #[test]
    fn a_void_gll_fix_keeps_the_last_position() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver.parse_nmea0183(ACTIVE_RMC).unwrap();
        let position = get_radar_position();
        receiver
            .parse_nmea0183("$GPGLL,4907.038,N,01131.000,E,123519,V*33")
            .unwrap();

        assert_eq!(get_radar_position(), position);
    }

    #[test]
    fn an_rmc_fix_without_motion_keeps_what_vtg_reported() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver
            .parse_nmea0183("$GPVTG,90.0,T,,M,6.0,N,11.1,K,A*03")
            .unwrap();
        receiver
            .parse_nmea0183("$GPRMC,123519,A,4807.038,N,01131.000,E,,,230394,003.1,W*66")
            .unwrap();

        assert!((get_cog().unwrap() - 90f64.to_radians()).abs() < 1e-9);
        assert!((get_sog().unwrap() - 11.1 / 3.6).abs() < 1e-9);
    }

    #[test]
    fn an_rmc_fix_without_a_status_changes_no_motion() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver
            .parse_nmea0183("$GPVTG,90.0,T,,M,6.0,N,11.1,K,A*03")
            .unwrap();
        receiver
            .parse_nmea0183("$GPRMC,123519,,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W*2B")
            .unwrap();

        assert!((get_cog().unwrap() - 90f64.to_radians()).abs() < 1e-9);
        assert!((get_sog().unwrap() - 11.1 / 3.6).abs() < 1e-9);
    }

    #[test]
    fn an_rmc_course_beyond_a_full_circle_is_a_sentence_error() {
        let _globals = nav_globals();
        let r = nmea0183_receiver()
            .parse_nmea0183("$GPRMC,123519,A,4807.038,N,01131.000,E,022.4,720.0,230394,003.1,W*67");

        assert!(matches!(r, Err(RadarError::ParseNmea0183(_))), "{r:?}");
        assert_eq!(get_cog(), None);
        assert_eq!(get_sog(), None);
    }

    #[test]
    fn a_negative_rmc_speed_is_a_sentence_error() {
        let _globals = nav_globals();
        let r = nmea0183_receiver()
            .parse_nmea0183("$GPRMC,123519,A,4807.038,N,01131.000,E,-1.0,084.4,230394,003.1,W*42");

        assert!(matches!(r, Err(RadarError::ParseNmea0183(_))), "{r:?}");
        assert_eq!(get_cog(), None, "a rejected sentence sets nothing");
        assert_eq!(get_sog(), None);
        assert_eq!(get_radar_position(), None);
    }

    #[test]
    fn an_impossible_nmea_position_is_a_sentence_error() {
        let _globals = nav_globals();
        let mut receiver = nmea0183_receiver();
        receiver.parse_nmea0183(ACTIVE_RMC).unwrap();
        let (position, cog) = (get_radar_position(), get_cog());
        assert!(position.is_some() && cog.is_some());
        for sentence in [
            "$GPRMC,123519,A,9507.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6A",
            "$GPGLL,4807.038,N,18131.000,E,123519,A*2D",
            "$GPGGA,123519,9507.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*47",
        ] {
            let r = receiver.parse_nmea0183(sentence);
            assert!(
                matches!(r, Err(RadarError::ParseNmea0183(_))),
                "{sentence}: {r:?}"
            );
            assert_eq!(get_radar_position(), position, "{sentence} changes nothing");
            assert_eq!(get_cog(), cog, "{sentence}");
        }
    }

    #[test]
    fn an_rmc_course_of_a_full_circle_is_north() {
        let _globals = nav_globals();
        nmea0183_receiver()
            .parse_nmea0183("$GPRMC,123519,A,4807.038,N,01131.000,E,022.4,360.0,230394,003.1,W*67")
            .unwrap();

        assert!(get_cog().unwrap().abs() < 1e-9, "{:?}", get_cog());
    }

    #[test]
    fn an_impossible_nmea_heading_or_course_is_a_sentence_error() {
        let _globals = nav_globals();
        for sentence in [
            "$GPHDT,720.0,T*30",
            "$GPHDT,NaN,T*7A",
            "$PASHR,085335.000,720.0,T,-01.26,+00.83,+00.00,0.101,0.113,0.267,1,0*3F",
            "$PASHR,085335.000,NaN,T,-01.26,+00.83,+00.00,0.101,0.113,0.267,1,0*75",
            "$GPVTG,720.0,T,,M,6.0,N,11.1,K,A*3F",
            "$GPVTG,90.0,T,,M,-6.0,N,-11.1,K,A*03",
            "$GPVTG,90.0,T,,M,-6.0,N,11.1,K,A*2E",
        ] {
            let r = nmea0183_receiver().parse_nmea0183(sentence);
            assert!(
                matches!(r, Err(RadarError::ParseNmea0183(_))),
                "{sentence}: {r:?}"
            );
            assert_eq!(get_heading_true(), None, "{sentence}");
            assert_eq!(get_cog(), None, "{sentence}");
            assert_eq!(get_sog(), None, "{sentence} sets nothing");
        }
    }

    /// An AIS receiver on NMEA 0183, or a replay carrying one, fills the AIS
    /// store as Signal K does: a position report places the vessel, and a
    /// two-part static report names it.
    #[test]
    fn nmea_ais_reports_fill_the_ais_store() {
        let _globals = nav_globals();
        init_ais_store(tokio::sync::broadcast::channel(16).0);
        let mut receiver = nmea0183_receiver();

        receiver.parse_nmea0183(NMEA_AIS).unwrap();
        for part in [
            "!AIVDM,2,1,1,A,55?MbV02;H;s<HtKR20EHE:0@T4@Dn2222222216L961O5Gf0NSQEp6ClRp8,0*1C",
            "!AIVDM,2,2,1,A,88888888880,2*25",
        ] {
            receiver.parse_nmea0183(part).unwrap();
        }

        let vessels = get_ais_store().unwrap().get_all_active();
        let vessel = |mmsi: &str| vessels.iter().find(|v| v.mmsi == mmsi).unwrap();
        let placed = vessel("477553000");
        let position = placed.position.as_ref().unwrap();
        assert!((position.latitude - 47.582833).abs() < 1e-5, "{position:?}");
        assert!(
            (position.longitude + 122.345833).abs() < 1e-5,
            "{position:?}"
        );
        assert!((placed.cog.unwrap() - 51f64.to_radians()).abs() < 1e-6);
        assert_eq!(vessel("351759000").name.as_deref(), Some("EVER DIADEM"));
    }

    /// The second half of a static report on a new connection does not
    /// belong to the first half the connection before it left behind.
    #[tokio::test]
    async fn a_new_connection_does_not_complete_the_last_ones_ais_message() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        use tokio_graceful_shutdown::Toplevel;

        const PARTS: [&str; 2] = [
            "!AIVDM,2,1,1,A,55?MbV02;H;s<HtKR20EHE:0@T4@Dn2222222216L961O5Gf0NSQEp6ClRp8,0*1C\n",
            "!AIVDM,2,2,1,A,88888888880,2*25\n",
        ];
        let _globals = nav_globals();
        init_ais_store(tokio::sync::broadcast::channel(16).0);
        let store = get_ais_store().unwrap();
        store.evict(&ais_context(351_759_000));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sender = tokio::spawn(async move {
            for part in PARTS {
                let (mut connection, _) = listener.accept().await.unwrap();
                connection.write_all(part.as_bytes()).await.unwrap();
            }
        });

        Toplevel::new(async move |subsys: &mut SubsystemHandle| {
            let mut receiver = nmea0183_receiver();
            for _ in PARTS {
                let stream = TcpStream::connect(addr).await.unwrap();
                receiver
                    .receive_loop(stream, subsys, Duration::from_secs(1))
                    .await
                    .unwrap();
            }
        })
        .handle_shutdown_requests(Duration::from_secs(1))
        .await
        .unwrap();
        sender.await.unwrap();

        let vessels = store.get_all_active();
        assert!(vessels.iter().all(|v| v.mmsi != "351759000"), "{vessels:?}");
    }

    /// An extended class B report carries position and name in one.
    #[test]
    fn an_extended_class_b_report_places_and_names_a_vessel() {
        let _globals = nav_globals();
        init_ais_store(tokio::sync::broadcast::channel(16).0);
        let store = get_ais_store().unwrap();
        store.evict(&ais_context(367_059_850));

        nmea0183_receiver()
            .parse_nmea0183(
                "!AIVDM,1,1,,B,C5N3SRgPEnJGEBT>NhWAwwo862PaLELTBJ:V00000000S0D:R220,0*0B",
            )
            .unwrap();

        let vessels = store.get_all_active();
        let vessel = vessels.iter().find(|v| v.mmsi == "367059850").unwrap();
        assert!(vessel.position.is_some());
        assert_eq!(vessel.name.as_deref(), Some("CAPT.J.RIMES"));
    }

    #[test]
    fn an_ais_speed_that_is_not_known_is_passed_on_as_such() {
        let position = AisPosition {
            latitude: 52.0,
            longitude: 4.0,
            cog_true: None,
            sog_knots: None,
            heading_true: None,
        };

        let updates = ais_position_updates(&position);

        let speed = updates[0]["values"]
            .as_array()
            .unwrap()
            .iter()
            .find(|value| value["path"] == "navigation.speedOverGround")
            .unwrap();
        assert!(speed["value"].is_null());
    }

    #[test]
    fn a_refused_line_is_quoted_only_in_part() {
        let _globals = nav_globals();
        let line = format!("!AIVDM,1,1,,A,{},0", "5".repeat(10 * MAX_QUOTED_SENTENCE));

        let error = nmea0183_receiver().parse_nmea0183(&line).unwrap_err();

        assert!(error.to_string().len() < 3 * MAX_QUOTED_SENTENCE, "{error}");
    }

    #[test]
    fn an_ais_context_keeps_the_mmsi_leading_zeros() {
        assert_eq!(ais_context(2_442_000), "vessels.urn:mrn:imo:mmsi:002442000");
        assert_eq!(
            ais_context(477_553_000),
            "vessels.urn:mrn:imo:mmsi:477553000"
        );
    }

    /// A class B transponder sends its name and its size in two messages,
    /// minutes apart; each is kept as it comes.
    #[test]
    fn class_b_static_reports_name_and_size_a_vessel_one_by_one() {
        let _globals = nav_globals();
        init_ais_store(tokio::sync::broadcast::channel(16).0);
        let mut receiver = nmea0183_receiver();
        let stored = || {
            get_ais_store()
                .unwrap()
                .get_all_active()
                .into_iter()
                .find(|v| v.mmsi == "271041815")
        };

        receiver
            .parse_nmea0183("!AIVDM,1,1,,A,H42O55i18tMET00000000000000,2*6D")
            .unwrap();
        assert_eq!(stored().unwrap().name.as_deref(), Some("PROGUY"));

        receiver
            .parse_nmea0183("!AIVDM,1,1,,A,H42O55lti4hhhilD3nink000?050,0*40")
            .unwrap();
        let vessel = stored().unwrap();
        assert_eq!(vessel.name.as_deref(), Some("PROGUY"));
        let dimensions = vessel.dimensions.unwrap();
        assert_eq!(dimensions.length, Some(15.0));
        assert_eq!(dimensions.beam, Some(5.0));
    }

    #[test]
    fn nmea_ais_reports_without_a_usable_position_are_not_stored() {
        let _globals = nav_globals();
        init_ais_store(tokio::sync::broadcast::channel(16).0);
        let mut receiver = nmea0183_receiver();

        // Latitude 91 and longitude 181 mean "not available".
        let no_position = "!AIVDM,1,1,,A,1819@f@P0jdtSF0l4Q@3Q?v00000,0*2C";
        let long_range = "!AIVDM,1,1,,B,KC5E2b@U19PFdLbMuc5=ROv62<7m,0*16";
        for sentence in [no_position, long_range] {
            receiver.parse_nmea0183(sentence).unwrap();
        }

        let mmsis: Vec<_> = get_ais_store()
            .unwrap()
            .get_all_active()
            .into_iter()
            .map(|v| v.mmsi)
            .collect();
        assert!(!mmsis.contains(&"538071225".to_string()), "{mmsis:?}");
        assert!(!mmsis.contains(&"206914217".to_string()), "{mmsis:?}");
    }

    #[test]
    fn an_nmea_heading_is_stored_in_radians() {
        let _globals = nav_globals();
        for (sentence, degrees) in [
            ("$GPHDT,90.0,T*0C", 90.0_f64),
            (
                "$PASHR,085335.000,224.19,T,-01.26,+00.83,+00.00,0.101,0.113,0.267,1,0*06",
                224.19,
            ),
        ] {
            assert!(carries_navigation(sentence.as_bytes()), "{sentence}");
            nmea0183_receiver().parse_nmea0183(sentence).unwrap();
            assert!(
                (get_heading_true().unwrap() - degrees.to_radians()).abs() < 1e-9,
                "{sentence}"
            );
        }

        for ignored in [
            "$PASHR,085335.000,90.0,T,-01.26,+00.83,+00.00,0.101,0.113,0.267,1,0",
            "$PASHR,085335.000,90.0,T,-01.26,+00.83,+00.00,0.101,0.113,0.267,1,0*0",
            "$PASHR,ACK*3D",
        ] {
            assert!(!carries_navigation(ignored.as_bytes()), "{ignored}");
            nmea0183_receiver().parse_nmea0183(ignored).unwrap();
            assert!(
                (get_heading_true().unwrap() - 224.19_f64.to_radians()).abs() < 1e-9,
                "{ignored}"
            );
        }
    }

    #[test]
    fn the_largest_vtg_speed_in_knots_converts_without_overflow() {
        let _globals = nav_globals();
        nmea0183_receiver()
            .parse_nmea0183("$GPVTG,90.0,T,,M,1e308,N,,K,A*5B")
            .unwrap();
        assert!(get_sog().unwrap().is_finite(), "{:?}", get_sog());
    }

    fn signalk_value(path: &str, value: Value) {
        apply_signalk_value(
            &serde_json::json!({ "path": path, "value": value }),
            "signalk",
        );
    }

    #[test]
    fn an_impossible_signalk_heading_or_course_is_ignored() {
        let _globals = nav_globals();
        signalk_value("navigation.headingTrue", 1.0.into());
        signalk_value("navigation.courseOverGroundTrue", 2.0.into());
        signalk_value("navigation.headingMagnetic", 3.0.into());

        signalk_value("navigation.headingTrue", 100.0.into());
        signalk_value("navigation.courseOverGroundTrue", (-100.0).into());
        signalk_value("navigation.headingMagnetic", 100.0.into());

        assert_eq!(get_heading_true(), Some(1.0));
        assert_eq!(get_cog(), Some(2.0));
        assert_eq!(get_heading_magnetic(), Some(3.0));
    }

    #[test]
    fn a_signalk_heading_or_course_that_is_not_a_number_is_ignored() {
        let _globals = nav_globals();
        signalk_value("navigation.headingTrue", 1.0.into());
        signalk_value("navigation.courseOverGroundTrue", 2.0.into());
        signalk_value("navigation.headingMagnetic", 3.0.into());

        signalk_value("navigation.headingTrue", "north".into());
        signalk_value("navigation.courseOverGroundTrue", serde_json::json!({}));
        signalk_value("navigation.headingMagnetic", true.into());

        assert_eq!(get_heading_true(), Some(1.0));
        assert_eq!(get_cog(), Some(2.0));
        assert_eq!(get_heading_magnetic(), Some(3.0));
    }

    #[test]
    fn a_null_signalk_heading_or_course_still_withdraws_it() {
        let _globals = nav_globals();
        signalk_value("navigation.headingTrue", 1.0.into());
        signalk_value("navigation.courseOverGroundTrue", 2.0.into());

        signalk_value("navigation.headingTrue", Value::Null);
        signalk_value("navigation.courseOverGroundTrue", Value::Null);

        assert_eq!(get_heading_true(), None);
        assert_eq!(get_cog(), None);
    }

    // ----- nav_status transport derivation -----

    #[test]
    fn nav_transport_defaults_to_mdns() {
        assert_eq!(nav_status(&cli(&[])).transport, "mdns");
    }

    #[test]
    fn nav_transport_reads_scheme_from_navigation_address() {
        assert_eq!(
            nav_status(&cli(&["-n", "tcp:127.0.0.1:8375"])).transport,
            "tcp"
        );
        assert_eq!(nav_status(&cli(&["-n", "ws:127.0.0.1:80"])).transport, "ws");
        assert_eq!(
            nav_status(&cli(&["-n", "wss:127.0.0.1:443"])).transport,
            "wss"
        );
        assert_eq!(
            nav_status(&cli(&["-n", "udp:0.0.0.0:2000"])).transport,
            "udp"
        );
    }

    #[test]
    fn nav_transport_interface_name_is_discovery() {
        // A bare interface name (no scheme) restricts mDNS, so it's discovery.
        assert_eq!(nav_status(&cli(&["-n", "eth0"])).transport, "mdns");
    }

    #[test]
    fn nav_transport_nmea0183_and_static() {
        assert_eq!(nav_status(&cli(&["--nmea0183"])).transport, "nmea0183");
        assert_eq!(
            nav_status(&cli(&["--static-position", "52.3", "4.9", "45.0"])).transport,
            "static"
        );
    }

    #[test]
    fn nav_transport_stays_in_sync_with_connection_type() {
        // nav_status derives its transport string independently of
        // ConnectionType::parse. This guard pins the two scheme sets together
        // so adding a scheme to one without the other fails here.
        // ConnectionType variant -> expected nav_status string.
        let addr = "127.0.0.1:80";
        // Upper case included: parse lowercases the scheme, so the status has
        // to read it the same way or the two disagree about one address.
        for (scheme, expected) in [
            ("tcp", "tcp"),
            ("udp", "udp"),
            ("ws", "ws"),
            ("wss", "wss"),
            ("WSS", "wss"),
            ("Tcp", "tcp"),
        ] {
            let arg = format!("{scheme}:{addr}");
            let parsed = ConnectionType::parse(&Some(arg.clone())).expect("a known scheme");
            let parsed_ok = matches!(
                (expected, &parsed),
                ("tcp", ConnectionType::Tcp(_))
                    | ("udp", ConnectionType::Udp(_))
                    | ("ws", ConnectionType::Ws(_, false))
                    | ("wss", ConnectionType::Ws(_, true))
            );
            assert!(parsed_ok, "ConnectionType::parse changed for {scheme}");
            // ...and nav_status must map it to the matching string.
            assert_eq!(nav_status(&cli(&["-n", &arg])).transport, expected);
        }
    }

    /// A navigation address may name a host, not only an IP. The address is
    /// kept as written and resolved when the connection is made, so a name
    /// that moves is followed across reconnects.
    #[test]
    fn a_navigation_address_may_name_a_host() {
        assert!(matches!(
            ConnectionType::parse(&Some("ws:signalk.local:3000".to_string())),
            Ok(ConnectionType::Ws(target, false)) if target == "signalk.local:3000"
        ));
        assert!(matches!(
            ConnectionType::parse(&Some("tcp:10.0.0.1:8375".to_string())),
            Ok(ConnectionType::Tcp(target)) if target == "10.0.0.1:8375"
        ));
        assert!(matches!(
            ConnectionType::parse(&Some("wss:[::1]:3443".to_string())),
            Ok(ConnectionType::Ws(target, true)) if target == "[::1]:3443"
        ));
    }

    /// A name with no scheme is an interface, which restricts discovery.
    #[test]
    fn a_bare_name_still_means_discovery() {
        assert!(matches!(
            ConnectionType::parse(&Some("en0".to_string())),
            Ok(ConnectionType::Mdns)
        ));
        assert!(matches!(
            ConnectionType::parse(&None),
            Ok(ConnectionType::Mdns)
        ));
    }

    /// The address is checked where the user can still see it: through the
    /// argument parser, the way it is reached in earnest.
    #[test]
    fn a_malformed_navigation_address_is_refused_at_startup() {
        for bad in [
            "ws:signalk.local",  // no port
            "ws:signalk.local:", // empty port
            "ws:signalk.local:not-a-port",
            "ws:signalk.local:99999", // not a u16
            "ws::3000",               // no address
            "ws:::1:3000",            // unbracketed IPv6
            "http:10.0.0.1:80",       // unknown scheme
        ] {
            assert!(
                Cli::try_parse_from(["mayara-server", "-n", bad]).is_err(),
                "'{bad}' must be refused before the server starts"
            );
        }

        for good in [
            "ws:signalk.local:3000",
            "tcp:10.0.0.1:8375",
            "wss:[::1]:3443",
            "udp:0.0.0.0:2000",
            "en0", // an interface name restricts discovery
        ] {
            assert!(
                Cli::try_parse_from(["mayara-server", "-n", good]).is_ok(),
                "'{good}' is a usable navigation address"
            );
        }
    }

    /// A malformed address is reported, not panicked on: it used to take the
    /// navigation subsystem down with it once the server was already running.
    #[test]
    fn a_malformed_navigation_address_is_an_error() {
        let no_port = ConnectionType::parse(&Some("ws:signalk.local".to_string()));
        assert!(
            no_port.is_err_and(|e| e.contains("port")),
            "must name the problem"
        );

        let bad_scheme = ConnectionType::parse(&Some("http:10.0.0.1:80".to_string()));
        assert!(
            bad_scheme.is_err_and(|e| e.contains("http") && e.contains("wss")),
            "must name what was given and what is accepted"
        );
    }

    /// Resolution prefers IPv4: the rest of mayara speaks it, and a marine
    /// network handing out both is likelier to route it.
    #[tokio::test]
    async fn resolving_a_host_prefers_ipv4() {
        let addr = resolve_target("localhost:3000")
            .await
            .expect("localhost resolves");
        assert_eq!(addr.port(), 3000);
        assert!(addr.is_ipv4(), "got {addr}");
    }

    #[tokio::test]
    async fn an_unresolvable_host_is_an_error_not_a_panic() {
        assert!(
            resolve_target("no-such-host-xyz.invalid:3000")
                .await
                .is_err()
        );
    }

    /// Own-ship nav lives in process-global atomics that the whole suite
    /// shares, so the tests that write them take this lock and restore what
    /// they touched on the way out.
    static NAV_GLOBALS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct NavGlobals(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    impl Drop for NavGlobals {
        fn drop(&mut self) {
            STATIC_NAV.store(false, Ordering::Release);
            TRUE_HEADING_AUTHORITATIVE.store(false, Ordering::Release);
            HEADING_FROM_EMULATOR.store(false, Ordering::Release);
            COG_FROM_EMULATOR.store(false, Ordering::Release);
            SOG_FROM_EMULATOR.store(false, Ordering::Release);
            PARENT_FEED.store(false, Ordering::Release);
            *LAST_OWN_NAV.lock().unwrap() = None;
            *LAST_OWN_AIS.lock().unwrap() = None;
            HEADING_MAGNETIC_OWN.store(false, Ordering::Release);
            for parents in [
                &POSITION_FROM_PARENT,
                &HEADING_FROM_PARENT,
                &HEADING_MAGNETIC_FROM_PARENT,
                &COG_FROM_PARENT,
                &SOG_FROM_PARENT,
            ] {
                parents.store(false, Ordering::Release);
            }
            set_heading_true(None, "test-reset");
            set_heading_magnetic(None, "test-reset");
            set_magnetic_variation(None);
            set_position(None, None, "test-reset");
            set_cog(None);
            set_sog(None);
        }
    }

    fn nav_globals() -> NavGlobals {
        // A test that panicked while holding the lock poisoned it; the guard
        // restores the globals either way, so the state is still usable.
        NavGlobals(NAV_GLOBALS.lock().unwrap_or_else(|e| e.into_inner()))
    }

    const STATIC_LAT: f64 = 52.0;
    const STATIC_LON: f64 = 4.0;
    const STATIC_HEADING: f64 = 2.1537;

    /// The emulator moves its own boat only while nothing else says where
    /// the vessel is; its own writes must not count as such a source.
    #[test]
    fn only_a_source_other_than_the_emulator_is_followed() {
        let _globals = nav_globals();

        set_position(Some(53.2), Some(5.3), EMULATOR_SOURCE);
        set_heading_true(Some(1.0), EMULATOR_SOURCE);
        assert_eq!(external_own_ship(), None);

        set_position(Some(53.19), Some(5.33), "signalk");
        set_heading_true(Some(5.18), "signalk");
        assert_eq!(
            external_own_ship(),
            Some((GeoPosition::new(53.19, 5.33), Some(5.18)))
        );
    }

    fn parent_nav(lat: f64, lon: f64, heading: f64) -> Value {
        serde_json::json!({
            "context": "vessels.self",
            "updates": [{"values": [
                {"path": "navigation.position", "value": {"latitude": lat, "longitude": lon}},
                {"path": "navigation.headingTrue", "value": heading},
            ]}]
        })
    }

    fn parent_ais(mmsi: u32, lat: f64, lon: f64) -> Value {
        serde_json::json!({
            "context": ais_context(mmsi),
            "updates": [{"values": [
                {"path": "navigation.position", "value": {"latitude": lat, "longitude": lon}},
            ]}]
        })
    }

    /// Only a chart plotter that started mayara may tell it where it is.
    #[test]
    fn navigation_from_a_client_is_refused_without_parent() {
        let _globals = nav_globals();

        assert_eq!(
            apply_parent_delta(&parent_nav(53.17, 5.41, 4.28)),
            ParentDelta::Refused
        );
        assert_eq!(get_position(), (None, None));
    }

    /// With nothing of its own, mayara uses what the chart plotter sends.
    #[test]
    fn the_chart_plotters_navigation_is_used_without_a_source_of_its_own() {
        let _globals = nav_globals();
        enable_parent_feed();

        assert_eq!(
            apply_parent_delta(&parent_nav(53.17, 5.41, 4.28)),
            ParentDelta::Applied
        );
        assert_eq!(get_position(), (Some(53.17), Some(5.41)));
        assert!((get_heading_true().unwrap() - 4.28).abs() < 1e-9);
    }

    /// A source mayara found itself wins over the chart plotter.
    #[test]
    fn a_source_of_its_own_wins_over_the_chart_plotter() {
        let _globals = nav_globals();
        enable_parent_feed();
        set_position(Some(53.19), Some(5.33), "signalk");

        assert_eq!(
            apply_parent_delta(&parent_nav(53.17, 5.41, 4.28)),
            ParentDelta::Deferred
        );
        assert_eq!(get_position(), (Some(53.19), Some(5.33)));
    }

    /// The chart plotter losing its fix takes the position away.
    #[test]
    fn the_chart_plotter_withdraws_a_position_it_no_longer_has() {
        let _globals = nav_globals();
        enable_parent_feed();
        apply_parent_delta(&parent_nav(53.17, 5.41, 4.28));

        apply_parent_delta(&serde_json::json!({
            "context": "vessels.self",
            "updates": [{"values": [{"path": "navigation.position", "value": null}]}]
        }));
        assert_eq!(get_position(), (None, None));
    }

    /// The chart plotter's navigation must not make mayara believe that the
    /// Signal K server it is probing gives own-ship navigation.
    #[test]
    fn the_chart_plotters_navigation_does_not_satisfy_the_signalk_probe() {
        let _globals = nav_globals();
        enable_parent_feed();
        SIGNALK_OWN_SHIP_NAV_SEEN.store(false, Ordering::SeqCst);

        apply_parent_delta(&parent_nav(53.17, 5.41, 4.28));
        assert!(!own_ship_nav_seen());
    }

    /// AIS from the chart plotter fills the store, unless mayara has AIS of
    /// its own.
    #[test]
    fn the_chart_plotters_ais_is_used_only_without_ais_of_its_own() {
        let _globals = nav_globals();
        enable_parent_feed();
        init_ais_store(tokio::sync::broadcast::channel(16).0);
        let store = get_ais_store().unwrap();
        for mmsi in [244_123_456, 244_654_321] {
            store.evict(&ais_context(mmsi));
        }

        assert_eq!(
            apply_parent_delta(&parent_ais(244_123_456, 53.18, 5.40)),
            ParentDelta::Applied
        );
        assert!(store.get_all_active().iter().any(|v| v.mmsi == "244123456"));

        update_ais_vessel(
            &ais_context(244_000_001),
            &ais_position_updates(&AisPosition {
                latitude: 53.0,
                longitude: 5.0,
                cog_true: None,
                sog_knots: None,
                heading_true: None,
            }),
        );
        assert_eq!(
            apply_parent_delta(&parent_ais(244_654_321, 53.18, 5.40)),
            ParentDelta::Deferred
        );
        assert!(store.get_all_active().iter().all(|v| v.mmsi != "244654321"));
        store.evict(&ais_context(244_000_001));
    }

    /// A Signal K server mayara found may call a source "parent": that is
    /// still a source of its own. Only what came in from the chart plotter
    /// is the chart plotter's.
    #[test]
    fn an_upstream_source_called_parent_is_still_its_own() {
        let _globals = nav_globals();
        SIGNALK_OWN_SHIP_NAV_SEEN.store(false, Ordering::SeqCst);

        apply_signalk_value(
            &serde_json::json!({"path": "navigation.position",
                                "value": {"latitude": 53.19, "longitude": 5.33}}),
            "parent",
        );
        assert!(own_ship_nav_seen());
        assert!(is_recent(&LAST_OWN_NAV));
    }

    /// A heading the chart plotter sends as magnetic heading and variation
    /// stays the chart plotter's once made true, so its next delta is used.
    #[test]
    fn a_heading_derived_from_the_chart_plotters_stays_the_chart_plotters() {
        let _globals = nav_globals();
        enable_parent_feed();
        SIGNALK_OWN_SHIP_NAV_SEEN.store(false, Ordering::SeqCst);
        let magnetic = serde_json::json!({
            "context": "vessels.self",
            "updates": [{"values": [
                {"path": "navigation.headingMagnetic", "value": 1.0},
                {"path": "navigation.magneticVariation", "value": 0.1},
            ]}]
        });

        assert_eq!(apply_parent_delta(&magnetic), ParentDelta::Applied);
        assert!((get_heading_true().unwrap() - 1.1).abs() < 1e-9);
        assert!(!own_ship_nav_seen());
        assert_eq!(apply_parent_delta(&magnetic), ParentDelta::Applied);
    }

    /// The chart plotter's true heading does not stop a source mayara finds
    /// later from giving its heading as magnetic heading and variation.
    #[test]
    fn the_chart_plotters_heading_does_not_block_a_derived_one() {
        let _globals = nav_globals();
        enable_parent_feed();
        apply_parent_delta(&parent_nav(53.17, 5.41, 4.28));
        assert!(!TRUE_HEADING_AUTHORITATIVE.load(Ordering::Acquire));

        set_heading_magnetic(Some(1.0), "signalk");
        set_magnetic_variation(Some(0.1));
        assert!((get_heading_true().unwrap() - 1.1).abs() < 1e-9);
    }

    /// A new variation does not make an old magnetic heading fresh again,
    /// so the chart plotter is not kept out by a heading that stopped.
    #[test]
    fn a_new_variation_does_not_freshen_an_old_heading() {
        let _globals = nav_globals();
        let long_ago = std::time::Instant::now()
            .checked_sub(Duration::from_secs(NAV_STALE_AFTER_SECS + 1))
            .unwrap();
        set_heading_magnetic_seen(Some(1.0), "signalk", long_ago);
        set_magnetic_variation(Some(0.1));
        assert!(!is_recent(&LAST_OWN_NAV));
    }

    /// A vessel the AIS store cannot take (no MMSI) is not AIS of mayara's
    /// own, and does not keep the chart plotter's AIS out.
    #[test]
    fn a_vessel_without_an_mmsi_is_not_ais_of_its_own() {
        let _globals = nav_globals();
        init_ais_store(tokio::sync::broadcast::channel(16).0);

        update_ais_vessel(
            "vessels.urn:mrn:signalk:uuid:c0d79334-4e25-4245-8892-54e8ccc8021d",
            &serde_json::json!([{"values": [{"path": "navigation.position",
                "value": {"latitude": 53.0, "longitude": 5.0}}]}]),
        );
        assert!(!is_recent(&LAST_OWN_AIS));
    }

    /// An upstream going away does not take the chart plotter's navigation,
    /// which is what is in use, with it.
    #[test]
    fn an_upstream_going_away_leaves_the_chart_plotters_navigation() {
        let _globals = nav_globals();
        enable_parent_feed();
        apply_parent_delta(&parent_nav(53.17, 5.41, 4.28));

        clear_own_ship_nav();
        assert_eq!(get_position(), (Some(53.17), Some(5.41)));
    }

    /// An upstream that goes away takes back what it wrote, even while the
    /// chart plotter keeps sending what it has: here the upstream's heading
    /// goes, the chart plotter's position stays.
    #[test]
    fn an_upstream_going_away_takes_its_own_heading_with_it() {
        let _globals = nav_globals();
        enable_parent_feed();
        let long_ago = std::time::Instant::now()
            .checked_sub(Duration::from_secs(NAV_STALE_AFTER_SECS + 1))
            .unwrap();
        set_heading_true_seen(Some(1.0), "signalk", long_ago);
        *LAST_OWN_NAV.lock().unwrap() = Some(long_ago);
        let position_only = serde_json::json!({"updates": [{"values": [
            {"path": "navigation.position", "value": {"latitude": 53.17, "longitude": 5.41}}]}]});
        assert_eq!(apply_parent_delta(&position_only), ParentDelta::Applied);

        clear_own_ship_nav();
        assert_eq!(get_heading_true(), None);
        assert_eq!(get_position(), (Some(53.17), Some(5.41)));
    }

    /// A GPS on NMEA 0183 that goes quiet withdraws its own fix, not the
    /// chart plotter's position that took over from it.
    #[test]
    fn a_quiet_gps_leaves_the_chart_plotters_position() {
        let _globals = nav_globals();
        enable_parent_feed();
        apply_parent_delta(&parent_nav(53.17, 5.41, 4.28));

        set_position(None, None, "nmea0183");
        set_heading_true(None, "nmea0183");
        set_cog(None);
        assert_eq!(get_position(), (Some(53.17), Some(5.41)));
        assert_eq!(get_heading_true(), Some(4.28));
    }

    /// A magnetic heading that stopped coming in does not replace the chart
    /// plotter's heading when a new variation arrives.
    #[test]
    fn an_old_magnetic_heading_does_not_replace_the_chart_plotters() {
        let _globals = nav_globals();
        enable_parent_feed();
        let long_ago = std::time::Instant::now()
            .checked_sub(Duration::from_secs(NAV_STALE_AFTER_SECS + 1))
            .unwrap();
        set_heading_magnetic_seen(Some(1.0), "signalk", long_ago);
        apply_parent_delta(&parent_nav(53.17, 5.41, 4.28));

        set_magnetic_variation(Some(0.1));
        assert_eq!(get_heading_true(), Some(4.28));

        // A magnetic heading that comes in now does take over.
        set_heading_magnetic(Some(1.0), "signalk");
        assert!((get_heading_true().unwrap() - 1.1).abs() < 1e-9);
    }

    /// A heading recomputed from an old magnetic heading does not make a
    /// newer position of mayara's own look old.
    #[test]
    fn an_old_heading_does_not_age_a_new_position() {
        let _globals = nav_globals();
        let long_ago = std::time::Instant::now()
            .checked_sub(Duration::from_secs(NAV_STALE_AFTER_SECS + 1))
            .unwrap();
        set_heading_magnetic_seen(Some(1.0), "signalk", long_ago);
        set_position(Some(53.19), Some(5.33), "signalk");
        set_magnetic_variation(Some(0.1));
        assert!(is_recent(&LAST_OWN_NAV));
    }

    /// Once the followed source disconnects, the emulator moves its boat
    /// again straight away, from where the source left it.
    #[test]
    fn a_disconnected_source_is_no_longer_followed() {
        let _globals = nav_globals();
        set_position(Some(53.19), Some(5.33), "signalk");

        clear_own_ship_nav();
        set_position(Some(53.19), Some(5.33), EMULATOR_SOURCE);

        assert_eq!(external_own_ship(), None);
    }

    /// The emulator writing the shared position after the followed source
    /// withdrew its own must not count as that source.
    #[test]
    fn a_withdrawn_position_is_no_longer_followed() {
        let _globals = nav_globals();
        set_position(Some(53.19), Some(5.33), "signalk");

        set_position(None, None, "signalk");
        set_position(Some(53.2), Some(5.3), EMULATOR_SOURCE);

        assert_eq!(external_own_ship(), None);
    }

    /// The emulator writes the shared values while it sails its own boat;
    /// the followed source's own report is what it follows.
    #[test]
    fn the_followed_fix_is_the_sources_not_the_emulators() {
        let _globals = nav_globals();
        set_position(Some(53.19), Some(5.33), "signalk");
        set_heading_true(Some(5.18), "signalk");

        set_position(Some(53.2), Some(5.3), EMULATOR_SOURCE);
        set_heading_true(Some(1.0), EMULATOR_SOURCE);

        assert_eq!(
            external_own_ship(),
            Some((GeoPosition::new(53.19, 5.33), Some(5.18)))
        );
    }

    /// A source that falls silent is followed for 10 s, then no longer.
    #[test]
    fn a_silent_source_is_followed_until_it_goes_stale() {
        let _globals = nav_globals();
        let start = std::time::Instant::now();
        set_position(Some(53.19), Some(5.33), "signalk");
        let after = |secs| start + std::time::Duration::from_secs(secs);

        assert!(external_own_ship_at(after(NAV_STALE_AFTER_SECS - 1)).is_some());
        assert_eq!(external_own_ship_at(after(NAV_STALE_AFTER_SECS + 1)), None);
    }

    /// A followed source's course is turned into [0, 2π) like the shared COG,
    /// so a negative course does not read as north.
    #[test]
    fn a_followed_course_is_normalized() {
        use std::f64::consts::TAU;
        let _globals = nav_globals();
        set_position(Some(53.19), Some(5.33), "signalk");

        for (cog, expected) in [(TAU, 0.0), (-0.5, TAU - 0.5)] {
            set_cog(Some(cog));
            let (_, direction) = external_own_ship().expect("followed");
            let direction = direction.expect("course");
            assert!((0.0..TAU).contains(&direction), "{cog} -> {direction}");
            assert!((direction - expected).abs() < 1e-9, "{cog} -> {direction}");
        }
    }

    /// A source whose heading and course have stopped while its positions
    /// still come is followed without them.
    #[test]
    fn a_stale_heading_or_course_is_not_followed() {
        let _globals = nav_globals();
        let start = std::time::Instant::now();
        let after = |secs| start + std::time::Duration::from_secs(secs);
        update_external_nav(|nav| {
            nav.heading_true = Some((1.0, start));
            nav.cog = Some((2.0, after(5)));
            nav.position = Some((53.19, 5.33, after(NAV_STALE_AFTER_SECS + 2)));
        });

        let heading = |secs| external_own_ship_at(after(secs)).and_then(|(_, h)| h);
        assert_eq!(
            heading(NAV_STALE_AFTER_SECS + 2),
            Some(2.0),
            "course once heading is stale"
        );
        assert_eq!(
            heading(NAV_STALE_AFTER_SECS + 6),
            None,
            "neither once both are stale"
        );
    }

    /// Course and speed each stop counting once they stop coming in, while
    /// the position may still come.
    #[test]
    fn a_stale_course_or_speed_is_not_reported() {
        let _globals = nav_globals();
        let start = std::time::Instant::now();
        let after = |secs| start + std::time::Duration::from_secs(secs);
        update_external_nav(|nav| {
            nav.cog = Some((2.0, start));
            nav.sog = Some((3.0, after(5)));
        });

        assert_eq!(external_course_and_speed_at(start), (Some(2.0), Some(3.0)));
        assert_eq!(
            external_course_and_speed_at(after(NAV_STALE_AFTER_SECS)),
            (None, Some(3.0)),
            "speed once course is stale"
        );
        assert_eq!(
            external_course_and_speed_at(after(NAV_STALE_AFTER_SECS + 5)),
            (None, None),
            "neither once both are stale"
        );
    }

    /// On takeover the emulator takes back its own heading and course, and
    /// only those: values the source sent stay.
    #[test]
    fn taking_over_withdraws_only_what_the_emulator_wrote() {
        let _globals = nav_globals();
        set_heading_true(Some(1.0), EMULATOR_SOURCE);
        set_emulator_course(1.0, 2.0);

        withdraw_emulator_nav();
        assert_eq!(get_heading_true(), None);
        assert_eq!(get_cog(), None);
        assert_eq!(get_sog(), None);

        set_heading_true(Some(1.0), EMULATOR_SOURCE);
        set_emulator_course(1.0, 2.0);
        set_heading_true(Some(5.18), "signalk");
        set_cog(Some(2.0));
        set_sog(Some(3.0));

        withdraw_emulator_nav();
        assert_eq!(get_heading_true(), Some(5.18));
        assert_eq!(get_cog(), Some(2.0));
        assert_eq!(get_sog(), Some(3.0));
    }

    /// A source that sends only COG, or only SOG, takes over just that value:
    /// the other one the emulator wrote is still withdrawn.
    #[test]
    fn cog_and_sog_are_taken_over_one_at_a_time() {
        let _globals = nav_globals();
        set_emulator_course(1.0, 2.0);
        set_cog(Some(2.5));
        withdraw_emulator_nav();
        assert_eq!(get_cog(), Some(2.5));
        assert_eq!(get_sog(), None);

        set_cog(None);
        set_emulator_course(1.0, 2.0);
        set_sog(Some(3.0));
        withdraw_emulator_nav();
        assert_eq!(get_cog(), None);
        assert_eq!(get_sog(), Some(3.0));
    }

    /// A followed source that sends only magnetic heading and variation still
    /// gets its true heading derived after the emulator steered by its own.
    #[test]
    fn the_emulators_heading_does_not_block_a_derived_one() {
        let _globals = nav_globals();
        set_heading_true(Some(1.0), EMULATOR_SOURCE);

        set_magnetic_variation(Some(0.03));
        set_heading_magnetic(Some(1.5), "signalk");

        let derived = get_heading_true().expect("derived from magnetic");
        assert!((derived - 1.53).abs() < 1e-9, "{derived}");
    }

    /// A source that sends a position but no heading still steers the
    /// emulator, by its course over ground.
    #[test]
    fn a_followed_source_without_heading_gives_its_course() {
        let _globals = nav_globals();

        set_position(Some(53.19), Some(5.33), "nmea0183");
        set_cog(Some(2.0));

        assert_eq!(
            external_own_ship(),
            Some((GeoPosition::new(53.19, 5.33), Some(2.0)))
        );
    }

    /// The whole point of `--static-position`: an upstream that disagrees is
    /// wrong, and a fixed installation stays where it was put.
    #[test]
    fn a_static_position_outranks_every_other_source() {
        let _globals = nav_globals();
        set_static_nav(STATIC_LAT, STATIC_LON, STATIC_HEADING);

        set_position(Some(32.95), Some(129.10), "signalk");
        set_heading_true(Some(5.49), "signalk");
        set_heading_magnetic(Some(1.54), "signalk");
        set_cog(Some(1.0));
        set_sog(Some(5.0));

        assert_eq!(
            get_radar_position(),
            Some(GeoPosition::new(STATIC_LAT, STATIC_LON))
        );
        assert_eq!(get_heading_true(), Some(STATIC_HEADING));
        assert_eq!(get_heading_magnetic(), None, "no vessel's magnetic heading");
        assert_eq!(get_cog(), Some(STATIC_HEADING));
        assert_eq!(get_sog(), Some(0.0));
    }

    /// A fixed installation reports its course and a speed of zero to
    /// whoever reads course and speed from the external sources.
    #[test]
    fn a_static_position_reports_its_course_and_no_speed() {
        let _globals = nav_globals();
        set_static_nav(STATIC_LAT, STATIC_LON, STATIC_HEADING);

        assert_eq!(
            external_course_and_speed(),
            (Some(STATIC_HEADING), Some(0.0))
        );
    }

    /// Positions that keep coming in must not keep an old heading alive.
    #[test]
    fn a_true_heading_ages_on_its_own() {
        let _globals = nav_globals();
        let now = std::time::Instant::now();
        let stale = now
            .checked_sub(Duration::from_secs(NAV_STALE_AFTER_SECS))
            .expect("the machine has been up for longer than this");
        set_heading_true(Some(1.5), "signalk");
        assert_eq!(external_heading_true(), Some(1.5));

        set_heading_true_seen(Some(1.5), "signalk", stale);
        set_position(Some(32.95), Some(129.10), "signalk");
        assert_eq!(external_heading_true_at(now), None);
    }

    /// A source that comes back with its variation first must not bring
    /// back the heading of before it went away.
    #[test]
    fn a_disconnected_source_takes_its_magnetic_heading_along() {
        let _globals = nav_globals();
        set_heading_magnetic(Some(1.0), "signalk");
        set_magnetic_variation(Some(0.5));
        assert_eq!(external_heading_true(), Some(1.5));

        clear_own_ship_nav();
        set_magnetic_variation(Some(0.5));

        assert_eq!(external_heading_true(), None);
    }

    /// A variation that keeps coming in must not keep alive the heading
    /// derived from a magnetic heading that stopped.
    #[test]
    fn a_derived_heading_is_as_old_as_its_magnetic_heading() {
        let _globals = nav_globals();
        let now = std::time::Instant::now();
        let stale = now
            .checked_sub(Duration::from_secs(NAV_STALE_AFTER_SECS))
            .expect("the machine has been up for longer than this");

        set_heading_magnetic_seen(Some(1.0), "signalk", stale);
        set_magnetic_variation(Some(0.5));
        assert_eq!(external_heading_true_at(now), None);

        set_heading_magnetic_seen(Some(1.0), "signalk", now);
        assert_eq!(external_heading_true_at(now), Some(1.5));
    }

    /// An upstream dropping clears own-ship nav so a stale position stops
    /// being shown. A fixed position did not come from that peer and must
    /// survive it -- losing it leaves the radar with nothing at all.
    #[test]
    fn a_dropped_upstream_leaves_a_static_position_alone() {
        let _globals = nav_globals();
        set_static_nav(STATIC_LAT, STATIC_LON, STATIC_HEADING);

        clear_own_ship_nav();

        assert_eq!(
            get_radar_position(),
            Some(GeoPosition::new(STATIC_LAT, STATIC_LON))
        );
        assert_eq!(get_heading_true(), Some(STATIC_HEADING));
        assert!(
            own_ship_nav_age_secs().is_some(),
            "a fixed installation never has 'no navigation data'"
        );
    }

    /// Without the flag nothing is guarded: the upstream writes, and its
    /// disconnect still clears what it wrote.
    #[test]
    fn without_a_static_position_the_upstream_writes_and_clears() {
        let _globals = nav_globals();

        set_position(Some(32.95), Some(129.10), "signalk");
        set_heading_true(Some(5.49), "signalk");
        assert_eq!(get_radar_position(), Some(GeoPosition::new(32.95, 129.10)));

        clear_own_ship_nav();

        assert_eq!(get_radar_position(), None);
        assert_eq!(get_heading_true(), None);
    }

    /// A fixed position never changes, so the change-gated broadcasts in the
    /// setters would announce it once and never again, and a client
    /// connecting later would never learn where the radar is.
    #[test]
    fn refreshing_a_static_position_republishes_it_unchanged() {
        let _globals = nav_globals();
        let (tx, _) = tokio::sync::broadcast::channel(16);
        let mut rx = NAV_BROADCAST_TX.get_or_init(|| tx).subscribe();

        set_static_nav(STATIC_LAT, STATIC_LON, STATIC_HEADING);
        while rx.try_recv().is_ok() {} // the seeding's own announcements

        refresh_static_nav(STATIC_LAT, STATIC_LON, STATIC_HEADING);

        let published: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|d| serde_json::to_string(&d).unwrap())
            .collect();
        assert!(
            published.iter().any(|d| d.contains("navigation.position")),
            "a late joiner has to be told the position: {published:?}"
        );
        assert!(
            published
                .iter()
                .any(|d| d.contains("navigation.headingTrue")),
            "and the heading: {published:?}"
        );
    }

    /// The emulator's course goes out as it is stored, in [0, 2π), so a
    /// client gets the same number on change as on the tick.
    #[test]
    fn the_emulator_course_is_broadcast_as_stored() {
        let _globals = nav_globals();
        let (tx, _) = tokio::sync::broadcast::channel(16);
        let mut rx = NAV_BROADCAST_TX.get_or_init(|| tx).subscribe();
        while rx.try_recv().is_ok() {}

        set_emulator_course(-std::f64::consts::FRAC_PI_2, 1.0);

        let stored = get_cog().unwrap();
        let published: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|d| serde_json::to_string(&d).unwrap())
            .collect();
        assert!(
            published
                .iter()
                .any(|d| d.contains("courseOverGroundTrue") && d.contains(&stored.to_string())),
            "{stored} not in {published:?}"
        );
    }

    /// A fixed installation knows where it is. Once `--static-position` has
    /// seeded own-ship nav, an upstream that disagrees is wrong and must not
    /// move the vessel.
    #[test]
    fn a_static_position_refuses_upstream_navigation() {
        assert!(static_nav_refuses(true, "signalk"));
        assert!(static_nav_refuses(true, "nmea0183"));
        assert!(static_nav_refuses(true, DERIVED_SOURCE));
    }

    /// The seeding, and the periodic re-assert that keeps it fresh, write
    /// under the static source and have to be let through.
    #[test]
    fn a_static_position_accepts_its_own_writes() {
        assert!(!static_nav_refuses(true, STATIC_SOURCE));
    }

    /// An upstream dropping clears own-ship nav so the GUI stops showing a
    /// frozen value. A fixed position is not that: it came from the command
    /// line, not from the peer that went away, so the clear must not take it.
    #[test]
    fn a_dropped_upstream_cannot_clear_a_static_position() {
        assert!(static_nav_refuses(true, "disconnect"));
    }

    /// Without `--static-position` nothing is refused; every source writes as
    /// it always did.
    #[test]
    fn without_a_static_position_every_source_writes() {
        assert!(!static_nav_refuses(false, "signalk"));
        assert!(!static_nav_refuses(false, "disconnect"));
        assert!(!static_nav_refuses(false, STATIC_SOURCE));
    }

    // ----- nav freshness / staleness (revoked-token / dropped upstream) -----

    // These exercise process-global nav state. nav_status reads shared atomics
    // that other tests also write, so assertions are kept to facts that hold
    // regardless of parallel writers (freshness is monotonic right after a set;
    // a clear drops the freshness clock) rather than global absence.

    #[test]
    fn marking_nav_fresh_makes_it_live() {
        // Receiving own-ship nav stamps the freshness clock: age is small and
        // nav_live is true. Takes the nav lock because a concurrent test
        // holding a static position would refuse this write.
        let _globals = nav_globals();
        set_heading_true(Some(1.0), "test");
        let age = own_ship_nav_age_secs();
        assert!(
            age.is_some_and(|a| a < NAV_STALE_AFTER_SECS),
            "age should be fresh right after a set, got {age:?}"
        );
        assert!(
            nav_status(&cli(&["-n", "ws:127.0.0.1:80"])).nav_live,
            "nav should be live right after an update"
        );
    }

    #[test]
    fn nav_status_includes_freshness_fields() {
        // The /signalk contract: nav_age_seconds + nav_live are always present.
        // nav_live must be false whenever age is unknown or beyond the cutoff.
        let s = nav_status(&cli(&["-n", "tcp:127.0.0.1:8375"]));
        match s.nav_age_seconds {
            None => assert!(!s.nav_live, "no age must mean not live"),
            Some(age) => assert_eq!(s.nav_live, age < NAV_STALE_AFTER_SECS),
        }
    }

    // ----- reconnect backoff (issue #274 companion to PR #284) -----

    #[test]
    fn reconnect_backoff_first_failure_is_free() {
        // The very first attempt after startup or after a clean reconnect
        // should not wait — we have no evidence yet that the upstream is
        // broken. Backoff only grows on consecutive failures.
        assert_eq!(reconnect_backoff_for(0), Duration::ZERO);
    }

    #[test]
    fn reconnect_backoff_doubles_until_cap() {
        assert_eq!(reconnect_backoff_for(1), Duration::from_secs(2));
        assert_eq!(reconnect_backoff_for(2), Duration::from_secs(4));
        assert_eq!(reconnect_backoff_for(3), Duration::from_secs(8));
        assert_eq!(reconnect_backoff_for(4), Duration::from_secs(16));
        assert_eq!(reconnect_backoff_for(5), Duration::from_secs(32));
        // 64 would exceed the 60 s cap; we land on the cap.
        assert_eq!(reconnect_backoff_for(6), Duration::from_secs(60));
    }

    #[test]
    fn reconnect_backoff_caps_at_one_minute() {
        // Pathological consecutive failures (boat stuck offline for hours)
        // settle at the cap rather than overflowing or busy-shifting.
        assert_eq!(reconnect_backoff_for(100), RECONNECT_BACKOFF_MAX);
        assert_eq!(reconnect_backoff_for(u32::MAX), RECONNECT_BACKOFF_MAX);
    }

    #[test]
    fn probe_timeout_first_is_5_seconds() {
        // Healthy Signal K servers deliver own-ship nav within seconds of
        // a vessel.self subscription, so a fresh probe stays at the
        // original 5 s window — fast diagnosis for the operator.
        assert_eq!(probe_timeout_for(0), OWN_SHIP_NAV_PROBE_TIMEOUT);
    }

    #[test]
    fn probe_timeout_grows_to_cap() {
        assert_eq!(probe_timeout_for(1), Duration::from_secs(10));
        assert_eq!(probe_timeout_for(2), Duration::from_secs(20));
        assert_eq!(probe_timeout_for(3), Duration::from_secs(40));
        // 5 * 2^4 = 80 would exceed the 60 s cap.
        assert_eq!(probe_timeout_for(4), Duration::from_secs(60));
        assert_eq!(probe_timeout_for(u32::MAX), OWN_SHIP_NAV_PROBE_TIMEOUT_MAX);
    }

    #[test]
    fn next_consecutive_resets_on_own_ship_nav() {
        // The moment any peer delivers own-ship navigation, we reset
        // immediately so a subsequent transient failure starts fresh
        // rather than inheriting a long-baked backoff. This is what
        // makes a boat that just got GPS responsive within seconds.
        assert_eq!(next_consecutive(0, true), 0);
        assert_eq!(next_consecutive(5, true), 0);
        assert_eq!(next_consecutive(u32::MAX, true), 0);
    }

    #[test]
    fn next_consecutive_increments_on_no_nav() {
        assert_eq!(next_consecutive(0, false), 1);
        assert_eq!(next_consecutive(1, false), 2);
        assert_eq!(next_consecutive(5, false), 6);
    }

    #[test]
    fn next_consecutive_saturates_at_u32_max() {
        // A boat that never gets GPS will eventually run the counter
        // past whatever shift cap we have; saturating add keeps us out
        // of overflow undefined behaviour without affecting the
        // already-capped backoff or probe timeout.
        assert_eq!(next_consecutive(u32::MAX, false), u32::MAX);
        assert_eq!(next_consecutive(u32::MAX - 1, false), u32::MAX);
    }

    // ----- magnetic -> true heading derivation -----

    use std::f64::consts::TAU;

    #[test]
    fn derive_true_adds_magnetic_and_variation() {
        // Signal K convention: true = magnetic + variation (radians).
        let t = derive_true_heading(Some(1.0), Some(0.1)).unwrap();
        assert!((t - 1.1).abs() < 1e-9);
    }

    #[test]
    fn derive_true_wraps_modulo_tau() {
        // Magnetic near a full turn plus easterly variation wraps into [0, TAU).
        let t = derive_true_heading(Some(TAU - 0.05), Some(0.2)).unwrap();
        assert!((0.0..TAU).contains(&t));
        assert!((t - 0.15).abs() < 1e-9);
    }

    #[test]
    fn derive_true_westerly_variation_reduces_true() {
        // Westerly variation is negative, so true < magnetic.
        let t = derive_true_heading(Some(1.0), Some(-0.2)).unwrap();
        assert!((t - 0.8).abs() < 1e-9);
    }

    #[test]
    fn derive_true_requires_variation() {
        // Magnetic alone is not enough — without variation there is no usable
        // true heading for plotting.
        assert_eq!(derive_true_heading(Some(1.0), None), None);
    }

    #[test]
    fn derive_true_requires_magnetic() {
        assert_eq!(derive_true_heading(None, Some(0.1)), None);
    }

    #[test]
    fn should_derive_blocks_when_true_is_authoritative() {
        // A real true-heading source must win over derived values.
        assert!(!should_derive(true));
        assert!(should_derive(false));
    }

    // ----- AIS subscription -----

    #[test]
    fn all_vessels_subscription_requests_only_paths_the_ais_store_reads() {
        let subscription: Value = serde_json::from_str(SUBSCRIBE_ALL.trim()).unwrap();
        assert_eq!(subscription["context"], "vessels.*");

        let (tx, _rx) = tokio::sync::broadcast::channel(16);
        let store = AisVesselStore::new(tx);
        for (i, row) in subscription["subscribe"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            let path = row["path"].as_str().unwrap();
            assert!(!path.contains('*'), "wildcard path {path:?}");
            let value = match path {
                "" => serde_json::json!({"name": "TEST VESSEL"}),
                "navigation.position" => {
                    serde_json::json!({"latitude": 52.3676, "longitude": 4.9041})
                }
                "design.length" => serde_json::json!({"overall": 25.0}),
                _ => serde_json::json!(1.5),
            };
            // A fresh vessel per path, so a change can only come from this path.
            let context = format!("vessels.urn:mrn:imo:mmsi:{}", 100_000_000 + i);
            let updates = serde_json::json!([{"values": [{"path": path, "value": value}]}]);
            assert!(
                store.update(&context, &updates),
                "AIS store ignores {path:?}"
            );
        }
    }

    /// Paths a Signal K server keeps for an AIS vessel, as its NMEA 0183 and
    /// NMEA 2000 AIS converters write them.
    const AIS_VESSEL_PATHS: &[&str] = &[
        "",
        "name",
        "mmsi",
        "communication.callsignVhf",
        "registrations.imo",
        "navigation.position",
        "navigation.headingTrue",
        "navigation.headingMagnetic",
        "navigation.courseOverGroundTrue",
        "navigation.courseOverGroundMagnetic",
        "navigation.speedOverGround",
        "navigation.rateOfTurn",
        "navigation.state",
        "navigation.specialManeuver",
        "navigation.destination.commonName",
        "navigation.destination.eta",
        "design.length",
        "design.beam",
        "design.draft",
        "design.airHeight",
        "design.aisShipType",
        "sensors.ais.class",
        "sensors.ais.fromBow",
        "sensors.ais.fromCenter",
    ];

    #[test]
    fn every_path_the_ais_store_reads_is_subscribed() {
        let subscribed = subscribed_paths(SUBSCRIBE_ALL);
        // Whatever shape a path's value has, one of these carries it.
        let values = [
            serde_json::json!(1.5),
            serde_json::json!("TEST"),
            serde_json::json!({"latitude": 52.3676, "longitude": 4.9041}),
            serde_json::json!({"name": "TEST VESSEL", "overall": 25.0, "value": 1.5}),
        ];

        let (tx, _rx) = tokio::sync::broadcast::channel(16);
        let store = AisVesselStore::new(tx);
        let mut mmsi = 200_000_000;
        for path in AIS_VESSEL_PATHS {
            for value in &values {
                // A fresh vessel per try, so a change can only come from this path.
                mmsi += 1;
                let context = format!("vessels.urn:mrn:imo:mmsi:{mmsi}");
                let updates = serde_json::json!([{"values": [{"path": path, "value": value}]}]);
                if store.update(&context, &updates) {
                    assert!(
                        subscribed.contains(*path),
                        "AIS store reads {path:?}, but it is not subscribed"
                    );
                }
            }
        }
    }

    fn subscribed_paths(subscription: &str) -> std::collections::BTreeSet<String> {
        let subscription: Value = serde_json::from_str(subscription.trim()).unwrap();
        subscription["subscribe"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["path"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn single_vessels_subscription_covers_own_ship_and_ais_paths() {
        let vessels: Value = serde_json::from_str(SUBSCRIBE_VESSELS.trim()).unwrap();
        assert_eq!(vessels["context"], "vessels.*");

        let mut expected = subscribed_paths(SUBSCRIBE_SELF);
        expected.extend(subscribed_paths(SUBSCRIBE_ALL));
        assert_eq!(subscribed_paths(SUBSCRIBE_VESSELS), expected);
    }

    #[test]
    fn hello_names_our_vessel() {
        let hello = r#"{"name":"signalk-server","version":"2.30.0","self":"vessels.urn:mrn:signalk:uuid:cf584f10-5686-4836-90cc-571bb95ed70c","roles":["master","main"]}"#;
        assert_eq!(
            hello_self_context(hello).as_deref(),
            Some("vessels.urn:mrn:signalk:uuid:cf584f10-5686-4836-90cc-571bb95ed70c")
        );
    }

    #[test]
    fn hello_without_a_vessel_context_names_none() {
        assert_eq!(hello_self_context(r#"{"name":"signalk-server"}"#), None);
        assert_eq!(
            hello_self_context(r#"{"name":"signalk-server","self":"urn:mrn:signalk:uuid:x"}"#),
            None
        );
        assert_eq!(
            hello_self_context(r#"{"name":"mayara","self":"vessels.self"}"#),
            None
        );
    }
}
