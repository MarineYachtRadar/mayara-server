use directories::ProjectDirs;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::time::SystemTime;

use crate::Brand;
use crate::radar::RadarInfo;
use crate::radar::range::Ranges;
use crate::radar::settings::{ControlId, DEFAULT_AUTO_STANDBY};

pub(crate) fn get_project_dirs() -> ProjectDirs {
    directories::ProjectDirs::from("net", "verruijt", "mayara")
        .expect("Cannot find project directories")
}

pub(crate) fn default_range_units() -> i32 {
    0 // Nautical (default)
}

fn default_auto_standby() -> i32 {
    DEFAULT_AUTO_STANDBY as i32
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct GuardZone {
    pub start_angle: f64,    // Start angle in radians (SI)
    pub end_angle: f64,      // End angle in radians (SI)
    pub start_distance: f64, // Inner distance in meters
    pub end_distance: f64,   // Outer distance in meters
    pub enabled: bool,
}

/// Exclusion zone for stationary radar installations.
/// Areas within exclusion zones are displayed differently and targets are not tracked.
pub type ExclusionZone = GuardZone;

/// Rectangular exclusion zone for stationary radar installations.
/// Defined by two corners (x1,y1) and (x2,y2) that form one edge, plus a width.
/// Coordinates are in meters from radar position (x=east, y=north).
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct ExclusionRect {
    pub x1: f64,    // First corner X (meters from radar, positive = east)
    pub y1: f64,    // First corner Y (meters from radar, positive = north)
    pub x2: f64,    // Second corner X (defines one edge with first corner)
    pub y2: f64,    // Second corner Y (defines one edge with first corner)
    pub width: f64, // Perpendicular width of rectangle (always positive)
    pub enabled: bool,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub(crate) struct Radar {
    pub id: usize,
    pub user_name: String,
    /// The spoke processing chosen, kept only for a radar that offers one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spoke_processing_mode: Option<i32>, // 0 = Clean, 1 = Fill, 2 = Reduce, 3 = Smooth
    /// The setting `spoke_processing_mode` replaced, which every radar saved:
    /// Clean where it offered no choice. Kept for a radar not found since,
    /// until it is.
    #[serde(
        default,
        rename = "spoke_processing",
        skip_serializing_if = "Option::is_none"
    )]
    legacy_spoke_processing: Option<i32>,
    #[serde(default = "default_range_units")]
    pub range_units: i32, // 0 = Nautical, 1 = Metric, 2 = Mixed, 3 = Statute, 4 = Kiloyards
    #[serde(default = "default_auto_standby")]
    pub auto_standby: i32, // Index into the AutoStandby control's choices
    /// Degrees clockwise, kept only for a radar that mayara aligns itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearing_alignment: Option<f64>,

    // Data that is computed and not immediately known when starting
    pub model_name: Option<String>, // Descriptive model name (4G, HALO)
    pub ranges: Option<Vec<i32>>,   // Detected ranges

    // Guard zones
    #[serde(default)]
    pub guard_zone_1: Option<GuardZone>,
    #[serde(default)]
    pub guard_zone_2: Option<GuardZone>,

    // Exclusion zones (stationary installations only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_zone_1: Option<ExclusionZone>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_zone_2: Option<ExclusionZone>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_zone_3: Option<ExclusionZone>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_zone_4: Option<ExclusionZone>,

    // Rectangular exclusion zones (stationary installations only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_rect_1: Option<ExclusionRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_rect_2: Option<ExclusionRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_rect_3: Option<ExclusionRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_rect_4: Option<ExclusionRect>,

    // ARPA/Target tracking settings
    #[serde(default)]
    pub arpa_max_speed: i32, // 0 = Normal (25kn), 1 = Medium (40kn), 2 = Fast (50kn)
    #[serde(default)]
    pub doppler_auto_track: bool,
    #[serde(default)]
    pub arpa_show_acquiring: bool,
    /// Absent means on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_fixed_echoes: Option<bool>,
}

/// Where the answer to the telemetry question lives, so the user is asked
/// once and never again. A run that cannot store settings cannot remember an
/// answer either, and so never asks and never reports.
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub(crate) struct TelemetryConfig {
    /// Random id for this install, created when consent is first given so
    /// repeat runs are not counted as separate installs. Never derived from
    /// anything about the boat, the radar or the network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_id: Option<String>,
    /// `None` until the user has answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub(crate) struct Config {
    pub radars: HashMap<String, Radar>,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
}

/// What the server may do about telemetry, and whether the GUI should put the
/// question to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    /// Settings are not being stored, so an answer could not be remembered.
    /// Never ask, never report.
    Unavailable,
    /// The user has not answered yet.
    Unasked,
    Granted,
    Denied,
}

#[derive(Debug, Clone)]
pub(crate) struct Persistence {
    pub config: Config,
    timestamp: SystemTime,
    path: PathBuf,
    /// The settings file this run wanted but cannot write. `None` when
    /// settings are stored, and when a replay run wants none.
    unwritable: Option<PathBuf>,
    /// Set when an answer to the telemetry question could not be written.
    /// The stored answer no longer matches what the user asked for, so this
    /// run neither reports nor asks again.
    consent_unwritable: bool,
    /// Radars whose model-dependent controls have taken their saved values.
    model_controls_restored: HashSet<String>,
}

const SETTINGS_FILE: &str = "settings.json";

/// A radar this install has seen before, remembered across restarts.
///
/// Discovery is the same for everyone, but the advice is not: someone whose
/// radar worked last week has a different problem from someone setting one up
/// for the first time, and the page can only say so if it knows.
#[derive(Debug, Clone, PartialEq)]
pub struct KnownRadar {
    pub brand: Option<Brand>,
    /// The name the user gave it, or the one the radar reported.
    pub name: String,
    /// Model as last detected, e.g. `HALO24`.
    pub model: Option<String>,
}

