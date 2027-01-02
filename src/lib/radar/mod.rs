use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use enum_primitive_derive::Primitive;
use portable_atomic::AtomicU64;
use protobuf::Message;
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::{max, min};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Display, Write},
    net::{Ipv4Addr, SocketAddrV4},
    sync::{
        Arc, LazyLock, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc};
use tokio_graceful_shutdown::{NestedSubsystem, SubsystemBuilder, SubsystemHandle};
use utoipa::ToSchema;

pub mod cpa;
pub mod exclusion;
pub mod fixed_echoes;
pub mod range;
pub(crate) mod resample;
pub mod settings;
pub mod spoke;
pub mod target;
pub mod trail;
#[cfg(test)]
pub(crate) mod ui_strings;
pub(crate) mod units;

use crate::brand::CommandSender;
use crate::config::{Consent, KnownRadar, Persistence, SettingsStorage};
use crate::protos::RadarMessage::RadarMessage;
use crate::protos::RadarMessage::radar_message::Spoke;
use crate::radar::fixed_echoes::{FixedEchoes, HeldSpots};
use crate::radar::resample::{Grid, Picture, SpokeResampler};
use crate::radar::settings::{
    ControlDestination, ControlError, ControlId, ControlUpdate, ControlValue, SharedControls,
};
use crate::radar::spoke::{GenericSpoke, to_protobuf_spoke};
use crate::radar::target::{
    BlobDetector, BlobMessage, MissingInputs, SpokeContext, TrackerCommand, TrackerInput,
    has_true_heading,
};
use crate::radar::trail::TrailBuffer;
use crate::stream::{ActiveSubscriptions, SignalKDelta};
use crate::{Brand, Cli, EmulateBrand, TargetMode};
use range::Ranges;

/// 1 nautical mile in metres, integer.
pub const NM: i32 = 1852;
/// 1 nautical mile in metres, floating point.
pub const NM_F64: f64 = 1852.;

/// `FRAC_NM_n` = 1 nm / n in metres, mirroring `std::f64::consts::FRAC_PI_n`.
/// Defined for the powers-of-two denominators that show up in radar range
/// tables; awkward fractions (3/4 nm, 1.5 nm, …) are written inline as
/// `NM * 3 / 4` / `NM * 3 / 2`.
pub const FRAC_NM_2: i32 = NM / 2;
pub const FRAC_NM_4: i32 = NM / 4;
pub const FRAC_NM_8: i32 = NM / 8;
pub const FRAC_NM_16: i32 = NM / 16;
pub const FRAC_NM_32: i32 = NM / 32;

/// 1 statute mile in metres.
pub(crate) const STATUTE_MILE_F64: f64 = 1609.344;
/// 1 kiloyard in metres.
pub(crate) const KILOYARD_F64: f64 = 914.4;

/// Knots ↔ m/s, derived from `NM_F64`. Placed here (alongside the NM
/// constants) rather than scattered as `1852.0 / 3600.0` literals.
pub const KN_TO_MS: f64 = NM_F64 / 3600.;
pub const MS_TO_KN: f64 = 3600. / NM_F64;

// A "native to radar" bearing, usually [0..2048] or [0..4096] or [0..8192]
pub type SpokeBearing = u16;

/// Angular slop, in radians, within which two zone angles are the same
/// bearing. Matches `ppi.js`, so the ring the operator sees drawn and the
/// zone the detector applies are decided by the same test.
pub(crate) const ZONE_ANGLE_EPSILON: f64 = 0.001;

/// Whether a zone running from `start_angle` to `end_angle` (radians)
/// covers every bearing.
///
/// Ends that coincide mean the whole circle, not a zero-width sliver: a
/// zone left at its default `0 -> 0` is drawn as a complete ring, and it is
/// the only way to ask for a distance band at every bearing. A full
/// `0 -> 2pi` sweep says the same thing the other way round.
///
/// This is decided on the angles rather than on the spokes they convert
/// to, because a sector narrower than one spoke collapses to a single
/// spoke index — and a deliberately narrow sector must stay narrow rather
/// than silently becoming a ring.
///
/// A sweep that stops just short of complete is left as the sector it is,
/// so the detector keeps agreeing with the arc the GUI draws. Quantising
/// it to spokes already covers all but at most the final spoke, which is
/// the gap the operator asked for.
pub(crate) fn zone_is_full_circle(start_angle: f64, end_angle: f64) -> bool {
    let span = (end_angle - start_angle).abs();
    !(ZONE_ANGLE_EPSILON..std::f64::consts::TAU).contains(&span)
}

/// Whether `spoke` falls inside the arc running clockwise from `start` to
/// `end`, both in spokes. A zone covering every bearing is recognised by
/// [`zone_is_full_circle`] before it reaches here.
pub(crate) fn spoke_in_arc(spoke: SpokeBearing, start: SpokeBearing, end: SpokeBearing) -> bool {
    if start <= end {
        spoke >= start && spoke <= end
    } else {
        // The arc spans 0.
        spoke >= start || spoke <= end
    }
}

pub const BYTE_LOOKUP_LENGTH: usize = (u8::MAX as usize) + 1;

#[derive(Error, Debug)]
pub enum RadarError {
    #[error("I/O operation failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("Axum operation failed")]
    Axum(#[from] axum::Error),
    #[error("Cannot encode radar command: {0}")]
    Encode(#[from] deku::DekuError),
    #[error("Interface '{0}' is not available")]
    InterfaceNotFound(String),
    #[error("Interface '{0}' has no valid IPv4 address")]
    InterfaceNoV4(String),
    #[error("Cannot detect Ethernet devices")]
    EnumerationFailed,
    #[error("{0}")]
    Config(String),
    #[error("Timeout")]
    Timeout,
    #[error("Shutdown")]
    Shutdown,
    #[error(
        "Radar at {0} cannot be reached from {1}: it is on a different subnet, so controls are unavailable. \
         Give this host an address on the radar's subnet."
    )]
    CannotReachRadar(std::net::Ipv4Addr, std::net::Ipv4Addr),
    #[error("No such control '{0}'")]
    InvalidControlId(String),
    #[error("{0}")]
    ControlError(#[from] ControlError),
    #[error("Cannot derive control from path '{0}'")]
    CannotParseControlId(String),
    #[error("Cannot set value for control '{0}'")]
    CannotSetControlId(ControlId),
    #[error("Cannot control '{0}' to value {1}")]
    CannotSetControlIdValue(ControlId, Value),
    #[error("Missing value for control '{0}'")]
    MissingValue(ControlId),
    #[error("Control '{0}' value '{1}' must be a valid number")]
    NotNumeric(ControlId, Value),
    #[error("No such radar with id '{0}'")]
    NoSuchRadar(String),
    #[error("Cannot parse JSON '{0}'")]
    ParseJson(String),
    #[error("Cannot parse NMEA0183 '{0}'")]
    ParseNmea0183(String),
    #[error("Signal K error: {0}")]
    SignalK(String),
    #[error("IP address changed")]
    IPAddressChanged,
    #[error("Cannot login to radar")]
    LoginFailed,
    #[error("Invalid port number")]
    InvalidPort,
    #[error("The radar is still warming up")]
    WarmingUp,
    #[error("Not connected")]
    NotConnected,
    #[cfg(windows)]
    #[error("OS error: {0}")]
    OSError(String),
}

// Tell axum how to convert `RadarError` into a response.
impl IntoResponse for RadarError {
    fn into_response(self) -> Response {
        let status = match &self {
            RadarError::NoSuchRadar(_) => StatusCode::NOT_FOUND,
            RadarError::InvalidControlId(_) => StatusCode::NOT_FOUND,
            RadarError::CannotSetControlId(_)
            | RadarError::CannotSetControlIdValue(_, _)
            | RadarError::MissingValue(_)
            | RadarError::NotNumeric(_, _)
            | RadarError::ControlError(_)
            | RadarError::CannotParseControlId(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, self.to_string()).into_response()
    }
}

//
// This order of pixeltypes is also how they are stored in the legend.
//
#[derive(Serialize, Clone, Debug, ToSchema)]
#[serde(rename_all = "camelCase")]
enum PixelType {
    Normal,
    DopplerApproaching,
    DopplerReceding,
    DopplerRain,
    StaticBackground,
    History,
}

#[derive(Clone, Debug)]
struct Color {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl Color {
    /// Parse a CSS hex color string like "#rgb", "#rgba", "#rrggbb", or "#rrggbbaa"
    fn from_css(s: &str) -> Self {
        let s = s.trim_start_matches('#');
        match s.len() {
            3 => {
                // #rgb -> #rrggbb
                let r = u8::from_str_radix(&s[0..1], 16).unwrap_or(0) * 17;
                let g = u8::from_str_radix(&s[1..2], 16).unwrap_or(0) * 17;
                let b = u8::from_str_radix(&s[2..3], 16).unwrap_or(0) * 17;
                Color { r, g, b, a: 255 }
            }
            4 => {
                // #rgba -> #rrggbbaa
                let r = u8::from_str_radix(&s[0..1], 16).unwrap_or(0) * 17;
                let g = u8::from_str_radix(&s[1..2], 16).unwrap_or(0) * 17;
                let b = u8::from_str_radix(&s[2..3], 16).unwrap_or(0) * 17;
                let a = u8::from_str_radix(&s[3..4], 16).unwrap_or(0) * 17;
                Color { r, g, b, a }
            }
            6 => {
                // #rrggbb
                let r = u8::from_str_radix(&s[0..2], 16).unwrap_or(0);
                let g = u8::from_str_radix(&s[2..4], 16).unwrap_or(0);
                let b = u8::from_str_radix(&s[4..6], 16).unwrap_or(0);
                Color { r, g, b, a: 255 }
            }
            8 => {
                // #rrggbbaa
                let r = u8::from_str_radix(&s[0..2], 16).unwrap_or(0);
                let g = u8::from_str_radix(&s[2..4], 16).unwrap_or(0);
                let b = u8::from_str_radix(&s[4..6], 16).unwrap_or(0);
                let a = u8::from_str_radix(&s[6..8], 16).unwrap_or(0);
                Color { r, g, b, a }
            }
            _ => Color {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            },
        }
    }
}

impl From<&str> for Color {
    fn from(s: &str) -> Self {
        Color::from_css(s)
    }
}

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "#{:02x}{:02x}{:02x}{:02x}",
            self.r, self.g, self.b, self.a
        )
    }
}

impl Serialize for Color {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct Lookup {
    r#type: PixelType,
    #[schema(value_type = String, example = "#334455ff")]
    color: Color,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Legend {
    /// Doppler approaching pixel range: `(first_index, count)`.
    /// Navico uses 1 level (single flat color), Garmin Fantom uses 4
    /// (brightness gradient). `None` if the radar has no Doppler.
    pub doppler_approaching: Option<(u8, u8)>,
    /// Doppler receding pixel range: `(first_index, count)`.
    pub doppler_receding: Option<(u8, u8)>,
    /// Doppler rain pixel range: `(first_index, count)`.
    /// Only populated for radars that classify rain on the wire (Furuno NXT
    /// Target Analyzer). `None` for all other radars.
    pub doppler_rain: Option<(u8, u8)>,
    pub history_start: u8,
    pub low_return: u8,
    pub medium_return: u8,
    pub strong_return: u8,
    pub pixel_colors: u8,
    pub pixels: Vec<Lookup>,
    /// The first of the shades for echoes that stay in place: land, buoys and
    /// moored vessels. The entries of type `staticBackground` from here on
    /// run from the weakest echo to the strongest. Left out unless the radar
    /// is stationary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub static_background: Option<u8>,
}

/// Shades of the static background.
const STATIC_BACKGROUND_LEVELS: u8 = 8;

/// What a legend has between the echo strengths and the Doppler colors.
/// Recordings store it, as their spokes hold legend indices.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StaticBackgroundLayout {
    /// Nothing: the radar moves
    Absent,
    /// One entry that no spoke uses, as in recordings that do not tell
    Unused,
    /// The shades of a stationary radar
    Shades,
}

impl StaticBackgroundLayout {
    fn of(stationary: bool) -> Self {
        if stationary {
            Self::Shades
        } else {
            Self::Absent
        }
    }

    fn entries(self) -> u8 {
        match self {
            Self::Absent => 0,
            Self::Unused => 1,
            Self::Shades => STATIC_BACKGROUND_LEVELS,
        }
    }
}

impl Legend {
    /// The legend indices of the static background; empty without one.
    pub(crate) fn static_background_range(&self) -> std::ops::Range<u8> {
        self.static_background
            .map_or(0..0, |first| first..first + STATIC_BACKGROUND_LEVELS)
    }

    /// `value` in the shade of the static background for its strength. What
    /// is no plain echo keeps its value: a Doppler color is a vessel's.
    fn as_static_background(&self, value: u8) -> u8 {
        match self.static_background {
            Some(first) if (1..self.pixel_colors).contains(&value) => {
                let level = u16::from(value - 1) * u16::from(STATIC_BACKGROUND_LEVELS)
                    / u16::from(self.pixel_colors - 1);
                first + level as u8
            }
            _ => value,
        }
    }

    /// The strongest echo, below `pixel_colors`, that the static background
    /// entry `value` stands for, or `None` when it is no such entry.
    pub(crate) fn static_background_strength(&self, value: u8) -> Option<u8> {
        let range = self.static_background_range();
        range.contains(&value).then(|| {
            let level = u16::from(value - range.start) + 1;
            (level * u16::from(self.pixel_colors.saturating_sub(1)))
                .div_ceil(u16::from(STATIC_BACKGROUND_LEVELS)) as u8
        })
    }
}

/// A geographic position expressed in degrees latitude and longitude.
/// Latitude is positive in the northern hemisphere, negative in the southern.
/// Longitude is positive in the eastern hemisphere, negative in the western.
/// The range for latitude is -90 to 90, and for longitude is -180 to 180.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct GeoPosition {
    lat: f64,
    lon: f64,
}

impl GeoPosition {
    pub fn new(lat: f64, lon: f64) -> Self {
        GeoPosition { lat, lon }
    }

    /// Get latitude in degrees
    pub fn lat(&self) -> f64 {
        self.lat
    }

    /// Get longitude in degrees
    pub fn lon(&self) -> f64 {
        self.lon
    }

    /// Calculate a new position from this position given a bearing and distance
    /// bearing: bearing in radians (0 = north, clockwise positive)
    /// distance: distance in meters
    pub fn position_from_bearing(&self, bearing: f64, distance: f64) -> GeoPosition {
        const EARTH_RADIUS: f64 = 6_371_000.0; // meters

        let lat1 = self.lat.to_radians();
        let lon1 = self.lon.to_radians();
        let d = distance / EARTH_RADIUS;

        let lat2 = (lat1.sin() * d.cos() + lat1.cos() * d.sin() * bearing.cos()).asin();
        let lon2 =
            lon1 + (bearing.sin() * d.sin() * lat1.cos()).atan2(d.cos() - lat1.sin() * lat2.sin());

        GeoPosition {
            lat: lat2.to_degrees(),
            lon: lon2.to_degrees(),
        }
    }
}

impl fmt::Display for GeoPosition {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "({}, {})", self.lat, self.lon)
    }
}

/// Monotonic epoch for the cheap `AtomicU64` millisecond timestamps shared
/// across `RadarInfo` clones (see [`RadarInfo::last_input`]). `Instant` is not
/// itself storable in an atomic, so timestamps are milliseconds since this base.
static RADAR_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_millis() -> u64 {
    RADAR_EPOCH.elapsed().as_millis() as u64
}

/// `RadarInfo::last_revolution` of a radar that has not swept yet.
const NO_REVOLUTION: u64 = u64::MAX;

/// A radar that has not completed a revolution for this long is taken to be
/// not sweeping, so the watchdog keeps its `targetTracking` current. Longer
/// than a revolution at the usual 24 rpm and up; an even slower antenna only
/// gets an extra check from the same computation, which cannot disagree.
const SWEEP_TIMEOUT: Duration = Duration::from_secs(3);

/// The subsystems serving one radar, so that forgetting the radar stops them
/// too. Shared via `Arc` so every clone of a `RadarInfo` sees the same list.
#[derive(Clone, Default)]
struct RadarTasks(Arc<Mutex<Vec<NestedSubsystem>>>);

impl RadarTasks {
    /// Whether both belong to the same registration of a radar: every clone of
    /// one `RadarInfo` shares the list, a radar registered anew gets its own.
    fn is_same(&self, other: &RadarTasks) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl fmt::Debug for RadarTasks {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "RadarTasks({})", self.0.lock().unwrap().len())
    }
}

#[derive(Clone, Debug)]
pub struct RadarInfo {
    key: String,

    // selected items from Cli args:
    targets: TargetMode,
    replay: bool,
    output: bool,
    pub(crate) emulate: Option<EmulateBrand>,
    pub(crate) emulate_radar: Option<String>,
    /// `--interface`, for an emulation that has to find the plotter's network.
    pub(crate) interface: Option<String>,

    pub brand: Brand,
    pub serial_no: Option<String>, // Serial # for this radar
    /// Stable per-unit identity for radars that report no usable serial
    /// number: a MAC on Furuno and Koden, the heartbeat's unique id on
    /// Garmin, the beacon link_id on Raymarine. Not the serial, and never
    /// shown as one.
    pub hardware_id: Option<String>,
    pub dual: Option<String>,            // "A", "B" or None
    pub pixel_values: u8,                // How many values per pixel, 0..220 or so
    pub spokes_per_revolution: u16,      // How many spokes per rotation
    pub max_spoke_len: u16,              // Fixed for some radars, variable for others
    pub addr: SocketAddrV4,              // The IP address of the radar
    pub nic_addr: Ipv4Addr,              // IPv4 address of NIC via which radar can be reached
    pub spoke_data_addr: SocketAddrV4,   // Where the radar will send data spokes
    pub report_addr: SocketAddrV4,       // Where the radar will send reports
    pub send_command_addr: SocketAddrV4, // Where displays will send commands to the radar
    legend: Legend,                      // What pixel values mean
    pub controls: SharedControls,        // Which controls there are, not complete in beginning
    pub ranges: Ranges,                  // Ranges for this radar, empty in beginning
    pub doppler: bool,                   // Does it support Doppler?
    doppler_levels: u8,                  // Intensity sub-levels per direction (0, 1, or 4)
    has_rain_class: bool,                // Radar classifies rain on the wire (Furuno NXT)
    pub dual_range: bool,                // Is it dual range capable?
    /// Whether this is the second range of a radar that has one transmitter
    /// for both: it transmits only while the radar runs two ranges, so
    /// asking it to transmit switches the radar to dual range. That is for a
    /// user to ask, not for `--transmit`.
    pub shares_transmitter: bool,
    pub sparse_spokes: bool, // Does it produce fewer spokes than spokes_per_revolution?
    pub stationary: bool,    // Is radar stationary (shore-based)?
    static_background: StaticBackgroundLayout,
    rotation_timestamp: Instant,

    /// The grid mayara resamples the picture onto for clients, when it does.
    picture: Option<Picture>,

    /// The address the radar was keyed by before it had a hardware
    /// identity, to find settings saved under that key. `addr` unless the
    /// brand used another.
    pub(crate) legacy_addr: SocketAddrV4,

    /// Display name reported by the radar itself (Navico 0xC406 NAME tag), with
    /// the trailing marker stripped. `None` until the radar reports one. Drives
    /// [`SharedRadars::refresh_user_names`] so radars reporting the same name are
    /// disambiguated by a minimal suffix of their technical key.
    pub(crate) reported_name: Option<String>,

    // Channels
    /// Serialized RadarMessage broadcast to subscribers (spoke WS clients,
    /// `--output` stdout forwarder, recording manager). Carried as `Bytes`
    /// so receivers share one underlying buffer instead of each cloning
    /// the full payload — fan-out cost goes from `N × memcpy(message)` to
    /// `N × refcount-bump` per send.
    pub message_tx: tokio::sync::broadcast::Sender<Bytes>,

    /// Soft idle flag. When `true`, the radar's data_loop drains the spoke
    /// multicast/broadcast socket but skips frame decoding and blob detection
    /// — saving ~1.5 cores on Furuno radars that emit spokes even in Standby
    /// (see issue #274). Entry condition: power == Standby AND
    /// `message_tx.receiver_count() == 0`. Exit: power transitions, spoke WS
    /// subscribe, or any control PUT — each of those call sites stores
    /// `false` directly. Wrapped in Arc so cloned RadarInfos (e.g. from
    /// `SharedRadars::get_by_key`) share the same flag. Kept private so the
    /// load/store contract stays narrow; callers use `is_idle()` and
    /// `wake_up()` below.
    is_idle: Arc<AtomicBool>,

    /// Milliseconds since [`RADAR_EPOCH`] of the last packet received from this
    /// radar on its report socket. A powered-off radar stops sending, so the
    /// central watchdog (`mark_silent_radars_off`) decays its power state to
    /// `Off` after [`SharedRadars::RADAR_SILENCE_TIMEOUT`]. Shared via `Arc` so
    /// brand receivers (which hold a clone) and the watchdog (reading the map)
    /// observe the same value. Updated via `mark_input`, read via `input_silence`.
    last_input: Arc<AtomicU64>,

    /// Milliseconds since [`RADAR_EPOCH`] the watchdog last saw a spoke
    /// subscriber on this radar's antenna (issue #633). A dual-range pair
    /// shares one antenna, so the stamp is refreshed on every range while any
    /// of them is watched. Shared via `Arc` like `last_input`.
    last_watched: Arc<AtomicU64>,

    /// Whether the brand receiver should stop holding the radar up so it can
    /// stand down: nobody has watched the antenna for the `AutoStandby` period
    /// of every range. Decided per antenna by the watchdog
    /// (`SharedRadars::refresh_stand_down`), read via `stand_down()`.
    stand_down: Arc<AtomicBool>,

    /// Milliseconds since [`RADAR_EPOCH`] of this radar's last antenna
    /// revolution, [`NO_REVOLUTION`] before its first. Tells the watchdog
    /// whether revolutions keep `targetTracking` current or it has to.
    /// Shared via `Arc` like `last_input`.
    last_revolution: Arc<AtomicU64>,

    /// Whether the radar sent its own heading with its spokes at its last
    /// revolution, as opposed to a bearing made from navdata's heading.
    /// Kept through standby, where no spoke shows the radar's own heading.
    last_sweep_had_radar_heading: Arc<AtomicBool>,

    /// The subsystems started for this radar; see [`track_task`](Self::track_task).
    tasks: RadarTasks,
}

/// Number of trailing characters of an identity that make a radar
/// distinguishable in its key and default name. Four is enough to tell
/// units apart on one vessel while staying short enough to read.
const IDENTITY_TAIL_LEN: usize = 4;