/// What this run does with radar settings. Reported by the status endpoint
/// and, when settings are going nowhere, sent to every connecting client as
/// a Signal K notification.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsStorage {
    /// Settings are read from and written to this file.
    Stored(PathBuf),
    /// This file cannot be written, so nothing the user sets up is
    /// remembered. Named, so they know which permissions to fix.
    Unwritable(PathBuf),
    /// A replay run keeps nothing on purpose.
    NotWanted,
}

/// What a run can do with the settings file it found.
enum Loaded {
    /// Settings are read and written normally.
    Writable,
    /// Existing settings were read but cannot be changed -- a file that
    /// belongs to someone else.
    ReadOnly,
    /// Nothing could be read and nothing can be written.
    Unusable,
}

/// The settings file to read and write, or `None` when the config directory
/// cannot be created. A radar works fine without one, so an unwritable
/// config directory -- a read-only mount, a host directory owned by another
/// user -- costs the user their remembered settings, never their radar.
fn settings_path(config_dir: &std::path::Path) -> Option<PathBuf> {
    if let Err(e) = fs::create_dir_all(config_dir) {
        warn!(
            "Cannot create settings directory '{}': {}",
            config_dir.display(),
            e
        );
        warn!("Radar names, guard zones and other settings will not be remembered");
        return None;
    }
    Some(config_dir.join(SETTINGS_FILE))
}

impl Persistence {
    /// A persistence that remembers nothing. An empty path is the marker
    /// every write path already checks; `unwritable` names the file this run
    /// failed to write, and stays `None` when it never wanted one.
    fn disabled(unwritable: Option<PathBuf>) -> Self {
        Persistence {
            config: Config {
                radars: HashMap::new(),
                telemetry: TelemetryConfig::default(),
            },
            timestamp: SystemTime::UNIX_EPOCH,
            path: PathBuf::new(),
            unwritable,
            consent_unwritable: false,
            model_controls_restored: HashSet::new(),
        }
    }

    /// Whether the settings file has a radar with this key.
    pub(crate) fn has_radar(&self, key: &str) -> bool {
        self.config.radars.contains_key(key)
    }

    /// Every radar in the settings file, whether or not it is on the air now.
    pub(crate) fn known_radars(&self) -> Vec<KnownRadar> {
        let mut known: Vec<KnownRadar> = self
            .config
            .radars
            .iter()
            .map(|(key, radar)| KnownRadar {
                brand: Brand::from_key(key),
                name: if radar.user_name.is_empty() {
                    key.clone()
                } else {
                    radar.user_name.clone()
                },
                model: radar.model_name.clone(),
            })
            .collect();
        // A map's order is nobody's idea of an order; the page shows these to
        // a person.
        known.sort_by(|a, b| a.name.cmp(&b.name));
        known
    }

    pub(crate) fn storage(&self) -> SettingsStorage {
        match &self.unwritable {
            Some(path) => SettingsStorage::Unwritable(path.clone()),
            None if self.path.as_os_str().is_empty() => SettingsStorage::NotWanted,
            None => SettingsStorage::Stored(self.path.clone()),
        }
    }

    pub(crate) fn new() -> Self {
        if crate::replay::is_active() {
            debug!("persistence disabled in pcap replay mode");
            return Self::disabled(None);
        }
        if crate::radar::uses_tokio_spoke_clock() {
            debug!("persistence disabled on a test's clock");
            return Self::disabled(None);
        }
        // A unit test that stores a radar must not write into the settings
        // of whoever runs the tests.
        if cfg!(test) {
            return Self::disabled(None);
        }

        let config_dir = get_project_dirs().config_dir().to_owned();
        let Some(settings_path) = settings_path(&config_dir) else {
            return Self::disabled(Some(config_dir.join(SETTINGS_FILE)));
        };

        let mut this = Persistence {
            config: Config {
                radars: HashMap::new(),
                telemetry: TelemetryConfig::default(),
            },
            timestamp: SystemTime::UNIX_EPOCH,
            path: settings_path,
            unwritable: None,
            consent_unwritable: false,
            model_controls_restored: HashSet::new(),
        };

        match this.load() {
            Loaded::Writable => {
                debug!("persistence loaded: {:?}", this);
                this
            }
            Loaded::ReadOnly => {
                warn!("Radar names, guard zones and other settings will not be remembered");
                this.read_only()
            }
            Loaded::Unusable => {
                warn!("Radar names, guard zones and other settings will not be remembered");
                Self::disabled(Some(this.path))
            }
        }
    }

    /// Keep the settings that were read, write no more of them. A file owned
    /// by another user still describes this radar correctly -- the user keeps
    /// their zones and names for this run -- it just cannot take changes.
    fn read_only(self) -> Self {
        Persistence {
            config: self.config,
            timestamp: self.timestamp,
            unwritable: Some(self.path),
            path: PathBuf::new(),
            consent_unwritable: self.consent_unwritable,
            model_controls_restored: self.model_controls_restored,
        }
    }

    /// Whether the settings file will take a change. Existing settings can be
    /// readable and still belong to another user, which is what a container
    /// mount produces after the uid it runs as changes; opening for writing
    /// is the only way to find out, and it leaves the contents alone.
    fn is_writable(&self) -> bool {
        match fs::OpenOptions::new().write(true).open(&self.path) {
            Ok(_) => true,
            Err(e) => {
                warn!("cannot write config '{}': {}", self.path.display(), e);
                false
            }
        }
    }

    fn get_file_time(&self) -> SystemTime {
        let metadata = fs::metadata(&self.path);

        match metadata {
            Ok(data) => {
                if let Ok(time) = data.modified() {
                    return time;
                }
            }
            Err(e) => {
                error!("{e}");
            }
        }

        panic!(
            "Cannot check file modification of '{}' on this platform",
            self.path.display()
        );
    }