/// The tail of a radar identity, used as the discriminator in both the
/// radar key and the default user-visible name so the two always agree.
pub(crate) fn identity_tail(identity: &str) -> &str {
    &identity[identity.len().saturating_sub(IDENTITY_TAIL_LEN)..]
}

/// The discriminator that distinguishes this radar from its siblings:
/// the tail of the serial number, or of a hardware identity such as a MAC
/// address when the radar reports no usable serial. `None` when the radar
/// offers neither, in which case only the key falls back to the IP.
pub(crate) fn identity_discriminator<'a>(
    serial_no: Option<&'a str>,
    hardware_id: Option<&'a str>,
) -> Option<&'a str> {
    // Filter each candidate before the fallback, or an unusable serial would
    // win over a perfectly good MAC and drop us to the IP.
    serial_no
        .filter(|s| usable_identity(s))
        .or(hardware_id.filter(|s| usable_identity(s)))
        .map(identity_tail)
}

/// Whether an identity string actually distinguishes one unit from another.
/// A radar that reports no serial may send an empty field or a run of ASCII
/// zeros; neither tells two units apart, and both must give way to the MAC.
fn usable_identity(identity: &str) -> bool {
    !identity.is_empty() && !identity.bytes().all(|b| b == b'0')
}

/// Format a MAC address as a radar hardware identity, or `None` when it
/// cannot identify anything: all-zero, or the broadcast address that
/// Furuno's virtual devices (e.g. the `CAN-BUS` entry) report.
pub(crate) fn mac_identity(mac: &[u8; 6]) -> Option<String> {
    if mac.iter().all(|&b| b == 0) || mac.iter().all(|&b| b == 0xff) {
        return None;
    }
    Some(mac.iter().fold(String::new(), |mut s, b| {
        write!(s, "{:02x}", b).unwrap();
        s
    }))
}

/// Build the stable per-radar key: the brand prefix, a four-character
/// discriminator, and the optional dual-range suffix.
///
/// The discriminator is the tail of the serial number; of `hardware_id`
/// when the serial is absent *or* empty, as on Furuno NavNet 3D DRS units
/// which report an all-zero serial; and only failing both, the low 16 bits
/// of the radar IP. The IP is a last resort because it moves with the DHCP
/// lease and takes the radar's saved settings with it, so only a radar that
/// offers neither of the first two lands there.
fn radar_key(
    prefix: &str,
    serial_no: Option<&str>,
    hardware_id: Option<&str>,
    dual: Option<&str>,
    addr: &SocketAddrV4,
) -> String {
    let mut key = prefix.to_string();
    match identity_discriminator(serial_no, hardware_id) {
        Some(discriminator) => key.push_str(discriminator),
        None => write!(key, "{:04x}", addr.ip().to_bits() & 0xffff).unwrap(),
    }
    if let Some(dual) = dual {
        key.push_str(dual);
    }
    key
}

/// The key a radar with this hardware id, and this range of a dual range
/// radar, gets: for asking about a radar before there is a `RadarInfo` of it.
pub(crate) fn radar_key_of(
    brand: Brand,
    hardware_id: Option<&str>,
    dual: Option<&str>,
    addr: &SocketAddrV4,
) -> String {
    radar_key(brand.to_prefix(), None, hardware_id, dual, addr)
}

/// The key a radar has when nothing identifies it but its address.
///
/// Used to find settings saved before the radar had a hardware identity.
/// Deriving it through the very function that produces the real key keeps
/// the two from drifting apart: a lookup that guessed the format wrongly
/// would silently find nothing.
pub(crate) fn legacy_address_key(info: &RadarInfo) -> String {
    radar_key(
        info.brand.to_prefix(),
        None,
        None,
        info.dual.as_deref(),
        &info.legacy_addr,
    )
}

/// When [`use_tokio_spoke_clock`] was called, and the time it gave.
static TOKIO_SPOKE_CLOCK: std::sync::OnceLock<(tokio::time::Instant, u64)> =
    std::sync::OnceLock::new();

/// Stamps spokes by tokio's clock from now on, counted from `epoch_ms`.
///
/// For a test that runs the emulator on paused time: there tokio's clock
/// jumps from one timer to the next, so the emulator's minutes pass in
/// moments of wall clock, and spokes stamped by the wall clock would all
/// carry nearly the same time.
///
/// Settings are then neither read nor stored, as in a replay: the test must
/// not depend on, or change, the settings of whoever runs it.
pub fn use_tokio_spoke_clock(epoch_ms: u64) {
    let _ = TOKIO_SPOKE_CLOCK.set((tokio::time::Instant::now(), epoch_ms));
}

/// Whether [`use_tokio_spoke_clock`] was called: a test is running.
pub(crate) fn uses_tokio_spoke_clock() -> bool {
    TOKIO_SPOKE_CLOCK.get().is_some()
}

/// The time a spoke is stamped with: the wall clock, or the capture's own
/// clock when a replay runs on it.
pub(crate) fn spoke_clock_ms() -> u64 {
    if let Some((start, epoch_ms)) = TOKIO_SPOKE_CLOCK.get() {
        return epoch_ms + start.elapsed().as_millis() as u64;
    }
    #[cfg(feature = "pcap-replay")]
    if let Some(t) = crate::replay::capture_time_ms() {
        return t;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap()
}

impl RadarInfo {
    #[allow(clippy::too_many_arguments)] // every radar field comes flat from per-brand discovery; the brands are the only callers
    pub fn new<F>(
        radars: &SharedRadars,
        args: &Cli,
        brand: Brand,
        serial_no: Option<&str>,
        hardware_id: Option<&str>,
        dual: Option<&str>,
        pixel_values: u8, // How many values per pixel, 0..220 or so
        spokes_per_revolution: usize,
        max_spoke_len: usize,
        addr: SocketAddrV4,
        nic_addr: Ipv4Addr,
        spoke_data_addr: SocketAddrV4,
        report_addr: SocketAddrV4,
        send_command_addr: SocketAddrV4,
        controls_fn: F,
        doppler: bool,
        sparse_spokes: bool,
    ) -> Self
    where
        F: FnOnce(String, tokio::sync::broadcast::Sender<SignalKDelta>) -> SharedControls,
    {
        let (message_tx, _message_rx) = tokio::sync::broadcast::channel(32);

        let (targets, replay, output) = { (args.targets.clone(), args.is_replay(), args.output) };
        let doppler_levels = if doppler { 1 } else { 0 };
        let has_rain_class = false;
        let static_background = StaticBackgroundLayout::of(args.stationary);
        let legend = build_legend(
            &targets,
            doppler_levels,
            has_rain_class,
            pixel_values,
            static_background,
        );

        // Normalize an empty serial to absent so both the key and the stored
        // `serial_no` field treat it the same way (avoids a `Some("")` that
        // later code guards with `is_some()` would mishandle).
        let serial_no = serial_no.filter(|s| !s.is_empty());
        let hardware_id = hardware_id.filter(|s| !s.is_empty());
        let key = radar_key(brand.to_prefix(), serial_no, hardware_id, dual, &addr);

        let sk_client_tx = radars.radars.read().unwrap().sk_client_tx.clone();
        let controls = controls_fn(key.clone(), sk_client_tx);
        if sparse_spokes {
            controls.add_spoke_processing(true);
        }

        let info = RadarInfo {
            targets,
            replay,
            output,
            emulate: args.emulate,
            emulate_radar: args.emulate_radar.clone(),
            interface: args.interface.clone(),
            key,
            brand,
            serial_no: serial_no.map(String::from),
            hardware_id: hardware_id.map(String::from),
            dual: dual.map(String::from),
            reported_name: None,
            pixel_values,
            spokes_per_revolution: spokes_per_revolution as u16,
            max_spoke_len: max_spoke_len as u16,
            addr,
            nic_addr,
            spoke_data_addr,
            report_addr,
            send_command_addr,
            legacy_addr: addr,
            legend,
            message_tx,
            ranges: Ranges::empty(),
            controls,
            doppler,
            doppler_levels,
            has_rain_class,
            dual_range: false,
            shares_transmitter: false,
            sparse_spokes,
            picture: None,
            stationary: args.stationary,
            static_background,
            rotation_timestamp: Instant::now() - Duration::from_secs(2),
            // Start non-idle so the first ~5s of operation always processes
            // frames; the data_loop's periodic re-check will flip it once
            // power and subscriber count have settled.
            is_idle: Arc::new(AtomicBool::new(false)),
            // Seed with "now" so a freshly discovered radar isn't immediately
            // considered silent before its first report arrives.
            last_input: Arc::new(AtomicU64::new(now_millis())),
            // Seed with "now" so a radar nobody ever watches stands down one
            // auto-standby period after discovery, not at once.
            last_watched: Arc::new(AtomicU64::new(now_millis())),
            stand_down: Arc::new(AtomicBool::new(false)),
            last_revolution: Arc::new(AtomicU64::new(NO_REVOLUTION)),
            last_sweep_had_radar_heading: Arc::new(AtomicBool::new(false)),
            tasks: RadarTasks::default(),
        };

        log::trace!("Created RadarInfo {:?}", info);
        info
    }

    pub fn new_client_subscription(&self) -> tokio::sync::broadcast::Receiver<ControlValue> {
        self.controls.new_client_subscription()
    }

    pub fn control_update_subscribe(&self) -> tokio::sync::broadcast::Receiver<ControlUpdate> {
        self.controls.control_update_subscribe()
    }

    pub fn key(&self) -> String {
        self.key.to_owned()
    }

    /// The discriminator this radar's key was built from, for brands that
    /// want the default user-visible name to match the key.
    pub(crate) fn discriminator(&self) -> Option<&str> {
        identity_discriminator(self.serial_no.as_deref(), self.hardware_id.as_deref())
    }

    /// True when this radar's data_loop is currently dropping decoded frames
    /// to save CPU (see the `is_idle` field comment). Reads with Relaxed
    /// ordering; the gate tolerates a one-frame race in either direction.
    pub fn is_idle(&self) -> bool {
        self.is_idle.load(Ordering::Relaxed)
    }

    /// Mark this radar as non-idle. Idempotent. Called from any path that
    /// should immediately resume frame decoding — control PUTs, spoke WS
    /// subscribes, power-state transitions in the report parser.
    pub fn wake_up(&self) {
        self.is_idle.store(false, Ordering::Relaxed);
    }

    /// Set the idle flag from a precomputed value. Used only by the data_loop's
    /// periodic refresh; external callers should prefer `wake_up()`.
    pub(crate) fn set_idle(&self, idle: bool) {
        self.is_idle.store(idle, Ordering::Relaxed);
    }

    /// Record that a packet was just received from this radar. Brand report
    /// receivers call this on every report-socket receive; the watchdog reads
    /// [`input_silence`](Self::input_silence) to detect a radar gone silent.
    pub(crate) fn mark_input(&self) {
        self.last_input.store(now_millis(), Ordering::Relaxed);
    }

    /// How long it has been since the last packet was received from this radar.
    pub(crate) fn input_silence(&self) -> Duration {
        self.input_silence_at(now_millis())
    }

    fn input_silence_at(&self, now: u64) -> Duration {
        Duration::from_millis(now.saturating_sub(self.last_input.load(Ordering::Relaxed)))
    }

    /// Tie a subsystem serving this radar to the radar's lifetime: removing
    /// the radar shuts it down, so a radar found again later does not end up
    /// with two receivers.
    pub(crate) fn track_task(&self, task: NestedSubsystem) {
        self.tasks.0.lock().unwrap().push(task);
    }

    fn stop_tasks(&self) {
        for task in self.tasks.0.lock().unwrap().drain(..) {
            task.initiate_shutdown();
        }
        crate::output::forget(&self.key, self.antenna_key());
    }

    fn mark_watched_at(&self, now: u64) {
        self.last_watched.store(now, Ordering::Relaxed);
    }

    fn unwatched_for_at(&self, now: u64) -> Duration {
        Duration::from_millis(now.saturating_sub(self.last_watched.load(Ordering::Relaxed)))
    }

    /// Whether the brand receiver should stop holding this radar up so it can
    /// stand down. See the `stand_down` field.
    pub(crate) fn stand_down(&self) -> bool {
        self.stand_down.load(Ordering::Relaxed)
    }

    fn set_stand_down(&self, stand_down: bool) {
        self.stand_down.store(stand_down, Ordering::Relaxed);
    }

    fn mark_revolution_at(&self, now: u64, had_radar_heading: bool) {
        self.last_sweep_had_radar_heading
            .store(had_radar_heading, Ordering::Relaxed);
        self.last_revolution.store(now, Ordering::Relaxed);
    }

    /// Whether the antenna completed a revolution within [`SWEEP_TIMEOUT`].
    fn sweeping_at(&self, now: u64) -> bool {
        let last = self.last_revolution.load(Ordering::Relaxed);
        last != NO_REVOLUTION && Duration::from_millis(now.saturating_sub(last)) < SWEEP_TIMEOUT
    }

    /// Where this radar's antenna is: own ship's position moved by the
    /// antenna offset. Without a true heading the offset cannot be turned
    /// north-up, and the position is own ship's.
    pub fn antenna_position(&self) -> Option<GeoPosition> {
        let (Some(lat), Some(lon)) = spoke::own_ship_position() else {
            return None;
        };
        let (lat, lon) = match crate::navdata::get_heading_true() {
            Some(heading) => antenna_position(lat, lon, heading, &self.controls),
            None => (lat, lon),
        };
        Some(GeoPosition::new(lat, lon))
    }

    /// The antenna's position and what target tracking lacks right now. The one
    /// computation behind `targetTracking`, whether a revolution or the
    /// watchdog asks.
    fn tracking_inputs(&self) -> (Option<GeoPosition>, MissingInputs) {
        let radar_position = self.antenna_position();
        let has_heading = has_true_heading(
            crate::navdata::get_heading_true().is_some(),
            self.last_sweep_had_radar_heading.load(Ordering::Relaxed),
        );
        let has_motion = crate::navdata::get_sog().is_some() && crate::navdata::get_cog().is_some();
        let missing = MissingInputs::of(
            radar_position.is_some(),
            has_heading,
            has_motion,
            self.stationary,
        );
        (radar_position, missing)
    }

    /// Whether a guard zone or Doppler auto-track asks this radar for
    /// targets, so that missing inputs matter.
    fn tracking_requested(&self) -> bool {
        let controls = &self.controls;
        controls.doppler_auto_track()
            || [ControlId::GuardZone1, ControlId::GuardZone2]
                .iter()
                .any(|id| controls.guard_zone(id).is_some_and(|zone| zone.enabled))
    }

    /// Publish whether tracking has what it needs. Clients hear of a change
    /// only: an unchanged value is not sent again.
    fn set_target_tracking(&self, missing: MissingInputs) {
        let value = missing.target_tracking().into();
        if let Err(e) = self.controls.set_value(&ControlId::TargetTracking, value) {
            log::warn!("{}: cannot set target tracking: {}", self.key, e);
        }
    }

    /// The key shared by every range of one antenna: a dual-range radar's
    /// ranges differ only in their trailing "A"/"B", a single-range radar is
    /// its own antenna.
    pub(crate) fn antenna_key(&self) -> &str {
        self.dual
            .as_deref()
            .and_then(|dual| self.key.strip_suffix(dual))
            .unwrap_or(&self.key)
    }

    /// Recompute the idle flag from this radar's live power state and spoke
    /// broadcast subscriber count. Brand data loops call this on their periodic
    /// tick; see [`should_idle`] for the entry condition. Brand-agnostic — it
    /// reads only the shared `Power` control and `message_tx.receiver_count()`.
    pub(crate) fn refresh_idle_flag(&self) {
        let power = self
            .controls
            .get(&ControlId::Power)
            .and_then(|c| c.value)
            .map(|v| v as i32);
        let receiver_count = self.message_tx.receiver_count();
        self.set_idle(should_idle(power, receiver_count));
    }

    pub fn replay(&self) -> bool {
        self.replay
    }

    pub fn targets(&self) -> TargetMode {
        self.targets.clone()
    }

    /// Resample the picture clients get onto `picture`. Its coarser grids
    /// send fewer spokes than it declares, always far apart, so a client
    /// fills the angles between them: Clean is not offered.
    pub(crate) fn set_picture(&mut self, picture: Picture) {
        self.picture = Some(picture);
        self.sparse_spokes = true;
        self.controls.add_spoke_processing(false);
    }

    /// Whether mayara resamples the picture clients get.
    pub(crate) fn has_picture(&self) -> bool {
        self.picture.is_some()
    }

    /// Spokes a turn in the picture clients get.
    pub fn picture_spokes(&self) -> u16 {
        self.picture
            .map_or(self.spokes_per_revolution, |p| p.grid.spokes)
    }

    /// Samples a spoke in the picture clients get.
    pub fn picture_spoke_len(&self) -> u16 {
        self.picture
            .map_or(self.max_spoke_len, |p| p.grid.samples as u16)
    }

    pub fn doppler_levels(&self) -> u8 {
        self.doppler_levels
    }

    pub fn has_rain_class(&self) -> bool {
        self.has_rain_class
    }

    /// Override the replay flag. Used by the recording player when constructing
    /// a playback radar so brand-specific receivers know not to attempt live
    /// network operations.
    pub fn set_replay(&mut self, replay: bool) {
        self.replay = replay;
    }

    //
    // Once the ranges are set non-zero the radar is findable by the GUI,
    // this version only to be called by config() that does not have CommonRadar.
    //
    pub(super) fn set_ranges(&mut self, ranges: Ranges) {
        if self.ranges.is_empty() && !ranges.is_empty() {
            log::info!(
                "{}: supports ranges {} and is now findable in GUI",
                self.key,
                ranges
            );
        }
        self.ranges = ranges;
        self.controls.set_valid_ranges(&self.ranges);
    }

    pub fn set_doppler(&mut self, doppler: bool) {
        if doppler != self.doppler {
            self.doppler = doppler;
            self.doppler_levels = if doppler { 1 } else { 0 };
            self.legend = build_legend(
                &self.targets,
                self.doppler_levels,
                self.has_rain_class,
                self.pixel_values,
                self.static_background,
            );
            log::debug!("Doppler changed to {}", doppler);
        }
    }

    /// Set the number of Doppler intensity sub-levels per direction.
    /// Garmin Fantom uses 4 (brightness gradient); Navico uses 1 (flat).
    pub fn set_doppler_levels(&mut self, levels: u8) {
        self.doppler = levels > 0;
        self.doppler_levels = levels;
        self.legend = build_legend(
            &self.targets,
            self.doppler_levels,
            self.has_rain_class,
            self.pixel_values,
            self.static_background,
        );
        log::debug!(
            "Doppler levels changed to {} (doppler={})",
            levels,
            self.doppler
        );
    }

    /// Enable the rain Doppler class on this radar. Used by Furuno NXT where
    /// the wire format encodes a third Doppler band (rain) in addition to
    /// stationary and approaching.
    pub(crate) fn set_has_rain_class(&mut self, has_rain_class: bool) {
        if has_rain_class != self.has_rain_class {
            self.has_rain_class = has_rain_class;
            self.legend = build_legend(
                &self.targets,
                self.doppler_levels,
                self.has_rain_class,
                self.pixel_values,
                self.static_background,
            );
            log::debug!("Rain class changed to {}", has_rain_class);
        }
    }

    pub(crate) fn static_background(&self) -> StaticBackgroundLayout {
        self.static_background
    }

    /// Give the legend the layout a recording was made with: the targets mode
    /// tells whether it has history colors.
    pub(crate) fn set_recorded_layout(
        &mut self,
        targets: TargetMode,
        static_background: StaticBackgroundLayout,
    ) {
        self.targets = targets;
        self.static_background = static_background;
        self.legend = build_legend(
            &self.targets,
            self.doppler_levels,
            self.has_rain_class,
            self.pixel_values,
            static_background,
        );
    }

    pub fn set_pixel_values(&mut self, pixel_values: u8) {
        if pixel_values != self.pixel_values {
            self.legend = build_legend(
                &self.targets,
                self.doppler_levels,
                self.has_rain_class,
                pixel_values,
                self.static_background,
            );
            log::debug!("Pixel_values changed to {}", pixel_values);
        }
        self.pixel_values = pixel_values;
    }

    fn full_rotation(&mut self) -> u32 {
        let now = Instant::now();
        let diff: Duration = now - self.rotation_timestamp;
        let diff = diff.as_millis() as f64;
        let rpm = format!("{:.0}", (600_000. / diff));

        self.rotation_timestamp = now;

        log::debug!(
            "{}: rotation speed elapsed {} = {} RPM",
            self.key,
            diff,
            rpm
        );

        if diff < 10000. && diff > 300. {
            let _ = self.controls.set_string(&ControlId::RotationSpeed, rpm);
            diff as u32
        } else {
            0
        }
    }

    pub(super) fn broadcast_radar_message(&self, message: RadarMessage) {
        crate::telemetry::note_spokes(self);

        // write_to_bytes() pre-sizes the Vec via compute_size(), avoiding the
        // ~16 doublings a fresh Vec::new() would do for a ~40 KB serialized
        // batch of spokes (the dominant per-frame allocator churn).
        let bytes = message
            .write_to_bytes()
            .expect("Cannot write RadarMessage to bytes");

        // Send the message to all receivers, normally the web client(s).
        // `Bytes::from(Vec)` is zero-copy; receivers will share this single
        // buffer via refcount instead of each cloning ~40 KB on recv().
        match self.message_tx.send(Bytes::from(bytes)) {
            Err(e) => {
                log::trace!("{}: Dropping received spoke: {}", self.key, e);
            }
            Ok(count) => {
                log::trace!("{}: sent to {} receivers", self.key, count);
            }
        }
    }

    /// Start whatever re-publishes this radar's spokes outside the Signal K
    /// API: `--output` on stdout and `--emulate` towards a chartplotter. Every
    /// brand calls this once the radar is registered, so an output need not
    /// know the brand.
    pub(crate) fn start_outputs(&self, radars: &SharedRadars, subsys: &SubsystemHandle) {
        if self.output {
            let info_clone2 = self.clone();

            self.track_task(subsys.start(SubsystemBuilder::new(
                "stdout",
                async move |s: &mut SubsystemHandle| info_clone2.forward_output(s).await,
            )));
        }

        crate::output::start(self, radars, subsys);
    }

    async fn forward_output(self, subsys: &mut SubsystemHandle) -> Result<(), RadarError> {
        use std::io::Write;

        let mut rx = self.message_tx.subscribe();

        loop {
            tokio::select! { biased;
                _ = subsys.on_shutdown_requested() => {
                    return Ok(());
                },
                r = rx.recv() => {
                    match r {
                        Ok(r) => {
                            std::io::stdout().write_all(r.as_ref()).unwrap_or_else(|_| { subsys.request_shutdown(); });
                        },
                        Err(_) => {
                            subsys.request_shutdown();
                        }
                    };
                },
            }
        }
    }

    pub fn get_legend(&self) -> Legend {
        self.legend.clone()
    }
}

impl Display for RadarInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Radar {} brand {}", self.key, self.brand)?;
        if let Some(which) = &self.dual {
            write!(f, " {}", which)?;
        }
        if let Some(serial_no) = &self.serial_no {
            write!(f, " [{}]", serial_no)?;
        }
        write!(
            f,
            " at {} via {} data {} report {} send {}",
            self.addr.ip(),
            self.nic_addr,
            self.spoke_data_addr,
            self.report_addr,
            self.send_command_addr
        )
    }
}