    /// What this run can do with the settings file. A first run writes an
    /// empty one, which doubles as the check that this run can write at all:
    /// `create_dir_all` succeeds on a directory that already exists but
    /// belongs to another user, so the write is what finds that out. An
    /// existing file gets the same question asked of it directly.
    fn load(&mut self) -> Loaded {
        let file = match File::open(&self.path) {
            Err(e) => {
                warn!(
                    "no config '{}' yet; starting fresh: {}",
                    self.path.display(),
                    e
                );

                return if self.save() {
                    Loaded::Writable
                } else {
                    Loaded::Unusable
                };
            }
            Ok(f) => f,
        };

        let reader = BufReader::new(file);

        match serde_json::from_reader(reader) {
            Ok(u) => {
                self.config = u;
                info!("Loaded config from '{}'", self.path.display());
            }
            Err(e) => {
                warn!(
                    "Config '{}' corrupted; starting fresh: {}",
                    self.path.display(),
                    e
                );
            }
        };

        self.timestamp = self.get_file_time();

        if self.is_writable() {
            Loaded::Writable
        } else {
            Loaded::ReadOnly
        }
    }

    fn saver(&mut self) -> Result<(), Box<dyn Error>> {
        let file = File::create(&self.path)?;

        let mut writer = BufWriter::new(&file);

        serde_json::to_writer_pretty(writer.by_ref(), &self.config)?;
        writeln!(writer)?;
        writer.flush()?;

        info!("Written config file '{}'", self.path.display());
        self.timestamp = self.get_file_time();
        Ok(())
    }

    fn save(&mut self) -> bool {
        match self.saver() {
            Err(e) => {
                warn!("cannot store config '{}': {}", self.path.display(), e);
                false
            }
            Ok(()) => true,
        }
    }

    /// Whether this run can remember anything at all.
    fn is_storing(&self) -> bool {
        matches!(self.storage(), SettingsStorage::Stored(_))
    }

    pub(crate) fn consent(&self) -> Consent {
        if !self.is_storing() || self.consent_unwritable {
            return Consent::Unavailable;
        }
        match self.config.telemetry.consent {
            None => Consent::Unasked,
            Some(true) => Consent::Granted,
            Some(false) => Consent::Denied,
        }
    }

    /// Record the user's answer. Withdrawing consent drops the install id, so
    /// a later yes is a new install rather than the old one resurfacing.
    ///
    /// An answer that cannot be written is not an answer: the file still
    /// holds the previous one, which a restart would restore -- turning a
    /// withdrawn consent back into a granted one behind the user's back. So a
    /// failed write puts this run in the same place as having no settings
    /// file at all: nothing is reported, and nothing more is asked.
    pub(crate) fn set_consent(&mut self, granted: bool) -> Consent {
        if !self.is_storing() || self.consent_unwritable {
            return Consent::Unavailable;
        }

        let previous = self.config.telemetry.clone();
        self.config.telemetry.consent = Some(granted);
        if !granted {
            self.config.telemetry.install_id = None;
        }

        if !self.save() {
            self.config.telemetry = previous;
            self.consent_unwritable = true;
            return Consent::Unavailable;
        }

        self.consent()
    }

    /// The id this install reports under, created on first use. Only ever
    /// called once reporting is allowed, so creating one here is not a
    /// decision about whether to report -- that has already been made.
    pub(crate) fn ensure_install_id(&mut self) -> Option<String> {
        if self.consent() == Consent::Unavailable {
            return None;
        }

        if self.config.telemetry.install_id.is_none() {
            self.config.telemetry.install_id = Some(uuid::Uuid::new_v4().to_string());
            // An id that cannot be stored would be a fresh one on every
            // start, counting one install many times over.
            if !self.save() {
                self.config.telemetry.install_id = None;
                return None;
            }
        }
        self.config.telemetry.install_id.clone()
    }