/// Capacity of the Signal K client broadcast channel. Sized to absorb a
/// full revolution's worth of target updates plus control value changes
/// without dropping messages, even when multiple WebSocket clients are
/// connected. A single lag event is now recoverable (see v2 stream
/// handler), but larger headroom reduces the chance of visible gaps.
const SK_CLIENT_CHANNEL_CAPACITY: usize = 128;

/// The last `n` characters of `s` (fewer if `s` is shorter).
fn suffix_chars(s: &str, n: usize) -> String {
    let count = s.chars().count();
    s.chars().skip(count.saturating_sub(n)).collect()
}

/// Smallest `n` for which the `n`-character suffixes of all `keys` are
/// distinct. Keys are globally unique, so a distinguishing length always
/// exists within the longest key.
fn distinguishing_suffix_len(keys: &[&str]) -> usize {
    let max_len = keys.iter().map(|k| k.chars().count()).max().unwrap_or(1);
    (1..=max_len)
        .find(|&n| {
            let mut seen = HashSet::new();
            keys.iter().all(|k| seen.insert(suffix_chars(k, n)))
        })
        .unwrap_or(max_len)
        .max(1)
}

#[derive(Clone)]
pub struct SharedRadars {
    radars: Arc<RwLock<Radars>>,
    /// Wakes the locator, which sleeps once it has found what it looks for.
    locator_wake: Arc<tokio::sync::Notify>,
}