    pub(crate) fn store(&mut self, radar_info: &RadarInfo) {
        self.restore_model_controls(radar_info);
        if self.path.as_os_str().is_empty() {
            return; // Pcap replay mode — no persistence
        }
        let mut modified = false;

        let radar = self.config.radars.entry(radar_info.key()).or_default();

        let user_name = radar_info.controls.user_name();
        if radar.user_name != user_name {
            radar.user_name = user_name;
            modified = true;
        }
        let spoke_processing = radar_info
            .controls
            .get(&ControlId::SpokeProcessing)
            .map(|_| radar_info.controls.spoke_processing());
        if spoke_processing.is_some() && radar.spoke_processing_mode != spoke_processing {
            radar.spoke_processing_mode = spoke_processing;
            radar.legacy_spoke_processing = None;
            modified = true;
        }
        let range_units = radar_info.controls.range_units();
        if radar.range_units != range_units {
            radar.range_units = range_units;
            modified = true;
        }
        if let Some(auto_standby) = radar_info.controls.auto_standby_index()
            && radar.auto_standby != auto_standby
        {
            radar.auto_standby = auto_standby;
            modified = true;
        }
        let bearing_alignment = radar_info.controls.mayara_bearing_alignment();
        if bearing_alignment.is_some() && radar.bearing_alignment != bearing_alignment {
            radar.bearing_alignment = bearing_alignment;
            modified = true;
        }
        let ranges = Some(radar_info.ranges.all.iter().map(|r| r.distance()).collect());
        if radar.ranges != ranges {
            radar.ranges = ranges;
            modified = true;
        }

        let model_name = radar_info.controls.model_name();
        if radar.model_name != model_name {
            radar.model_name = model_name;
            modified = true;
        }

        let guard_zone_1 = radar_info.controls.guard_zone(&ControlId::GuardZone1);
        if radar.guard_zone_1 != guard_zone_1 {
            radar.guard_zone_1 = guard_zone_1;
            modified = true;
        }

        let guard_zone_2 = radar_info.controls.guard_zone(&ControlId::GuardZone2);
        if radar.guard_zone_2 != guard_zone_2 {
            radar.guard_zone_2 = guard_zone_2;
            modified = true;
        }

        // Only persist enabled exclusion zones to keep settings.json clean
        let exclusion_zone_1 = radar_info
            .controls
            .exclusion_zone(&ControlId::ExclusionZone1)
            .filter(|z| z.enabled);
        if radar.exclusion_zone_1 != exclusion_zone_1 {
            radar.exclusion_zone_1 = exclusion_zone_1;
            modified = true;
        }

        let exclusion_zone_2 = radar_info
            .controls
            .exclusion_zone(&ControlId::ExclusionZone2)
            .filter(|z| z.enabled);
        if radar.exclusion_zone_2 != exclusion_zone_2 {
            radar.exclusion_zone_2 = exclusion_zone_2;
            modified = true;
        }

        let exclusion_zone_3 = radar_info
            .controls
            .exclusion_zone(&ControlId::ExclusionZone3)
            .filter(|z| z.enabled);
        if radar.exclusion_zone_3 != exclusion_zone_3 {
            radar.exclusion_zone_3 = exclusion_zone_3;
            modified = true;
        }

        let exclusion_zone_4 = radar_info
            .controls
            .exclusion_zone(&ControlId::ExclusionZone4)
            .filter(|z| z.enabled);
        if radar.exclusion_zone_4 != exclusion_zone_4 {
            radar.exclusion_zone_4 = exclusion_zone_4;
            modified = true;
        }

        // Only persist enabled exclusion rects to keep settings.json clean
        let exclusion_rect_1 = radar_info
            .controls
            .exclusion_rect(&ControlId::ExclusionRect1)
            .filter(|r| r.enabled);
        if radar.exclusion_rect_1 != exclusion_rect_1 {
            radar.exclusion_rect_1 = exclusion_rect_1;
            modified = true;
        }

        let exclusion_rect_2 = radar_info
            .controls
            .exclusion_rect(&ControlId::ExclusionRect2)
            .filter(|r| r.enabled);
        if radar.exclusion_rect_2 != exclusion_rect_2 {
            radar.exclusion_rect_2 = exclusion_rect_2;
            modified = true;
        }

        let exclusion_rect_3 = radar_info
            .controls
            .exclusion_rect(&ControlId::ExclusionRect3)
            .filter(|r| r.enabled);
        if radar.exclusion_rect_3 != exclusion_rect_3 {
            radar.exclusion_rect_3 = exclusion_rect_3;
            modified = true;
        }

        let exclusion_rect_4 = radar_info
            .controls
            .exclusion_rect(&ControlId::ExclusionRect4)
            .filter(|r| r.enabled);
        if radar.exclusion_rect_4 != exclusion_rect_4 {
            radar.exclusion_rect_4 = exclusion_rect_4;
            modified = true;
        }

        let arpa_max_speed = radar_info.controls.arpa_detect_max_speed();
        if radar.arpa_max_speed != arpa_max_speed {
            radar.arpa_max_speed = arpa_max_speed;
            modified = true;
        }

        // A run without ARPA has no such control, and its absence must not
        // overwrite the saved choice.
        if radar_info
            .controls
            .contains_key(&ControlId::ArpaShowAcquiring)
        {
            let arpa_show_acquiring = radar_info.controls.arpa_show_acquiring();
            if radar.arpa_show_acquiring != arpa_show_acquiring {
                radar.arpa_show_acquiring = arpa_show_acquiring;
                modified = true;
            }
        }

        // Only a stationary radar has this control.
        if radar_info
            .controls
            .contains_key(&ControlId::ColorFixedEchoes)
        {
            let color_fixed_echoes = Some(radar_info.controls.color_fixed_echoes());
            if radar.color_fixed_echoes != color_fixed_echoes {
                radar.color_fixed_echoes = color_fixed_echoes;
                modified = true;
            }
        }

        // Until the model is known there is no Doppler Auto Track control,
        // and its absence must not overwrite the saved choice.
        if radar_info
            .controls
            .contains_key(&ControlId::DopplerAutoTrack)
        {
            let doppler_auto_track = radar_info.controls.doppler_auto_track();
            if radar.doppler_auto_track != doppler_auto_track {
                radar.doppler_auto_track = doppler_auto_track;
                modified = true;
            }
        }

        if modified {
            let _ = self.save();
        }
    }

    /// Give the controls a radar only gets once its model is known their
    /// saved values, the first time they are there. They do not exist yet
    /// when `update_info_from_persistence` runs as the radar is found.
    fn restore_model_controls(&mut self, radar_info: &RadarInfo) {
        let controls = &radar_info.controls;
        if !controls.contains_key(&ControlId::DopplerAutoTrack)
            || !self.model_controls_restored.insert(radar_info.key())
        {
            return;
        }
        if let Some(p) = self.config.radars.get(&radar_info.key()) {
            controls.set_doppler_auto_track(p.doppler_auto_track);
        }
    }

    /// Move settings saved under a radar's address-derived key across to
    /// the key it is known by now, once.
    ///
    /// The move matters as much as the copy: leaving the old entry behind
    /// would have every later start find it again, and would let a
    /// different radar that happens to take the same address inherit the
    /// settings of the one it replaced.
    fn take_legacy_entry(&mut self, key: &str, legacy: &str) -> bool {
        if legacy == key || self.config.radars.contains_key(key) {
            return false;
        }
        let Some(entry) = self.config.radars.remove(legacy) else {
            return false;
        };
        log::info!(
            "{}: adopting the settings saved under its previous key '{}'",
            key,
            legacy
        );
        self.config.radars.insert(key.to_string(), entry);
        if !self.path.as_os_str().is_empty() {
            let _ = self.save();
        }
        true
    }

    pub(crate) fn update_info_from_persistence(&mut self, info: &mut RadarInfo) {
        self.take_legacy_entry(&info.key(), &crate::radar::legacy_address_key(info));
        // A radar found again after it was removed gets its controls anew.
        self.model_controls_restored.remove(&info.key());

        if let Some(p) = self.config.radars.get(&info.key()) {
            if let Some(model_name) = p.model_name.as_ref() {
                info.controls.set_model_name(model_name.clone());
            }
            info.controls.set_user_name(p.user_name.clone());
            // A radar whose picture mayara resamples offered no choice before
            // it did, so its old setting is only the Clean every radar saved.
            let legacy = p.legacy_spoke_processing.filter(|_| !info.has_picture());
            if let Some(mode) = p.spoke_processing_mode.or(legacy) {
                info.controls.set_spoke_processing(mode);
            }
            info.controls.set_range_units(p.range_units);
            info.controls.set_auto_standby(p.auto_standby);
            if let Some(degrees) = p.bearing_alignment {
                info.controls.set_mayara_bearing_alignment(degrees);
            }
            if let Some(ranges) = &p.ranges
                && !ranges.is_empty()
            {
                info.set_ranges(Ranges::new_by_distance(ranges));
            }
            if let Some(zone) = &p.guard_zone_1 {
                info.controls.set_guard_zone(&ControlId::GuardZone1, zone);
            }
            if let Some(zone) = &p.guard_zone_2 {
                info.controls.set_guard_zone(&ControlId::GuardZone2, zone);
            }
            if let Some(zone) = &p.exclusion_zone_1 {
                info.controls
                    .set_exclusion_zone(&ControlId::ExclusionZone1, zone);
            }
            if let Some(zone) = &p.exclusion_zone_2 {
                info.controls
                    .set_exclusion_zone(&ControlId::ExclusionZone2, zone);
            }
            if let Some(zone) = &p.exclusion_zone_3 {
                info.controls
                    .set_exclusion_zone(&ControlId::ExclusionZone3, zone);
            }
            if let Some(zone) = &p.exclusion_zone_4 {
                info.controls
                    .set_exclusion_zone(&ControlId::ExclusionZone4, zone);
            }
            if let Some(rect) = &p.exclusion_rect_1 {
                info.controls
                    .set_exclusion_rect(&ControlId::ExclusionRect1, rect);
            }
            if let Some(rect) = &p.exclusion_rect_2 {
                info.controls
                    .set_exclusion_rect(&ControlId::ExclusionRect2, rect);
            }
            if let Some(rect) = &p.exclusion_rect_3 {
                info.controls
                    .set_exclusion_rect(&ControlId::ExclusionRect3, rect);
            }
            if let Some(rect) = &p.exclusion_rect_4 {
                info.controls
                    .set_exclusion_rect(&ControlId::ExclusionRect4, rect);
            }
            info.controls.set_arpa_max_speed(p.arpa_max_speed);
            info.controls.set_arpa_show_acquiring(p.arpa_show_acquiring);
            if let Some(on) = p.color_fixed_echoes {
                info.controls.set_color_fixed_echoes(on);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn persistence_with(key: &str, user_name: &str) -> Persistence {
        let mut radars = HashMap::new();
        radars.insert(
            key.to_string(),
            Radar {
                user_name: user_name.to_string(),
                ..Default::default()
            },
        );
        Persistence {
            config: Config {
                radars,
                ..Config::default()
            },
            ..Persistence::disabled(None)
        }
    }

    /// Tests that store radars must leave the real settings file alone.
    #[test]
    fn unit_tests_use_no_settings_file() {
        assert!(matches!(
            Persistence::new().storage(),
            SettingsStorage::NotWanted
        ));
    }

    /// Settings follow a radar to its new key exactly once, and the old
    /// entry does not linger: leaving it would have every later start find
    /// it again, and would let a different radar that later takes the same
    /// address inherit the settings of the one it replaced.
    #[test]
    fn legacy_settings_move_to_the_stable_key() {
        let mut p = persistence_with("kod0102", "Bow Radar");

        assert!(p.take_legacy_entry("kod3456", "kod0102"));
        assert_eq!(
            p.config.radars.get("kod3456").map(|r| r.user_name.as_str()),
            Some("Bow Radar")
        );
        assert!(
            !p.config.radars.contains_key("kod0102"),
            "the old entry must not linger"
        );

        assert!(
            !p.take_legacy_entry("kod3456", "kod0102"),
            "a second start has nothing left to move"
        );
    }

    /// A radar that already has settings under its stable key keeps them:
    /// whatever is under an address key is older and must not win.
    #[test]
    fn an_existing_stable_entry_is_not_overwritten() {
        let mut p = persistence_with("kod0102", "Old Name");
        p.config.radars.insert(
            "kod3456".to_string(),
            Radar {
                user_name: "Current Name".to_string(),
                ..Default::default()
            },
        );

        assert!(!p.take_legacy_entry("kod3456", "kod0102"));
        assert_eq!(
            p.config.radars.get("kod3456").map(|r| r.user_name.as_str()),
            Some("Current Name")
        );
    }

    /// The discovery page names the radars this install has had working, so
    /// someone whose radar worked last week is told something different from
    /// someone setting one up for the first time. A radar the user renamed is
    /// named the way they named it.
    #[test]
    fn known_radars_are_listed_by_the_name_the_user_would_recognise() {
        let mut p = persistence_with("nav1034A", "Bow Radar");
        p.config.radars.insert(
            "fur6424A".to_string(),
            Radar {
                user_name: String::new(),
                model_name: Some("DRS4D-NXT".to_string()),
                ..Default::default()
            },
        );

        let known = p.known_radars();

        assert_eq!(known.len(), 2);
        // Sorted, so the page does not reshuffle them between visits.
        assert_eq!(known[0].name, "Bow Radar");
        assert_eq!(known[0].brand, Some(Brand::Navico));
        // No name of its own falls back to the key, which at least identifies it.
        assert_eq!(known[1].name, "fur6424A");
        assert_eq!(known[1].brand, Some(Brand::Furuno));
        assert_eq!(known[1].model.as_deref(), Some("DRS4D-NXT"));
    }

    /// A first run has nothing to say about radars seen before.
    #[test]
    fn a_run_with_no_stored_radars_knows_of_none() {
        assert!(Persistence::disabled(None).known_radars().is_empty());
    }

    /// The question is only ever put to a user whose answer can be kept.
    #[test]
    fn a_run_that_stores_nothing_is_never_asked() {
        let mut p = Persistence::disabled(None);

        assert_eq!(p.consent(), Consent::Unavailable);
        assert_eq!(p.set_consent(true), Consent::Unavailable);
        assert_eq!(p.ensure_install_id(), None);
    }

    /// The answer and the id outlive the run that produced them, which is the
    /// whole reason the question is asked only once.
    #[test]
    fn consent_and_install_id_are_written_to_the_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let mut p = persistence_at(path.clone());
        assert_eq!(p.consent(), Consent::Unasked);
        assert_eq!(p.set_consent(true), Consent::Granted);

        let id = p.ensure_install_id().expect("consent means an id");
        assert!(uuid::Uuid::parse_str(&id).is_ok());
        assert_eq!(p.ensure_install_id(), Some(id.clone()), "id is stable");

        let saved: Config = serde_json::from_reader(File::open(&path).unwrap()).unwrap();
        assert_eq!(saved.telemetry.consent, Some(true));
        assert_eq!(saved.telemetry.install_id, Some(id));
    }

    /// An answer that cannot be written is worse than no answer: the file
    /// still holds the previous one, so a restart would restore it -- turning
    /// a withdrawn consent back into a granted one. The run must then behave
    /// as if it could store nothing at all.
    #[test]
    fn an_answer_that_cannot_be_written_is_not_acknowledged() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = persistence_at(dir.path().join("settings.json"));
        p.set_consent(true);
        assert_eq!(p.consent(), Consent::Granted);

        // Take the file away from under it: the parent is now a plain file,
        // which no user can write through.
        let blocked = dir.path().join("blocker");
        fs::write(&blocked, b"not a directory").unwrap();
        p.path = blocked.join("settings.json");

        assert_eq!(p.set_consent(false), Consent::Unavailable);
        assert_eq!(
            p.consent(),
            Consent::Unavailable,
            "a run that cannot record the answer must not keep reporting under the old one"
        );
        assert_eq!(p.ensure_install_id(), None);
    }

    /// Saying no drops the id, so a later yes counts as a new install rather
    /// than resurrecting the old one.
    #[test]
    fn declining_forgets_the_install_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = persistence_at(dir.path().join("settings.json"));

        p.set_consent(true);
        let first = p.ensure_install_id().unwrap();
        assert_eq!(p.set_consent(false), Consent::Denied);
        assert_eq!(p.config.telemetry.install_id, None);

        p.set_consent(true);
        assert_ne!(p.ensure_install_id().unwrap(), first);
    }