impl Default for SharedRadars {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedRadars {
    pub fn new() -> Self {
        let (sk_client_tx, _) = tokio::sync::broadcast::channel(SK_CLIENT_CHANNEL_CAPACITY);

        SharedRadars {
            radars: Arc::new(RwLock::new(Radars {
                info: HashMap::new(),
                persistent_data: Persistence::new(),
                sk_client_tx,
                arpa_tx: None,
                tracker_command_tx: None,
            })),
            locator_wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Have the locator look again at what it should listen for, now and
    /// not at its next tick. For a radar that was forgotten so that its next
    /// beacon finds it anew. A call made while the locator is busy is kept
    /// for when it next waits.
    pub(crate) fn wake_locator(&self) {
        self.locator_wake.notify_one();
    }

    /// Wait for [`Self::wake_locator`].
    pub(crate) async fn locator_woken(&self) {
        self.locator_wake.notified().await;
    }

    // A radar has been found
    pub fn add(&self, mut new_info: RadarInfo) -> Option<RadarInfo> {
        let key = new_info.key.to_owned();
        let mut radars = self.radars.write().unwrap();

        let is_new = !radars.info.contains_key(&key);
        if is_new {
            // Set any previously detected model and ranges
            radars
                .persistent_data
                .update_info_from_persistence(&mut new_info);

            log::info!(
                "Found radar: key '{}' name '{}' with {} ranges",
                new_info.key,
                new_info.controls.user_name(),
                new_info.ranges.len()
            );
            radars.info.insert(key, new_info.clone());
            crate::telemetry::note_radar_found();
            Some(new_info)
        } else {
            None
        }
    }

    /// Radars this install has seen before, for the discovery page to name
    /// while it waits for them to turn up again.
    pub fn known_radars(&self) -> Vec<KnownRadar> {
        self.radars.read().unwrap().persistent_data.known_radars()
    }

    /// Whether settings are saved for the radar with this key: it was seen
    /// before under it.
    pub(crate) fn has_saved_settings(&self, key: &str) -> bool {
        self.radars.read().unwrap().persistent_data.has_radar(key)
    }

    /// What this run does with radar settings, for the status endpoint and
    /// the warning a connecting client is sent.
    pub fn settings_storage(&self) -> SettingsStorage {
        self.radars.read().unwrap().persistent_data.storage()
    }

    /// Whether the user has agreed to report that this install works, and
    /// whether the question can be put to them at all.
    pub fn telemetry_consent(&self) -> Consent {
        self.radars.read().unwrap().persistent_data.consent()
    }

    /// Record the user's answer to the telemetry question.
    pub fn set_telemetry_consent(&self, granted: bool) -> Consent {
        self.radars
            .write()
            .unwrap()
            .persistent_data
            .set_consent(granted)
    }

    /// The id this install reports under, created on first use. Called only
    /// once reporting is already allowed.
    pub(crate) fn telemetry_install_id(&self) -> Option<String> {
        self.radars
            .write()
            .unwrap()
            .persistent_data
            .ensure_install_id()
    }

    /// Store a change to a registered radar. Only the registration currently
    /// held under the radar's key is changed: a receiver still winding down
    /// after its radar was forgotten, or replaced under the same key, must not
    /// bring its stale copy back.
    pub fn update(&self, radar_info: &mut RadarInfo) {
        let mut radars = self.radars.write().unwrap();

        match radars.info.get_mut(&radar_info.key) {
            Some(current) if current.tasks.is_same(&radar_info.tasks) => {
                *current = radar_info.clone();
            }
            _ => return,
        }

        radars.persistent_data.store(radar_info);
    }

    ///
    /// Return iterater over completed fully available radars
    ///
    pub fn get_active(&self) -> Vec<RadarInfo> {
        let radars = self.radars.read().unwrap();
        radars
            .info
            .values()
            .filter(|i| !i.ranges.is_empty())
            .cloned()
            .collect()
    }

    pub fn have_active(&self) -> bool {
        let radars = self.radars.read().unwrap();
        radars
            .info
            .values()
            .filter(|i| !i.ranges.is_empty())
            .count()
            > 0
    }

    /// Re-evaluate, for every known radar, whether its command address can be
    /// reached from the interface it was discovered on.
    ///
    /// Binding a socket to a source address does not pin the outgoing
    /// interface — the kernel routes by destination — so a radar addressed on
    /// a subnet this host has no address on receives none of our commands
    /// while its multicast picture and status arrive perfectly. Raymarine RD
    /// and HD radomes make this routine: they address themselves in 10/8 while
    /// a host on the RayNet network is given 198.18.x by the chartplotter.
    ///
    /// Cheap to call repeatedly: [`SharedControls::set_command_reachable`]
    /// only acts on a change of state, so this is driven both by the radar
    /// watchdog and by address-change events.
    pub(crate) fn refresh_command_reachability(&self) {
        let infos: Vec<RadarInfo> = {
            let radars = self.radars.read().unwrap();
            radars.info.values().cloned().collect()
        };

        for info in infos {
            let dst = *info.send_command_addr.ip();
            // Multicast and broadcast reach the wire whatever the addressing.
            if dst.is_multicast() || dst.is_broadcast() {
                continue;
            }
            let Some(reachable) =
                crate::network::can_reach(&info.nic_addr, &info.send_command_addr)
            else {
                // The route leads somewhere we cannot identify; say nothing
                // rather than guess. An interface address that went away is
                // the locator's to handle: it forgets the radar.
                continue;
            };
            let ifname = crate::network::interface_for(&info.nic_addr)
                .map(|(name, _)| name)
                .unwrap_or_else(|| "the radar interface".to_string());
            // Never name a concrete address to configure: the only address
            // known here is the radar's own, and telling the user to assign
            // that to the host would collide with the radar. The prefix length
            // is unknown too. A host route to the radar is safe to suggest
            // because it names the radar as a destination, not as our address.
            let reason = format!(
                "radar address {} cannot be reached from {} on interface '{}'. \
                 Give this host an unused address in the radar's subnet, or add a \
                 route to it: `ip route add {}/32 dev {}`",
                dst, info.nic_addr, ifname, dst, ifname
            );
            if info.controls.set_command_reachable(reachable, &reason) {
                if !reachable {
                    log::warn!("{}: controls disabled: {}", info.key(), reason);
                } else {
                    log::info!(
                        "{}: radar is reachable again; controls restored",
                        info.key()
                    );
                }
            }
        }
    }

    /// A radar is considered powered off once no packet has been received from
    /// it for this long. A standby radar still emits periodic status reports, so
    /// only a genuinely silent (powered-off or disconnected) radar decays to
    /// [`Power::Off`]. See issue #432.
    pub(crate) const RADAR_SILENCE_TIMEOUT: Duration = Duration::from_secs(30);

    /// A radar silent this long is taken to be switched off or unplugged, and
    /// is forgotten so that discovery finds it anew if it comes back. A
    /// standby radar keeps reporting, so this only catches one that is really
    /// gone. See issue #852.
    pub(crate) const RADAR_FORGET_TIMEOUT: Duration = Duration::from_secs(5 * 60);

    /// Decay the power state of any radar gone silent to [`Power::Off`], so the
    /// GUI reflects a powered-off radar instead of holding its last reported
    /// state. Called on a fixed cadence by the radar watchdog. The next report
    /// from a radar that comes back overwrites this with its real state.
    pub(crate) fn mark_silent_radars_off(&self) {
        let radars = self.radars.read().unwrap();
        for info in radars.info.values() {
            let current = info
                .controls
                .get(&ControlId::Power)
                .and_then(|c| c.value)
                .map(|v| v as i32);
            if !should_power_off(info.input_silence(), current) {
                continue;
            }
            log::debug!(
                "{}: no data for {}s, marking powered off",
                info.key,
                info.input_silence().as_secs()
            );
            let _ = info
                .controls
                .set_value(&ControlId::Power, Value::from(Power::Off as i32));
        }
    }

    /// Decide for every antenna whether its ranges should let the radar stand
    /// down, and write the verdict to each of them. Called on a fixed cadence
    /// by the radar watchdog. Any range with a spoke subscriber keeps the whole
    /// antenna watched; see [`antenna_should_stand_down`] for the verdict.
    pub(crate) fn refresh_stand_down(&self) {
        self.refresh_stand_down_at(now_millis());
    }

    /// Count the antenna that `key` is a range of as watched from now on, and
    /// let its brand receiver hold it up at once rather than after the next
    /// watchdog tick. A viewer that just opened the spoke stream, or a client
    /// that just asked for Transmit, gets the full `AutoStandby` period
    /// before the radar stands down: such a client opens its spoke stream
    /// only once the radar transmits.
    pub fn hold_up_antenna(&self, key: &str) {
        self.hold_up_antenna_at(key, now_millis());
    }

    fn hold_up_antenna_at(&self, key: &str, now: u64) {
        // The write lock waits out a watchdog verdict being computed, which
        // would otherwise be stored over this one from the old watch time.
        let radars = self.radars.write().unwrap();
        let Some(antenna) = radars.info.get(key).map(RadarInfo::antenna_key) else {
            return;
        };
        for range in radars.info.values().filter(|r| r.antenna_key() == antenna) {
            range.mark_watched_at(now);
            range.set_stand_down(false);
        }
    }

    /// A client's control request for radar `key` is about to be sent: one
    /// that asks for Transmit holds the antenna up, see
    /// [`hold_up_antenna`](Self::hold_up_antenna).
    pub fn note_client_request(&self, key: &str, cv: &ControlValue) {
        self.note_client_request_at(key, cv, now_millis());
    }

    fn note_client_request_at(&self, key: &str, cv: &ControlValue, now: u64) {
        if asks_to_transmit(cv) {
            self.hold_up_antenna_at(key, now);
        }
    }

    /// Keep `targetTracking` and its notification current on every ARPA
    /// radar that is not sweeping: without revolutions nothing else would,
    /// and a GPS fix that returns in standby would go unnoticed until the
    /// radar next transmits. A sweeping radar is left to its revolutions, so
    /// the two never disagree. Called on a fixed cadence by the watchdog.
    pub(crate) fn refresh_idle_target_tracking(&self) {
        self.refresh_idle_target_tracking_at(now_millis());
    }

    fn refresh_idle_target_tracking_at(&self, now: u64) {
        let radars = self.radars.read().unwrap();
        let Some(arpa_tx) = radars.arpa_tx.as_ref() else {
            return;
        };
        for info in radars
            .info
            .values()
            .filter(|info| info.targets == TargetMode::Arpa && !info.sweeping_at(now))
        {
            let (_, missing) = info.tracking_inputs();
            info.set_target_tracking(missing);
            let inputs = TrackerInput::Inputs {
                radar_key: info.key.clone(),
                missing,
                tracking_requested: info.tracking_requested(),
                show_acquiring: info.controls.arpa_show_acquiring(),
            };
            if arpa_tx.try_send(inputs).is_err() {
                log::debug!("{}: tracker busy, inputs not reported", info.key);
            }
        }
    }

    fn refresh_stand_down_at(&self, now: u64) {
        let radars = self.radars.read().unwrap();
        let mut antennas: HashMap<&str, Vec<&RadarInfo>> = HashMap::new();
        for info in radars.info.values() {
            antennas.entry(info.antenna_key()).or_default().push(info);
        }
        for ranges in antennas.values() {
            if ranges.iter().any(|r| r.message_tx.receiver_count() > 0) {
                ranges.iter().for_each(|r| r.mark_watched_at(now));
            }
            let periods: Vec<(Option<Duration>, Duration)> = ranges
                .iter()
                .map(|r| (r.controls.auto_standby(), r.unwatched_for_at(now)))
                .collect();
            let stand_down = antenna_should_stand_down(&periods);
            ranges.iter().for_each(|r| r.set_stand_down(stand_down));
        }
    }

    ///
    /// Return every radar that has been discovered, including those that have
    /// not yet reported their ranges. Use this where a radar should surface as
    /// soon as it is found (e.g. the `/radars` listing) rather than only once
    /// it is fully usable — see [`get_active`](Self::get_active) for the
    /// range-filtered set used by the spoke/data paths.
    ///
    pub fn get_discovered(&self) -> Vec<RadarInfo> {
        let radars = self.radars.read().unwrap();
        radars.info.values().cloned().collect()
    }

    /// True once any radar has been discovered, regardless of whether its
    /// ranges have arrived. The locator uses this (not `have_active`) to decide
    /// when to stop hunting for beacons: a Quantum that is discovered but still
    /// asleep keeps `have_active` false forever, which would otherwise keep the
    /// locator marking the external-controller witness and starve the wake
    /// nudge that is meant to wake it.
    pub fn have_discovered(&self) -> bool {
        let radars = self.radars.read().unwrap();
        !radars.info.is_empty()
    }

    /// The brands a radar has been found of.
    pub(crate) fn brands(&self) -> HashSet<Brand> {
        let radars = self.radars.read().unwrap();
        radars.info.values().map(|info| info.brand).collect()
    }

    /// Whether the locator goes on listening for radars.
    ///
    /// It stops at the first radar found unless told to find them all. A radar
    /// named with `--emulate-radar` is one the user is waiting for, so finding
    /// a different one first does not end the search. Where both ranges of
    /// a dual range radar are shown, it may be named by its antenna, without
    /// the "A" or "B" of a range.
    pub(crate) fn keep_looking(&self, args: &Cli) -> bool {
        let by_antenna = args.emulate.is_some_and(EmulateBrand::shows_both_ranges);
        args.multiple_radar
            || !self.have_discovered()
            || args
                .emulate_radar
                .as_deref()
                .is_some_and(|named| !self.is_found(named, by_antenna))
    }

    /// Whether a radar with this key, or `by_antenna` with a range of this
    /// antenna, is known.
    fn is_found(&self, named: &str, by_antenna: bool) -> bool {
        let radars = self.radars.read().unwrap();
        radars
            .info
            .values()
            .any(|info| info.key == named || (by_antenna && info.antenna_key() == named))
    }

    /// The alarms of the errors that radars report right now, as far as
    /// `subscriptions` asks for them: what a client that connects or
    /// subscribes while they stand has missed. A radar that has not
    /// reported its ranges yet may already have reported an error.
    pub fn standing_error_alarms(
        &self,
        subscriptions: &mut ActiveSubscriptions,
    ) -> Option<SignalKDelta> {
        let mut delta = SignalKDelta::new();
        for radar in self.get_discovered() {
            radar.controls.add_active_error_notifications(&mut delta);
        }
        delta.apply_subscriptions(subscriptions);
        delta.build()
    }

    /// What puts the error alarms of a client right after it missed updates:
    /// the alarms that stand, as [`Self::standing_error_alarms`] gives them,
    /// and the end of every alarm in `raised`, the ones it was told of, that
    /// stands no more. Its radar may have been forgotten since.
    pub fn error_alarms_after_a_gap(
        &self,
        subscriptions: &mut ActiveSubscriptions,
        raised: &HashSet<String>,
    ) -> Option<SignalKDelta> {
        let mut delta = SignalKDelta::new();
        for radar in self.get_discovered() {
            radar.controls.add_active_error_notifications(&mut delta);
        }
        let mut standing = HashSet::new();
        delta.note_radar_error_alarms(&mut standing);
        delta.apply_subscriptions(subscriptions);
        for path in raised.difference(&standing) {
            delta.add_notification_update(path, settings::radar_error_cleared(path), "mayara");
        }
        delta.build()
    }

    /// The brands whose beacons the locator listens for.
    ///
    /// While it keeps looking that is every brand. After that it is only the
    /// brands with a radar that is kept while silent and is silent now: such a
    /// radar may have come back at another address, which only its beacon
    /// tells. A replay's radar is silent whenever the recording is.
    pub(crate) fn listen_for(&self, args: &Cli) -> ListenFor {
        self.listen_for_at(args, now_millis())
    }

    fn listen_for_at(&self, args: &Cli, now: u64) -> ListenFor {
        if self.keep_looking(args) {
            return ListenFor::Every;
        }
        if args.is_replay() {
            return ListenFor::Only(HashSet::new());
        }
        let radars = self.radars.read().unwrap();
        ListenFor::Only(
            radars
                .info
                .values()
                .filter(|info| {
                    kept_while_silent(&info.brand)
                        && info.input_silence_at(now) >= Self::RADAR_SILENCE_TIMEOUT
                })
                .map(|info| info.brand)
                .collect(),
        )
    }

    /// Recompute the `UserName` control for every radar that has reported a name
    /// (see [`RadarInfo::reported_name`]). A radar whose reported name is unique
    /// gets that name verbatim; radars sharing a reported name are disambiguated
    /// by appending the shortest suffix of their technical key that tells them
    /// apart (in practice a single character — "A"/"B" for a dual-range antenna
    /// pair, or a serial digit when two separate radars carry the same name).
    /// Radars that never report a name keep their existing `UserName`.
    pub(crate) fn refresh_user_names(&self) {
        let assignments: Vec<(SharedControls, String)> = {
            let radars = self.radars.read().unwrap();

            let mut groups: HashMap<&str, Vec<&RadarInfo>> = HashMap::new();
            for info in radars.info.values() {
                if let Some(base) = info.reported_name.as_deref() {
                    groups.entry(base).or_default().push(info);
                }
            }

            let mut assignments = Vec::new();
            for (base, infos) in groups {
                if infos.len() == 1 {
                    assignments.push((infos[0].controls.clone(), base.to_string()));
                    continue;
                }
                let keys: Vec<&str> = infos.iter().map(|i| i.key.as_str()).collect();
                let suffix_len = distinguishing_suffix_len(&keys);
                for info in infos {
                    let suffix = suffix_chars(&info.key, suffix_len);
                    assignments.push((info.controls.clone(), format!("{base} {suffix}")));
                }
            }
            assignments
        };

        for (controls, name) in assignments {
            let _ = controls.set_string(&ControlId::UserName, name);
        }
    }

    #[allow(dead_code)]
    pub fn get_by_key(&self, key: &str) -> Option<RadarInfo> {
        let radars = self.radars.read().unwrap();
        radars.info.get(key).cloned()
    }

    /// Every radar key, in a stable order: the map behind them is a HashMap,
    /// whose order changes between runs. Sorted also puts a dual-range
    /// radar's `A` ahead of its `B`, which is the order anyone naming one of
    /// them expects.
    pub fn get_keys(&self) -> Vec<String> {
        let radars = self.radars.read().unwrap();
        let mut keys: Vec<String> = radars.info.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// Save persistence for a radar by key
    /// This should be called when a control value changes that needs to be persisted
    pub fn save_persistence(&self, key: &str) {
        let mut radars = self.radars.write().unwrap();
        if let Some(radar_info) = radars.info.get(key).cloned() {
            radars.persistent_data.store(&radar_info);
        }
    }

    pub fn remove(&self, key: &str) {
        let removed = self.radars.write().unwrap().forget(key);
        if let Some(info) = removed {
            info.stop_tasks();
        }
    }

    /// Tie a subsystem serving the radar `key` to that radar's lifetime; see
    /// [`RadarInfo::track_task`]. A radar already forgotten has nothing left
    /// to serve, so its subsystem is stopped at once.
    pub(crate) fn track_task(&self, key: &str, task: NestedSubsystem) {
        match self.radars.read().unwrap().info.get(key) {
            Some(info) => info.track_task(task),
            None => task.initiate_shutdown(),
        }
    }

    /// Forget every radar found via an interface address this host no longer
    /// has, returning their keys. Such a radar can never be reached again: its
    /// receiver binds to that address. Forgetting it lets discovery find it
    /// anew on whatever address the host has now.
    pub(crate) fn remove_radars_without_address(
        &self,
        host_has: impl Fn(&Ipv4Addr) -> bool,
    ) -> Vec<String> {
        // Select and remove under one lock, so a radar that replaces a lost
        // one under the same key in between is not removed in its place.
        let lost: Vec<RadarInfo> = {
            let mut radars = self.radars.write().unwrap();
            let keys: Vec<String> = radars
                .info
                .values()
                .filter(|info| !host_has(&info.nic_addr))
                .map(|info| info.key.clone())
                .collect();
            keys.iter().filter_map(|key| radars.forget(key)).collect()
        };
        lost.into_iter()
            .map(|info| {
                info.stop_tasks();
                info.key
            })
            .collect()
    }

    /// Forget every antenna that has been silent for
    /// [`RADAR_FORGET_TIMEOUT`](Self::RADAR_FORGET_TIMEOUT) on all its ranges,
    /// returning the keys of the ranges forgotten.
    pub(crate) fn remove_silent_radars(&self) -> Vec<String> {
        self.remove_silent_radars_at(now_millis())
    }

    fn remove_silent_radars_at(&self, now: u64) -> Vec<String> {
        let gone: Vec<RadarInfo> = {
            let mut radars = self.radars.write().unwrap();
            let mut antennas: HashMap<&str, Vec<&RadarInfo>> = HashMap::new();
            for info in radars.info.values() {
                antennas.entry(info.antenna_key()).or_default().push(info);
            }
            let keys: Vec<String> = antennas
                .values()
                .filter(|ranges| {
                    let silences: Vec<Duration> =
                        ranges.iter().map(|r| r.input_silence_at(now)).collect();
                    should_forget(&ranges[0].brand, &silences)
                })
                .flatten()
                .map(|info| info.key.clone())
                .collect();
            keys.iter().filter_map(|key| radars.forget(key)).collect()
        };
        gone.into_iter()
            .map(|info| {
                info.stop_tasks();
                info.key
            })
            .collect()
    }

    ///
    /// Update radar info in radars container
    ///
    #[deprecated]
    pub fn update_serial_no(&self, key: &str, serial_no: String) {
        let mut radars = self.radars.write().unwrap();

        if let Some(radar_info) = {
            if let Some(radar_info) = radars.info.get_mut(key) {
                if radar_info.serial_no != Some(serial_no.clone()) {
                    radar_info.serial_no = Some(serial_no);
                    Some(radar_info.clone())
                } else {
                    None
                }
            } else {
                None
            }
        } {
            radars.persistent_data.store(&radar_info);
        }
    }

    pub fn is_radar_active_on_nic(&self, brand: &Brand, ip: &Ipv4Addr) -> bool {
        let radars = self.radars.read().unwrap();
        for info in radars.info.values() {
            log::trace!(
                "is_active_radar: brand {}/{} ip {}/{}",
                info.brand,
                brand,
                info.nic_addr,
                ip
            );
            if info.brand == *brand && info.nic_addr == *ip {
                return true;
            }
        }
        false
    }

    pub fn is_radar_active_by_addr(&self, brand: &Brand, ip: &SocketAddrV4) -> bool {
        let radars = self.radars.read().unwrap();
        for info in radars.info.values() {
            log::trace!(
                "is_active_radar: brand {}/{} ip {}/{}",
                info.brand,
                brand,
                info.addr,
                ip
            );
            if info.brand == *brand && info.addr == *ip {
                return true;
            }
        }
        false
    }

    /// Whether a radar of this brand is known at this address, whichever port
    /// it was found on.
    pub(crate) fn is_radar_active_by_ip(&self, brand: &Brand, ip: &Ipv4Addr) -> bool {
        let radars = self.radars.read().unwrap();
        radars
            .info
            .values()
            .any(|info| info.brand == *brand && info.addr.ip() == ip)
    }

    pub fn new_sk_client_subscription(&self) -> tokio::sync::broadcast::Receiver<SignalKDelta> {
        self.radars.read().unwrap().sk_client_tx.subscribe()
    }

    /// Get the SignalK delta broadcast sender for pushing target updates
    pub fn get_sk_client_tx(&self) -> tokio::sync::broadcast::Sender<SignalKDelta> {
        self.radars.read().unwrap().sk_client_tx.clone()
    }

    /// Get the sender that feeds blobs and revolution ticks to the tracker
    pub fn get_arpa_tx(&self) -> Option<mpsc::Sender<TrackerInput>> {
        self.radars.read().unwrap().arpa_tx.clone()
    }

    /// Set the sender that feeds blobs and revolution ticks to the tracker
    pub fn set_arpa_tx(&self, arpa_tx: mpsc::Sender<TrackerInput>) {
        self.radars.write().unwrap().arpa_tx = Some(arpa_tx);
    }

    /// Get the tracker command sender for MARPA requests and control changes
    pub fn get_tracker_command_tx(&self) -> Option<mpsc::Sender<TrackerCommand>> {
        self.radars.read().unwrap().tracker_command_tx.clone()
    }

    /// Set the tracker command sender for MARPA requests and control changes
    pub fn set_tracker_command_tx(&self, command_tx: mpsc::Sender<TrackerCommand>) {
        self.radars.write().unwrap().tracker_command_tx = Some(command_tx);
    }

    /// Request all radars to switch to transmit mode
    /// This sends a Power=Transmit control update to each radar's control handler
    ///
    /// The second range of a radar with one transmitter is left as it is: it
    /// stands by whenever the radar runs a single range, and asking it to
    /// transmit would switch the radar to dual range every time.
    pub fn request_transmit_all(&self) {
        let radars = self.radars.read().unwrap();
        for (key, info) in radars.info.iter() {
            // Check if radar is in standby (can be switched to transmit)
            if let Some(status) = info.controls.get_status()
                && status == Power::Standby
                && !info.shares_transmitter
            {
                log::info!("Requesting transmit mode for radar '{}'", key);
                let control_value = ControlValue::new(
                    ControlId::Power,
                    serde_json::Value::Number(serde_json::Number::from(Power::Transmit as i32)),
                );
                // Create a dummy reply channel - we don't need the response
                let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);
                if let Err(e) = info
                    .controls
                    .send_to_command_handler(control_value, reply_tx)
                {
                    log::error!("Failed to send transmit command to '{}': {:?}", key, e);
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct Radars {
    pub info: HashMap<String, RadarInfo>,
    pub persistent_data: Persistence,
    sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
    arpa_tx: Option<mpsc::Sender<TrackerInput>>,
    tracker_command_tx: Option<mpsc::Sender<TrackerCommand>>,
}

impl Radars {
    /// Take the radar `key` out of the registry and clear its error alarms.
    /// The caller holds the registry lock, so the clears go out before the
    /// same radar can be found again and raise an alarm of its own.
    fn forget(&mut self, key: &str) -> Option<RadarInfo> {
        let info = self.info.remove(key)?;
        info.controls.retire_radar_error_notifications();
        Some(info)
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Power {
    Off,
    Standby,
    Transmit,
    Preparing,
    Fault,
}

impl fmt::Display for Power {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl Power {
    pub(crate) fn from_value(s: &Value) -> Result<Self, RadarError> {
        match s {
            Value::Number(n) => match n.as_i64() {
                Some(0) => Ok(Power::Off),
                Some(1) => Ok(Power::Standby),
                Some(2) => Ok(Power::Transmit),
                Some(3) => Ok(Power::Preparing),
                Some(4) => Ok(Power::Fault),
                _ => match n.as_f64() {
                    Some(0.) => Ok(Power::Off),
                    Some(1.) => Ok(Power::Standby),
                    Some(2.) => Ok(Power::Transmit),
                    Some(3.) => Ok(Power::Preparing),
                    Some(4.) => Ok(Power::Fault),
                    _ => Err(RadarError::ParseJson(format!("Unknown status: {}", s))),
                },
            },
            Value::String(s) => match s.to_ascii_lowercase().as_str() {
                "0" | "off" => Ok(Power::Off),
                "1" | "standby" => Ok(Power::Standby),
                "2" | "transmit" => Ok(Power::Transmit),
                "3" | "preparing" => Ok(Power::Preparing),
                "4" | "fault" => Ok(Power::Fault),
                _ => Err(RadarError::ParseJson(format!("Unknown status: {}", s))),
            },
            _ => Err(RadarError::ParseJson(format!("Unknown status: {}", s))),
        }
    }
}

/// Decide whether a radar's data loop should enter idle mode, where it drains
/// the spoke socket but skips decoding. Idle is safe when both: the radar is in
/// Standby (so the frames it emits are essentially noise) AND nobody is
/// subscribed to the spoke broadcast (so no one downstream observes the result).
/// `power` is None when the Power control has not yet been reported by the radar
/// — treated as non-idle so the first frames after startup are always decoded.
///
/// Brand-agnostic: any brand whose radar keeps emitting spokes in Standby can
/// gate its decode on [`RadarInfo::is_idle`] and refresh it via
/// [`RadarInfo::refresh_idle_flag`]. If a radar simply stops emitting in
/// Standby, the gate never triggers and is a harmless no-op.
///
/// CARE: `spoke_receiver_count` is the spoke-broadcast WebSocket subscriber
/// count only. ARPA does not subscribe to that broadcast — it consumes blobs
/// over a separate mpsc channel, and idle skips the blob detection that feeds
/// it. So a radar tracking ARPA targets with no GUI viewer counts as zero here
/// and would idle, silently killing tracking. Before widening this predicate to
/// the transmit-but-unwatched case, fold in an active-tracker signal so an
/// ARPA-tracked radar stays awake. See docs/internals/radar-status.md.
pub(crate) fn should_idle(power: Option<i32>, spoke_receiver_count: usize) -> bool {
    let standby = power.map(|p| p == Power::Standby as i32).unwrap_or(false);
    standby && spoke_receiver_count == 0
}

/// Decide whether a radar that has been silent for `silence` should have its
/// power state forced to [`Power::Off`]. True once the silence reaches
/// [`SharedRadars::RADAR_SILENCE_TIMEOUT`] and the radar is not already Off.
/// `current_power` is `None` when the Power control has never been reported —
/// still forced Off, since a radar that has said nothing at all for that long
/// is powered off from the operator's point of view.
fn should_power_off(silence: Duration, current_power: Option<i32>) -> bool {
    silence >= SharedRadars::RADAR_SILENCE_TIMEOUT && current_power != Some(Power::Off as i32)
}

/// The brands the locator listens for; see [`SharedRadars::listen_for`].
#[derive(Debug, PartialEq)]
pub(crate) enum ListenFor {
    Every,
    Only(HashSet<Brand>),
}

impl ListenFor {
    pub(crate) fn includes(&self, brand: Brand) -> bool {
        match self {
            ListenFor::Every => true,
            ListenFor::Only(brands) => brands.contains(&brand),
        }
    }

    pub(crate) fn any(&self) -> bool {
        match self {
            ListenFor::Every => true,
            ListenFor::Only(brands) => !brands.is_empty(),
        }
    }
}

/// Whether a radar of `brand` stays listed however long it is silent; see
/// [`should_forget`].
fn kept_while_silent(brand: &Brand) -> bool {
    *brand == Brand::Raymarine
}

/// Decide whether an antenna whose ranges have been silent for `silences`
/// should be forgotten: once every range has been silent for
/// [`SharedRadars::RADAR_FORGET_TIMEOUT`]. A Raymarine radar is kept: a
/// silent one may be asleep, and only its Power control can wake it. The
/// search for radars that a forgotten one restarts would instead wake it
/// unasked, undoing an MFD's Off.
fn should_forget(brand: &Brand, silences: &[Duration]) -> bool {
    !kept_while_silent(brand)
        && silences
            .iter()
            .all(|s| *s >= SharedRadars::RADAR_FORGET_TIMEOUT)
}

/// What became of a control request; see
/// [`CommonRadar::process_control_update`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CommandOutcome {
    /// The request was carried out, or handed to the radar.
    Done,
    /// The request did not reach the radar and the client was told why.
    Refused,
}

/// The dual-range ids a transmit claim is keyed on: the primary range and,
/// on a dual-range radar, the secondary one.
pub(crate) const DUAL_RANGE_A: i32 = 0;
pub(crate) const DUAL_RANGE_B: i32 = 1;

/// Which range's transmit is mayara's to stand down, for brands whose radar
/// keeps transmitting until a client tells it to stop (Furuno, Garmin). The
/// claim is the dual-range id a client asked to Transmit through mayara; a
/// transmit started by any other controller is never claimed, so standing it
/// down is never on the table.
///
/// After a client's control request for `range` has reached the radar: a
/// Transmit request claims that range, any other Power request gives the
/// claim up, anything else leaves it alone.
pub(crate) fn transmit_claim_after_request(
    current: Option<i32>,
    range: i32,
    cv: &ControlValue,
) -> Option<i32> {
    match requested_power(cv) {
        Some(Power::Transmit) => Some(range),
        Some(_) => None,
        None => current,
    }
}

/// The power state a control request asks for, if it is a Power request with
/// a value mayara knows.
pub(crate) fn requested_power(cv: &ControlValue) -> Option<Power> {
    if cv.id != ControlId::Power {
        return None;
    }
    cv.as_value().ok().and_then(|v| Power::from_value(&v).ok())
}

pub(crate) fn asks_to_transmit(cv: &ControlValue) -> bool {
    requested_power(cv) == Some(Power::Transmit)
}

/// After the radar reported its power: the claim ends once the radar is in
/// Standby or Off, whoever put it there. Preparing is the radar warming or
/// spinning up on the way to the Transmit we asked for, and keeps the claim.
pub(crate) fn transmit_claim_after_report(current: Option<i32>, reported: Power) -> Option<i32> {
    match reported {
        Power::Standby | Power::Off => None,
        _ => current,
    }
}

/// Decide whether one antenna should be let go so it can stand down. Each
/// entry is one range: its `AutoStandby` period (`None` = off) and how long
/// nobody has watched it. The ranges of a dual-range radar share the antenna,
/// so every one of them must agree: a range set to Off, or watched more
/// recently than its period, holds the whole antenna up.
///
/// "Watched" is the spoke-broadcast subscriber count, plus a client's request
/// for Transmit ([`SharedRadars::note_client_request`]), by design: other
/// control PUTs and REST reads do not keep a radar transmitting, and neither does ARPA
/// tracking or an armed guard zone — a radar nobody is looking at stands down
/// even while it is tracking. See docs/internals/radar-status.md.
fn antenna_should_stand_down(ranges: &[(Option<Duration>, Duration)]) -> bool {
    !ranges.is_empty()
        && ranges
            .iter()
            .all(|(period, unwatched)| period.is_some_and(|period| *unwatched >= period))
}

// The actual values are not arbitrary: these are the exact values as reported
// by HALO radars, simplifying the navico::report code.
#[derive(Copy, Clone, Debug, Primitive, PartialEq)]
pub enum DopplerMode {
    None = 0,
    Both = 1,
    Approaching = 2,
}

impl fmt::Display for DopplerMode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

pub const BLOB_HISTORY_COLORS: u8 = 32;
const OPAQUE: u8 = 255;

/// Build the default legend for a radar.
///
/// `doppler_levels` is the number of intensity sub-levels **per direction**:
/// - `0` — no Doppler (HD, plain xHD)
/// - `1` — single flat Doppler color per direction (Navico HALO)
/// - `4` — 4-level brightness gradient per direction (Garmin Fantom)
///
/// `static_background` tells what comes between those and the echoes.
pub(crate) fn build_legend(
    targets: &TargetMode,
    doppler_levels: u8,
    has_rain_class: bool,
    pixel_values: u8,
    static_background: StaticBackgroundLayout,
) -> Legend {
    let mut legend = Legend {
        pixels: Vec::new(),
        pixel_colors: 0,
        history_start: 0,
        doppler_approaching: None,
        doppler_receding: None,
        doppler_rain: None,
        strong_return: 0,
        medium_return: 0,
        low_return: 0,
        static_background: None,
    };

    let rain_levels: u8 = if has_rain_class && doppler_levels > 0 {
        doppler_levels
    } else {
        0
    };
    let doppler_total = doppler_levels * 2 + rain_levels;

    // Calculate extra colors needed for special purposes
    let static_levels = static_background.entries();
    let pixel_values = min(
        pixel_values,
        u8::MAX
            - if *targets != TargetMode::None {
                BLOB_HISTORY_COLORS
            } else {
                0
            }
            - 1 // transparent/none color
            - static_levels
            - doppler_total,
    );

    // No return is transparent (black)
    legend.pixels.push(Lookup {
        r#type: PixelType::Normal,
        color: Color::from("#00000000"),
    });
    legend.pixel_colors = pixel_values;
    if pixel_values == 0 {
        return legend;
    }

    let pixels_with_color = pixel_values - 1;
    let one_third = pixels_with_color / 3;
    let two_thirds = one_third * 2;
    legend.low_return = max(1, one_third / 3);
    legend.medium_return = one_third;
    legend.strong_return = two_thirds;

    for v in 1..pixel_values {
        legend.pixels.push(Lookup {
            r#type: PixelType::Normal,
            color: Color {
                // red starts at 2/3 and peaks at end
                r: if v >= two_thirds {
                    (255.0 * (v - two_thirds) as f64 / one_third as f64) as u8
                } else {
                    0
                },
                // green starts at 1/3 and peaks at 2/3
                g: if v >= one_third && v < two_thirds {
                    (255.0 * (v - one_third) as f64 / one_third as f64) as u8
                } else if v >= two_thirds {
                    (255.0 * (pixels_with_color - v) as f64 / one_third as f64) as u8
                } else {
                    0
                },
                // blue peaks at 1/3
                b: if v < one_third {
                    (255.0 * v as f64 / one_third as f64) as u8
                } else if v >= one_third && v < two_thirds {
                    (255.0 * (two_thirds - v) as f64 / one_third as f64) as u8
                } else {
                    0
                },
                a: OPAQUE,
            },
        });
    }

    if static_background == StaticBackgroundLayout::Unused {
        legend.pixels.push(Lookup {
            r#type: PixelType::History,
            color: Color::from("#505050"),
        });
    }
    if static_background == StaticBackgroundLayout::Shades {
        // The buff that charts paint land in, dim to bright
        const WEAKEST: [f64; 3] = [58.0, 50.0, 36.0];
        const STRONGEST: [f64; 3] = [214.0, 190.0, 140.0];
        legend.static_background = Some(legend.pixels.len() as u8);
        for level in 0..static_levels {
            let t = f64::from(level) / f64::from(static_levels - 1);
            let mix = |i: usize| (WEAKEST[i] + (STRONGEST[i] - WEAKEST[i]) * t) as u8;
            legend.pixels.push(Lookup {
                r#type: PixelType::StaticBackground,
                color: Color {
                    r: mix(0),
                    g: mix(1),
                    b: mix(2),
                    a: OPAQUE,
                },
            });
        }
    }

    if doppler_levels > 0 {
        let approaching_start = legend.pixels.len() as u8;
        for i in 0..doppler_levels {
            let brightness = if doppler_levels == 1 {
                255
            } else {
                // Dim → bright gradient: 64, 128, 191, 255 for 4 levels
                64 + (i as u16 * 191 / (doppler_levels as u16 - 1)) as u8
            };
            legend.pixels.push(Lookup {
                r#type: PixelType::DopplerApproaching,
                color: Color {
                    r: brightness,
                    g: 0,
                    b: brightness,
                    a: OPAQUE,
                }, // Purple at varying brightness
            });
        }
        legend.doppler_approaching = Some((approaching_start, doppler_levels));

        let receding_start = legend.pixels.len() as u8;
        for i in 0..doppler_levels {
            let brightness = if doppler_levels == 1 {
                255
            } else {
                64 + (i as u16 * 191 / (doppler_levels as u16 - 1)) as u8
            };
            legend.pixels.push(Lookup {
                r#type: PixelType::DopplerReceding,
                color: Color {
                    r: 0,
                    g: brightness,
                    b: 0,
                    a: OPAQUE,
                }, // Green at varying brightness
            });
        }
        legend.doppler_receding = Some((receding_start, doppler_levels));

        if rain_levels > 0 {
            let rain_start = legend.pixels.len() as u8;
            for i in 0..rain_levels {
                let brightness = if rain_levels == 1 {
                    255
                } else {
                    64 + (i as u16 * 191 / (rain_levels as u16 - 1)) as u8
                };
                legend.pixels.push(Lookup {
                    r#type: PixelType::DopplerRain,
                    color: Color {
                        r: 0,
                        g: 0,
                        b: brightness,
                        a: OPAQUE,
                    }, // Blue at varying brightness
                });
            }
            legend.doppler_rain = Some((rain_start, rain_levels));
        }
    }

    if *targets != TargetMode::None {
        legend.history_start = legend.pixels.len() as u8;
        const START_DENSITY: u8 = 255; // Target trail starts as white
        const END_DENSITY: u8 = 63; // Ends as gray
        const DELTA_INTENSITY: u8 = (START_DENSITY - END_DENSITY) / BLOB_HISTORY_COLORS;
        let mut density = START_DENSITY;
        for _history in 0..BLOB_HISTORY_COLORS {
            let color = Color {
                r: density,
                g: density,
                b: density,
                a: OPAQUE,
            };
            density -= DELTA_INTENSITY;
            legend.pixels.push(Lookup {
                r#type: PixelType::History,
                color,
            });
        }
    }

    log::debug!("Created legend {:?}", legend);
    legend
}

/// The legend of a radar that is not stationary.
#[cfg(test)]
pub(crate) fn default_legend(
    targets: &TargetMode,
    doppler_levels: u8,
    has_rain_class: bool,
    pixel_values: u8,
) -> Legend {
    build_legend(
        targets,
        doppler_levels,
        has_rain_class,
        pixel_values,
        StaticBackgroundLayout::Absent,
    )
}

pub(crate) struct CommonRadar {
    pub key: String,
    pub info: RadarInfo,
    radars: SharedRadars,
    pub control_update_rx: broadcast::Receiver<ControlUpdate>,
    pub replay: bool,

    // Common state so we can process spokes
    trails: TrailBuffer,
    blob_detector: Option<BlobDetector>,
    /// Fixed echoes, kept from the blob detector and given their own color
    /// (stationary installations only).
    fixed_echoes: Option<FixedEchoes>,
    /// Where the tracker asks `fixed_echoes` to spare its targets.
    held_spots: HeldSpots,
    arpa_tx: Option<mpsc::Sender<TrackerInput>>,
    /// Puts the picture clients get on the image resolution chosen.
    picture: Option<SpokeResampler>,
    /// The last angle sent in the picture, to start a batch on each turn.
    prev_picture_angle: u32,
    spoke_message: Option<RadarMessage>,
    /// Part of the turn, in spoke angles, that the current batch covers. Not
    /// a count of its spokes: a radar with sparse spokes, such as a Furuno,
    /// sends one for every ten or so angles, and a resampled picture carries
    /// more than the radar sent.
    batch_sweep: usize,
    spoke_time: u64,
    prev_angle: SpokeBearing,
    spoke_count: u32,
    max_spoke_length: u32,
    /// Whether the last spoke came with the radar's own heading.
    last_spoke_had_radar_heading: bool,
    /// Where the last spoke put the antenna
    last_spoke_position: Option<GeoPosition>,

    /// Minimum `batch_sweep` before `send_spoke_message` actually broadcasts
    /// the accumulated batch. `0` disables batching (the default) so brands
    /// that already emit a reasonable number of spokes per UDP frame —
    /// Navico's 32, Furuno's variable, etc. — are unchanged. Brands that
    /// emit 1 spoke per UDP packet (Raymarine Quantum / Garmin Fantom) set
    /// this higher so each broadcast carries roughly 1/32 of a revolution,
    /// amortising the per-message compression / WebSocket framing cost.
    /// Set via `set_spoke_batch_threshold()` at receiver construction.
    spoke_batch_threshold: usize,

    /// Range of the spokes currently sitting in the un-flushed batch. Used
    /// in `add_spoke` to detect a mid-batch range change and force-flush
    /// before mixing two ranges into one broadcast message.
    batch_range: Option<u32>,

    // Exclusion zones (stationary installations only)
    exclusion_zones: [Option<crate::config::ExclusionZone>; 4],
    exclusion_rects: [Option<crate::config::ExclusionRect>; 4],
    exclusion_mask: Option<exclusion::ExclusionMask>,
    current_exclusion_range: u32,
    current_exclusion_spoke_len: usize,
}

impl CommonRadar {
    pub fn new(
        _args: &Cli,
        key: String,
        info: RadarInfo,
        radars: SharedRadars,
        control_update_rx: broadcast::Receiver<ControlUpdate>,
        replay: bool,
        arpa_tx: Option<mpsc::Sender<TrackerInput>>,
    ) -> Self {
        let trails = TrailBuffer::new(&info);
        let spoke_message = None;
        let picture = info
            .picture
            .map(|picture| SpokeResampler::new(info.spokes_per_revolution, picture.grid.spokes));

        // Create blob detector if ARPA mode is enabled
        let blob_detector = if info.targets == TargetMode::Arpa {
            log::info!(
                "{}: BlobDetector created with threshold={} (strong return), spokes={}",
                key,
                info.legend.strong_return,
                info.spokes_per_revolution
            );
            let mut detector =
                BlobDetector::new(info.spokes_per_revolution, info.legend.strong_return);
            detector.set_doppler(
                info.legend.doppler_approaching,
                info.legend.doppler_receding,
            );
            // Initialize guard zones from current control values
            detector.set_guard_zone_1(info.controls.guard_zone(&ControlId::GuardZone1));
            detector.set_guard_zone_2(info.controls.guard_zone(&ControlId::GuardZone2));
            Some(detector)
        } else {
            None
        };

        let fixed_echoes = info
            .stationary
            .then(|| FixedEchoes::new(info.spokes_per_revolution));

        // Initialize exclusion zones from control values (stationary only)
        let exclusion_zones = [
            info.controls.exclusion_zone(&ControlId::ExclusionZone1),
            info.controls.exclusion_zone(&ControlId::ExclusionZone2),
            info.controls.exclusion_zone(&ControlId::ExclusionZone3),
            info.controls.exclusion_zone(&ControlId::ExclusionZone4),
        ];

        // Initialize rectangular exclusion zones from control values (stationary only)
        let exclusion_rects = [
            info.controls.exclusion_rect(&ControlId::ExclusionRect1),
            info.controls.exclusion_rect(&ControlId::ExclusionRect2),
            info.controls.exclusion_rect(&ControlId::ExclusionRect3),
            info.controls.exclusion_rect(&ControlId::ExclusionRect4),
        ];

        CommonRadar {
            key,
            info,
            radars,
            control_update_rx,
            replay,
            trails,
            blob_detector,
            fixed_echoes,
            held_spots: HeldSpots::default(),
            arpa_tx,
            picture,
            prev_picture_angle: 0,
            spoke_message,
            batch_sweep: 0,
            spoke_time: 0,
            prev_angle: 0,
            spoke_count: 0,
            max_spoke_length: 0,
            last_spoke_had_radar_heading: false,
            last_spoke_position: None,
            spoke_batch_threshold: 0,
            batch_range: None,
            exclusion_zones,
            exclusion_rects,
            exclusion_mask: None,
            current_exclusion_range: 0,
            current_exclusion_spoke_len: 0,
        }
    }

    pub(crate) fn update(&mut self) {
        if let Some(ref mut detector) = self.blob_detector {
            let legend = &self.info.legend;
            detector.set_doppler(legend.doppler_approaching, legend.doppler_receding);
        }
        self.radars.update(&mut self.info);
    }

    pub(crate) fn refresh_user_names(&self) {
        self.radars.refresh_user_names();
    }

    //
    // Once the ranges are set non-zero the radar is findable by the GUI
    //
    pub(crate) fn set_ranges(&mut self, ranges: Ranges) {
        if self.info.ranges.is_empty() && !ranges.is_empty() {
            log::info!(
                "{}: supports ranges {} and is now findable in GUI",
                self.key,
                ranges
            );
        }
        self.info.ranges = ranges;
        self.info.controls.set_valid_ranges(&self.info.ranges);
        self.update();
    }

    ///
    /// Received a control update from the (web) client over the receiver channel
    ///
    /// `Err` means the receiver cannot go on. A request the radar did not
    /// get, with the client told why, is `Ok(CommandOutcome::Refused)`.
    pub async fn process_control_update<T: CommandSender>(
        &mut self,
        control_update: ControlUpdate,
        command_sender: &mut Option<T>,
    ) -> Result<CommandOutcome, RadarError> {
        let cv = control_update.control_value;
        let reply_tx = control_update.reply_tx;

        match cv.id.get_destination() {
            ControlDestination::Internal | ControlDestination::ReadOnly => {
                panic!("{:?} should not be sent to radar receiver", cv)
            }
            ControlDestination::Trail | ControlDestination::Target => {
                // Update blob detector guard zones when those controls change
                if let Some(ref mut detector) = self.blob_detector {
                    match cv.id {
                        ControlId::GuardZone1 => {
                            detector.set_guard_zone_1(
                                self.info.controls.guard_zone(&ControlId::GuardZone1),
                            );
                        }
                        ControlId::GuardZone2 => {
                            detector.set_guard_zone_2(
                                self.info.controls.guard_zone(&ControlId::GuardZone2),
                            );
                        }
                        _ => {}
                    }
                }

                // Update exclusion zones when those controls change
                match cv.id {
                    ControlId::ExclusionZone1 => {
                        self.exclusion_zones[0] = self
                            .info
                            .controls
                            .exclusion_zone(&ControlId::ExclusionZone1);
                        self.current_exclusion_range = 0; // Force mask rebuild
                    }
                    ControlId::ExclusionZone2 => {
                        self.exclusion_zones[1] = self
                            .info
                            .controls
                            .exclusion_zone(&ControlId::ExclusionZone2);
                        self.current_exclusion_range = 0;
                    }
                    ControlId::ExclusionZone3 => {
                        self.exclusion_zones[2] = self
                            .info
                            .controls
                            .exclusion_zone(&ControlId::ExclusionZone3);
                        self.current_exclusion_range = 0;
                    }
                    ControlId::ExclusionZone4 => {
                        self.exclusion_zones[3] = self
                            .info
                            .controls
                            .exclusion_zone(&ControlId::ExclusionZone4);
                        self.current_exclusion_range = 0;
                    }
                    ControlId::ExclusionRect1 => {
                        self.exclusion_rects[0] = self
                            .info
                            .controls
                            .exclusion_rect(&ControlId::ExclusionRect1);
                        self.current_exclusion_range = 0; // Force mask rebuild
                    }
                    ControlId::ExclusionRect2 => {
                        self.exclusion_rects[1] = self
                            .info
                            .controls
                            .exclusion_rect(&ControlId::ExclusionRect2);
                        self.current_exclusion_range = 0;
                    }
                    ControlId::ExclusionRect3 => {
                        self.exclusion_rects[2] = self
                            .info
                            .controls
                            .exclusion_rect(&ControlId::ExclusionRect3);
                        self.current_exclusion_range = 0;
                    }
                    ControlId::ExclusionRect4 => {
                        self.exclusion_rects[3] = self
                            .info
                            .controls
                            .exclusion_rect(&ControlId::ExclusionRect4);
                        self.current_exclusion_range = 0;
                    }
                    _ => {}
                }

                // Handle ARPA/target tracking and exclusion zone controls directly
                match cv.id {
                    ControlId::GuardZone1 | ControlId::GuardZone2 => {
                        self.update();
                        // Send to hardware if the brand supports it (e.g. Furuno).
                        // Mayara evaluates the zone itself either way, so an
                        // unreachable radar keeps a working guard zone; only the
                        // optional hardware copy is skipped.
                        if let Some(command_sender) = command_sender
                            .as_mut()
                            .filter(|_| self.info.controls.command_reachable())
                        {
                            match command_sender.set_control(&cv, &self.info.controls).await {
                                Ok(()) => {}
                                Err(RadarError::CannotSetControlId(_)) => {}
                                Err(e) => {
                                    log::warn!(
                                        "{}: guard zone hardware sync failed: {}",
                                        self.key,
                                        e
                                    );
                                }
                            }
                        }
                        return Ok(CommandOutcome::Done);
                    }
                    ControlId::ArpaDetectMaxSpeed
                    | ControlId::ArpaShowAcquiring
                    | ControlId::ColorFixedEchoes
                    | ControlId::DopplerAutoTrack => {
                        let value = cv.as_value()?;
                        let result = self
                            .info
                            .controls
                            .set_value(&cv.id, value)
                            .map(|_| ())
                            .map_err(RadarError::ControlError);
                        if result.is_ok() {
                            self.update(); // Persist the change
                        }
                        return result.map(|()| CommandOutcome::Done);
                    }
                    ControlId::ExclusionZone1
                    | ControlId::ExclusionZone2
                    | ControlId::ExclusionZone3
                    | ControlId::ExclusionZone4
                    | ControlId::ExclusionRect1
                    | ControlId::ExclusionRect2
                    | ControlId::ExclusionRect3
                    | ControlId::ExclusionRect4 => {
                        self.update();
                        return Ok(CommandOutcome::Done);
                    }
                    ControlId::ClearTargets => {
                        if let Some(tx) = self.radars.get_tracker_command_tx() {
                            let _ = tx.try_send(TrackerCommand::ClearTargets {
                                radar_key: self.key.clone(),
                            });
                        }
                        return Ok(CommandOutcome::Done);
                    }
                    _ => {}
                }

                match self.trails.set_control_value(&self.info.controls, &cv) {
                    Ok(()) => {
                        return Ok(CommandOutcome::Done);
                    }
                    Err(e) => {
                        return self
                            .info
                            .controls
                            .send_error_to_client(reply_tx, &cv, &e)
                            .await
                            .map(|()| CommandOutcome::Refused);
                    }
                };
            }
            ControlDestination::Command => {
                // A radar we cannot reach swallows commands silently: the
                // datagram is routed away and both connect() and send()
                // succeed. Refuse the set instead, so the client is told why
                // rather than watching the control snap back.
                if !self.info.controls.command_reachable() {
                    let e = RadarError::CannotReachRadar(
                        *self.info.send_command_addr.ip(),
                        self.info.nic_addr,
                    );
                    return self
                        .info
                        .controls
                        .send_error_to_client(reply_tx, &cv, &e)
                        .await
                        .map(|()| CommandOutcome::Refused);
                }
                if let Some(command_sender) = command_sender {
                    if let Err(e) = command_sender.set_control(&cv, &self.info.controls).await {
                        return self
                            .info
                            .controls
                            .send_error_to_client(reply_tx, &cv, &e)
                            .await
                            .map(|()| CommandOutcome::Refused);
                    } else {
                        self.info.controls.set_refresh(&cv.id);
                    }
                } else {
                    // Without this branch a PUT against a radar whose brand
                    // module has not yet wired up its command channel
                    // silently disappears with HTTP 200, which has cost
                    // contributors many hours of misdiagnosis (issue #228).
                    log::warn!(
                        "{}: control PUT {:?}={:?} dropped — command channel \
                         not initialised yet for this radar",
                        self.key,
                        cv.id,
                        cv.value
                    );
                    return self
                        .info
                        .controls
                        .send_error_to_client(reply_tx, &cv, &RadarError::NotConnected)
                        .await
                        .map(|()| CommandOutcome::Refused);
                }
            }
        }

        Ok(CommandOutcome::Done)
    }

    /// Begin (or continue) a spoke-batch. Idempotent: if a batch is already
    /// open it stays open so the next `add_spoke` call appends to it. Brands
    /// call this once at the start of each UDP frame just like before — the
    /// idempotence is what lets `spoke_batch_threshold > 0` accumulate
    /// across multiple frames without losing the partial batch.
    pub fn new_spoke_message(&mut self) {
        if self.spoke_message.is_none() {
            self.spoke_message = Some(RadarMessage::new());
            self.spoke_time = spoke_clock_ms();
        }
    }

    /// Set the minimum part of a turn, in spoke angles, per broadcast
    /// message. `0` (the default) means every `send_spoke_message` flushes.
    /// Larger values batch spokes across UDP frames; the batch is also
    /// force-flushed on revolution wrap or range change in `add_spoke`,
    /// so the trailing partial batch of each revolution is shipped as-is.
    pub fn set_spoke_batch_threshold(&mut self, threshold: usize) {
        self.spoke_batch_threshold = threshold;
    }

    /// Drop the current batch onto the broadcast channel and reset the
    /// batch-range tracker. No-op if there's no active batch.
    fn flush_spoke_message(&mut self) {
        if let Some(message) = self.spoke_message.take()
            && !message.spokes.is_empty()
        {
            self.info.broadcast_radar_message(message);
        }
        self.batch_range = None;
        self.batch_sweep = 0;
    }

    /// The grid of the image resolution chosen; `None` sends the spokes as
    /// they are.
    fn picture_grid(&self) -> Option<Grid> {
        let picture = self.info.picture?;
        let index = self
            .info
            .controls
            .get(&ControlId::ImageResolution)
            .and_then(|c| c.value)
            .unwrap_or(0.) as usize;
        picture.resolutions.get(index).and_then(|(_, grid)| *grid)
    }

    /// Add a resampled spoke to the batch, starting a new batch on a new
    /// range or turn as `add_spoke` does for the spokes it resamples. A batch
    /// `add_spoke` has only just started is kept, with its time.
    fn push_picture_spoke(&mut self, spoke: Spoke) {
        let batch_has_spokes = self
            .spoke_message
            .as_ref()
            .is_some_and(|m| !m.spokes.is_empty());
        if batch_has_spokes
            && (self.batch_range.is_some_and(|r| r != spoke.range)
                || spoke.angle < self.prev_picture_angle)
        {
            self.flush_spoke_message();
        }
        self.prev_picture_angle = spoke.angle;
        self.new_spoke_message();
        self.batch_range = Some(spoke.range);
        if let Some(message) = &mut self.spoke_message {
            message.spokes.push(spoke);
        }
    }

    /// Refresh exclusion mask when range or spoke length changes.
    /// Only applies to stationary installations.
    fn refresh_exclusion_mask(&mut self, range: u32, spoke_len: usize) {
        if !self.info.stationary {
            return;
        }

        // Check if we need to rebuild the mask
        if range == self.current_exclusion_range
            && spoke_len == self.current_exclusion_spoke_len
            && self.exclusion_mask.is_some()
        {
            return;
        }

        self.current_exclusion_range = range;
        self.current_exclusion_spoke_len = spoke_len;

        // Collect enabled sector zones
        let active_zones: Vec<exclusion::ExclusionZoneInternal> = self
            .exclusion_zones
            .iter()
            .filter_map(|z| z.as_ref())
            .filter(|z| z.enabled)
            .map(|z| {
                exclusion::zone_to_internal(z, self.info.spokes_per_revolution, range, spoke_len)
            })
            .collect();

        // Collect enabled rectangular zones
        let active_rects: Vec<exclusion::ExclusionRectInternal> = self
            .exclusion_rects
            .iter()
            .filter_map(|r| r.as_ref())
            .filter(|r| r.enabled)
            .map(exclusion::rect_to_internal)
            .collect();

        if active_zones.is_empty() && active_rects.is_empty() {
            self.exclusion_mask = None;
            return;
        }

        log::debug!(
            "{}: Building exclusion mask for {} sector zones + {} rects, range={}m, spoke_len={}",
            self.key,
            active_zones.len(),
            active_rects.len(),
            range,
            spoke_len
        );

        self.exclusion_mask = Some(exclusion::ExclusionMask::new(
            &active_zones,
            &active_rects,
            self.info.spokes_per_revolution,
            spoke_len,
            range,
        ));
    }

    pub(crate) fn add_spoke(
        &mut self,
        range: u32,
        angle: SpokeBearing,
        heading: Option<u16>,
        mut generic_spoke: GenericSpoke,
    ) {
        // Every buffer below is sized per angle of this radar.
        if angle >= self.info.spokes_per_revolution {
            log::debug!("{}: spoke angle {} out of range; dropped", self.key, angle);
            return;
        }
        // Refresh exclusion mask before borrowing spoke_message
        if self.info.stationary {
            self.refresh_exclusion_mask(range, generic_spoke.len());
        }
        let picture_grid = self.picture_grid();
        let mut picture = Vec::new();

        // End the current batch BEFORE pushing this spoke if:
        //   - range changed (would mix two ranges into one broadcast), or
        //   - the revolution wrapped (would mix end-of-old and start-of-new
        //     revolution into one broadcast).
        // In both cases this spoke belongs to a fresh batch.
        let range_changed = self.batch_range.is_some_and(|r| r != range);
        let rev_wrapped = angle < self.prev_angle && self.spoke_message.is_some();
        if rev_wrapped {
            // Publish per-revolution stats describing the rev that just
            // finished, before the batch carrying them is flushed.
            let ms = self.info.full_rotation();
            self.trails.set_rotation_speed(ms);
            log::debug!("spoke_count = {}", self.spoke_count);
            self.info
                .controls
                .set_value(&ControlId::Spokes, Value::Number(self.spoke_count.into()))
                .unwrap();
            self.info
                .controls
                .set_value(
                    &ControlId::SpokeLength,
                    Value::Number(self.max_spoke_length.into()),
                )
                .unwrap();
            self.spoke_count = 0;
            self.max_spoke_length = 0;

            // The tracker's revolution clock has to follow the antenna. Its
            // lost, delete and deduplication timeouts are all counted in
            // revolutions, and in open water a whole sweep can pass without
            // a single echo to carry the count forward.
            self.info
                .mark_revolution_at(now_millis(), self.last_spoke_had_radar_heading);
            if self.blob_detector.is_some()
                && let Some(ref arpa_tx) = self.arpa_tx
            {
                let (radar_position, missing) = self.info.tracking_inputs();
                // The spokes placed the echoes from where they put the
                // antenna, so the targets are told from there too.
                let radar_position = self.last_spoke_position.or(radar_position);
                // Always, not only while tracking is in use: a client greys
                // out what needs tracking before anyone tries it.
                self.info.set_target_tracking(missing);
                let tick = TrackerInput::Revolution {
                    radar_key: self.key.clone(),
                    radar_position,
                    missing,
                    tracking_requested: self.info.tracking_requested(),
                    show_acquiring: self.info.controls.arpa_show_acquiring(),
                    held_spots: self.held_spots.clone(),
                };
                // A dropped blob costs one echo; a dropped tick slows the
                // clock itself, so say so rather than losing it silently.
                if arpa_tx.try_send(tick).is_err() {
                    log::warn!("{}: tracker busy, revolution not counted", self.key);
                }
            }
        }
        if range_changed || rev_wrapped {
            self.flush_spoke_message();
        }

        // Ensure a batch exists for the spoke we're about to push (creates
        // a fresh one if we just flushed, or reuses the existing one).
        self.new_spoke_message();
        self.batch_range = Some(range);
        // At least one per spoke, so that a batch also fills up while the
        // antenna stands still.
        self.batch_sweep += if self.batch_sweep == 0 {
            1
        } else {
            usize::from(angle.saturating_sub(self.prev_angle)).max(1)
        };

        if let Some(message) = &mut self.spoke_message {
            // Apply exclusion zones for stationary installations
            // Pixels in exclusion zones are set to 0 (transparent)
            if let Some(ref mask) = self.exclusion_mask {
                for (pixel_idx, pixel) in generic_spoke.iter_mut().enumerate() {
                    if mask.is_excluded(angle, pixel_idx) {
                        *pixel = 0;
                    }
                }
            }

            if log::log_enabled!(log::Level::Trace) {
                // Verify spoke contains legal values
                let max_value = self.info.legend.pixels.len() as u8;
                for pixel in generic_spoke.iter_mut() {
                    if *pixel >= max_value {
                        log::error!(
                            "{}: Spoke contains value {} which is >= {}",
                            self.key,
                            *pixel,
                            max_value
                        );
                        *pixel = 0;
                    }
                }
            }
            let mut spoke = to_protobuf_spoke(
                self.info.spokes_per_revolution,
                range,
                angle,
                heading,
                Some(self.spoke_time),
                generic_spoke,
            );
            apply_antenna_offset(
                &mut spoke,
                &self.info.controls,
                self.info.spokes_per_revolution as usize,
            );
            self.spoke_count += 1;
            self.max_spoke_length = max(self.max_spoke_length, spoke.data.len() as u32);
            self.last_spoke_had_radar_heading = heading.is_some();
            // `None` when the position is lost: a report must not go on
            // from where the antenna was.
            self.last_spoke_position = spoke_position(&spoke);

            if let Some(fixed) = &mut self.fixed_echoes {
                let strong_return = self.info.legend.strong_return;
                fixed.learn(&spoke, self.held_spots.get(), strong_return);
            }

            // Feed spoke to blob detector for target tracking
            if let Some(ref mut detector) = self.blob_detector {
                let completed_blobs = match &self.fixed_echoes {
                    Some(fixed) => detector.process_spoke(&fixed.hide(&spoke)),
                    None => detector.process_spoke(&spoke),
                };

                if !completed_blobs.is_empty()
                    && let Some(ref arpa_tx) = self.arpa_tx
                {
                    let max_speed_mode = self.info.controls.arpa_detect_max_speed();
                    let max_target_speed_ms = SpokeContext::max_speed_from_mode(max_speed_mode);

                    for blob in &completed_blobs {
                        let ctx = SpokeContext {
                            time: spoke.time.unwrap_or(self.spoke_time),
                            range: spoke.range,
                            bearing: spoke.bearing.map(|b| b as u16),
                            lat: spoke.lat,
                            lon: spoke.lon,
                            spokes_per_revolution: self.info.spokes_per_revolution,
                            spoke_len: spoke.data.len(),
                            angle: spoke.angle as u16,
                            max_target_speed_ms,
                            doppler_auto_track: self.info.controls.doppler_auto_track(),
                            show_acquiring: self.info.controls.arpa_show_acquiring(),
                            stationary: self.info.stationary,
                        };
                        let msg = BlobMessage {
                            radar_key: self.key.clone(),
                            blob: blob.clone(),
                            context: ctx,
                        };
                        let _ = arpa_tx.try_send(TrackerInput::Blob(msg));
                    }
                }
            }

            // Per-spoke heading from the radar's inline bearing is NOT fed
            // back to navdata. The radar typically receives its heading
            // from N2K and re-emits it once per spoke; pushing it into
            // set_heading_true would race the authoritative compass source
            // (typically YDEN02 / direct N2K) on `navigation.headingTrue`
            // and saturate downstream subscribers with kHz-rate updates.
            // The PPI still uses `spoke.bearing` directly for rotation, so
            // dropping this feed is invisible to single-radar displays.

            // Always broadcast spoke to clients
            self.trails
                .update_trails(&mut spoke, &self.info.legend, &self.info.controls);
            // Last, for the trails and the tracker want echo strengths
            if let Some(fixed) = &self.fixed_echoes
                && self.info.controls.color_fixed_echoes()
            {
                fixed.color(&mut spoke.data, &self.info.legend);
            }
            match &mut self.picture {
                Some(resampler) => {
                    picture = resampler.push(spoke, picture_grid, &self.info.legend);
                }
                None => message.spokes.push(spoke),
            }

            if ((self.prev_angle + 1) % self.info.spokes_per_revolution) != angle {
                let missing_spokes = ((angle as u32 + self.info.spokes_per_revolution as u32)
                    - self.prev_angle as u32
                    - 1)
                    % self.info.spokes_per_revolution as u32;
                log::trace!(
                    "{}: Spoke angle {} is not consecutive to previous angle {}, missing spokes {}",
                    self.key,
                    angle,
                    self.prev_angle,
                    missing_spokes
                );
            }
            self.prev_angle = angle;
        }
        for spoke in picture {
            self.push_picture_spoke(spoke);
        }
    }

    pub(crate) fn send_spoke_message(&mut self) {
        // Flush only when the batch is large enough; otherwise the partial
        // batch stays open and the next UDP frame's `add_spoke` calls
        // append to it. add_spoke force-flushes on revolution wrap or
        // range change, so a stalled batch is never held forever.
        let ready = self.spoke_message.is_some() && self.batch_sweep >= self.spoke_batch_threshold;
        if ready {
            self.flush_spoke_message();
        }
    }

    pub(crate) fn set<T>(
        &mut self,
        control_id: &ControlId,
        value: T,
        auto: Option<bool>,
        enabled: Option<bool>,
    ) where
        f64: From<T>,
    {
        match self
            .info
            .controls
            .set_value_auto_enabled(control_id, value, auto, enabled)
        {
            Err(e) => {
                log::error!("{}: {}", self.key, e);
            }
            Ok(Some(())) => {
                if log::log_enabled!(log::Level::Debug) {
                    let control = self.info.controls.get(control_id).unwrap();
                    log::trace!(
                        "{}: Control '{}' new value {:?} auto {:?} auto_value {:?} enabled {:?}",
                        self.key,
                        control_id,
                        control.value,
                        control.auto,
                        control.auto_value,
                        control.enabled
                    );
                }
            }
            Ok(None) => {}
        };
    }

    pub(crate) fn set_value<T>(&mut self, control_id: &ControlId, value: T)
    where
        f64: From<T>,
    {
        self.set(control_id, value, None, None)
    }

    pub(crate) fn set_value_auto<T>(&mut self, control_id: &ControlId, value: T, auto: u8)
    where
        f64: From<T>,
    {
        self.set(control_id, value, Some(auto > 0), None)
    }

    pub(crate) fn set_value_enabled<T>(&mut self, control_id: &ControlId, value: T, enabled: u8)
    where
        f64: From<T>,
    {
        self.set(control_id, value, None, Some(enabled > 0))
    }

    pub(crate) fn set_string(&mut self, control: &ControlId, value: String) {
        match self.info.controls.set_string(control, value) {
            Err(e) => {
                log::error!("{}: {}", self.key, e);
            }
            Ok(Some(v)) => {
                log::debug!("{}: Control '{}' new value '{}'", self.key, control, v);
            }
            Ok(None) => {}
        };
    }

    pub(crate) fn map_wire_range(&mut self, control_id: &ControlId, min: u8, max: u8) {
        if let Err(e) = self
            .info
            .controls
            .map_wire_range(control_id, min as f64, max as f64)
        {
            log::error!("{}: {}", self.key, e);
        }
    }

    pub(crate) fn set_value_with_many_auto(
        &mut self,
        control_id: &ControlId,
        value: f64,
        auto_value: f64,
    ) {
        match self
            .info
            .controls
            .set_value_with_many_auto(control_id, value, auto_value)
        {
            Err(e) => {
                log::error!("{}: {}", self.key, e);
            }
            Ok(Some(())) => {
                if log::log_enabled!(log::Level::Debug) {
                    let control = self.info.controls.get(control_id).unwrap();
                    log::debug!(
                        "{}: Control '{}' new value {:?} auto_value {:?} auto {:?}",
                        self.key,
                        control_id,
                        control.value,
                        control.auto_value,
                        control.auto
                    );
                }
            }
            Ok(None) => {}
        };
    }

    pub(crate) fn set_sector<T>(
        &mut self,
        control_id: &ControlId,
        start: T,
        end: T,
        enabled: Option<bool>,
    ) where
        f64: From<T>,
    {
        match self
            .info
            .controls
            .set_sector(control_id, start.into(), end.into(), enabled)
        {
            Err(e) => {
                log::error!("{}: {}", self.key, e);
            }
            Ok(Some(())) => {
                if log::log_enabled!(log::Level::Debug) {
                    let control = self.info.controls.get(control_id).unwrap();
                    log::debug!(
                        "{}: Control '{}' new sector start {:?} end {:?} enabled {:?}",
                        self.key,
                        control_id,
                        control.value,
                        control.end_value,
                        control.enabled
                    );
                }
            }
            Ok(None) => {}
        };
    }
}

/// Where a spoke puts the antenna, if it has a position.
fn spoke_position(
    spoke: &crate::protos::RadarMessage::radar_message::Spoke,
) -> Option<GeoPosition> {
    match (spoke.lat, spoke.lon) {
        (Some(lat), Some(lon)) => Some(GeoPosition::new(lat, lon)),
        _ => None,
    }
}

/// Adjust a spoke's lat/lon by the antenna offset (forward/starboard of GPS).
/// Requires both a valid position and heading to compute the offset.
fn apply_antenna_offset(
    spoke: &mut crate::protos::RadarMessage::radar_message::Spoke,
    controls: &SharedControls,
    spokes_per_revolution: usize,
) {
    let (Some(lat), Some(lon)) = (spoke.lat, spoke.lon) else {
        return;
    };
    // Prefer the spoke's own heading over the global navdata heading to avoid
    // a one-spoke lag on startup or when heading only comes from the radar feed.
    let heading = if let Some(bearing) = spoke.bearing {
        let heading_spokes =
            (bearing as i32 - spoke.angle as i32).rem_euclid(spokes_per_revolution as i32) as f64;
        heading_spokes / spokes_per_revolution as f64 * std::f64::consts::TAU
    } else if let Some(h) = crate::navdata::get_heading_true() {
        h
    } else {
        return;
    };

    let (lat, lon) = antenna_position(lat, lon, heading, controls);
    spoke.lat = Some(lat);
    spoke.lon = Some(lon);
}

/// The antenna's latitude and longitude, given the position fix, the true
/// heading in radians and the radar's antenna offset (forward and to
/// starboard of the fix).
fn antenna_position(lat: f64, lon: f64, heading: f64, controls: &SharedControls) -> (f64, f64) {
    let forward_m = controls
        .get(&ControlId::AntennaForward)
        .and_then(|c| c.as_f64())
        .unwrap_or(0.0);
    let starboard_m = controls
        .get(&ControlId::AntennaStarboard)
        .and_then(|c| c.as_f64())
        .unwrap_or(0.0);

    if forward_m == 0.0 && starboard_m == 0.0 {
        return (lat, lon);
    }

    // Rotate forward/starboard into north/east using vessel heading
    let (sin_h, cos_h) = heading.sin_cos();
    let north_m = forward_m * cos_h - starboard_m * sin_h;
    let east_m = forward_m * sin_h + starboard_m * cos_h;

    const METERS_PER_DEG_LAT: f64 = 111_111.0;
    (
        lat + north_m / METERS_PER_DEG_LAT,
        lon + east_m / (METERS_PER_DEG_LAT * lat.to_radians().cos()),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::response::IntoResponse;

    /// A spoke received after the position was lost has no antenna
    /// position, so that the report at the next revolution has none either.
    #[test]
    fn a_spoke_without_a_position_gives_no_antenna_position() {
        let mut spoke = crate::protos::RadarMessage::radar_message::Spoke {
            lat: Some(52.0),
            lon: Some(4.0),
            ..Default::default()
        };
        assert_eq!(spoke_position(&spoke), Some(GeoPosition::new(52.0, 4.0)));
        spoke.lon = None;
        assert_eq!(spoke_position(&spoke), None);
    }

    /// An antenna 20 m forward of the position fix lies 20 m north of it
    /// heading north and 20 m east of it heading east.
    #[test]
    fn the_antenna_lies_where_its_offset_and_the_heading_put_it() {
        use clap::Parser;
        let args = crate::Cli::parse_from(["mayara-server"]);
        let (tx, _rx) = tokio::sync::broadcast::channel(32);
        let mut controls = HashMap::new();
        crate::radar::settings::new_numeric(ControlId::AntennaForward, -100., 100.)
            .build(&mut controls);
        crate::radar::settings::new_numeric(ControlId::AntennaStarboard, -100., 100.)
            .build(&mut controls);
        let controls = SharedControls::new("test".to_string(), tx, &args, controls);
        let fix = GeoPosition::new(52.0, 4.0);
        let antenna_heading = |heading: f64| {
            let (lat, lon) = antenna_position(fix.lat(), fix.lon(), heading, &controls);
            target::bearing_and_distance(&fix, &GeoPosition::new(lat, lon))
        };

        assert_eq!(antenna_heading(0.0), (0.0, 0));
        controls
            .set(&ControlId::AntennaForward, 20.0, None)
            .unwrap();
        let (bearing, distance) = antenna_heading(0.0);
        assert!(bearing.abs() < 0.01 && (19..=20).contains(&distance));
        let (bearing, distance) = antenna_heading(std::f64::consts::FRAC_PI_2);
        assert!((bearing - std::f64::consts::FRAC_PI_2).abs() < 0.01);
        assert!((19..=20).contains(&distance));
    }

    fn test_addr() -> SocketAddrV4 {
        // 10.0.1.2 -> low 16 bits 0x0102
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 1, 2), 6878)
    }

    #[test]
    fn radar_key_uses_serial_tail() {
        assert_eq!(
            radar_key("fur", Some("1403302452"), None, None, &test_addr()),
            "fur2452"
        );
        // Serials shorter than four characters are used in full.
        assert_eq!(
            radar_key("fur", Some("12"), None, None, &test_addr()),
            "fur12"
        );
    }

    #[test]
    fn radar_key_prefers_serial_over_mac() {
        assert_eq!(
            radar_key(
                "fur",
                Some("1403302452"),
                Some("00d01d057903"),
                None,
                &test_addr()
            ),
            "fur2452"
        );
    }

    #[test]
    fn radar_key_falls_back_to_mac_without_serial() {
        // The NavNet 3D case from issue #447: two units, both reporting an
        // all-zero serial from the same DHCP pool, told apart by their MACs.
        assert_eq!(
            radar_key("fur", None, Some("00d01d057903"), None, &test_addr()),
            "fur7903"
        );
        assert_eq!(
            radar_key("fur", Some(""), Some("00d01d057045"), None, &test_addr()),
            "fur7045"
        );
    }

    #[test]
    fn legacy_address_key_matches_the_address_fallback() {
        // The migration key must be byte-identical to what a radar with no
        // serial and no hardware identity used to be called, or settings
        // saved under the old key would never be found.
        assert_eq!(radar_key("ray", None, None, None, &test_addr()), "ray0102");
        assert_eq!(
            radar_key("ray", None, None, Some("B"), &test_addr()),
            "ray0102B"
        );
    }

    #[test]
    fn radar_key_treats_an_all_zero_serial_as_unusable() {
        // A radar reporting its serial as ASCII zeros rather than an empty
        // field must still key on the MAC, not on "0000".
        assert_eq!(
            radar_key(
                "fur",
                Some("000000000000"),
                Some("00d01d057903"),
                None,
                &test_addr()
            ),
            "fur7903"
        );
        // With nothing better, an all-zero serial still must not become the key.
        assert_eq!(
            radar_key("fur", Some("000000000000"), None, None, &test_addr()),
            "fur0102"
        );
    }

    #[test]
    fn radar_key_falls_back_to_ip_without_serial_or_mac() {
        // Garmin, Raymarine and Koden expose neither; the IP is all they have.
        assert_eq!(radar_key("gar", None, None, None, &test_addr()), "gar0102");
        assert_eq!(
            radar_key("gar", Some(""), Some(""), None, &test_addr()),
            "gar0102"
        );
    }

    #[test]
    fn radar_key_appends_dual_suffix() {
        assert_eq!(
            radar_key("nav", Some("1403302452"), None, Some("A"), &test_addr()),
            "nav2452A"
        );
        // Two ranges of one MAC-identified radar stay distinct via the suffix.
        assert_eq!(
            radar_key(
                "fur",
                Some(""),
                Some("00d01d057903"),
                Some("A"),
                &test_addr()
            ),
            "fur7903A"
        );
        assert_eq!(
            radar_key(
                "fur",
                Some(""),
                Some("00d01d057903"),
                Some("B"),
                &test_addr()
            ),
            "fur7903B"
        );
    }

    #[test]
    fn mac_identity_rejects_non_identifying_addresses() {
        // Furuno's virtual devices (the CAN-BUS entry) report broadcast.
        assert_eq!(mac_identity(&[0xff; 6]), None);
        assert_eq!(mac_identity(&[0; 6]), None);
        assert_eq!(
            mac_identity(&[0x00, 0xd0, 0x1d, 0x05, 0x79, 0x03]).as_deref(),
            Some("00d01d057903")
        );
    }

    #[test]
    fn suffix_chars_takes_tail() {
        assert_eq!(suffix_chars("Navico1234A", 1), "A");
        assert_eq!(suffix_chars("Navico1234A", 4), "234A");
        assert_eq!(suffix_chars("AB", 5), "AB");
        assert_eq!(suffix_chars("", 3), "");
    }

    #[test]
    fn distinguishing_suffix_len_dual_range_pair() {
        // A dual-range antenna pair differs only in the trailing A/B.
        assert_eq!(
            distinguishing_suffix_len(&["Navico1234A", "Navico1234B"]),
            1
        );
    }

    #[test]
    fn distinguishing_suffix_len_separate_radars() {
        // Two separate radars share the brand prefix but differ in serial.
        assert_eq!(distinguishing_suffix_len(&["Navico1234", "Navico5678"]), 1);
        // Serials that share their tail need a longer suffix to separate.
        assert_eq!(distinguishing_suffix_len(&["Navico1234", "Navico5234"]), 4);
    }

    #[test]
    fn distinguishing_suffix_len_single_key() {
        assert_eq!(distinguishing_suffix_len(&["Navico1234"]), 1);
    }

    #[test]
    fn legend() {
        let targets = crate::TargetMode::Arpa;
        let legend = default_legend(&targets, 1, false, 16);
        let json = serde_json::to_string_pretty(&legend).unwrap();
        println!("{}", json);
    }

    #[test]
    fn radar_error_into_response_not_recursive() {
        // This test verifies that RadarError::into_response() does not cause
        // infinite recursion. If the implementation is broken, this test will
        // cause a stack overflow.
        let error = RadarError::NoSuchRadar("test".to_string());
        let response = error.into_response();

        // If we reach here, no stack overflow occurred
        assert_eq!(response.status(), http::StatusCode::NOT_FOUND);
    }

    /// Idle mode (issue #274) relies on `RadarInfo.is_idle` being an
    /// `Arc<AtomicBool>` so every clone — including the ones
    /// `SharedRadars::get_by_key` returns to the web layer — points at
    /// the SAME atomic. If anyone refactors the field to a plain
    /// `AtomicBool`, `wake_up()` calls on the clone the web layer sees
    /// become no-ops against the clone the data_loop sees, and the GUI
    /// silently falls back to "PPI blank for a beat every time you
    /// connect".
    ///
    /// We can't easily construct a full `RadarInfo` in a unit test
    /// (the factory needs `SharedRadars`, a controls closure, several
    /// `SocketAddrV4`s, …), so this test pins the contract on the
    /// `is_idle` field itself: a function that accepts only
    /// `Arc<AtomicBool>` and the cross-clone propagation that depends
    /// on that exact type. A refactor to a plain `AtomicBool` fails
    /// the compile-time portion; a refactor that keeps the type but
    /// breaks sharing through some other mechanism fails the runtime
    /// portion.
    #[test]
    fn is_idle_field_must_be_arc_atomic_bool() {
        fn assert_arc_atomic_bool_field(_field: &Arc<AtomicBool>) {}

        // Use the actual field by name — if a refactor renames or
        // retypes it, this test fails to compile.
        let info = test_helpers::dummy_is_idle_field();
        assert_arc_atomic_bool_field(&info);

        let clone = info.clone();
        clone.store(true, Ordering::Relaxed);
        assert!(
            info.load(Ordering::Relaxed),
            "wake_up on a RadarInfo clone must reach the data_loop's clone"
        );
        assert!(Arc::ptr_eq(&info, &clone));
    }

    // ----- idle-mode predicate (issue #274) -----

    #[test]
    fn should_idle_yes_when_standby_and_no_subscribers() {
        assert!(should_idle(Some(Power::Standby as i32), 0));
    }

    #[test]
    fn should_idle_no_when_transmitting_even_with_no_subscribers() {
        // A transmitting radar drives downstream consumers we may not see
        // directly (MFDs over multicast, recording, ARPA targets via the
        // tracker channel). Never idle while it's broadcasting useful data.
        assert!(!should_idle(Some(Power::Transmit as i32), 0));
    }

    #[test]
    fn should_idle_no_when_standby_with_subscribers() {
        // Some client is watching the spoke stream — keep the pipeline hot
        // so the moment the radar transitions to Transmit, the first frame
        // is decoded and rendered without a tick of blank PPI.
        assert!(!should_idle(Some(Power::Standby as i32), 1));
    }

    #[test]
    fn should_idle_no_when_power_is_unknown() {
        // Before the radar has reported its first Status frame we don't
        // know its state. Default to processing frames so we never blank
        // the PPI for a viewer that connects very early in startup.
        assert!(!should_idle(None, 0));
    }

    #[test]
    fn should_power_off_no_before_timeout() {
        let recent = SharedRadars::RADAR_SILENCE_TIMEOUT - Duration::from_secs(1);
        assert!(!should_power_off(recent, Some(Power::Transmit as i32)));
        assert!(!should_power_off(recent, Some(Power::Standby as i32)));
    }

    #[test]
    fn should_power_off_yes_from_transmit_and_standby_after_timeout() {
        // A silent radar decays to Off from any live state, including Standby.
        assert!(should_power_off(
            SharedRadars::RADAR_SILENCE_TIMEOUT,
            Some(Power::Transmit as i32)
        ));
        assert!(should_power_off(
            SharedRadars::RADAR_SILENCE_TIMEOUT,
            Some(Power::Standby as i32)
        ));
    }

    #[test]
    fn should_power_off_no_when_already_off() {
        assert!(!should_power_off(
            SharedRadars::RADAR_SILENCE_TIMEOUT * 10,
            Some(Power::Off as i32)
        ));
    }

    #[test]
    fn should_power_off_yes_when_power_never_reported() {
        // A radar that has said nothing at all for the whole timeout is off.
        assert!(should_power_off(SharedRadars::RADAR_SILENCE_TIMEOUT, None));
    }

    // ----- stand-down (issue #633) -----

    const PERIOD: Duration = Duration::from_secs(60);

    fn power_request(power: Power) -> ControlValue {
        ControlValue::new(ControlId::Power, Value::from(power as i32))
    }

    #[test]
    fn a_transmit_asked_through_mayara_is_claimed_until_standby_is_asked() {
        assert_eq!(
            transmit_claim_after_request(None, 1, &power_request(Power::Transmit)),
            Some(1)
        );
        assert_eq!(
            transmit_claim_after_request(Some(1), 0, &power_request(Power::Standby)),
            None
        );
        assert_eq!(
            transmit_claim_after_request(Some(0), 0, &power_request(Power::Off)),
            None
        );
    }

    #[test]
    fn other_controls_and_unreadable_requests_leave_the_claim_alone() {
        let gain = ControlValue::new(ControlId::Gain, Value::from(50));
        assert_eq!(transmit_claim_after_request(Some(0), 0, &gain), Some(0));
        let junk = ControlValue::new(ControlId::Power, Value::from("nonsense"));
        assert_eq!(transmit_claim_after_request(Some(1), 1, &junk), Some(1));
        assert_eq!(transmit_claim_after_request(None, 0, &junk), None);
    }

    #[test]
    fn the_claim_survives_warm_up_and_ends_in_standby() {
        assert_eq!(
            transmit_claim_after_report(Some(0), Power::Preparing),
            Some(0)
        );
        assert_eq!(
            transmit_claim_after_report(Some(0), Power::Transmit),
            Some(0)
        );
        assert_eq!(transmit_claim_after_report(Some(0), Power::Standby), None);
        assert_eq!(transmit_claim_after_report(Some(1), Power::Off), None);
        assert_eq!(transmit_claim_after_report(None, Power::Transmit), None);
    }

    #[test]
    fn antenna_should_stand_down_single_range() {
        assert!(!antenna_should_stand_down(&[]));
        assert!(!antenna_should_stand_down(&[(None, PERIOD * 10)]));
        assert!(!antenna_should_stand_down(&[(
            Some(PERIOD),
            PERIOD - Duration::from_secs(1)
        )]));
        assert!(antenna_should_stand_down(&[(Some(PERIOD), PERIOD)]));
        assert!(antenna_should_stand_down(&[(Some(PERIOD), PERIOD * 10)]));
    }

    #[test]
    fn antenna_should_stand_down_only_when_every_range_agrees() {
        // A range set to Off holds the antenna up.
        assert!(!antenna_should_stand_down(&[
            (Some(PERIOD), PERIOD * 10),
            (None, PERIOD * 10)
        ]));
        // So does a range that has not yet reached its own period.
        assert!(!antenna_should_stand_down(&[
            (Some(PERIOD), PERIOD * 10),
            (Some(PERIOD * 5), PERIOD * 2)
        ]));
        assert!(antenna_should_stand_down(&[
            (Some(PERIOD), PERIOD * 10),
            (Some(PERIOD * 5), PERIOD * 5)
        ]));
    }

    #[test]
    fn radars_on_a_lost_address_are_forgotten() {
        let radars = SharedRadars::new();
        let kept = radars
            .add(test_helpers::radar_info(&radars, "0001", None))
            .unwrap();
        let mut lost = test_helpers::radar_info(&radars, "0002", None);
        lost.nic_addr = Ipv4Addr::new(223, 168, 1, 100);
        let lost = radars.add(lost).unwrap();

        let forgotten = radars.remove_radars_without_address(|addr| *addr == kept.nic_addr);

        assert_eq!(forgotten, vec![lost.key()]);
        assert!(radars.get_by_key(&kept.key()).is_some());
        assert!(radars.get_by_key(&lost.key()).is_none());
    }

    #[test]
    fn the_search_goes_on_until_the_radar_to_emulate_is_found() {
        use clap::Parser;
        let radars = SharedRadars::new();
        let first = radars
            .add(test_helpers::radar_info(&radars, "0001", None))
            .unwrap();
        let wanted = test_helpers::radar_info(&radars, "0002", None);

        let plain = Cli::parse_from(["mayara-server"]);
        assert!(!radars.keep_looking(&plain), "one radar is enough");

        let named = |key: &str| {
            Cli::parse_from([
                "mayara-server",
                "--emulate",
                "garmin",
                "--emulate-radar",
                key,
            ])
        };
        assert!(!radars.keep_looking(&named(&first.key())));
        assert!(radars.keep_looking(&named(&wanted.key())));

        radars.add(wanted.clone()).unwrap();
        assert!(!radars.keep_looking(&named(&wanted.key())));
    }

    /// An antenna's name finds its ranges only on a plotter brand that is
    /// shown both: elsewhere it names no radar, and the search goes on.
    #[test]
    fn an_antenna_name_ends_the_search_only_where_both_ranges_are_shown() {
        use clap::Parser;
        let radars = SharedRadars::new();
        let range = radars
            .add(test_helpers::radar_info(&radars, "0001", Some("A")))
            .unwrap();
        let antenna = range.antenna_key();
        assert_ne!(antenna, range.key());

        let named = |brand: &str| {
            Cli::parse_from([
                "mayara-server",
                "--emulate",
                brand,
                "--emulate-radar",
                antenna,
            ])
        };
        assert!(!radars.keep_looking(&named("navico")));
        assert!(radars.keep_looking(&named("raymarine")));
    }

    const NOW: u64 = 10 * 60 * 60 * 1000;

    /// Make `info` last heard from `silence` before [`NOW`].
    fn heard_before_now(info: &RadarInfo, silence: Duration) {
        info.last_input
            .store(NOW - silence.as_millis() as u64, Ordering::Relaxed);
    }

    const GONE: Duration = Duration::from_secs(SharedRadars::RADAR_FORGET_TIMEOUT.as_secs() + 1);
    const STANDBY: Duration = Duration::from_secs(1);

    /// A radar that went silent is forgotten, one still reporting is kept.
    #[test]
    fn a_radar_silent_too_long_is_forgotten() {
        let radars = SharedRadars::new();
        let on = radars
            .add(test_helpers::radar_info(&radars, "0001", None))
            .unwrap();
        let off = radars
            .add(test_helpers::radar_info(&radars, "0002", None))
            .unwrap();
        heard_before_now(&on, STANDBY);
        heard_before_now(&off, GONE);

        assert_eq!(radars.remove_silent_radars_at(NOW), vec![off.key()]);
        assert!(radars.get_by_key(&on.key()).is_some());
        assert!(radars.get_by_key(&off.key()).is_none());
    }

    /// Both ranges of an antenna go together, and only once both are silent.
    #[test]
    fn a_dual_range_antenna_is_forgotten_whole() {
        let radars = SharedRadars::new();
        let a = radars
            .add(test_helpers::radar_info(&radars, "852A", Some("A")))
            .unwrap();
        let b = radars
            .add(test_helpers::radar_info(&radars, "852A", Some("B")))
            .unwrap();
        heard_before_now(&a, GONE);
        heard_before_now(&b, STANDBY);
        assert!(radars.remove_silent_radars_at(NOW).is_empty());

        heard_before_now(&b, GONE);
        let mut forgotten = radars.remove_silent_radars_at(NOW);
        forgotten.sort();
        assert_eq!(forgotten, vec![a.key(), b.key()]);
    }

    /// A silent Raymarine may be asleep, and its Power control is the only
    /// way to wake it, so it stays listed.
    #[test]
    fn a_silent_raymarine_is_kept() {
        let radars = SharedRadars::new();
        let mut asleep = test_helpers::radar_info(&radars, "0003", None);
        asleep.brand = Brand::Raymarine;
        let asleep = radars.add(asleep).unwrap();
        heard_before_now(&asleep, GONE);

        assert!(radars.remove_silent_radars_at(NOW).is_empty());
        assert!(radars.get_by_key(&asleep.key()).is_some());
    }

    /// Once a radar is found the locator used to stop listening for good, so
    /// a Raymarine that came back at another address was never heard (#1039).
    #[test]
    fn a_silent_raymarine_is_listened_for() {
        use clap::Parser;
        let args = Cli::parse_from(["mayara-server"]);
        let radars = SharedRadars::new();
        let mut radar = test_helpers::radar_info(&radars, "0003", None);
        radar.brand = Brand::Raymarine;
        let radar = radars.add(radar).unwrap();

        heard_before_now(&radar, Duration::ZERO);
        let heard = radars.listen_for_at(&args, NOW);
        assert!(!heard.any(), "a radar that reports needs no beacon");

        heard_before_now(&radar, SharedRadars::RADAR_SILENCE_TIMEOUT);
        let silent = radars.listen_for_at(&args, NOW);
        assert!(silent.includes(Brand::Raymarine));
        assert!(!silent.includes(Brand::Navico), "no other radar is wanted");
    }

    #[test]
    fn a_silent_radar_of_a_brand_that_is_forgotten_is_not_listened_for() {
        use clap::Parser;
        let args = Cli::parse_from(["mayara-server"]);
        let radars = SharedRadars::new();
        let radar = radars
            .add(test_helpers::radar_info(&radars, "0003", None))
            .unwrap();
        assert_ne!(radar.brand, Brand::Raymarine);

        heard_before_now(&radar, SharedRadars::RADAR_SILENCE_TIMEOUT);

        assert!(!radars.listen_for_at(&args, NOW).any());
    }

    #[test]
    fn every_brand_is_listened_for_while_looking() {
        use clap::Parser;
        let args = Cli::parse_from(["mayara-server"]);

        assert_eq!(
            SharedRadars::new().listen_for_at(&args, NOW),
            ListenFor::Every
        );
    }

    use crate::stream::Subscribe;

    /// A radar with an error standing, which has not reported its ranges.
    fn radars_with_a_standing_error() -> SharedRadars {
        let radars = SharedRadars::new();
        let radar = radars
            .add(test_helpers::radar_info(&radars, "1006", None))
            .unwrap();
        assert!(radars.get_active().is_empty());
        radar
            .controls
            .send_radar_error_notification(0x12, None, true);
        radars
    }

    fn subscribed_to(mode: Subscribe, paths: &[&str]) -> ActiveSubscriptions {
        use crate::stream::Subscription;
        let mut subscriptions = ActiveSubscriptions::new(mode);
        if !paths.is_empty() {
            let paths: Vec<Value> = paths
                .iter()
                .map(|path| serde_json::json!({ "path": path }))
                .collect();
            let subscription: Subscription =
                serde_json::from_value(serde_json::json!({ "subscribe": paths })).unwrap();
            subscriptions.subscribe(subscription).unwrap();
        }
        subscriptions
    }

    /// An error was announced once, when it appeared, so a client that
    /// connected later never saw it (#1006).
    #[test]
    fn a_client_is_told_of_the_errors_that_stand() {
        let radars = radars_with_a_standing_error();

        for mut subscriptions in [
            subscribed_to(Subscribe::All, &[]),
            subscribed_to(Subscribe::SelfOnly, &[]),
            subscribed_to(Subscribe::None, &["notifications.radar.*"]),
        ] {
            let delta = radars.standing_error_alarms(&mut subscriptions).unwrap();
            let delta = serde_json::to_string(&delta).unwrap();
            assert!(delta.contains(".error.0x12"), "{delta}");
            assert!(delta.contains(r#""state":"alarm""#), "{delta}");
        }
    }

    /// The notification that clears an alarm reaches only a client that
    /// subscribed to it, so no other client may be told of the alarm.
    #[test]
    fn a_client_that_did_not_ask_is_not_told_of_an_error() {
        let radars = radars_with_a_standing_error();

        for mut subscriptions in [
            subscribed_to(Subscribe::None, &[]),
            subscribed_to(Subscribe::None, &["radars.*"]),
        ] {
            assert!(radars.standing_error_alarms(&mut subscriptions).is_none());
        }
    }

    /// The alarms a client knows to stand once it was sent those of
    /// `radars`.
    fn told_of_the_standing_alarms(
        radars: &SharedRadars,
        subscriptions: &mut ActiveSubscriptions,
    ) -> HashSet<String> {
        let mut raised = HashSet::new();
        radars
            .standing_error_alarms(subscriptions)
            .unwrap()
            .note_radar_error_alarms(&mut raised);
        raised
    }

    /// A client that fell behind on the stream may have missed the end of an
    /// alarm, and nothing would ever lower it again.
    #[test]
    fn a_client_that_missed_the_end_of_an_alarm_is_told_it() {
        let radars = radars_with_a_standing_error();
        let mut subscriptions = subscribed_to(Subscribe::SelfOnly, &[]);
        let mut raised = told_of_the_standing_alarms(&radars, &mut subscriptions);
        radars.get_discovered()[0]
            .controls
            .send_radar_error_notification(0x12, None, false);

        let delta = radars
            .error_alarms_after_a_gap(&mut subscriptions, &raised)
            .unwrap();

        let text = serde_json::to_string(&delta).unwrap();
        assert!(text.contains(".error.0x12"), "{text}");
        assert!(text.contains(r#""state":"normal""#), "{text}");
        delta.note_radar_error_alarms(&mut raised);
        assert!(raised.is_empty());
    }

    #[test]
    fn a_client_that_missed_a_radar_being_forgotten_is_told_its_alarms_ended() {
        let radars = radars_with_a_standing_error();
        let mut subscriptions = subscribed_to(Subscribe::SelfOnly, &[]);
        let raised = told_of_the_standing_alarms(&radars, &mut subscriptions);
        radars.remove(&radars.get_discovered()[0].key());

        let delta = radars
            .error_alarms_after_a_gap(&mut subscriptions, &raised)
            .unwrap();

        let text = serde_json::to_string(&delta).unwrap();
        assert!(text.contains(".error.0x12"), "{text}");
        assert!(text.contains(r#""state":"normal""#), "{text}");
    }

    #[test]
    fn a_client_that_missed_an_alarm_being_raised_is_told_it() {
        let radars = radars_with_a_standing_error();
        let mut subscriptions = subscribed_to(Subscribe::SelfOnly, &[]);

        let delta = radars
            .error_alarms_after_a_gap(&mut subscriptions, &HashSet::new())
            .unwrap();

        let text = serde_json::to_string(&delta).unwrap();
        assert!(text.contains(r#""state":"alarm""#), "{text}");
        assert!(!text.contains(r#""state":"normal""#), "{text}");
    }

    /// An alarm that still stands is not ended, whatever the client missed.
    #[test]
    fn an_alarm_that_stands_is_not_ended_after_a_gap() {
        let radars = radars_with_a_standing_error();
        let mut subscriptions = subscribed_to(Subscribe::SelfOnly, &[]);
        let raised = told_of_the_standing_alarms(&radars, &mut subscriptions);

        let delta = radars
            .error_alarms_after_a_gap(&mut subscriptions, &raised)
            .unwrap();

        let text = serde_json::to_string(&delta).unwrap();
        assert!(!text.contains(r#""state":"normal""#), "{text}");
    }

    /// A radar forgotten while it reports an error leaves no receiver to
    /// clear the alarm, so forgetting it must (#1006).
    #[test]
    fn forgetting_a_radar_clears_its_error_alarms() {
        let radars = SharedRadars::new();
        let radar = radars
            .add(test_helpers::radar_info(&radars, "1006", None))
            .unwrap();
        radar
            .controls
            .send_radar_error_notification(0x12, None, true);
        let mut deltas = radars.new_sk_client_subscription();

        radars.remove(&radar.key());

        let delta = serde_json::to_string(&deltas.try_recv().unwrap()).unwrap();
        assert!(delta.contains(".error.0x12"), "{delta}");
        assert!(delta.contains(r#""state":"normal""#), "{delta}");
    }

    #[test]
    fn an_update_changes_the_registered_radar() {
        let radars = SharedRadars::new();
        let mut info = radars
            .add(test_helpers::radar_info(&radars, "0004", None))
            .unwrap();
        // Storing the radar saves its name, which a locator always sets.
        info.controls.set_user_name("Radar".to_string());

        info.serial_no = Some("changed".to_string());
        radars.update(&mut info);

        let stored = radars.get_by_key(&info.key()).unwrap();
        assert_eq!(stored.serial_no.as_deref(), Some("changed"));
    }

    /// A receiver still winding down after its radar was forgotten must not
    /// list the radar again.
    #[test]
    fn an_update_does_not_bring_back_a_forgotten_radar() {
        let radars = SharedRadars::new();
        let mut info = radars
            .add(test_helpers::radar_info(&radars, "0005", None))
            .unwrap();
        radars.remove(&info.key());

        radars.update(&mut info);

        assert!(radars.get_by_key(&info.key()).is_none());
    }

    /// Once a radar is registered anew under the same key, the old
    /// registration's receiver must not overwrite it.
    #[test]
    fn an_update_from_an_older_registration_is_ignored() {
        let radars = SharedRadars::new();
        let mut old = radars
            .add(test_helpers::radar_info(&radars, "0006", None))
            .unwrap();
        radars.remove(&old.key());
        let current = radars
            .add(test_helpers::radar_info(&radars, "0006", None))
            .unwrap();

        old.serial_no = Some("stale".to_string());
        radars.update(&mut old);

        let stored = radars.get_by_key(&current.key()).unwrap();
        assert_ne!(stored.serial_no.as_deref(), Some("stale"));
    }

    /// Start a subsystem that reports, through the returned receiver, when it
    /// is asked to shut down.
    fn start_task_watching_shutdown(
        subsys: &SubsystemHandle,
    ) -> (NestedSubsystem, tokio::sync::oneshot::Receiver<()>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = subsys.start(SubsystemBuilder::new(
            "task",
            async move |s: &mut SubsystemHandle| {
                s.on_shutdown_requested().await;
                let _ = tx.send(());
                Ok::<(), RadarError>(())
            },
        ));
        (task, rx)
    }

    async fn stopped(rx: tokio::sync::oneshot::Receiver<()>) -> bool {
        tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .is_ok_and(|received| received.is_ok())
    }

    #[tokio::test]
    async fn removing_a_radar_stops_its_tasks() {
        tokio_graceful_shutdown::Toplevel::new(async |subsys: &mut SubsystemHandle| {
            let radars = SharedRadars::new();
            let info = radars
                .add(test_helpers::radar_info(&radars, "0003", None))
                .unwrap();
            let (task, rx) = start_task_watching_shutdown(subsys);
            radars.track_task(&info.key(), task);

            radars.remove(&info.key());

            assert!(stopped(rx).await, "the radar's task was not stopped");
            subsys.request_shutdown();
        })
        .handle_shutdown_requests(Duration::from_secs(1))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_task_for_a_forgotten_radar_stops_at_once() {
        tokio_graceful_shutdown::Toplevel::new(async |subsys: &mut SubsystemHandle| {
            let radars = SharedRadars::new();
            let (task, rx) = start_task_watching_shutdown(subsys);

            radars.track_task("gone", task);

            assert!(stopped(rx).await, "the task outlived its radar");
            subsys.request_shutdown();
        })
        .handle_shutdown_requests(Duration::from_secs(1))
        .await
        .unwrap();
    }

    #[test]
    fn antenna_key_strips_dual_suffix() {
        let radars = SharedRadars::new();
        let a = test_helpers::radar_info(&radars, "633A", Some("A"));
        let b = test_helpers::radar_info(&radars, "633A", Some("B"));
        let single = test_helpers::radar_info(&radars, "633S", None);
        assert_eq!(a.antenna_key(), b.antenna_key());
        assert_ne!(a.key(), b.key());
        assert_eq!(single.antenna_key(), single.key());
    }

    #[test]
    fn refresh_stand_down_keeps_a_watched_antenna_up_on_every_range() {
        let radars = SharedRadars::new();
        let a = radars
            .add(test_helpers::radar_info(&radars, "633B", Some("A")))
            .unwrap();
        let b = radars
            .add(test_helpers::radar_info(&radars, "633B", Some("B")))
            .unwrap();
        let _watching_a = a.message_tx.subscribe();
        a.mark_watched_at(0);
        b.mark_watched_at(0);

        radars.refresh_stand_down_at(PERIOD.as_millis() as u64 + 1000);

        assert_eq!(
            b.unwatched_for_at(PERIOD.as_millis() as u64 + 1000),
            Duration::ZERO
        );
        assert!(!a.stand_down());
        assert!(!b.stand_down());
    }

    #[test]
    fn refresh_stand_down_stands_both_ranges_down_together() {
        let radars = SharedRadars::new();
        let a = radars
            .add(test_helpers::radar_info(&radars, "633C", Some("A")))
            .unwrap();
        let b = radars
            .add(test_helpers::radar_info(&radars, "633C", Some("B")))
            .unwrap();
        a.mark_watched_at(0);
        b.mark_watched_at(0);
        let later = PERIOD.as_millis() as u64 + 1000;

        radars.refresh_stand_down_at(later);
        assert!(a.stand_down());
        assert!(b.stand_down());

        // Switching one range off brings the whole antenna back up.
        b.controls.set_auto_standby(0);
        radars.refresh_stand_down_at(later);
        assert!(!a.stand_down());
        assert!(!b.stand_down());
    }

    #[test]
    fn refresh_stand_down_leaves_an_unrelated_radar_alone() {
        let radars = SharedRadars::new();
        let pair = radars
            .add(test_helpers::radar_info(&radars, "633D", Some("A")))
            .unwrap();
        let other = radars
            .add(test_helpers::radar_info(&radars, "633E", None))
            .unwrap();
        let _watching_other = other.message_tx.subscribe();
        pair.mark_watched_at(0);
        other.mark_watched_at(0);

        radars.refresh_stand_down_at(PERIOD.as_millis() as u64 + 1000);

        assert!(pair.stand_down());
        assert!(!other.stand_down());
    }

    /// A client that asks a radar nobody watched to transmit gets the whole
    /// Auto standby period to open its spoke stream (#859), on every range of
    /// the antenna; only after that, still unwatched, does it stand down.
    #[test]
    fn a_transmit_request_holds_a_stood_down_antenna_up() {
        let radars = SharedRadars::new();
        let a = radars
            .add(test_helpers::radar_info(&radars, "859A", Some("A")))
            .unwrap();
        let b = radars
            .add(test_helpers::radar_info(&radars, "859A", Some("B")))
            .unwrap();
        a.mark_watched_at(0);
        b.mark_watched_at(0);
        let period = PERIOD.as_millis() as u64;
        let request = period + 1000;
        radars.refresh_stand_down_at(request);
        assert!(a.stand_down() && b.stand_down());

        let transmit = ControlValue::new(ControlId::Power, Value::from(Power::Transmit as i32));
        radars.note_client_request_at(&b.key(), &transmit, request);
        assert!(!a.stand_down() && !b.stand_down());

        radars.refresh_stand_down_at(request + period - 1);
        assert!(!a.stand_down() && !b.stand_down());
        radars.refresh_stand_down_at(request + period);
        assert!(a.stand_down() && b.stand_down());
    }

    /// Only a request for Transmit holds the antenna up: asking for Standby,
    /// or setting any other control, is no reason to keep it transmitting.
    #[test]
    fn other_requests_leave_stand_down_alone() {
        let radars = SharedRadars::new();
        let radar = radars
            .add(test_helpers::radar_info(&radars, "859B", None))
            .unwrap();
        radar.mark_watched_at(0);
        let request = PERIOD.as_millis() as u64 + 1000;
        radars.refresh_stand_down_at(request);

        for cv in [
            ControlValue::new(ControlId::Power, Value::from(Power::Standby as i32)),
            ControlValue::new(ControlId::Gain, Value::from(Power::Transmit as i32)),
        ] {
            radars.note_client_request_at(&radar.key(), &cv, request);
            assert!(radar.stand_down(), "{cv:?}");
            radars.refresh_stand_down_at(request + PERIOD.as_millis() as u64 - 1);
            assert!(radar.stand_down(), "{cv:?}");
        }
    }

    /// A command sender that answers every request the same way.
    struct FixedSender {
        accepts: bool,
    }

    #[async_trait::async_trait]
    impl crate::brand::CommandSender for FixedSender {
        async fn set_control(
            &mut self,
            _cv: &ControlValue,
            _controls: &SharedControls,
        ) -> Result<(), RadarError> {
            if self.accepts {
                Ok(())
            } else {
                Err(RadarError::NotConnected)
            }
        }
    }

    /// What a Power request for `power` comes to with `sender`.
    async fn outcome_of_power_request(
        power: Power,
        sender: Option<FixedSender>,
    ) -> Result<CommandOutcome, RadarError> {
        let radars = SharedRadars::new();
        let info = test_helpers::radar_info(&radars, "1046", None);
        let control_update_rx = info.controls.control_update_subscribe();
        let args = <Cli as clap::Parser>::parse_from(["mayara-server"]);
        let mut common = CommonRadar::new(
            &args,
            info.key(),
            info,
            radars,
            control_update_rx,
            false,
            None,
        );
        let (reply_tx, _reply_rx) = mpsc::channel(4);
        let update = ControlUpdate {
            reply_tx,
            control_value: ControlValue::new(ControlId::Power, Value::from(power as i32)),
        };
        let mut sender = sender;
        common.process_control_update(update, &mut sender).await
    }

    /// A command the radar did not get used to come back as `Ok`, the same
    /// as one it got, once the client had been told. Auto standby then took
    /// a failed Transmit for its own and forgot one after a failed Standby
    /// (#1046).
    #[tokio::test]
    async fn a_power_request_that_fails_is_refused() {
        for power in [Power::Transmit, Power::Standby] {
            let failing = Some(FixedSender { accepts: false });
            assert_eq!(
                outcome_of_power_request(power, failing).await.unwrap(),
                CommandOutcome::Refused,
                "{power:?}"
            );
            assert_eq!(
                outcome_of_power_request(power, None).await.unwrap(),
                CommandOutcome::Refused,
                "{power:?} with no command channel"
            );
        }
    }

    #[tokio::test]
    async fn a_power_request_the_radar_gets_is_done() {
        for power in [Power::Transmit, Power::Standby] {
            let accepting = Some(FixedSender { accepts: true });
            assert_eq!(
                outcome_of_power_request(power, accepting).await.unwrap(),
                CommandOutcome::Done,
                "{power:?}"
            );
        }
    }

    /// The handlers' entry point holds the antenna up as the timed one does.
    #[test]
    fn note_client_request_holds_the_antenna_up_now() {
        let radars = SharedRadars::new();
        let radar = radars
            .add(test_helpers::radar_info(&radars, "859D", None))
            .unwrap();
        radar.mark_watched_at(0);
        radars.refresh_stand_down_at(PERIOD.as_millis() as u64 + 1000);
        assert!(radar.stand_down());

        let transmit = ControlValue::new(ControlId::Power, Value::from(Power::Transmit as i32));
        radars.note_client_request(&radar.key(), &transmit);

        assert!(!radar.stand_down());
        radars.refresh_stand_down();
        assert!(!radar.stand_down(), "the watch time was renewed too");
    }

    /// A viewer opening the spoke stream holds the antenna up at once, not
    /// only once the watchdog next sees it subscribed.
    #[test]
    fn hold_up_antenna_clears_stand_down_on_every_range() {
        let radars = SharedRadars::new();
        let a = radars
            .add(test_helpers::radar_info(&radars, "859C", Some("A")))
            .unwrap();
        let b = radars
            .add(test_helpers::radar_info(&radars, "859C", Some("B")))
            .unwrap();
        a.mark_watched_at(0);
        b.mark_watched_at(0);
        let later = PERIOD.as_millis() as u64 + 1000;
        radars.refresh_stand_down_at(later);

        radars.hold_up_antenna_at(&a.key(), later);

        assert!(!a.stand_down() && !b.stand_down());
        assert_eq!(b.unwatched_for_at(later), Duration::ZERO);
    }

    /// The static background is there on a stationary radar only, its shades
    /// run with the strength of the echo, and each gives that strength back.
    #[test]
    fn a_stationary_radar_has_shades_for_the_static_background() {
        for pixel_values in [16, 128, 255] {
            let legend = build_legend(
                &TargetMode::Arpa,
                4,
                true,
                pixel_values,
                StaticBackgroundLayout::Shades,
            );
            let shades = legend.static_background_range();
            let of_strength: Vec<u8> = (1..legend.pixel_colors)
                .map(|v| legend.as_static_background(v))
                .collect();
            assert!(of_strength.is_sorted(), "{pixel_values}");
            assert_eq!(of_strength.first(), Some(&shades.start));
            assert_eq!(of_strength.last(), Some(&(shades.end - 1)));
            for shade in shades {
                let strength = legend.static_background_strength(shade).unwrap();
                assert_eq!(legend.as_static_background(strength), shade);
            }
            assert_eq!(legend.as_static_background(0), 0, "no echo");
            assert_eq!(legend.pixels.len(), legend.history_start as usize + 32);
        }

        // Koden has fewer strengths than there are shades
        let few = build_legend(
            &TargetMode::Arpa,
            0,
            false,
            8,
            StaticBackgroundLayout::Shades,
        );
        for strength in 1..few.pixel_colors {
            let shade = few.as_static_background(strength);
            assert_eq!(few.static_background_strength(shade), Some(strength));
        }

        let moving = default_legend(&TargetMode::Arpa, 1, false, 16);
        assert_eq!(moving.static_background, None);
        assert_eq!(moving.static_background_strength(16), None);
        let json = serde_json::to_value(&moving).unwrap();
        assert!(json.get("staticBackground").is_none(), "left out, not null");
    }

    /// Trails, the picture and the tracker all index by angle, so a spoke at
    /// an angle the radar does not have goes nowhere.
    #[test]
    fn a_spoke_beyond_the_last_angle_is_dropped() {
        let radars = SharedRadars::new();
        let info = test_helpers::radar_info(&radars, "ANGLE", None);
        let spokes = info.spokes_per_revolution;
        let control_update_rx = info.controls.control_update_subscribe();
        let args = <Cli as clap::Parser>::parse_from(["mayara-server"]);
        let mut common = CommonRadar::new(
            &args,
            info.key(),
            info,
            radars,
            control_update_rx,
            false,
            None,
        );

        common.add_spoke(1000, spokes, None, vec![0; 16]);
        common.add_spoke(1000, u16::MAX, None, vec![0; 16]);
        assert_eq!(common.spoke_count, 0);

        common.add_spoke(1000, spokes - 1, None, vec![0; 16]);
        assert_eq!(common.spoke_count, 1);
    }

    /// The control is set from the same inputs as the tick the tracker
    /// gets, each revolution, whether or not anything asks for tracking.
    #[test]
    fn a_revolution_sets_target_tracking() {
        let radars = SharedRadars::new();
        let info = test_helpers::radar_info(&radars, "TRACK", None);
        assert!(info.controls.get(&ControlId::TargetTracking).is_some());
        let control_update_rx = info.controls.control_update_subscribe();
        let controls = info.controls.clone();
        let (arpa_tx, mut arpa_rx) = mpsc::channel(4);
        let args = <Cli as clap::Parser>::parse_from(["mayara-server"]);
        let mut common = CommonRadar::new(
            &args,
            info.key(),
            info,
            radars,
            control_update_rx,
            false,
            Some(arpa_tx),
        );
        let target_tracking = || {
            controls
                .get(&ControlId::TargetTracking)
                .and_then(|c| c.value)
        };

        common.add_spoke(1000, 0, None, vec![0; 16]);
        common.add_spoke(1000, 100, None, vec![0; 16]);
        assert_eq!(target_tracking(), None, "no value before a revolution");

        common.add_spoke(1000, 0, None, vec![0; 16]);
        let Ok(TrackerInput::Revolution { missing, .. }) = arpa_rx.try_recv() else {
            panic!("the revolution reached the tracker");
        };
        assert_eq!(target_tracking(), Some(missing.target_tracking() as f64));
    }

    fn idle_tracking_rig() -> (SharedRadars, RadarInfo, mpsc::Receiver<TrackerInput>) {
        let radars = SharedRadars::new();
        let (arpa_tx, arpa_rx) = mpsc::channel(4);
        radars.set_arpa_tx(arpa_tx);
        let info = radars
            .add(test_helpers::radar_info(&radars, "IDLE", None))
            .unwrap();
        (radars, info, arpa_rx)
    }

    fn target_tracking_of(info: &RadarInfo) -> Option<f64> {
        info.controls
            .get(&ControlId::TargetTracking)
            .and_then(|c| c.value)
    }

    /// Revolutions are the only source while the antenna sweeps, so the
    /// watchdog never contradicts them.
    #[test]
    fn idle_target_tracking_leaves_a_sweeping_radar_alone() {
        let (radars, info, mut arpa_rx) = idle_tracking_rig();
        info.mark_revolution_at(1000, true);

        let soon = 1000 + SWEEP_TIMEOUT.as_millis() as u64 - 1;
        radars.refresh_idle_target_tracking_at(soon);

        assert!(arpa_rx.try_recv().is_err());
        assert_eq!(target_tracking_of(&info), None);
    }

    /// Once revolutions stop, the watchdog sets the control and tells the
    /// tracker, without a revolution that would age its targets.
    #[test]
    fn idle_target_tracking_rechecks_a_radar_that_stopped_sweeping() {
        let (radars, info, mut arpa_rx) = idle_tracking_rig();
        info.mark_revolution_at(1000, true);

        radars.refresh_idle_target_tracking_at(1000 + SWEEP_TIMEOUT.as_millis() as u64);

        let Ok(TrackerInput::Inputs {
            radar_key, missing, ..
        }) = arpa_rx.try_recv()
        else {
            panic!("the inputs reached the tracker");
        };
        assert_eq!(radar_key, info.key());
        assert!(!missing.heading, "the last sweep had the radar's heading");
        assert_eq!(
            target_tracking_of(&info),
            Some(missing.target_tracking() as f64)
        );
    }

    /// A radar found in standby gets a value without ever transmitting.
    #[test]
    fn idle_target_tracking_covers_a_radar_that_never_swept() {
        let (radars, info, mut arpa_rx) = idle_tracking_rig();

        radars.refresh_idle_target_tracking_at(0);

        assert!(matches!(
            arpa_rx.try_recv(),
            Ok(TrackerInput::Inputs { .. })
        ));
        assert!(target_tracking_of(&info).is_some());
    }

    /// Only the radar's own heading outlasts the sweep. A bearing made from
    /// navdata's heading is not the radar's, and once that heading expires
    /// in standby, nothing is left to give echoes a true bearing.
    #[test]
    fn standby_keeps_only_a_heading_the_radar_sent() {
        let sweep = |heading| {
            let radars = SharedRadars::new();
            let info = test_helpers::radar_info(&radars, "HDG", None);
            let shared = info.clone();
            let control_update_rx = info.controls.control_update_subscribe();
            let args = <Cli as clap::Parser>::parse_from(["mayara-server"]);
            let mut common = CommonRadar::new(
                &args,
                info.key(),
                info,
                radars,
                control_update_rx,
                false,
                None,
            );
            for angle in [0, 100, 0] {
                common.add_spoke(1000, angle, heading, vec![0; 16]);
            }
            shared.last_sweep_had_radar_heading.load(Ordering::Relaxed)
        };

        assert!(sweep(Some(0)), "the radar sent its heading");
        assert!(!sweep(None), "the radar sent no heading");
    }

    /// A picture twice as fine as the test radar's 2048 spokes, and a choice
    /// between the spokes as they are and that grid.
    const FINE: Grid = Grid {
        spokes: 4096,
        samples: 32,
    };
    const PICTURE: Picture = Picture {
        grid: FINE,
        resolutions: &[("As sent", None), ("Fine", Some(FINE))],
    };

    /// A radar with `PICTURE` at the image resolution `resolution`, and the
    /// spoke batches it broadcasts.
    fn picture_rig(resolution: i32) -> (CommonRadar, broadcast::Receiver<Bytes>) {
        let radars = SharedRadars::new();
        let mut info = test_helpers::radar_info_with_image_resolution(&radars, "PIC");
        info.set_picture(PICTURE);
        info.controls
            .set_value(
                &ControlId::ImageResolution,
                Value::Number(resolution.into()),
            )
            .unwrap();
        let rx = info.message_tx.subscribe();
        let control_update_rx = info.controls.control_update_subscribe();
        let args = <Cli as clap::Parser>::parse_from(["mayara-server"]);
        let common = CommonRadar::new(
            &args,
            info.key(),
            info,
            radars,
            control_update_rx,
            false,
            None,
        );
        (common, rx)
    }

    fn broadcast_spokes(rx: &mut broadcast::Receiver<Bytes>) -> Vec<(u32, usize)> {
        let bytes = rx.try_recv().expect("a batch was broadcast");
        RadarMessage::parse_from_bytes(&bytes)
            .unwrap()
            .spokes
            .iter()
            .map(|s| (s.angle, s.data.len()))
            .collect()
    }

    /// Clients are told the picture's grid, with sparse spokes, while the
    /// radar keeps its own for tracking and trails.
    #[test]
    fn a_picture_declares_its_own_geometry() {
        let (common, _) = picture_rig(0);
        let info = &common.info;

        assert_eq!(
            (info.picture_spokes(), info.picture_spoke_len()),
            (4096, 32)
        );
        assert_eq!(
            (info.spokes_per_revolution, info.max_spoke_len),
            (2048, 512)
        );
        assert!(info.sparse_spokes);
    }

    /// The spokes of a picture are always far apart, so they are drawn
    /// filled: smoothed by default, and Clean is not on offer.
    #[test]
    fn a_picture_is_drawn_filled() {
        use crate::radar::settings::SPOKE_PROCESSING_SMOOTH;
        const CLEAN: i32 = 0;
        let (common, _) = picture_rig(0);
        let controls = &common.info.controls;
        let spoke_processing = controls.get(&ControlId::SpokeProcessing).unwrap();

        assert_eq!(controls.spoke_processing(), SPOKE_PROCESSING_SMOOTH);
        assert!(
            !spoke_processing
                .item()
                .valid_values
                .clone()
                .unwrap()
                .contains(&CLEAN)
        );
        controls.set_spoke_processing(CLEAN);
        assert_eq!(controls.spoke_processing(), SPOKE_PROCESSING_SMOOTH);
    }

    #[test]
    fn the_spokes_as_sent_go_out_once_on_the_picture_angles() {
        let (mut common, mut rx) = picture_rig(0);

        for angle in [0, 1, 2, 0] {
            common.add_spoke(1000, angle, None, vec![5; 16]);
        }

        assert_eq!(broadcast_spokes(&mut rx), [(0, 16), (2, 16), (4, 16)]);
    }

    /// Each spoke waits for the next to blend with, so a turn goes out one
    /// spoke late, and the spoke count stays the radar's.
    #[test]
    fn a_fine_picture_goes_out_resampled() {
        let (mut common, mut rx) = picture_rig(1);

        for angle in [0, 1, 2, 0] {
            common.add_spoke(1000, angle, None, vec![5; 16]);
        }

        assert_eq!(
            broadcast_spokes(&mut rx),
            [(0, 32), (1, 32), (2, 32), (3, 32)]
        );
        let spokes = common.info.controls.get(&ControlId::Spokes);
        assert_eq!(spokes.and_then(|c| c.value), Some(3.));
    }

    /// A radar learns its legend after it is found, as a Quantum does from
    /// its model: strengths blend by the legend the spokes come with.
    #[test]
    fn a_picture_blends_by_the_legend_the_radar_reports() {
        let (mut common, mut rx) = picture_rig(1);
        common.info.set_pixel_values(128);

        for (angle, strength) in [(0, 0), (1, 100), (2, 100), (0, 0)] {
            common.add_spoke(1000, angle, None, vec![strength; 16]);
        }

        let bytes = rx.try_recv().expect("a batch was broadcast");
        let message = RadarMessage::parse_from_bytes(&bytes).unwrap();
        let between = message.spokes[1].data[0];
        assert!(0 < between && between < 100, "{between}");
    }

    pub(crate) mod test_helpers {
        use super::*;
        use crate::radar::settings::new_auto_standby;
        use clap::Parser;

        /// Mint a stand-in for `RadarInfo.is_idle` so the test above
        /// doesn't have to construct a full `RadarInfo`. If the field
        /// type changes, the caller fails to compile.
        pub(super) fn dummy_is_idle_field() -> Arc<AtomicBool> {
            Arc::new(AtomicBool::new(false))
        }

        /// A radar with the `AutoStandby` control at its default, keyed on
        /// `serial` plus the optional dual-range suffix.
        pub(crate) fn radar_info(
            radars: &SharedRadars,
            serial: &str,
            dual: Option<&str>,
        ) -> RadarInfo {
            radar_info_with_spokes(radars, serial, dual, false)
        }

        /// A radar with an image resolution control to choose its picture.
        pub(super) fn radar_info_with_image_resolution(
            radars: &SharedRadars,
            serial: &str,
        ) -> RadarInfo {
            let args = Cli::parse_from(["mayara-server"]);
            let addr = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 6878);
            RadarInfo::new(
                radars,
                &args,
                Brand::Emulator,
                Some(serial),
                None,
                None,
                16,
                2048,
                512,
                addr,
                Ipv4Addr::new(10, 0, 0, 1),
                addr,
                addr,
                addr,
                |id, tx| {
                    let mut controls = HashMap::new();
                    crate::radar::settings::new_list(
                        ControlId::ImageResolution,
                        &["As sent", "Fine"],
                    )
                    .applied_by_mayara()
                    .build(&mut controls);
                    SharedControls::new(id, tx, &args, controls)
                },
                false,
                false,
            )
        }

        pub(super) fn radar_info_with_spokes(
            radars: &SharedRadars,
            serial: &str,
            dual: Option<&str>,
            sparse_spokes: bool,
        ) -> RadarInfo {
            let args = Cli::parse_from(["mayara-server"]);
            let addr = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 6878);
            RadarInfo::new(
                radars,
                &args,
                Brand::Emulator,
                Some(serial),
                None,
                dual,
                16,
                2048,
                512,
                addr,
                Ipv4Addr::new(10, 0, 0, 1),
                addr,
                addr,
                addr,
                |id, tx| {
                    let mut controls = HashMap::new();
                    new_auto_standby().build(&mut controls);
                    SharedControls::new(id, tx, &args, controls)
                },
                false,
                sparse_spokes,
            )
        }
    }

    /// The angles of each batch broadcast while a radar sends a spoke for
    /// each of `angles`, in batches of 64.
    fn batches_with_spokes_at(angles: impl Iterator<Item = u16>) -> Vec<Vec<u32>> {
        let radars = SharedRadars::new();
        let info = test_helpers::radar_info_with_spokes(&radars, "BATCH", None, true);
        let mut rx = info.message_tx.subscribe();
        let control_update_rx = info.controls.control_update_subscribe();
        let args = <Cli as clap::Parser>::parse_from(["mayara-server"]);
        let mut common = CommonRadar::new(
            &args,
            info.key(),
            info,
            radars,
            control_update_rx,
            false,
            None,
        );
        common.set_spoke_batch_threshold(64);

        for angle in angles {
            common.add_spoke(1000, angle, None, vec![5; 16]);
            common.send_spoke_message();
        }

        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|bytes| {
                let message = RadarMessage::parse_from_bytes(&bytes).unwrap();
                message.spokes.iter().map(|s| s.angle).collect()
            })
            .collect()
    }

    #[test]
    fn a_batch_covers_the_same_part_of_a_turn_however_sparse_the_spokes() {
        let last_angles = |step| -> Vec<u32> {
            batches_with_spokes_at((0..256).step_by(step))
                .iter()
                .filter_map(|batch| batch.last().copied())
                .collect()
        };

        assert_eq!(last_angles(1), [63, 127, 191, 255]);
        assert_eq!(last_angles(8), [64, 136, 208]);
    }

    #[test]
    fn a_batch_fills_up_while_the_antenna_stands_still() {
        let batches = batches_with_spokes_at(std::iter::repeat_n(7, 130));

        assert_eq!(batches.iter().map(Vec::len).collect::<Vec<_>>(), [64, 64]);
    }

    /// Anything drawn into a replayed spoke is an echo to the tracker: a ring
    /// at the edge of the range swallowed ships that came in across it.
    #[test]
    fn a_replayed_spoke_shows_only_what_the_radar_sent() {
        let radars = SharedRadars::new();
        let info = test_helpers::radar_info(&radars, "REPLAY", None);
        let mut rx = info.message_tx.subscribe();
        let control_update_rx = info.controls.control_update_subscribe();
        let args = <Cli as clap::Parser>::parse_from(["mayara-server"]);
        let replay = true;
        let mut common = CommonRadar::new(
            &args,
            info.key(),
            info,
            radars,
            control_update_rx,
            replay,
            None,
        );
        common.set_spoke_batch_threshold(1);

        let sent = vec![0, 3, 5, 0, 0, 0, 0, 0];
        common.add_spoke(1000, 0, None, sent.clone());
        common.send_spoke_message();

        let message = RadarMessage::parse_from_bytes(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(message.spokes[0].data, sent);
    }

    /// Only a radar that skips spokes offers a way to process them; setting
    /// it on another radar, as an old config or recording may, is ignored.
    #[test]
    fn only_a_radar_that_skips_spokes_offers_spoke_processing() {
        let radars = SharedRadars::new();
        let sparse = test_helpers::radar_info_with_spokes(&radars, "SPARSE", None, true);
        let full = test_helpers::radar_info_with_spokes(&radars, "FULL", None, false);

        sparse.controls.set_spoke_processing(2);
        full.controls.set_spoke_processing(2);

        assert_eq!(sparse.controls.spoke_processing(), 2);
        assert!(full.controls.get(&ControlId::SpokeProcessing).is_none());
    }

    // ----- Power::from_value -----

    #[test]
    fn power_from_value_parses_fault_variants() {
        assert_eq!(
            Power::from_value(&serde_json::json!(4)).unwrap(),
            Power::Fault
        );
        assert_eq!(
            Power::from_value(&serde_json::json!(4.0)).unwrap(),
            Power::Fault
        );
        assert_eq!(
            Power::from_value(&serde_json::json!("fault")).unwrap(),
            Power::Fault
        );
        // Case-insensitive matching.
        assert_eq!(
            Power::from_value(&serde_json::json!("Fault")).unwrap(),
            Power::Fault
        );
        // Numeric string form, same as the non-Fault states.
        assert_eq!(
            Power::from_value(&serde_json::json!("4")).unwrap(),
            Power::Fault
        );
    }

    #[test]
    fn power_from_value_rejects_unknown_status() {
        assert!(Power::from_value(&serde_json::json!("faulty")).is_err());
        assert!(Power::from_value(&serde_json::json!(5)).is_err());
        assert!(Power::from_value(&serde_json::json!(-1)).is_err());
    }

    /// The full-circle shorthand is decided on a tolerance, so pin both
    /// sides of it — and the complete sweep it also has to recognise.
    #[test]
    fn zone_is_full_circle_boundaries() {
        use std::f64::consts::TAU;

        // Coincident ends: the documented shorthand for every bearing.
        assert!(zone_is_full_circle(0.0, 0.0));
        assert!(zone_is_full_circle(1.5, 1.5));

        // Just inside the tolerance is still the shorthand...
        assert!(zone_is_full_circle(0.0, ZONE_ANGLE_EPSILON * 0.999));
        // ...and just outside it is a deliberate, if very narrow, sector.
        assert!(!zone_is_full_circle(0.0, ZONE_ANGLE_EPSILON));
        assert!(!zone_is_full_circle(0.0, ZONE_ANGLE_EPSILON * 1.001));

        // A complete sweep, in either direction.
        assert!(zone_is_full_circle(0.0, TAU));
        assert!(zone_is_full_circle(-TAU, 0.0));
        assert!(zone_is_full_circle(TAU, 0.0));

        // A sweep that stops short stays the sector the operator asked for,
        // so the detector keeps agreeing with the arc the GUI draws.
        assert!(!zone_is_full_circle(0.0, TAU - 0.0009));
        assert!(!zone_is_full_circle(0.0, TAU / 2.0));
    }
}