    /// Brands that never had an identity key on their address as before,
    /// so there is nothing to move.
    #[test]
    fn a_radar_still_keyed_on_its_address_moves_nothing() {
        let mut p = persistence_with("gar0102", "Radar");
        assert!(!p.take_legacy_entry("gar0102", "gar0102"));
        assert!(p.config.radars.contains_key("gar0102"));
    }

    /// The usual case: the config directory does not exist yet on first run.
    #[test]
    fn a_missing_config_directory_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("mayara");

        let path = settings_path(&config_dir).expect("first run must get a settings file");

        assert_eq!(path, config_dir.join(SETTINGS_FILE));
        assert!(config_dir.is_dir());
    }

    /// A radar must keep working when its settings cannot be stored: the
    /// config directory may be a read-only mount, or a host directory owned
    /// by another user. Blocked by a plain file standing where the directory
    /// should be, which no user -- root included -- can create through.
    #[test]
    fn an_unusable_config_directory_disables_persistence_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"not a directory").unwrap();

        assert!(settings_path(&blocker.join("mayara")).is_none());
    }

    /// The status endpoint and the connect-time warning both read this, and
    /// they must tell apart "cannot write" from "a replay run wants none" --
    /// only the first is worth warning a user about.
    #[test]
    fn storage_tells_a_failed_run_from_one_that_wants_nothing() {
        let path = PathBuf::from("/config/mayara/settings.json");

        assert_eq!(
            persistence_at(path.clone()).storage(),
            SettingsStorage::Stored(path.clone())
        );
        assert_eq!(
            Persistence::disabled(Some(path.clone())).storage(),
            SettingsStorage::Unwritable(path)
        );
        assert_eq!(
            Persistence::disabled(None).storage(),
            SettingsStorage::NotWanted
        );
    }

    /// A radar as discovery finds it: with only the controls every radar of
    /// its brand has, before its model is known.
    fn found_radar() -> RadarInfo {
        found_radar_started_with(&[])
    }

    /// The same, in a server started with these options.
    fn found_radar_started_with(options: &[&str]) -> RadarInfo {
        use crate::radar::SharedRadars;
        use crate::radar::settings::SharedControls;
        use clap::Parser;
        use std::net::{Ipv4Addr, SocketAddrV4};

        const PIXEL_VALUES: u8 = 64;
        const SPOKES: usize = 2048;
        const SPOKE_LEN: usize = 1024;
        let args = crate::Cli::parse_from(["mayara-server"].iter().chain(options));
        let addr = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 10000);
        RadarInfo::new(
            &SharedRadars::new(),
            &args,
            Brand::Furuno,
            Some("TEST0001"),
            None,
            None,
            PIXEL_VALUES,
            SPOKES,
            SPOKE_LEN,
            addr,
            Ipv4Addr::new(10, 0, 0, 1),
            addr,
            addr,
            addr,
            |id, tx| SharedControls::new(id, tx, &args, HashMap::new()),
            true,
            true,
        )
    }

    /// Doppler Auto Track only exists once the radar has told its model,
    /// which is after the saved settings were applied to the radar found.
    /// A restart must still bring the switch back the way the user left it.
    #[test]
    fn doppler_auto_track_survives_a_restart() {
        use crate::radar::settings::new_list;

        let dir = tempfile::tempdir().unwrap();
        let mut p = persistence_at(dir.path().join("settings.json"));
        let mut info = found_radar();
        p.config.radars.insert(
            info.key(),
            Radar {
                doppler_auto_track: true,
                ..Default::default()
            },
        );

        p.update_info_from_persistence(&mut info);
        p.store(&info);
        assert!(
            p.config.radars[&info.key()].doppler_auto_track,
            "a radar without the control must not overwrite the saved choice"
        );

        info.controls
            .add(new_list(ControlId::DopplerAutoTrack, &["Off", "On"]));
        p.store(&info);
        assert!(info.controls.doppler_auto_track());

        info.controls.set_doppler_auto_track(false);
        p.store(&info);
        assert!(
            !p.config.radars[&info.key()].doppler_auto_track,
            "the user's later choice is saved, not undone"
        );
    }

    /// A run without ARPA has no "Show acquiring targets" control. It must
    /// not undo the choice saved by a run that had one, and a run that has
    /// one gets the choice back and can change it.
    #[test]
    fn show_acquiring_survives_a_run_without_arpa() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = persistence_at(dir.path().join("settings.json"));
        let mut without_arpa = found_radar_started_with(&["--targets", "none"]);
        let key = without_arpa.key();
        assert!(
            !without_arpa
                .controls
                .contains_key(&ControlId::ArpaShowAcquiring)
        );
        p.config.radars.insert(
            key.clone(),
            Radar {
                arpa_show_acquiring: true,
                ..Default::default()
            },
        );

        p.update_info_from_persistence(&mut without_arpa);
        p.store(&without_arpa);
        assert!(p.config.radars[&key].arpa_show_acquiring);

        let mut with_arpa = found_radar();
        assert_eq!(with_arpa.key(), key);
        p.update_info_from_persistence(&mut with_arpa);
        assert!(with_arpa.controls.arpa_show_acquiring());

        with_arpa.controls.set_arpa_show_acquiring(false);
        p.store(&with_arpa);
        assert!(!p.config.radars[&key].arpa_show_acquiring);
    }

    /// The color of fixed echoes is on until the user turns it off, and a run
    /// that is not stationary does not undo that.
    #[test]
    fn color_fixed_echoes_survives_a_run_that_is_not_stationary() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = persistence_at(dir.path().join("settings.json"));
        let mut stationary = found_radar_started_with(&["--stationary"]);
        let key = stationary.key();
        stationary.controls.set_user_name("Quay".to_string());
        p.update_info_from_persistence(&mut stationary);
        assert!(stationary.controls.color_fixed_echoes());
        stationary.controls.set_color_fixed_echoes(false);
        p.store(&stationary);

        let mut moving = found_radar();
        p.update_info_from_persistence(&mut moving);
        p.store(&moving);
        assert_eq!(p.config.radars[&key].color_fixed_echoes, Some(false));

        let mut again = found_radar_started_with(&["--stationary"]);
        p.update_info_from_persistence(&mut again);
        assert!(!again.controls.color_fixed_echoes());
    }

    /// A radar removed and found again under the same key, as when an
    /// interface loses its address, gets a new switch that must take the
    /// saved value too.
    #[test]
    fn doppler_auto_track_survives_finding_the_radar_again() {
        use crate::radar::settings::new_list;

        let dir = tempfile::tempdir().unwrap();
        let mut p = persistence_at(dir.path().join("settings.json"));
        let key = found_radar().key();
        p.config.radars.insert(
            key.clone(),
            Radar {
                doppler_auto_track: true,
                ..Default::default()
            },
        );

        for _ in 0..2 {
            let mut info = found_radar();
            p.update_info_from_persistence(&mut info);
            info.controls
                .add(new_list(ControlId::DopplerAutoTrack, &["Off", "On"]));
            p.store(&info);
            assert!(info.controls.doppler_auto_track());
        }
        assert!(p.config.radars[&key].doppler_auto_track);
    }

    fn persistence_at(path: PathBuf) -> Persistence {
        Persistence {
            path,
            ..Persistence::disabled(None)
        }
    }

    /// First run: no settings file yet, so one is written and kept.
    #[test]
    fn a_first_run_writes_the_settings_file_it_found_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);

        assert!(matches!(
            persistence_at(path.clone()).load(),
            Loaded::Writable
        ));
        assert!(path.is_file());
    }

    /// A settings file that opens for reading may still belong to another
    /// user -- exactly what a container mount produces once the uid it runs
    /// as changes. Opening it for writing is the only way to find out.
    /// A directory standing in for the file is refused by every user, root
    /// included, which no chmod can claim.
    #[test]
    fn a_settings_file_that_rejects_writes_is_not_storage() {
        let dir = tempfile::tempdir().unwrap();

        let writable = dir.path().join("settings.json");
        fs::write(&writable, b"{}").unwrap();
        assert!(persistence_at(writable).is_writable());

        let refuses_writes = dir.path().join("unwritable.json");
        fs::create_dir(&refuses_writes).unwrap();
        assert!(!persistence_at(refuses_writes).is_writable());
    }

    /// Settings that cannot be updated are still worth having: the user keeps
    /// their radar names and zones for this run, and is told they will not
    /// survive it.
    #[test]
    fn settings_that_cannot_be_updated_are_still_read() {
        let path = PathBuf::from("/config/mayara/settings.json");
        let mut p = persistence_with("nav1034A", "Bow Radar");
        p.path = path.clone();

        let p = p.read_only();

        assert_eq!(
            p.config
                .radars
                .get("nav1034A")
                .map(|r| r.user_name.as_str()),
            Some("Bow Radar"),
            "what was read stays available for this run"
        );
        assert_eq!(p.storage(), SettingsStorage::Unwritable(path));
    }

    /// An existing directory says nothing about being able to write in it --
    /// it may belong to another user -- so a settings file that cannot be
    /// created has to disable persistence too, or every later save retries a
    /// write that cannot succeed.
    #[test]
    fn a_settings_file_that_cannot_be_written_disables_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"not a directory").unwrap();

        assert!(matches!(
            persistence_at(blocker.join(SETTINGS_FILE)).load(),
            Loaded::Unusable
        ));
    }

    /// A settings file written before auto standby existed enables it at its
    /// default, so an upgrade stands an unwatched radar down like a fresh
    /// A radar whose picture mayara resamples, which sends fewer spokes than
    /// it declares and draws them filled.
    fn radar_with_a_picture() -> RadarInfo {
        use crate::radar::resample::{Grid, Picture};
        const FINE: Grid = Grid {
            spokes: 4096,
            samples: 1024,
        };
        let mut info = found_radar();
        info.set_picture(Picture {
            grid: FINE,
            resolutions: &[("Native", None), ("Fine", Some(FINE))],
        });
        info
    }

    const FILL: i32 = 1;
    const SMOOTH: i32 = 3;

    fn restored(info: &mut RadarInfo, saved: &str) -> Persistence {
        let dir = tempfile::tempdir().unwrap();
        let mut p = persistence_at(dir.path().join("settings.json"));
        p.config
            .radars
            .insert(info.key(), serde_json::from_str(saved).unwrap());
        p.update_info_from_persistence(info);
        p.store(info);
        p
    }

    /// Settings from before a Quantum's picture was resampled hold the Clean
    /// every radar saved, which would leave its native picture full of gaps.
    #[test]
    fn a_picture_keeps_its_default_over_the_clean_every_radar_saved() {
        let mut info = radar_with_a_picture();

        let p = restored(
            &mut info,
            r#"{"id": 1, "user_name": "", "spoke_processing": 0}"#,
        );

        assert_eq!(info.controls.spoke_processing(), SMOOTH);
        let saved = serde_json::to_string(&p.config.radars[&info.key()]).unwrap();
        assert!(saved.contains(r#""spoke_processing_mode":3"#), "{saved}");
        assert!(!saved.contains(r#""spoke_processing":"#), "{saved}");
    }

    /// A radar not found since the upgrade keeps its old setting through
    /// whatever else is saved in the meantime.
    #[test]
    fn an_old_setting_waits_for_its_radar() {
        let saved = r#"{"id": 1, "user_name": "", "spoke_processing": 3}"#;
        let radar: Radar = serde_json::from_str(saved).unwrap();

        let rewritten = serde_json::to_string(&radar).unwrap();

        assert!(rewritten.contains(r#""spoke_processing":3"#), "{rewritten}");
    }

    /// What a user chose on a radar that already offered the choice is kept.
    #[test]
    fn an_older_spoke_processing_choice_survives() {
        let mut info = found_radar();

        restored(
            &mut info,
            r#"{"id": 1, "user_name": "", "spoke_processing": 3}"#,
        );

        assert_eq!(info.controls.spoke_processing(), SMOOTH);
    }

    #[test]
    fn a_later_choice_on_a_picture_is_kept() {
        let mut info = radar_with_a_picture();

        restored(
            &mut info,
            r#"{"id": 1, "user_name": "", "spoke_processing_mode": 1}"#,
        );

        assert_eq!(info.controls.spoke_processing(), FILL);
    }

    /// A picture offers no Clean, so a Clean saved for it is not taken up.
    #[test]
    fn a_picture_never_restores_clean() {
        let mut info = radar_with_a_picture();

        restored(
            &mut info,
            r#"{"id": 1, "user_name": "", "spoke_processing_mode": 0}"#,
        );

        assert_eq!(info.controls.spoke_processing(), SMOOTH);
    }

    /// install does.
    #[test]
    fn auto_standby_defaults_to_one_minute_for_old_settings() {
        let radar: Radar = serde_json::from_str(r#"{"id": 1, "user_name": "Bow"}"#).unwrap();
        assert_eq!(radar.auto_standby, DEFAULT_AUTO_STANDBY as i32);
    }

    #[test]
    fn auto_standby_round_trips() {
        let radar = Radar {
            auto_standby: 3,
            ..Default::default()
        };
        let json = serde_json::to_string(&radar).unwrap();
        let back: Radar = serde_json::from_str(&json).unwrap();
        assert_eq!(back.auto_standby, 3);
    }

    /// Mayara turns the picture of some radars itself, and then nothing else
    /// remembers how the radar is mounted. Another keeps its own alignment.
    #[test]
    fn only_an_alignment_of_mayaras_own_is_saved() {
        use crate::radar::settings::{ControlValue, new_numeric};
        use crate::radar::units::Units;

        let dir = tempfile::tempdir().unwrap();
        let mut p = persistence_at(dir.path().join("settings.json"));
        let found = |by_mayara: bool| {
            let control = new_numeric(ControlId::BearingAlignment, -180., 180.)
                .step(0.1)
                .wire_units(Units::Degrees);
            let mut info = found_radar();
            info.controls.set_user_name("Bow".to_string());
            info.controls.add(if by_mayara {
                control.applied_by_mayara()
            } else {
                control
            });
            info
        };
        let set = |info: &RadarInfo| {
            let _ = info.controls.set(&ControlId::BearingAlignment, -24.5, None);
        };
        let request = |info: &RadarInfo| {
            let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);
            let request = ControlValue {
                units: Some(Units::Degrees),
                ..ControlValue::new(ControlId::BearingAlignment, (-24.5).into())
            };
            info.controls
                .process_client_request(request, reply_tx)
                .unwrap();
        };

        let info = found(false);
        set(&info);
        p.store(&info);
        assert_eq!(p.config.radars[&info.key()].bearing_alignment, None);

        let info = found(true);
        request(&info);
        p.store(&info);
        let mut again = found(true);
        p.update_info_from_persistence(&mut again);
        let degrees = again.controls.mayara_bearing_alignment().unwrap();
        assert!((degrees + 24.5).abs() < 1e-9, "{degrees}");
    }
}
