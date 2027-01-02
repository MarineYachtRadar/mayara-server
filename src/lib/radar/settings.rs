use jiff::Timestamp;
use num_derive::{FromPrimitive, ToPrimitive};
use num_traits::{FromPrimitive, ToPrimitive};
use serde::{Deserialize, Deserializer, Serialize, de::Visitor, ser::Serializer};
use serde_json::{Number, Value};
use std::cell::RefCell;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    collections::{HashMap, HashSet},
    convert::From,
    fmt::{self, Display},
    str::FromStr,
    sync::{Arc, RwLock},
    time::Duration,
};
use strum::{EnumCount, EnumIter, EnumString, IntoStaticStr};
use thiserror::Error;
use utoipa::ToSchema;

use super::NM;
use super::range::Range;
use super::target::{FIRST_UNAVAILABLE, UNAVAILABLE_PREFIX, target_tracking_descriptions};
use super::units::Units;
use crate::Cli;
use crate::config::GuardZone;
use crate::stream::{NotificationMethod, NotificationState, NotificationValue, SignalKDelta};
use crate::{
    TargetMode,
    radar::{Power, RadarError, range::Ranges},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiVersion {
    V1 = 1,
    V3 = 3,
}

thread_local! {
    static API_VERSION: RefCell<ApiVersion> = const { RefCell::new(ApiVersion::V3) };
}

pub fn set_api_version(version: ApiVersion) {
    API_VERSION.with(|v| {
        *v.borrow_mut() = version;
    });
}
pub fn get_api_version() -> ApiVersion {
    API_VERSION.with(|v| *v.borrow())
}

#[derive(
    Eq,
    PartialEq,
    PartialOrd,
    Hash,
    Copy,
    Clone,
    Debug,
    FromPrimitive,
    ToPrimitive,
    EnumIter,
    EnumString,
    IntoStaticStr,
    EnumCount,
    ToSchema,
)]
#[repr(u8)]
#[strum(ascii_case_insensitive, serialize_all = "camelCase")]
// The order is the one in which we deem the representation is "right"
// when present as a straight list of controls. This is the same order
// as shown in the radar page for HALO on NOS MFDs.
//
// A control's number is its place in this list and nothing more: clients
// get it as `id` to sort by, and identify a control by its name. So a new
// control goes where it belongs in the order, and the numbers of those
// after it shift.
pub enum ControlId {
    Power,
    WarmupTime,
    Range,
    Mode,
    // AllAuto,
    Gain,
    ColorGain,
    Sea,
    SeaState,
    // Stc,
    // StcCurve,
    Rain,
    // Scaling,
    Doppler,
    DopplerMode,
    // Client Only, not here: ColorPalette,
    // Client Only, not here: Orientation,
    // Client Only, not here: Position,
    // Client Only, not here: Symbology,

    // Target tracking
    GuardZone1,
    GuardZone2,
    DopplerAutoTrack,
    ArpaDetectMaxSpeed,
    ArpaShowAcquiring,
    ClearTargets,

    // Exclusion zones (stationary installations only)
    ExclusionZone1,
    ExclusionZone2,
    ExclusionZone3,
    ExclusionZone4,
    // Rectangular exclusion zones (stationary installations only)
    ExclusionRect1,
    ExclusionRect2,
    ExclusionRect3,
    ExclusionRect4,
    ColorFixedEchoes,

    // Trails
    TargetTrails,
    TrailsMotion,
    DopplerTrailsOnly,
    ClearTrails,
    // TimedIdle,
    // TimedRun,
    DopplerSpeedThreshold,
    NoiseRejection,
    TargetBoost,
    TargetExpansion,
    InterferenceRejection,
    TargetSeparation,
    LocalInterferenceRejection,
    BirdMode,
    ScanSpeed,
    SideLobeSuppression,
    Tune,
    TuneFine,
    // ColorGain,
    // DisplayTiming,
    Ftc,
    // MainBangSize,
    RangeUnits,
    MainBangSuppression,
    SeaClutterCurve,
    WeakEchoes,
    DisplayTiming,
    NoTransmitSector1,
    NoTransmitSector2,
    NoTransmitSector3,
    NoTransmitSector4,
    AccentLight,
    AntennaHeight,
    AntennaForward,
    AntennaStarboard,
    BearingAlignment,
    // Orientation,
    RotationSpeed,
    MagnetronCurrent,
    SignalStrength,
    OperatingTime,
    TransmitTime,
    ModelName,
    FirmwareVersion,
    SerialNumber,
    Spokes,
    SpokeLength,
    SpokeProcessing,
    UserName,
    // Appended (not inserted above) to keep u8 discriminants of all existing
    // ControlIds stable for numeric API clients.
    TimedIdle,
    TimedRun,
    SupplyVoltage,
    DeviceTemperature,
    ScanAverageMode,
    ScanAverageSensitivity,
    ParkPosition,
    TransmitChannel,
    PulseWidth,
    NearStcCurve,
    MiddleStcCurve,
    FarStcCurve,
    StcRange,
    AntiJamming,
    EchoFormat,
    AutoStandby,
    Supply12Voltage,
    Supply5Voltage,
    ImageResolution,
    TargetTracking,
    RestoreDefaults,
    DopplerSensitivity,
}

impl Display for ControlId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s: &'static str = self.into();

        write!(f, "{}", s)
    }
}

impl ControlId {
    pub fn from_u8(value: u8) -> ControlId {
        FromPrimitive::from_u8(value).unwrap()
    }

    pub fn parse_str(s: Cow<'_, str>) -> Result<ControlId, RadarError> {
        // Numeric discriminant encoded as string
        if let Ok(num) = s.parse::<u8>() {
            return match FromPrimitive::from_u8(num) {
                Some(ct) => Ok(ct),
                None => Err(RadarError::InvalidControlId(
                    "invalid ControlId discriminant".to_string(),
                )),
            };
        }

        // Case-insensitive name lookup (Strum)
        ControlId::from_str(&s)
            .map_err(|_| RadarError::InvalidControlId("invalid ControlId discriminant".to_string()))
    }

    pub fn get_category(&self) -> Category {
        match self {
            ControlId::Power
            | ControlId::BirdMode
            | ControlId::Range
            | ControlId::Mode
            | ControlId::Gain
            | ControlId::ColorGain
            | ControlId::Sea
            | ControlId::SeaState
            | ControlId::Rain
            | ControlId::Doppler
            | ControlId::DopplerMode => Category::Base,
            ControlId::DopplerAutoTrack
            | ControlId::ArpaDetectMaxSpeed
            | ControlId::ArpaShowAcquiring
            | ControlId::ClearTargets
            | ControlId::GuardZone1
            | ControlId::GuardZone2
            | ControlId::TargetTracking => Category::Targets,
            ControlId::DopplerTrailsOnly
            | ControlId::TargetTrails
            | ControlId::ClearTrails
            | ControlId::TrailsMotion => Category::Trails,
            ControlId::AccentLight
            | ControlId::AntennaForward
            | ControlId::AntennaHeight
            | ControlId::AntennaStarboard
            | ControlId::BearingAlignment
            | ControlId::NoTransmitSector1
            | ControlId::NoTransmitSector2
            | ControlId::NoTransmitSector3
            | ControlId::NoTransmitSector4
            | ControlId::ExclusionZone1
            | ControlId::ExclusionZone2
            | ControlId::ExclusionZone3
            | ControlId::ExclusionZone4
            | ControlId::ExclusionRect1
            | ControlId::ExclusionRect2
            | ControlId::ExclusionRect3
            | ControlId::ExclusionRect4
            | ControlId::ColorFixedEchoes
            | ControlId::RangeUnits => Category::Installation,
            ControlId::UserName
            | ControlId::ModelName
            | ControlId::WarmupTime
            | ControlId::FirmwareVersion
            | ControlId::OperatingTime
            | ControlId::TransmitTime
            | ControlId::MagnetronCurrent
            | ControlId::RotationSpeed
            | ControlId::SerialNumber
            | ControlId::SignalStrength
            | ControlId::Spokes
            | ControlId::SpokeLength
            | ControlId::PulseWidth => Category::Info,
            ControlId::SupplyVoltage
            | ControlId::Supply12Voltage
            | ControlId::Supply5Voltage
            | ControlId::DeviceTemperature => Category::Info,
            ControlId::ScanAverageMode | ControlId::ScanAverageSensitivity => Category::Advanced,
            ControlId::ParkPosition | ControlId::AutoStandby | ControlId::RestoreDefaults => {
                Category::Installation
            }
            ControlId::TransmitChannel => Category::Advanced,
            ControlId::ImageResolution => Category::Advanced,
            ControlId::NoiseRejection
            | ControlId::TargetBoost
            | ControlId::TargetExpansion
            | ControlId::InterferenceRejection
            | ControlId::TargetSeparation
            | ControlId::LocalInterferenceRejection
            | ControlId::ScanSpeed
            | ControlId::SideLobeSuppression
            | ControlId::Tune
            | ControlId::TuneFine
            | ControlId::Ftc
            | ControlId::MainBangSuppression
            | ControlId::SeaClutterCurve
            | ControlId::WeakEchoes
            | ControlId::DisplayTiming
            | ControlId::SpokeProcessing
            | ControlId::DopplerSpeedThreshold
            | ControlId::DopplerSensitivity
            | ControlId::TimedIdle
            | ControlId::TimedRun
            | ControlId::NearStcCurve
            | ControlId::MiddleStcCurve
            | ControlId::FarStcCurve
            | ControlId::StcRange
            | ControlId::AntiJamming
            | ControlId::EchoFormat => Category::Advanced,
        }
    }

    pub fn get_description(&self) -> &'static str {
        match self {
            ControlId::Power => "Radar operational state",
            ControlId::WarmupTime => {
                "How long the radar still needs to warm up before transmitting"
            }
            ControlId::Range => "Maximum distance the radar is looking at",
            ControlId::Mode => "Choice of radar mode tuning to certain conditions, or custom",
            ControlId::Gain => "How sensitive the radar is to returning echoes",
            ControlId::ColorGain => "Adjust the color curve relative to gain",
            ControlId::Sea => "Sea clutter suppression",
            ControlId::SeaState => "Sea state for sea clutter suppression",
            ControlId::Rain => "Rain clutter suppression",
            ControlId::Doppler => {
                "Targets coming towards or going away from own ship shown in different colors"
            }
            ControlId::DopplerMode => "For what type of targets Doppler is used",
            ControlId::DopplerAutoTrack => {
                "Convert all Doppler targets to ARPA targets automatically"
            }
            ControlId::ArpaDetectMaxSpeed => {
                "Maximum target speed: Normal (25kn), Medium (40kn), Fast (50kn)"
            }
            ControlId::ArpaShowAcquiring => {
                "Show a target from its third echo, before it is confirmed and has a course"
            }
            ControlId::ClearTargets => "Clear all ARPA targets",
            ControlId::GuardZone1 => "First guard zone for target detection",
            ControlId::GuardZone2 => "Second guard zone for target detection",
            ControlId::TargetTracking => {
                "Whether target tracking has the GPS position and true heading it needs"
            }
            ControlId::RestoreDefaults => "Put the radar's own settings back to factory defaults",
            ControlId::ExclusionZone1 => "First exclusion zone (stationary only)",
            ControlId::ExclusionZone2 => "Second exclusion zone (stationary only)",
            ControlId::ExclusionZone3 => "Third exclusion zone (stationary only)",
            ControlId::ExclusionZone4 => "Fourth exclusion zone (stationary only)",
            ControlId::ExclusionRect1 => "First rectangular exclusion zone (stationary only)",
            ControlId::ExclusionRect2 => "Second rectangular exclusion zone (stationary only)",
            ControlId::ExclusionRect3 => "Third rectangular exclusion zone (stationary only)",
            ControlId::ExclusionRect4 => "Fourth rectangular exclusion zone (stationary only)",
            ControlId::ColorFixedEchoes => {
                "Show land, buoys and moored vessels in a color of their own (stationary only)"
            }
            ControlId::TargetTrails => "Whether target trails are shown",
            ControlId::TrailsMotion => "How target trails behave",
            ControlId::DopplerTrailsOnly => "Convert only Doppler targets to target trails",
            ControlId::ClearTrails => "Clear target trails",
            ControlId::DopplerSpeedThreshold => "Threshold speed above which Doppler is applied",
            ControlId::DopplerSensitivity => "How readily an echo is marked as moving",
            ControlId::NoiseRejection => "Filters out noise",
            ControlId::TargetBoost => "Level of how much small targets are boosted",
            ControlId::TargetExpansion => "Increases target length for small targets",
            ControlId::InterferenceRejection => "Reduces interference from other radars",
            ControlId::TargetSeparation => "Makes separation between targets more prominent",
            ControlId::LocalInterferenceRejection => {
                "How much local interference rejection is applied"
            }
            ControlId::BirdMode => "Level of optimization for bird targets",
            ControlId::ScanSpeed => "Desired rotation speed of the radar antenna",
            ControlId::SideLobeSuppression => "Level of side lobe suppression",
            ControlId::Tune => "Method to finely tune the radar receiver",
            ControlId::TuneFine => "Fine adjustment of the radar receiver tuning",
            ControlId::Ftc => "FTC",
            ControlId::RangeUnits => "Which unit system to use for range values",
            ControlId::MainBangSuppression => "Main bang suppression",
            ControlId::SeaClutterCurve => "Sea clutter curve",
            ControlId::WeakEchoes => "How many of the weak echoes are shown",
            ControlId::DisplayTiming => "Display timing",
            ControlId::NoTransmitSector1 => "First no-transmit sector",
            ControlId::NoTransmitSector2 => "Second no-transmit sector",
            ControlId::NoTransmitSector3 => "Third no-transmit sector",
            ControlId::NoTransmitSector4 => "Fourth no-transmit sector",
            ControlId::AccentLight => "Strength of the accent light",
            ControlId::AntennaForward => "Antenna offset forward of GPS position",
            ControlId::AntennaHeight => "Height of the antenna above waterline",
            ControlId::AntennaStarboard => "Antenna offset starboard of GPS position",
            ControlId::BearingAlignment => "Alignment of the antenna relative to the vessel's bow",
            ControlId::RotationSpeed => "How quickly the radar antenna rotates",
            ControlId::MagnetronCurrent => "The current supplied to the magnetron",
            ControlId::SignalStrength => "Signal strength of the radar",
            ControlId::OperatingTime => "How long the radar has been operating over its lifetime",
            ControlId::TransmitTime => "How long the radar has been transmitting over its lifetime",
            ControlId::ModelName => "Manufacturer model name of the radar",
            ControlId::FirmwareVersion => "Version of the radar firmware",
            ControlId::SerialNumber => "Manufacturer serial number of the radar",
            ControlId::Spokes => "How many spokes the radar transmitted last rotation",
            ControlId::SpokeLength => {
                "How long the spokes are that the radar transmitted last rotation"
            }
            ControlId::SpokeProcessing => "How to process spoke data for display",
            ControlId::TimedIdle => "Periodically switch between transmit and standby",
            ControlId::TimedRun => "How long the radar transmits during timed idle",
            ControlId::PulseWidth => "Current transmit pulse width selected by the radar",
            ControlId::UserName => "User defined name for the radar",
            ControlId::SupplyVoltage => "DC supply voltage at the radar",
            ControlId::Supply12Voltage => "12 V supply rail measured inside the radar",
            ControlId::Supply5Voltage => "5 V supply rail measured inside the radar",
            ControlId::DeviceTemperature => "Internal temperature of the radar",
            ControlId::ScanAverageMode => {
                "Scan-to-scan averaging reduces noise by comparing successive sweeps"
            }
            ControlId::ScanAverageSensitivity => "Threshold for scan averaging filter",
            ControlId::ParkPosition => "Antenna park position when entering standby",
            ControlId::TransmitChannel => "Transmit frequency channel selection (auto or manual)",
            ControlId::ImageResolution => {
                "Samples per spoke and spokes per rotation of the radar picture"
            }
            ControlId::NearStcCurve => "Near-range STC suppression curve",
            ControlId::MiddleStcCurve => "Middle-range STC suppression curve",
            ControlId::FarStcCurve => "Far-range STC suppression curve",
            ControlId::StcRange => "Distance boundary between STC range bands",
            ControlId::AntiJamming => {
                "Anti-jamming filter reduces interference from other radars on the same frequency"
            }
            ControlId::EchoFormat => "Experimental echo format request (NXT only: IMO or Tile)",
            ControlId::AutoStandby => {
                "Let the radar stand down when nobody has watched it for this long"
            }
        }
    }

    pub(crate) fn get_name(&self) -> &'static str {
        match self {
            ControlId::AccentLight => "Accent light",
            ControlId::AntennaForward => "Antenna forward",
            ControlId::AntennaHeight => "Antenna height",
            ControlId::AntennaStarboard => "Antenna starboard",
            ControlId::BearingAlignment => "Bearing alignment",
            // ControlId::ColorGain => "Color gain",
            ControlId::ClearTargets => "Clear targets",
            ControlId::ClearTrails => "Clear trails",
            ControlId::ColorGain => "Color gain",
            ControlId::DisplayTiming => "Display timing",
            ControlId::Doppler => "Doppler",
            ControlId::DopplerMode => "Doppler mode",
            ControlId::DopplerAutoTrack => "Doppler Auto Track",
            ControlId::ArpaDetectMaxSpeed => "ARPA Max Speed",
            ControlId::ArpaShowAcquiring => "Show acquiring targets",
            ControlId::DopplerSpeedThreshold => "Doppler speed threshold",
            ControlId::DopplerSensitivity => "Doppler sensitivity",
            ControlId::DopplerTrailsOnly => "Doppler trails only",
            ControlId::FirmwareVersion => "Firmware version",
            ControlId::Ftc => "FTC",
            ControlId::Gain => "Gain",
            ControlId::GuardZone1 => "Guard zone",
            ControlId::GuardZone2 => "Guard zone (2)",
            ControlId::TargetTracking => "Target tracking",
            ControlId::RestoreDefaults => "Restore defaults",
            ControlId::ExclusionZone1 => "Exclusion zone",
            ControlId::ExclusionZone2 => "Exclusion zone (2)",
            ControlId::ExclusionZone3 => "Exclusion zone (3)",
            ControlId::ExclusionZone4 => "Exclusion zone (4)",
            ControlId::ExclusionRect1 => "Exclusion rect",
            ControlId::ExclusionRect2 => "Exclusion rect (2)",
            ControlId::ExclusionRect3 => "Exclusion rect (3)",
            ControlId::ExclusionRect4 => "Exclusion rect (4)",
            ControlId::ColorFixedEchoes => "Color fixed echoes",
            ControlId::InterferenceRejection => "Interference rejection",
            ControlId::LocalInterferenceRejection => "Local interference rejection",
            ControlId::BirdMode => "Bird mode",
            // ControlId::MainBangSize => "Main bang size",
            ControlId::MagnetronCurrent => "Magnetron current",
            ControlId::MainBangSuppression => "Main bang suppression",
            ControlId::Mode => "Mode",
            ControlId::ModelName => "Model name",
            ControlId::NoTransmitSector1 => "No Transmit sector",
            ControlId::NoTransmitSector2 => "No Transmit sector (2)",
            ControlId::NoTransmitSector3 => "No Transmit sector (3)",
            ControlId::NoTransmitSector4 => "No Transmit sector (4)",
            ControlId::NoiseRejection => "Noise rejection",
            ControlId::OperatingTime => "Operating time",
            ControlId::TransmitTime => "Transmit time",
            // ControlId::Orientation => "Orientation",
            ControlId::Rain => "Rain clutter",
            ControlId::Range => "Range",
            ControlId::RotationSpeed => "Rotation speed",
            // ControlId::Scaling => "Scaling",
            ControlId::ScanSpeed => "Scan speed",
            ControlId::Sea => "Sea clutter",
            ControlId::SeaClutterCurve => "Sea clutter curve",
            ControlId::WeakEchoes => "Weak echoes",
            ControlId::SeaState => "Sea state",
            ControlId::SerialNumber => "Serial Number",
            ControlId::SideLobeSuppression => "Side lobe suppression",
            // ControlId::Stc => "Sensitivity Time Control",
            // ControlId::StcCurve => "STC curve",
            ControlId::SignalStrength => "Signal strength",
            ControlId::Power => "Power",
            ControlId::TargetBoost => "Target boost",
            ControlId::TargetExpansion => "Target expansion",
            ControlId::TargetSeparation => "Target separation",
            ControlId::TargetTrails => "Target trails",
            ControlId::TimedIdle => "Timed idle",
            ControlId::TimedRun => "Timed idle transmit",
            // ControlId::TimedRun => "Timed run",
            ControlId::TrailsMotion => "Target trails motion",
            ControlId::Tune => "Tune",
            ControlId::TuneFine => "Fine tune",
            ControlId::Spokes => "Spokes",
            ControlId::SpokeLength => "Spoke length",
            ControlId::SpokeProcessing => "Spoke Processing",
            ControlId::PulseWidth => "Pulse width",
            ControlId::RangeUnits => "Range Units",
            ControlId::UserName => "Custom name",
            ControlId::WarmupTime => "Warmup time",
            ControlId::SupplyVoltage => "Supply voltage",
            ControlId::Supply12Voltage => "12 V supply",
            ControlId::Supply5Voltage => "5 V supply",
            ControlId::DeviceTemperature => "Device temperature",
            ControlId::ScanAverageMode => "Scan average",
            ControlId::ScanAverageSensitivity => "Scan average sensitivity",
            ControlId::ParkPosition => "Park position",
            ControlId::TransmitChannel => "Transmit channel",
            ControlId::ImageResolution => "Image resolution",
            ControlId::NearStcCurve => "Near STC curve",
            ControlId::MiddleStcCurve => "Middle STC curve",
            ControlId::FarStcCurve => "Far STC curve",
            ControlId::StcRange => "STC range",
            ControlId::AntiJamming => "Anti-jamming",
            ControlId::EchoFormat => "Echo format",
            ControlId::AutoStandby => "Auto standby",
        }
    }

    pub(crate) fn get_destination(&self) -> ControlDestination {
        match self {
            ControlId::AccentLight => ControlDestination::Command,
            ControlId::AntennaHeight => ControlDestination::Command,
            ControlId::BearingAlignment => ControlDestination::Command,
            ControlId::BirdMode => ControlDestination::Command,
            ControlId::ClearTargets => ControlDestination::Target,
            ControlId::ClearTrails => ControlDestination::Trail,
            ControlId::ColorGain => ControlDestination::Command,
            ControlId::DisplayTiming => ControlDestination::Command,
            ControlId::Power => ControlDestination::Command,
            ControlId::WarmupTime => ControlDestination::ReadOnly,
            ControlId::Range => ControlDestination::Command,
            ControlId::Mode => ControlDestination::Command,
            ControlId::Gain => ControlDestination::Command,
            ControlId::GuardZone1 => ControlDestination::Target,
            ControlId::GuardZone2 => ControlDestination::Target,
            ControlId::TargetTracking => ControlDestination::ReadOnly,
            ControlId::RestoreDefaults => ControlDestination::Command,
            ControlId::ExclusionZone1 => ControlDestination::Target,
            ControlId::ExclusionZone2 => ControlDestination::Target,
            ControlId::ExclusionZone3 => ControlDestination::Target,
            ControlId::ExclusionZone4 => ControlDestination::Target,
            ControlId::ExclusionRect1 => ControlDestination::Target,
            ControlId::ExclusionRect2 => ControlDestination::Target,
            ControlId::ExclusionRect3 => ControlDestination::Target,
            ControlId::ExclusionRect4 => ControlDestination::Target,
            ControlId::ColorFixedEchoes => ControlDestination::Target,
            ControlId::Sea => ControlDestination::Command,
            ControlId::SeaState => ControlDestination::Command,
            ControlId::Rain => ControlDestination::Command,
            ControlId::Doppler => ControlDestination::Command,
            ControlId::DopplerMode => ControlDestination::Command,
            ControlId::DopplerAutoTrack => ControlDestination::Target,
            ControlId::ArpaDetectMaxSpeed => ControlDestination::Target,
            ControlId::ArpaShowAcquiring => ControlDestination::Target,
            ControlId::DopplerSpeedThreshold => ControlDestination::Command,
            ControlId::DopplerSensitivity => ControlDestination::Command,
            ControlId::TargetTrails => ControlDestination::Trail,
            ControlId::TrailsMotion => ControlDestination::Trail,
            ControlId::DopplerTrailsOnly => ControlDestination::Trail,
            ControlId::NoiseRejection => ControlDestination::Command,
            ControlId::TargetBoost => ControlDestination::Command,
            ControlId::TargetExpansion => ControlDestination::Command,
            ControlId::InterferenceRejection => ControlDestination::Command,
            ControlId::TargetSeparation => ControlDestination::Command,
            ControlId::LocalInterferenceRejection => ControlDestination::Command,
            ControlId::ScanSpeed => ControlDestination::Command,
            ControlId::SideLobeSuppression => ControlDestination::Command,
            ControlId::Tune => ControlDestination::Command,
            ControlId::TuneFine => ControlDestination::Command,
            ControlId::Ftc => ControlDestination::Command,
            ControlId::MainBangSuppression => ControlDestination::Command,
            ControlId::SeaClutterCurve => ControlDestination::Command,
            ControlId::WeakEchoes => ControlDestination::Command,
            ControlId::NoTransmitSector1 => ControlDestination::Command,
            ControlId::NoTransmitSector2 => ControlDestination::Command,
            ControlId::NoTransmitSector3 => ControlDestination::Command,
            ControlId::NoTransmitSector4 => ControlDestination::Command,
            ControlId::RotationSpeed => ControlDestination::Command,
            ControlId::MagnetronCurrent => ControlDestination::Command,
            ControlId::SignalStrength => ControlDestination::Command,
            ControlId::AntennaForward => ControlDestination::Command,
            ControlId::AntennaStarboard => ControlDestination::Command,
            ControlId::OperatingTime => ControlDestination::ReadOnly,
            ControlId::TransmitTime => ControlDestination::ReadOnly,
            ControlId::ModelName => ControlDestination::ReadOnly,
            ControlId::FirmwareVersion => ControlDestination::ReadOnly,
            ControlId::SerialNumber => ControlDestination::ReadOnly,
            ControlId::Spokes => ControlDestination::ReadOnly,
            ControlId::SpokeLength => ControlDestination::ReadOnly,
            ControlId::SpokeProcessing => ControlDestination::Internal,
            // Settable where a radar takes it (Koden); a brand that only
            // reports it marks its control read-only.
            ControlId::PulseWidth => ControlDestination::Command,
            ControlId::TimedIdle => ControlDestination::Command,
            ControlId::TimedRun => ControlDestination::Command,
            ControlId::RangeUnits => ControlDestination::Command,
            ControlId::UserName => ControlDestination::Internal,
            ControlId::SupplyVoltage => ControlDestination::ReadOnly,
            ControlId::Supply12Voltage => ControlDestination::ReadOnly,
            ControlId::Supply5Voltage => ControlDestination::ReadOnly,
            ControlId::DeviceTemperature => ControlDestination::ReadOnly,
            ControlId::ScanAverageMode => ControlDestination::Command,
            ControlId::ScanAverageSensitivity => ControlDestination::Command,
            ControlId::ParkPosition => ControlDestination::Command,
            ControlId::TransmitChannel => ControlDestination::Command,
            ControlId::ImageResolution => ControlDestination::Command,
            ControlId::NearStcCurve => ControlDestination::Command,
            ControlId::MiddleStcCurve => ControlDestination::Command,
            ControlId::FarStcCurve => ControlDestination::Command,
            ControlId::StcRange => ControlDestination::Command,
            ControlId::AntiJamming => ControlDestination::Command,
            ControlId::EchoFormat => ControlDestination::Command,
            ControlId::AutoStandby => ControlDestination::Internal,
        }
    }
}
///
/// Radars have settings. There are some common ones that every radar supports:
/// range, gain, sea clutter and rain clutter. Some others are less common, and
/// are usually expressed in slightly different ways.
/// For instance, a radar may have an interference rejection setting. Some will
/// have two possible values (off or on) whilst others may have multiple levels,
/// like off, low, medium and high.
///
/// To cater for this, we keep the state of these settings in generalized state
/// structures in Rust.
///
/// Per radar we keep a single Controls structure in memory that is
/// accessed from all threads that are working for that radar and any user
/// clients.
///
/// If you've got a reference to the controls object for a radar, you can
/// subscribe to any changes made to it.
///

#[derive(Debug, Serialize)]
pub struct Controls {
    #[serde(skip)]
    replay: bool,

    #[serde(flatten)]
    controls: HashMap<ControlId, Control>,

    #[serde(skip)]
    radar_id: String, // A copy of the radar's key() value
    #[serde(skip)]
    all_ranges: Ranges, // All supported ranges, used for filtering by RangeUnits
    #[serde(skip)]
    default_range_units: i32, // Default range units (0=Metric, 1=Nautical, 2=Mixed) when no control exists
    #[serde(skip)]
    all_clients_tx: tokio::sync::broadcast::Sender<ControlValue>,
    #[serde(skip)]
    sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
    #[serde(skip)]
    control_update_tx: tokio::sync::broadcast::Sender<ControlUpdate>,

    /// False when this radar's command address cannot be reached from the
    /// interface it was discovered on. Its controls are then marked read-only
    /// and sets are refused rather than sent into the void.
    #[serde(skip)]
    command_reachable: bool,

    /// Command controls a replay applies to the recording itself, so they
    /// stay settable whether or not the recorded radar's address is
    /// reachable.
    #[serde(skip)]
    replay_local: HashSet<ControlId>,

    /// The errors the radar reports right now, by code, each with its name
    /// when the code is recognised. Kept so that a client that connects
    /// later can be told, and so that they can be cleared with the radar.
    #[serde(skip)]
    active_errors: BTreeMap<u32, Option<String>>,

    /// True once the radar is forgotten and its alarms are cleared. Its
    /// receiver may still be handling a report then, and an error from that
    /// report would raise an alarm that nothing clears.
    #[serde(skip)]
    errors_retired: bool,
}

impl Controls {
    /// A copy of `control` as clients should see it: read-only if it is stored
    /// that way, or if it would be sent to a radar that cannot currently be
    /// commanded.
    ///
    /// Derived on the way out rather than written into the control, so a radar
    /// going unreachable and coming back cannot leave a stale flag behind.
    fn effective(&self, control: &Control) -> Control {
        let mut control = control.clone();
        control.item.is_read_only |= !self.command_reachable && self.sent_to_radar(&control);

        control
    }

    /// Send clients the definition and value of `controls`. The value goes
    /// along because a list starts out at 0, and a radar that then reports 0
    /// changes nothing, so no update would ever bring it.
    fn announce<'a>(&self, controls: impl IntoIterator<Item = &'a Control>) {
        let mut delta = SignalKDelta::new();
        let mut values = Vec::new();
        for control in controls {
            delta.add_meta_for_control(&self.radar_id, &self.effective(control));
            if control.item.data_type != ControlDataType::Button {
                values.push(RadarControlValue::new(&self.radar_id, control, None));
            }
        }
        delta.add_updates(values);
        if let Err(e) = self.sk_client_tx.send(delta) {
            log::trace!("No client to announce controls to: {}", e);
        }
    }

    fn sent_to_radar(&self, control: &Control) -> bool {
        control.item.destination() == ControlDestination::Command
            && !self.replay_local.contains(&control.item.control_id)
    }

    fn insert(&mut self, control_id: ControlId, value: Control) {
        // A replay cannot reach a radar, but mayara's own target controls
        // still act on the recording, as `new_base` allows.
        let replay_locked = self.replay
            && control_id.get_destination() != ControlDestination::Target
            && !value.item.applied_by_mayara;
        let v = Control {
            item: ControlDefinition {
                is_read_only: replay_locked || value.item.is_read_only,
                ..value.item
            },
            ..value
        };

        self.controls.insert(control_id, v);
    }

    pub(self) fn new_base(
        radar_id: String,
        sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
        args: &Cli,
        mut controls: HashMap<ControlId, Control>,
    ) -> Self {
        // Add _mandatory_ controls
        if !controls.contains_key(&ControlId::ModelName) {
            new_string(ControlId::ModelName)
                .read_only(true)
                .build(&mut controls);
        }

        // Note: valid range values are set per-model in update_when_model_known()
        let max_value = 120. * NM as f64;
        new_numeric(ControlId::Range, 0., max_value)
            .wire_units(Units::Meters)
            .build(&mut controls);

        new_numeric(ControlId::Spokes, 0., 9999.)
            .read_only(true)
            .build(&mut controls);
        new_numeric(ControlId::SpokeLength, 0., 9999.)
            .read_only(true)
            .build(&mut controls);

        if args.is_replay() {
            controls.iter_mut().for_each(|(_k, v)| {
                if v.item.control_id.get_destination() != ControlDestination::Target
                    && !v.item.applied_by_mayara
                {
                    v.item.is_read_only = true;
                }
            });
        }

        // Add controls that are not radar dependent

        if !controls.contains_key(&ControlId::UserName) {
            new_string(ControlId::UserName)
                .read_only(false)
                .build(&mut controls);
        }

        if args.targets != TargetMode::None {
            new_map(
                ControlId::TargetTrails,
                HashMap::from([
                    (0, "Off".to_string()),
                    (1, "15s".to_string()),
                    (2, "30s".to_string()),
                    (3, "1 min".to_string()),
                    (4, "3 min".to_string()),
                    (5, "5 min".to_string()),
                    (6, "10 min".to_string()),
                ]),
            )
            .build(&mut controls);

            new_map(
                ControlId::TrailsMotion,
                HashMap::from([(0, "Relative".to_string()), (1, "True".to_string())]),
            )
            .build(&mut controls);

            new_button(ControlId::ClearTrails).build(&mut controls);

            new_list(ControlId::ArpaDetectMaxSpeed, &["Normal", "Medium", "Fast"])
                .build(&mut controls);

            new_list(ControlId::ArpaShowAcquiring, &["Off", "On"]).build(&mut controls);

            new_button(ControlId::ClearTargets).build(&mut controls);
        }

        // Only ARPA has a tracker whose inputs can be missing. The control
        // has no value until a revolution or the watchdog tells it one.
        if args.targets == TargetMode::Arpa {
            let (id, mut control) =
                new_map(ControlId::TargetTracking, target_tracking_descriptions())
                    .read_only(true)
                    .take();
            control.value = None;
            control.timestamp = None;
            controls.insert(id, control);
        }

        let (all_clients_tx, _) = tokio::sync::broadcast::channel(32);
        let (control_update_tx, _) = tokio::sync::broadcast::channel(32);

        Controls {
            replay: args.is_replay(),
            controls,
            radar_id,
            all_ranges: Ranges::empty(),
            default_range_units: 0, // Nautical (default) - can be overridden per brand
            all_clients_tx,
            sk_client_tx,
            control_update_tx,
            command_reachable: true,
            replay_local: HashSet::new(),
            active_errors: BTreeMap::new(),
            errors_retired: false,
        }
    }
}

fn radar_error_path(radar_id: &str, code: u32) -> String {
    format!("notifications.radar.{}.error.{:#x}", radar_id, code)
}

/// Whether `path` is the alarm of an error some radar reports.
pub(crate) fn is_radar_error_path(path: &str) -> bool {
    let mut parts = path.split('.');
    parts.next() == Some("notifications")
        && parts.next() == Some("radar")
        && parts.next().is_some()
        && parts.next() == Some("error")
        && parts.next().is_some()
        && parts.next().is_none()
}

/// The notification that ends the alarm at `path`, a radar error path.
pub(crate) fn radar_error_cleared(path: &str) -> NotificationValue {
    error_cleared(path.rsplit('.').next().unwrap_or_default())
}

fn error_cleared(code: &str) -> NotificationValue {
    NotificationValue {
        state: NotificationState::Normal,
        method: Vec::new(),
        message: format!("Radar error {code} cleared"),
    }
}

fn radar_error_notification(code: u32, name: Option<&str>, active: bool) -> NotificationValue {
    if !active {
        return error_cleared(&format!("{code:#x}"));
    }
    NotificationValue {
        state: NotificationState::Alarm,
        method: vec![NotificationMethod::Visual, NotificationMethod::Sound],
        message: match name {
            Some(name) => format!("Radar error: {}", name),
            None => format!("Radar error code {:#x}", code),
        },
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SharedControls {
    #[serde(flatten, with = "arc_rwlock_serde")]
    controls: Arc<RwLock<Controls>>,
}

mod arc_rwlock_serde {
    use serde::de::Deserializer;
    use serde::ser::Serializer;
    use serde::{Deserialize, Serialize};
    use std::sync::{Arc, RwLock};

    pub fn serialize<S, T>(val: &Arc<RwLock<T>>, s: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        T::serialize(&*val.read().unwrap(), s)
    }

    #[allow(dead_code)]
    pub fn deserialize<'de, D, T>(d: D) -> Result<Arc<RwLock<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Ok(Arc::new(RwLock::new(T::deserialize(d)?)))
    }
}

impl SharedControls {
    // Create a new set of controls, for a radar.
    // There is only one set that is shared amongst the various threads and
    // structs, hence the word Shared.
    pub(crate) fn new(
        radar_id: String,
        sk_client_tx: tokio::sync::broadcast::Sender<SignalKDelta>,
        args: &Cli,
        mut controls: HashMap<ControlId, Control>,
    ) -> SharedControls {
        // All radars must have the same Status control
        new_list(
            ControlId::Power,
            &["Off", "Standby", "Transmit", "Preparing", "Fault"],
        )
        //.send_always()
        .set_valid_values([1, 2].to_vec())
        .build(&mut controls); // Only allow setting to Standby (index 1) and Transmit (index 2)

        // Guard zones - generic controls for all radars
        new_zone(ControlId::GuardZone1, -180., 180., 100000.)
            .wire_units(Units::Degrees)
            .build(&mut controls);
        new_zone(ControlId::GuardZone2, -180., 180., 100000.)
            .wire_units(Units::Degrees)
            .build(&mut controls);

        // Exclusion zones - only for stationary installations
        if args.stationary {
            new_zone(ControlId::ExclusionZone1, -180., 180., 100000.)
                .wire_units(Units::Degrees)
                .build(&mut controls);
            new_zone(ControlId::ExclusionZone2, -180., 180., 100000.)
                .wire_units(Units::Degrees)
                .build(&mut controls);
            new_zone(ControlId::ExclusionZone3, -180., 180., 100000.)
                .wire_units(Units::Degrees)
                .build(&mut controls);
            new_zone(ControlId::ExclusionZone4, -180., 180., 100000.)
                .wire_units(Units::Degrees)
                .build(&mut controls);

            // Rectangular exclusion zones - only for stationary installations
            new_rect(ControlId::ExclusionRect1, 100000.)
                .wire_units(Units::Meters)
                .build(&mut controls);
            new_rect(ControlId::ExclusionRect2, 100000.)
                .wire_units(Units::Meters)
                .build(&mut controls);
            new_rect(ControlId::ExclusionRect3, 100000.)
                .wire_units(Units::Meters)
                .build(&mut controls);
            new_rect(ControlId::ExclusionRect4, 100000.)
                .wire_units(Units::Meters)
                .build(&mut controls);

            new_list(ControlId::ColorFixedEchoes, &["Off", "On"])
                .default_value(1.)
                .build(&mut controls);
        }

        SharedControls {
            controls: Arc::new(RwLock::new(Controls::new_base(
                radar_id,
                sk_client_tx,
                args,
                controls,
            ))),
        }
    }

    pub(crate) fn add(&mut self, control_builder: ControlBuilder) {
        let (id, control) = control_builder.take();
        // Via Controls::insert, so a control added after startup is subject to
        // the same read-only rules as one added during it.
        self.controls.write().unwrap().insert(id, control);
    }

    /// Add a control to a radar that clients may already show, and send them
    /// its definition and value, as they otherwise keep the control list they
    /// fetched.
    pub(crate) fn add_announced(&mut self, control_builder: ControlBuilder) {
        let (id, control) = control_builder.take();
        let mut locked = self.controls.write().unwrap();
        locked.insert(id, control);
        locked.announce([&locked.controls[&id]]);
    }

    /// Send clients the definition and value of every control, once a step that adds
    /// controls or reshapes them, such as learning the model, is complete.
    /// A client sees a radar's definitions once, when it first sees the
    /// radar, and a radar with saved ranges is visible before its model is
    /// known. Announcing at the end of the step, not per control, means a
    /// client never sees a list before its valid values are narrowed.
    pub(crate) fn announce_controls(&self) {
        let locked = self.controls.read().unwrap();
        locked.announce(locked.controls.values());
    }

    /// Lift the replay lock from a control that its brand applies to the
    /// recording itself instead of sending it to a radar. A no-op when this
    /// is not a replay, where the radar decides as usual.
    pub(crate) fn settable_on_replay(&self, control_id: &ControlId) {
        let mut guard = self.controls.write().unwrap();
        let locked = &mut *guard;
        if !locked.replay {
            return;
        }
        if let Some(control) = locked.controls.get_mut(control_id) {
            control.item.is_read_only = false;
            locked.replay_local.insert(*control_id);
        }
    }

    /// Replace a control's definition (auto flags, min/max, etc.) while
    /// preserving any runtime state (value, auto, enabled, …) that has
    /// already been set. Falls back to a plain `add` when the control
    /// does not yet exist.
    pub(crate) fn update_definition(&mut self, control_builder: ControlBuilder) {
        let (id, new_control) = control_builder.take();
        let mut locked = self.controls.write().unwrap();
        if let Some(existing) = locked.controls.get_mut(&id) {
            let was_read_only = existing.item.is_read_only;
            existing.item = new_control.item;
            existing.item.is_read_only |= was_read_only;
        } else {
            locked.insert(id, new_control);
        }
    }

    fn get_command_tx(&self) -> tokio::sync::broadcast::Sender<ControlUpdate> {
        let locked = self.controls.read().unwrap();

        locked.control_update_tx.clone()
    }

    pub fn get_controls(&self) -> HashMap<ControlId, Control> {
        let locked = self.controls.read().unwrap();
        locked
            .controls
            .iter()
            .map(|(id, control)| (*id, locked.effective(control)))
            .collect()
    }

    pub(crate) fn new_client_subscription(&self) -> tokio::sync::broadcast::Receiver<ControlValue> {
        let locked = self.controls.read().unwrap();

        locked.all_clients_tx.subscribe()
    }

    fn normalize_value(value: &Value, control: &Control) -> Result<Value, RadarError> {
        match value {
            // Primitive types are returned unchanged
            Value::Null | Value::Bool(_) | Value::Number(_) => Ok(value.clone()),

            Value::String(s) => {
                if let Ok(num) = s.parse::<f64>() {
                    // `serde_json::Number` can hold both ints and floats.
                    // We create a Number from the parsed f64.
                    let n = match Number::from_f64(num) {
                        Some(n) => n,
                        None => {
                            return Err(RadarError::CannotSetControlIdValue(
                                control.item.control_id,
                                value.clone(),
                            ));
                        }
                    };
                    return Ok(Value::Number(n));
                }

                // Use `find` and return the HashMap key, not `position` —
                // `position` returns the iteration index, which for a
                // HashMap is nondeterministic and unrelated to the
                // control's numeric value.
                if let Some(descriptions) = &control.item.descriptions
                    && let Some((&key, _)) =
                        descriptions.iter().find(|(_, d)| d.eq_ignore_ascii_case(s))
                {
                    return Ok(Value::Number(Number::from(key)));
                }

                // 3. If no match, keep the string as it is.
                Ok(value.clone())
            }

            // For arrays we recurse into each element
            Value::Array(_) | Value::Object(_) => Err(RadarError::CannotSetControlIdValue(
                control.item.control_id,
                value.clone(),
            )),
        }
    }

    //
    // Convert to number, possibly to SI if the control_value contains a user unit.
    // If the control is an Enum style, also convert to number.
    // If it is a string or button, leave it alone.
    //
    fn convert_to_wire_number(
        cv_units: Option<Units>,
        cv_value: Option<Value>,
        control: &Control,
    ) -> Result<(Option<Units>, Option<Value>), RadarError> {
        if control.item.data_type == ControlDataType::Button
            || control.item.data_type == ControlDataType::String
        {
            return Ok((None, cv_value));
        }

        if let Some(mut value) = cv_value {
            // convert boolean and enums into numbers
            value = Self::normalize_value(&value, control)?;

            let mut value_float = match value.as_f64() {
                None => {
                    return Err(RadarError::NotNumeric(control.item.control_id, value));
                }
                Some(v) => v,
            };

            let mut units: Units = Units::None;
            if let Some(cv_units) = cv_units {
                (units, value_float) = cv_units.to_si(value_float);
            }
            if let Some(wire_units) = control.item.wire_units {
                value_float = wire_units.from_si(value_float);
                units = wire_units;
            }
            let value_number = serde_json::Number::from_f64(value_float);
            if value_number.is_none() {
                return Err(RadarError::NotNumeric(control.item.control_id, value));
            }
            let units = match units {
                Units::None => None,
                v => Some(v),
            };
            let value = Some(Value::Number(value_number.unwrap()));
            return Ok((units, value));
        }

        Ok((cv_units, cv_value))
    }

    fn convert_f64_to_wire(
        cv_units: Option<Units>,
        cv_value: Option<f64>,
        control: &Control,
    ) -> Result<Option<f64>, RadarError> {
        let value_as_value = cv_value.and_then(Number::from_f64).map(Value::Number);
        let (_, result) = Self::convert_to_wire_number(cv_units, value_as_value, control)?;
        Ok(result.and_then(|v| v.as_f64()))
    }

    // process_client_request()
    //
    // In theory this could be from anywhere that somebody holds a SharedControls reference,
    // but in practice only called from the websocket request handler in web.rs.
    // The end user has sent a control update and we need to process this.
    //
    // Some controls are handled internally, some in the data handler for a radar and the
    // rest are settings that need to be sent to the radar.
    //
    pub fn process_client_request(
        &self,
        control_value: ControlValue,
        reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
    ) -> Result<(), RadarError> {
        match self.get(&control_value.id) {
            Some(c) => {
                // Snap a requested number to the nearest settable value, so
                // a client can ask for any range and get the closest one the
                // radar has. Nearly every control is sent straight to the
                // radar rather than stored locally, so the snap in
                // Control::set only ever sees what the radar reports back —
                // the request has to be normalised here too.
                //
                // Only when the client left the units to us, which is what
                // they all do; a value in explicit units would have to be
                // converted before it could be compared with valid_values,
                // and the radar can deal with that rarity itself.
                let control_value = if c.item.data_type == ControlDataType::Number
                    && control_value.units.is_none()
                {
                    let snapped = control_value
                        .value
                        .as_ref()
                        .and_then(|v| v.as_f64())
                        .map(|v| c.snap_to_valid_value(v));
                    match snapped {
                        Some(v) => ControlValue {
                            value: Some(v.into()),
                            ..control_value
                        },
                        None => control_value,
                    }
                } else {
                    control_value
                };

                let cv_orig = control_value.clone();
                let (units, value) =
                    Self::convert_to_wire_number(control_value.units, control_value.value, &c)?;
                let end_value =
                    Self::convert_f64_to_wire(control_value.units, control_value.end_value, &c)?;
                let auto_value =
                    Self::convert_f64_to_wire(control_value.units, control_value.auto_value, &c)?;
                let cv = ControlValue {
                    units,
                    value,
                    auto_value,
                    end_value,
                    ..control_value
                };
                log::info!(
                    "Client request to update {:?} to {:?} wire {:?}",
                    ControlValue::from(&c, None),
                    cv_orig,
                    cv
                );

                // A fraction for a control that only takes whole numbers is
                // most likely a value meant for another control, so refuse it
                // rather than truncate or round it to a setting nobody chose:
                // 1.5 would switch an Off/On control on.
                // A list's options are numbered whatever units come with
                // the request; a number in explicit units is converted, and
                // may then rightly be a fraction.
                if c.takes_whole_numbers_only()
                    && (c.item.data_type == ControlDataType::Enum || cv_orig.units.is_none())
                    && let Some(f) = cv_orig
                        .value
                        .as_ref()
                        .and_then(|v| Self::normalize_value(v, &c).ok())
                        .and_then(|v| v.as_f64())
                    && f.fract() != 0.
                {
                    return Err(RadarError::ControlError(ControlError::Invalid(
                        cv_orig.id,
                        format!("{}", f),
                    )));
                }

                // Reject a value the control does not offer, when "nearest"
                // would be a guess: an Enum's valid values are distinct
                // options, not points on a scale. Numbers are snapped
                // instead, further down in Control::set, so a client can
                // ask for any range and get the closest one the radar has.
                if c.item.data_type != ControlDataType::Number
                    && let Some(ref valid_values) = c.item.valid_values
                    && let Some(ref v) = cv.value
                    && let Some(f) = v.as_f64()
                {
                    let i = f as i32;
                    if !valid_values.contains(&i) {
                        return Err(RadarError::ControlError(ControlError::Invalid(
                            cv.id,
                            format!("{}", i),
                        )));
                    }
                }

                if Self::starts_auto_track(&cv) {
                    self.require_tracking()?;
                }

                // Handle zone controls specially - they have multiple values and are stored directly
                // This applies to both Internal and Target destinations (guard zones are Target)
                if c.item.data_type == ControlDataType::Zone {
                    // Pass the request through as-is: a field the client did
                    // not send stays `None` and set_zone keeps the stored
                    // value, so a drag of the start angle cannot wipe the
                    // zone's range or its enabled flag.
                    self.set_zone(
                        &cv.id,
                        cv.value.as_ref().and_then(|v| v.as_f64()),
                        cv.end_value,
                        cv.start_distance,
                        cv.end_distance,
                        cv.enabled,
                    )
                    .map_err(RadarError::ControlError)?;
                    // Broadcast the update to the radar so blob detector gets updated
                    return self.send_to_command_handler(cv, reply_tx);
                }

                // Handle rect controls specially - they have corner-based coordinates
                if c.item.data_type == ControlDataType::Rect {
                    self.set_rect(&cv.id, cv.x1, cv.y1, cv.x2, cv.y2, cv.width, cv.enabled)
                        .map_err(RadarError::ControlError)?;
                    // Broadcast the update to the radar so exclusion mask gets updated
                    return self.send_to_command_handler(cv, reply_tx);
                }

                match c.item.destination() {
                    ControlDestination::Internal => {
                        if let Some(value) = cv.value {
                            self.set_value(&cv.id, value)
                                .map(|_| ())
                                .map_err(RadarError::ControlError)
                        } else {
                            Err(RadarError::CannotSetControlId(cv.id))
                        }
                    }
                    ControlDestination::Command
                    | ControlDestination::Target
                    | ControlDestination::Trail => self.send_to_command_handler(cv, reply_tx),
                    ControlDestination::ReadOnly => Err(RadarError::CannotSetControlId(cv.id)),
                }
            }
            None => Err(RadarError::CannotSetControlId(control_value.id)),
        }
    }

    /// Whether a request turns Doppler auto-track on, which has the tracker
    /// start looking for targets. Turning it off asks nothing of it. A guard
    /// zone is checked in [`Self::set_zone`], against its live state.
    fn starts_auto_track(request: &ControlValue) -> bool {
        request.id == ControlId::DopplerAutoTrack
            && request
                .value
                .as_ref()
                .and_then(|v| v.as_f64())
                .is_some_and(|v| v != 0.0)
    }

    /// Refuse what needs target tracking while the radar's `targetTracking`
    /// control says tracking cannot work, naming why. Allowed while the
    /// value is unknown: the radar may simply not have transmitted yet.
    pub fn require_tracking(&self) -> Result<(), ControlError> {
        match self.tracking_unavailable() {
            Some(reason) => Err(ControlError::TrackingUnavailable(reason)),
            None => Ok(()),
        }
    }

    fn tracking_unavailable(&self) -> Option<String> {
        Self::unavailable_reason(self.get(&ControlId::TargetTracking).as_ref())
    }

    /// Why the given `targetTracking` control says tracking cannot work, or
    /// `None` when it can or nothing is known yet.
    fn unavailable_reason(control: Option<&Control>) -> Option<String> {
        let control = control?;
        let value = control.value? as i32;
        if value < FIRST_UNAVAILABLE {
            return None;
        }
        let description = control.item.descriptions.as_ref()?.get(&value)?;
        Some(
            description
                .strip_prefix(UNAVAILABLE_PREFIX)
                .unwrap_or(description)
                .to_string(),
        )
    }

    pub fn control_update_subscribe(&self) -> tokio::sync::broadcast::Receiver<ControlUpdate> {
        let locked = self.controls.read().unwrap();

        locked.control_update_tx.subscribe()
    }

    pub fn get_radar_control_values(&self) -> Vec<RadarControlValue> {
        let locked = self.controls.read().unwrap();

        locked
            .controls
            .iter()
            .filter(|(_, c)| c.item.data_type != ControlDataType::Button)
            .map(|(_, c)| RadarControlValue::new(&locked.radar_id, c, None))
            .collect()
    }

    pub async fn send_all_controls(
        &self,
        reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
    ) -> Result<(), RadarError> {
        let controls: Vec<Control> = {
            let locked = self.controls.read().unwrap();

            locked
                .controls
                .clone()
                .into_values()
                .filter(|c| c.item.data_type != ControlDataType::Button)
                .collect()
        };

        for c in controls {
            self.send_reply_to_client(reply_tx.clone(), &c, None)
                .await?;
        }
        Ok(())
    }

    /// As [`Self::process_client_request`], for a chartplotter that mayara
    /// poses as a radar to.
    ///
    /// A plotter steps through the ranges of its own units, whatever units
    /// the radar is set to. So a radar that can range in nautical miles and
    /// in kilometres is asked for the nearest range of either, and takes on
    /// the units of that range. Held to its own units it would answer 1/4 nm
    /// with 500 m, from where a plotter's next step in is 1/4 nm again.
    pub(crate) fn process_plotter_request(
        &self,
        mut control_value: ControlValue,
        reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
    ) -> Result<(), RadarError> {
        if control_value.id == ControlId::Range
            && control_value.units.is_none()
            && let Some(asked) = control_value.value.as_ref().and_then(|v| v.as_f64())
            && let Some(range) = self.nearest_range_in_either_units(asked)
        {
            control_value.value = Some(range.into());
            // In explicit units a range is not held to the current list.
            control_value.units = Some(Units::Meters);
        }
        self.process_client_request(control_value, reply_tx)
    }

    /// The nautical or metric range nearest to `meters`, for a radar that
    /// has both and is set to one of them.
    fn nearest_range_in_either_units(&self, meters: f64) -> Option<f64> {
        let locked = self.controls.read().unwrap();
        let units = locked
            .controls
            .get(&ControlId::RangeUnits)?
            .value
            .map(|v| v as i32)?;
        if units != RANGE_UNITS_NAUTICAL && units != RANGE_UNITS_METRIC {
            return None;
        }
        locked
            .all_ranges
            .all
            .iter()
            .map(|range| range.distance() as f64)
            .min_by(|a, b| (a - meters).abs().total_cmp(&(b - meters).abs()))
    }

    pub fn send_to_command_handler(
        &self,
        control_value: ControlValue,
        reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
    ) -> Result<(), RadarError> {
        let control_update = ControlUpdate {
            control_value,
            reply_tx,
        };
        self.get_command_tx()
            .send(control_update)
            .map(|_| ())
            .map_err(|_| RadarError::Shutdown)
    }

    fn send_to_all_clients(&self, control: &Control) {
        if control.item.control_id == ControlId::RangeUnits {
            self.update_valid_ranges();
        }
        let control_value = ControlValue::from(control, None);
        let locked = self.controls.read().unwrap();
        match locked.all_clients_tx.send(control_value) {
            Err(_e) => {}
            Ok(cnt) => {
                log::trace!(
                    "Sent control value {} to {} JSON clients",
                    control.item.control_id,
                    cnt
                );
            }
        }
        let radar_control_value = RadarControlValue::new(&locked.radar_id, control, None);

        log::debug!("Sending {:?} to SignalK", radar_control_value);
        let mut sk_delta = SignalKDelta::new();
        if control.item.control_id == ControlId::RangeUnits {
            let range_control = locked
                .controls
                .get(&ControlId::Range)
                .expect("Range should always be set");
            sk_delta.add_meta_for_control(&locked.radar_id, &locked.effective(range_control));
            log::debug!("meta: {:?}", sk_delta);
        }
        sk_delta.add_updates(vec![radar_control_value]);
        match locked.sk_client_tx.send(sk_delta.build().unwrap()) {
            Err(_e) => {}
            Ok(cnt) => {
                log::debug!(
                    "Sent control value {} to {} SK clients",
                    control.item.control_id,
                    cnt
                );
            }
        }
    }

    /// Emit a Signal K `notifications.radar.<id>.error.<code>` alarm for a
    /// radar-reported error. `active` raises it (Alarm); otherwise it clears
    /// the prior notification (Normal). `name` is the human-readable error
    /// name when the code is recognised.
    pub(crate) fn send_radar_error_notification(
        &self,
        code: u32,
        name: Option<&str>,
        active: bool,
    ) {
        let mut locked = self.controls.write().unwrap();
        if locked.errors_retired {
            return;
        }
        if active {
            locked.active_errors.insert(code, name.map(str::to_string));
        } else {
            locked.active_errors.remove(&code);
        }
        let mut delta = SignalKDelta::new();
        delta.add_notification_update(
            &radar_error_path(&locked.radar_id, code),
            radar_error_notification(code, name, active),
            "mayara",
        );
        if let Err(e) = locked.sk_client_tx.send(delta) {
            log::trace!("Failed to broadcast radar error notification: {}", e);
        }
    }

    /// Add the alarm of every error this radar reports right now to `delta`,
    /// for a client that connects while they stand: an error is announced
    /// only when it appears.
    pub fn add_active_error_notifications(&self, delta: &mut SignalKDelta) {
        let locked = self.controls.read().unwrap();
        for (code, name) in &locked.active_errors {
            delta.add_notification_update(
                &radar_error_path(&locked.radar_id, *code),
                radar_error_notification(*code, name.as_deref(), true),
                "mayara",
            );
        }
    }

    /// Clear the alarm of every error this radar reports, and raise no more.
    /// For a radar that is forgotten: its receiver stops and will never clear
    /// them itself. A radar found again has controls of its own.
    pub(crate) fn retire_radar_error_notifications(&self) {
        let mut locked = self.controls.write().unwrap();
        locked.errors_retired = true;
        let codes = std::mem::take(&mut locked.active_errors);
        if codes.is_empty() {
            return;
        }
        let mut delta = SignalKDelta::new();
        for code in codes.into_keys() {
            delta.add_notification_update(
                &radar_error_path(&locked.radar_id, code),
                radar_error_notification(code, None, false),
                "mayara",
            );
        }
        if let Err(e) = locked.sk_client_tx.send(delta) {
            log::trace!("Failed to broadcast radar error notification: {}", e);
        }
    }

    /// True while this radar's command address is reachable from the interface
    /// it was discovered on.
    pub(crate) fn command_reachable(&self) -> bool {
        self.controls.read().unwrap().command_reachable
    }

    /// Record whether the radar can be commanded, and make that visible.
    ///
    /// A radar on a subnet this host has no address on still delivers its
    /// picture and status, because those are multicast — only the unicast
    /// commands are lost, silently, which makes the radar look healthy and
    /// broken at the same time. When that is detected every control that would
    /// be sent to the radar is marked read-only, updated definitions are
    /// pushed as Signal K meta deltas, and a notification carries the reason.
    /// All of it is undone when the radar becomes reachable again.
    ///
    /// Returns true when the state changed.
    pub(crate) fn set_command_reachable(&self, reachable: bool, reason: &str) -> bool {
        let mut delta = SignalKDelta::new();
        let radar_id;
        {
            let mut locked = self.controls.write().unwrap();
            if locked.command_reachable == reachable {
                return false;
            }
            locked.command_reachable = reachable;
            radar_id = locked.radar_id.clone();

            // Controls handled inside mayara (trails, targets, guard zones)
            // keep working and stay settable; only those that end up as a
            // datagram to the radar read differently now. Ones that are stored
            // read-only anyway did not change, so clients need not hear of them.
            for control in locked.controls.values() {
                if locked.sent_to_radar(control) && !control.item.is_read_only {
                    delta.add_meta_for_control(&radar_id, &locked.effective(control));
                }
            }
        }

        let path = format!("notifications.radar.{}.unreachable", radar_id);
        let (state, method, message) = if reachable {
            (
                NotificationState::Normal,
                Vec::new(),
                "Radar is reachable again; controls restored".to_string(),
            )
        } else {
            (
                NotificationState::Alarm,
                vec![NotificationMethod::Visual],
                format!("Radar cannot be controlled: {}", reason),
            )
        };
        delta.add_notification_update(
            &path,
            NotificationValue {
                state,
                method,
                message,
            },
            "mayara",
        );

        let locked = self.controls.read().unwrap();
        if let Err(e) = locked.sk_client_tx.send(delta) {
            log::trace!("Failed to broadcast reachability change: {}", e);
        }
        true
    }

    pub async fn send_reply_to_client(
        &self,
        reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
        control: &Control,
        error: Option<String>,
    ) -> Result<(), RadarError> {
        let control_value = ControlValue::from(control, error);

        log::debug!(
            "Sending reply {:?} to requesting JSON client",
            control_value,
        );

        // A client that left before its answer came has nobody to tell. That
        // is not an error: the radar's receiver would take one for mayara
        // shutting down and stop.
        if reply_tx.send(control_value).await.is_err() {
            log::debug!("{}: the client that asked is gone", control.item.control_id);
        }
        Ok(())
    }

    pub async fn send_error_to_client(
        &self,
        reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
        cv: &ControlValue,
        e: &RadarError,
    ) -> Result<(), RadarError> {
        if let Some(control) = self.get(&cv.id) {
            self.send_reply_to_client(reply_tx, &control, Some(e.to_string()))
                .await?;
            // An I/O error means the radar connection failed, not that the
            // user's value was invalid — word the log accordingly.
            match e {
                RadarError::Io(_) => {
                    log::warn!("Failed to send {} to radar: {}", cv.id, e)
                }
                _ => log::warn!("User tried to set invalid {}: {}", cv.id, e),
            }
            Ok(())
        } else {
            Err(RadarError::CannotSetControlId(cv.id))
        }
    }

    // ******* GET & SET METHODS

    pub fn insert(&self, control_id: ControlId, value: Control) {
        let mut locked = self.controls.write().unwrap();

        locked.insert(control_id, value);
    }

    pub fn get(&self, control_id: &ControlId) -> Option<Control> {
        let locked = self.controls.read().unwrap();

        locked.controls.get(control_id).cloned()
    }

    pub fn get_by_id(&self, control_id: &str) -> Option<Control> {
        match ControlId::parse_str(Cow::Borrowed(control_id)) {
            Ok(cv) => self.get(&cv),
            Err(_) => None,
        }
    }

    pub fn get_control_keys(&self) -> Vec<&'static str> {
        let locked = self.controls.read().unwrap();

        locked.controls.keys().map(|k| k.into()).collect()
    }

    pub fn contains_key(&self, control_id: &ControlId) -> bool {
        let locked = self.controls.read().unwrap();

        locked.controls.contains_key(control_id)
    }

    pub fn set_refresh(&self, control_id: &ControlId) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(control_id) {
            control.needs_refresh = true;
        }
    }

    pub fn set_allowed(&self, control_id: &ControlId, read_only: bool) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(control_id) {
            control.set_allowed(read_only);
        }
    }

    pub fn set_value_auto_enabled<T>(
        &self,
        control_id: &ControlId,
        value: T,
        auto: Option<bool>,
        enabled: Option<bool>,
    ) -> Result<Option<()>, ControlError>
    where
        f64: From<T>,
    {
        let control = {
            let mut locked = self.controls.write().unwrap();
            if let Some(control) = locked.controls.get_mut(control_id) {
                control
                    .set(value.into(), None, auto, enabled)?
                    .map(|_| control.clone())
            } else {
                return Err(ControlError::NotSupported(*control_id));
            }
        };

        // If the control changed, control.set returned Some(control)
        if let Some(control) = control {
            self.send_to_all_clients(&control);
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    pub fn set_wire_range(
        &self,
        control_id: &ControlId,
        min: f64,
        max: f64,
    ) -> Result<Option<()>, ControlError> {
        let control = {
            let mut locked = self.controls.write().unwrap();
            if let Some(control) = locked.controls.get_mut(control_id) {
                Ok(control.set_wire_range(min, max)?.map(|_| control.clone()))
            } else {
                Err(ControlError::NotSupported(*control_id))
            }
        }?;

        // If the control changed, control.set returned Some(control)
        if let Some(control) = control {
            self.send_to_all_clients(&control);
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    /// Map the raw range a radar advertises for a control onto the control's
    /// own `min_value..max_value`, for reports and commands alike.
    pub(crate) fn map_wire_range(
        &self,
        control_id: &ControlId,
        wire_min: f64,
        wire_max: f64,
    ) -> Result<(), ControlError> {
        let mut locked = self.controls.write().unwrap();
        match locked.controls.get_mut(control_id) {
            Some(control) => control.map_wire_range(wire_min, wire_max),
            None => Err(ControlError::NotSupported(*control_id)),
        }
    }

    /// The raw value to send the radar for `value`, when the radar has
    /// advertised a wire range for the control.
    pub(crate) fn wire_value(&self, control_id: &ControlId, value: f64) -> Option<f64> {
        let locked = self.controls.read().unwrap();
        locked
            .controls
            .get(control_id)
            .and_then(|control| control.wire_value(value))
    }

    /// Keep a setting as a client asked for it. A request reaches a command
    /// sender in the control's wire units but not yet on its wire scale,
    /// which `set` takes off again; this puts it on. For a radar that has no
    /// hardware to report the value back, such as the emulator.
    pub(crate) fn set_requested(
        &self,
        control_id: &ControlId,
        value: Option<f64>,
        auto_value: Option<f64>,
        auto: Option<bool>,
        enabled: Option<bool>,
    ) -> Result<(), ControlError> {
        let control = {
            let mut locked = self.controls.write().unwrap();
            let Some(control) = locked.controls.get_mut(control_id) else {
                return Err(ControlError::NotSupported(*control_id));
            };
            let scale = control.item.wire_scale_factor.unwrap_or(1.);
            // As `set` takes it off: only a positive offset shifts, a negative one is a marker
            let offset = control.item.wire_offset.unwrap_or(0.).max(0.);
            let on_wire = |v: f64| v * scale + offset;
            // Auto switched on or off carries no number: the one there stays
            let kept = |v: f64| control.item.wire_units.map_or(v, |u| u.from_si(v));
            match value.or_else(|| control.value.map(kept)) {
                Some(value) => control
                    .set(on_wire(value), auto_value.map(on_wire), auto, enabled)?
                    .map(|_| control.clone()),
                None => control.set_flags(auto, enabled)?.map(|_| control.clone()),
            }
        };
        if let Some(control) = control {
            self.send_to_all_clients(&control);
        }
        Ok(())
    }

    /// Add `value` to a control's set of valid values if it is not already
    /// present, keeping the list sorted. Used to widen a control beyond the
    /// generic default for a brand that supports the extra value — e.g. the
    /// Power control defaults to Standby/Transmit, and Raymarine adds Off.
    pub(crate) fn add_valid_value(&self, control_id: &ControlId, value: i32) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(control_id) {
            let mut values = control.item.valid_values.clone().unwrap_or_default();
            if !values.contains(&value) {
                values.push(value);
                values.sort_unstable();
                control.item.valid_values = Some(values);
            }
        }
    }

    /// Update the valid values of a list control from a bitmask.
    /// Set bits indicate which values the radar accepts. Descriptions are
    /// left as-is (set when the control was created).
    pub fn set_valid_values_bitmask(&self, control_id: &ControlId, mask: u8) {
        if mask == 0 {
            return;
        }
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(control_id) {
            let values: Vec<i32> = (0..8u8)
                .filter(|bit| mask & (1 << bit) != 0)
                .map(|bit| bit as i32)
                .collect();
            control.item.min_value = Some(*values.first().unwrap() as f64);
            control.item.max_value = Some(*values.last().unwrap() as f64);
            control.item.valid_values = Some(values);
        }
    }

    //
    // Set a control from a wire value, so apply all transformations
    // to convert it to a user visible value
    //
    pub fn set(
        &self,
        control_id: &ControlId,
        value: f64,
        auto: Option<bool>,
    ) -> Result<Option<()>, ControlError> {
        let control = {
            let mut locked = self.controls.write().unwrap();
            if let Some(control) = locked.controls.get_mut(control_id) {
                Ok(control
                    .set(value, None, auto, None)?
                    .map(|_| control.clone()))
            } else {
                Err(ControlError::NotSupported(*control_id))
            }
        }?;

        // If the control changed, control.set returned Some(control)
        if let Some(control) = control {
            self.send_to_all_clients(&control);
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    /// Record an auto state the radar just reported, and tell clients.
    ///
    /// The broadcast has to happen here. `set_auto` only raises
    /// `needs_refresh`, which is flushed by the next `Control::set` -- and for
    /// a control whose auto flag arrives in a status report without a value
    /// beside it (HALO's Sea), no such call is guaranteed to follow. The
    /// pending refresh could then sit unsent indefinitely, leaving every
    /// client that renders from the delta stream showing the old auto state
    /// while REST and the radar itself have moved on.
    pub fn set_auto_state(&self, control_id: &ControlId, auto: bool) -> Result<(), ControlError> {
        let changed = {
            let mut locked = self.controls.write().unwrap();
            let Some(control) = locked.controls.get_mut(control_id) else {
                return Err(ControlError::NotSupported(*control_id));
            };
            control.set_auto(auto);

            if control.needs_refresh {
                // Flushed here, so a later value-bearing set does not
                // re-broadcast the same news.
                control.needs_refresh = false;
                Some(control.clone())
            } else {
                None
            }
        };

        if let Some(control) = changed {
            self.send_to_all_clients(&control);
        }
        Ok(())
    }

    pub fn set_value_auto(
        &self,
        control_id: &ControlId,
        auto: bool,
        value: f64,
    ) -> Result<Option<()>, ControlError> {
        self.set(control_id, value, Some(auto))
    }

    pub fn set_value_with_many_auto(
        &self,
        control_id: &ControlId,
        value: f64,
        auto_value: f64,
    ) -> Result<Option<()>, ControlError> {
        let control = {
            let mut locked = self.controls.write().unwrap();
            if let Some(control) = locked.controls.get_mut(control_id) {
                let auto = control.auto;
                Ok(control
                    .set(value, Some(auto_value), auto, None)?
                    .map(|_| control.clone()))
            } else {
                Err(ControlError::NotSupported(*control_id))
            }
        }?;

        // If the control changed, control.set returned Some(control)
        if let Some(control) = control {
            self.send_to_all_clients(&control);
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    pub fn set_string(
        &self,
        control_id: &ControlId,
        value: String,
    ) -> Result<Option<String>, ControlError> {
        let control = {
            let mut locked = self.controls.write().unwrap();
            if let Some(control) = locked.controls.get_mut(control_id) {
                if control.item().data_type == ControlDataType::String {
                    Ok(control.set_string(value).map(|_| control.clone()))
                } else {
                    let i = value
                        .parse::<i32>()
                        .map_err(|_| ControlError::Invalid(*control_id, value))?;
                    Ok(control
                        .set(i as f64, None, None, None)?
                        .map(|_| control.clone()))
                }
            } else {
                Err(ControlError::NotSupported(*control_id))
            }
        }?;

        if let Some(control) = control {
            self.send_to_all_clients(&control);
            Ok(control.description)
        } else {
            Ok(None)
        }
    }

    pub fn set_value(
        &self,
        control_id: &ControlId,
        value: Value,
    ) -> Result<Option<String>, ControlError> {
        let control = {
            let mut locked = self.controls.write().unwrap();
            if let Some(control) = locked.controls.get_mut(control_id) {
                if control.item().data_type == ControlDataType::String {
                    match value {
                        Value::String(s) => Ok(control.set_string(s).map(|_| control.clone())),
                        _ => Err(ControlError::Invalid(*control_id, format!("{:?}", value))),
                    }
                } else {
                    let n = match value.clone() {
                        Value::String(s) => s.parse::<i32>().map(|i| i as f64).map_err(|_| {
                            ControlError::Invalid(*control_id, format!("{:?}", value))
                        }),
                        Value::Bool(b) => Ok(b as i32 as f64),
                        Value::Number(n) => n.as_f64().ok_or_else(|| {
                            ControlError::Invalid(*control_id, format!("{:?}", value))
                        }),
                        _ => Err(ControlError::Invalid(*control_id, format!("{:?}", value))),
                    }?;
                    Ok(control.set(n, None, None, None)?.map(|_| control.clone()))
                }
            } else {
                Err(ControlError::NotSupported(*control_id))
            }
        }?;

        if let Some(control) = control {
            self.send_to_all_clients(&control);

            Ok(control.description)
        } else {
            Ok(None)
        }
    }

    /// Set a sector control with start (value) and end (end_value) angles
    pub fn set_sector(
        &self,
        control_id: &ControlId,
        start: f64,
        end: f64,
        enabled: Option<bool>,
    ) -> Result<Option<()>, ControlError> {
        let control = {
            let mut locked = self.controls.write().unwrap();
            if let Some(control) = locked.controls.get_mut(control_id) {
                Ok(control
                    .set_sector(start, end, enabled)?
                    .map(|_| control.clone()))
            } else {
                Err(ControlError::NotSupported(*control_id))
            }
        }?;

        if let Some(control) = control {
            self.send_to_all_clients(&control);
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    /// Set a zone control with start/end angles and start/end distances
    /// Apply a (possibly partial) zone update. Fields left `None` keep
    /// their stored value; the merge happens under the write lock so two
    /// concurrent partial updates cannot each merge from the same stale
    /// snapshot and clobber one another. Switching a zone on is refused
    /// while target tracking is unavailable.
    pub fn set_zone(
        &self,
        control_id: &ControlId,
        start_angle: Option<f64>,
        end_angle: Option<f64>,
        start_distance: Option<f64>,
        end_distance: Option<f64>,
        enabled: Option<bool>,
    ) -> Result<Option<()>, ControlError> {
        let control = {
            let mut locked = self.controls.write().unwrap();
            // Under the same lock as the change, so another client cannot
            // switch the zone off between this check and the change.
            let switches_on = enabled == Some(true)
                && matches!(control_id, ControlId::GuardZone1 | ControlId::GuardZone2)
                && locked
                    .controls
                    .get(control_id)
                    .is_some_and(|c| c.enabled != Some(true));
            if switches_on
                && let Some(reason) =
                    Self::unavailable_reason(locked.controls.get(&ControlId::TargetTracking))
            {
                return Err(ControlError::TrackingUnavailable(reason));
            }
            if let Some(control) = locked.controls.get_mut(control_id) {
                Ok(control
                    .set_zone(
                        start_angle,
                        end_angle,
                        start_distance,
                        end_distance,
                        enabled,
                    )?
                    .map(|_| control.clone()))
            } else {
                Err(ControlError::NotSupported(*control_id))
            }
        }?;

        if let Some(control) = control {
            self.send_to_all_clients(&control);
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    /// Set a rectangular exclusion zone with corner-based coordinates
    #[allow(clippy::too_many_arguments)] // 4 corner coords + zone id + label + ack channel — flat is clearer than a struct
    /// Apply a (possibly partial) rectangle update; see [`Self::set_zone`].
    pub fn set_rect(
        &self,
        control_id: &ControlId,
        x1: Option<f64>,
        y1: Option<f64>,
        x2: Option<f64>,
        y2: Option<f64>,
        width: Option<f64>,
        enabled: Option<bool>,
    ) -> Result<Option<()>, ControlError> {
        let control = {
            let mut locked = self.controls.write().unwrap();
            if let Some(control) = locked.controls.get_mut(control_id) {
                Ok(control
                    .set_rect(x1, y1, x2, y2, width, enabled)?
                    .map(|_| control.clone()))
            } else {
                Err(ControlError::NotSupported(*control_id))
            }
        }?;

        if let Some(control) = control {
            self.send_to_all_clients(&control);
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    #[allow(dead_code)]
    fn get_description(control: &Control) -> Option<String> {
        if let (Some(value), Some(descriptions)) = (control.value, &control.item().descriptions) {
            let value = value as i32;
            if value >= 0 && value < (descriptions.len() as i32) {
                return descriptions.get(&value).cloned();
            }
        }
        None
    }

    pub fn set_user_name(&self, name: String) {
        let mut locked = self.controls.write().unwrap();
        let control = locked.controls.get_mut(&ControlId::UserName).unwrap();
        control.set_string(name);
    }

    pub fn user_name(&self) -> String {
        self.get(&ControlId::UserName)
            .and_then(|c| c.description)
            .unwrap()
    }

    /// Spoke processing exists for a radar that reports more spokes than it
    /// sends; one that sends every spoke is drawn as it arrives. Clean draws
    /// only the spokes sent, which is no choice where they are always far
    /// apart.
    pub(crate) fn add_spoke_processing(&self, offer_clean: bool) {
        let mut builder = new_list(
            ControlId::SpokeProcessing,
            &["Clean", "Fill", "Reduce", "Smooth"],
        );
        if !offer_clean {
            builder = builder
                .set_valid_values(SPOKE_PROCESSING_FILLED.to_vec())
                .default_value(SPOKE_PROCESSING_SMOOTH as f64);
        }
        let (id, control) = builder.take();
        // Straight into the map: a display setting stays settable on a replay.
        self.controls.write().unwrap().controls.insert(id, control);
    }

    /// No-op on a radar that does not offer the control or that value.
    pub fn set_spoke_processing(&self, value: i32) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(&ControlId::SpokeProcessing)
            && control
                .item
                .valid_values
                .as_ref()
                .is_none_or(|valid| valid.contains(&value))
        {
            let _ = control.set(value as f64, None, None, None);
        }
    }

    pub fn spoke_processing(&self) -> i32 {
        self.get(&ControlId::SpokeProcessing)
            .and_then(|c| c.value)
            .map(|v| v as i32)
            .unwrap_or(0)
    }

    /// The bearing alignment in degrees, clockwise, of a radar that mayara
    /// aligns; `None` for one that turns its own picture, or cannot be aligned.
    pub(crate) fn mayara_bearing_alignment(&self) -> Option<f64> {
        let locked = self.controls.read().unwrap();
        locked
            .controls
            .get(&ControlId::BearingAlignment)
            .filter(|c| c.item.applied_by_mayara)
            .map(|c| c.value.unwrap_or(0.).to_degrees())
    }

    /// No-op for a radar that mayara does not align.
    pub(crate) fn set_mayara_bearing_alignment(&self, degrees: f64) {
        if self.mayara_bearing_alignment().is_some() {
            let _ = self.set(&ControlId::BearingAlignment, degrees, None);
        }
    }

    /// No-op on a brand that does not offer the control.
    pub(crate) fn set_auto_standby(&self, value: i32) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(&ControlId::AutoStandby) {
            let _ = control.set(value as f64, None, None, None);
        }
    }

    /// The wire value of the `AutoStandby` control, for persistence; `None`
    /// on a brand that does not offer the control.
    pub(crate) fn auto_standby_index(&self) -> Option<i32> {
        self.get(&ControlId::AutoStandby)
            .and_then(|c| c.value)
            .map(|v| v as i32)
    }

    /// How long nobody may watch this radar before it is let go to stand
    /// down; `None` when auto standby is off or not offered.
    pub(crate) fn auto_standby(&self) -> Option<Duration> {
        AUTO_STANDBY_CHOICES
            .get(usize::try_from(self.auto_standby_index()?).ok()?)
            .and_then(|(_, period)| *period)
    }

    /// Returns the current ARPA max speed setting: 0 = Normal (25kn), 1 = Medium (40kn), 2 = Fast (50kn)
    pub fn doppler_auto_track(&self) -> bool {
        self.get(&ControlId::DopplerAutoTrack)
            .and_then(|c| c.value)
            .map(|v| v != 0.0)
            .unwrap_or(false)
    }

    pub fn arpa_detect_max_speed(&self) -> i32 {
        self.get(&ControlId::ArpaDetectMaxSpeed)
            .and_then(|c| c.value)
            .map(|v| v as i32)
            .unwrap_or(0)
    }

    /// Whether clients are told of a target while it is still being acquired
    pub fn arpa_show_acquiring(&self) -> bool {
        self.get(&ControlId::ArpaShowAcquiring)
            .and_then(|c| c.value)
            .is_some_and(|v| v != 0.0)
    }

    pub fn set_arpa_show_acquiring(&self, value: bool) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(&ControlId::ArpaShowAcquiring) {
            let _ = control.set(if value { 1.0 } else { 0.0 }, None, None, None);
        }
    }

    /// Whether fixed echoes are drawn in their own color. Unlike other
    /// switches it is on until the user turns it off.
    pub fn color_fixed_echoes(&self) -> bool {
        self.get(&ControlId::ColorFixedEchoes)
            .is_some_and(|c| c.value != Some(0.0))
    }

    pub fn set_color_fixed_echoes(&self, value: bool) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(&ControlId::ColorFixedEchoes) {
            let _ = control.set(if value { 1.0 } else { 0.0 }, None, None, None);
        }
    }

    pub fn set_arpa_max_speed(&self, value: i32) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(&ControlId::ArpaDetectMaxSpeed) {
            let _ = control.set(value as f64, None, None, None);
        }
    }

    pub fn set_doppler_auto_track(&self, value: bool) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(&ControlId::DopplerAutoTrack) {
            let _ = control.set(if value { 1.0 } else { 0.0 }, None, None, None);
        }
    }

    pub fn set_range_units(&self, value: i32) {
        let mut locked = self.controls.write().unwrap();
        match locked.controls.get_mut(&ControlId::RangeUnits) {
            Some(control) => {
                let _ = control.set(value as f64, None, None, None);
            }
            None => {
                if value != locked.default_range_units {
                    panic!("Cannot set range_units on a radar that has no range units");
                }
            }
        }
    }

    pub fn range_units(&self) -> i32 {
        let locked = self.controls.read().unwrap();
        locked
            .controls
            .get(&ControlId::RangeUnits)
            .and_then(|c| c.value)
            .map(|v| v as i32)
            .unwrap_or(locked.default_range_units)
    }

    pub fn set_model_name(&self, name: String) {
        let mut locked = self.controls.write().unwrap();
        let control = locked.controls.get_mut(&ControlId::ModelName).unwrap();
        control.set_string(name);
    }

    pub fn model_name(&self) -> Option<String> {
        self.get(&ControlId::ModelName).and_then(|c| c.description)
    }

    pub fn guard_zone(&self, control_id: &ControlId) -> Option<GuardZone> {
        self.get(control_id).and_then(|c| {
            Some(GuardZone {
                start_angle: c.value?,
                end_angle: c.end_value?,
                start_distance: c.start_distance?,
                end_distance: c.end_distance?,
                enabled: c.enabled.unwrap_or(false),
            })
        })
    }

    pub fn set_guard_zone(&self, control_id: &ControlId, zone: &GuardZone) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(control_id) {
            control.value = Some(zone.start_angle);
            control.end_value = Some(zone.end_angle);
            control.start_distance = Some(zone.start_distance);
            control.end_distance = Some(zone.end_distance);
            control.enabled = Some(zone.enabled);
            control.timestamp = Some(Timestamp::now());
        }
    }

    pub fn exclusion_zone(&self, control_id: &ControlId) -> Option<crate::config::ExclusionZone> {
        self.get(control_id).and_then(|c| {
            Some(crate::config::ExclusionZone {
                start_angle: c.value?,
                end_angle: c.end_value?,
                start_distance: c.start_distance?,
                end_distance: c.end_distance?,
                enabled: c.enabled.unwrap_or(false),
            })
        })
    }

    pub fn set_exclusion_zone(&self, control_id: &ControlId, zone: &crate::config::ExclusionZone) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(control_id) {
            control.value = Some(zone.start_angle);
            control.end_value = Some(zone.end_angle);
            control.start_distance = Some(zone.start_distance);
            control.end_distance = Some(zone.end_distance);
            control.enabled = Some(zone.enabled);
            control.timestamp = Some(Timestamp::now());
        }
    }

    pub fn exclusion_rect(&self, control_id: &ControlId) -> Option<crate::config::ExclusionRect> {
        self.get(control_id).and_then(|c| {
            Some(crate::config::ExclusionRect {
                x1: c.x1?,
                y1: c.y1?,
                x2: c.x2?,
                y2: c.y2?,
                width: c.width?,
                enabled: c.enabled.unwrap_or(false),
            })
        })
    }

    pub fn set_exclusion_rect(&self, control_id: &ControlId, rect: &crate::config::ExclusionRect) {
        let mut locked = self.controls.write().unwrap();
        if let Some(control) = locked.controls.get_mut(control_id) {
            control.x1 = Some(rect.x1);
            control.y1 = Some(rect.y1);
            control.x2 = Some(rect.x2);
            control.y2 = Some(rect.y2);
            control.width = Some(rect.width);
            control.enabled = Some(rect.enabled);
            control.timestamp = Some(Timestamp::now());
        }
    }

    pub(crate) fn set_valid_ranges(&self, ranges: &Ranges) {
        self.controls.write().unwrap().all_ranges = ranges.clone();

        self.update_valid_ranges();
    }

    pub(crate) fn update_valid_ranges(&self) {
        // read this before taking the lock as it also locks
        let range_units = self.range_units();

        let mut locked = self.controls.write().unwrap();
        let ranges = &locked.all_ranges;

        let filtered_ranges = match range_units {
            RANGE_UNITS_NAUTICAL => &ranges.nautical,
            RANGE_UNITS_METRIC => &ranges.metric,
            RANGE_UNITS_STATUTE => &ranges.statute,
            RANGE_UNITS_KILOYARDS => &ranges.kiloyards,
            _ => &ranges.mixed,
        }
        .clone(); // to avoid borrow mut problem

        locked
            .controls
            .get_mut(&ControlId::Range)
            .expect("Range is mandatory control")
            .set_valid_ranges(&filtered_ranges);
    }

    pub(crate) fn get_status(&self) -> Option<Power> {
        let locked = self.controls.read().unwrap();
        if let Some(control) = locked.controls.get(&ControlId::Power) {
            return control.value().and_then(|v| Power::from_value(&v).ok());
        }

        None
    }
}

#[derive(Clone, Debug)]
pub struct ControlUpdate {
    pub reply_tx: tokio::sync::mpsc::Sender<ControlValue>,
    pub control_value: ControlValue,
}

// This is what we send back and forth internally between (web) clients and radar managers for v1
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ControlValue {
    pub id: ControlId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    #[serde(skip_serializing)]
    pub units: Option<Units>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub auto_value: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub end_value: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub start_distance: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub end_distance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub allowed: Option<bool>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    // Rectangular exclusion zone fields (corner-based, meters from radar position)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub x1: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub y1: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub x2: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub y2: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub width: Option<f64>,
    /// Timestamp when the control value was last changed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<Timestamp>,
}

impl ControlValue {
    pub(crate) fn new(id: ControlId, value: Value) -> Self {
        ControlValue {
            id,
            value: Some(value),
            units: None,
            auto: None,
            auto_value: None,
            end_value: None,
            start_distance: None,
            end_distance: None,
            enabled: None,
            allowed: None,
            error: None,
            x1: None,
            y1: None,
            x2: None,
            y2: None,
            width: None,
            timestamp: None,
        }
    }

    pub fn from_request(id: ControlId, b: BareControlValue) -> Self {
        ControlValue {
            id,
            value: b.value,
            units: b.units,
            auto: b.auto,
            auto_value: b.auto_value,
            end_value: b.end_value,
            start_distance: b.start_distance,
            end_distance: b.end_distance,
            enabled: b.enabled,
            allowed: b.allowed,
            error: b.error,
            x1: b.x1,
            y1: b.y1,
            x2: b.x2,
            y2: b.y2,
            width: b.width,
            timestamp: b.timestamp,
        }
    }

    pub fn from(control: &Control, error: Option<String>) -> Self {
        ControlValue {
            id: control.item.control_id,
            value: control.value(),
            units: control.item().units,
            auto: control.reported_auto(),
            auto_value: control.auto_value(),
            end_value: control.end_value(),
            start_distance: control.start_distance(),
            end_distance: control.end_distance(),
            enabled: control.enabled,
            allowed: control.allowed,
            error,
            x1: control.x1,
            y1: control.y1,
            x2: control.x2,
            y2: control.y2,
            width: control.width,
            timestamp: control.timestamp,
        }
    }

    pub fn as_value(&self) -> Result<Value, RadarError> {
        match &self.value {
            None => Err(RadarError::CannotSetControlId(self.id)),
            Some(v) => Ok(v.clone()),
        }
    }

    pub fn as_bool(&self) -> Result<bool, RadarError> {
        self.as_i64().map(|n| n != 0)
    }

    pub fn as_i32(&self) -> Result<i32, RadarError> {
        self.as_i64()?
            .try_into()
            .map_err(|_| RadarError::CannotSetControlId(self.id))
    }

    pub fn as_i64(&self) -> Result<i64, RadarError> {
        let value = self.as_value()?;
        match value {
            Value::String(s) => {
                // TODO enum style
                s.parse::<i64>().map_err(|_| RadarError::EnumerationFailed)
            }
            Value::Bool(b) => Ok(if b { 1 } else { 0 }),
            Value::Number(n) => n
                .as_i64()
                .or_else(|| n.as_f64().map(|f| f as i64))
                .ok_or(RadarError::EnumerationFailed),
            _ => Err(RadarError::EnumerationFailed),
        }
        .map_err(|_| RadarError::CannotSetControlId(self.id))
    }

    pub fn as_f64(&self) -> Result<f64, RadarError> {
        if let Some(value) = &self.value {
            match value {
                Value::String(s) => {
                    // TODO enum style
                    s.parse::<f64>().map_err(|_| RadarError::EnumerationFailed)
                }
                Value::Bool(b) => Ok(if *b { 1. } else { 0. }),
                Value::Number(n) => n.as_f64().ok_or(RadarError::EnumerationFailed),
                _ => Err(RadarError::EnumerationFailed),
            }
            .map_err(|_| RadarError::CannotSetControlId(self.id))
        } else {
            Err(RadarError::CannotSetControlId(self.id))
        }
    }

    pub fn auto_as_f64(&self) -> Result<f64, RadarError> {
        self.auto_value
            .ok_or(RadarError::CannotSetControlId(self.id))
    }

    pub fn end_as_f64(&self) -> Result<f64, RadarError> {
        self.end_value
            .ok_or(RadarError::CannotSetControlId(self.id))
    }
}

/// Client-to-server message to set a radar control value via WebSocket stream.
///
/// Used in the `/signalk/v1/stream` WebSocket to send control commands.
/// The path identifies which radar and control to modify.
#[derive(Deserialize, Serialize, Clone, Debug, ToSchema)]
#[serde(rename_all = "camelCase")]
#[schema(example = json!({
    "path": "radars.nav1034A.controls.gain",
    "value": 50
}))]
pub struct RadarControlValue {
    #[serde(skip)]
    #[schema(ignore)]
    pub radar_id: Option<String>,
    #[serde(skip)]
    #[schema(ignore)]
    pub control_id: Option<ControlId>,
    /// Full path to the control: "radars.{radarId}.controls.{controlId}"
    #[schema(example = "radars.nav1034A.controls.gain")]
    pub path: String,
    /// The value to set (type depends on control: number, boolean, or string)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Value, example = json!(50))]
    pub value: Option<serde_json::Value>,
    /// Units for the value (e.g., "degrees", "meters")
    #[serde(skip_serializing)]
    #[schema(ignore)]
    pub units: Option<Units>,
    /// Enable/disable automatic mode for controls that support it
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = false)]
    pub auto: Option<bool>,
    /// Current auto-computed value (read-only, server-to-client only)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    pub auto_value: Option<f64>,
    /// End angle for guard zones (degrees)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 90.0)]
    pub end_value: Option<f64>,
    /// Start distance for guard zones (meters)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 100.0)]
    pub start_distance: Option<f64>,
    /// End distance for guard zones (meters)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 500.0)]
    pub end_distance: Option<f64>,
    /// Enable/disable the control (for guard zones)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = true)]
    pub enabled: Option<bool>,
    /// Whether the control is currently allowed (read-only)
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub allowed: Option<bool>,
    /// Error message if the control command failed (read-only)
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// First corner X for rectangular exclusion zones (meters from radar, positive = east)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 100.0)]
    pub x1: Option<f64>,
    /// First corner Y for rectangular exclusion zones (meters from radar, positive = north)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 200.0)]
    pub y1: Option<f64>,
    /// Second corner X for rectangular exclusion zones (meters from radar, positive = east)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 300.0)]
    pub x2: Option<f64>,
    /// Second corner Y for rectangular exclusion zones (meters from radar, positive = north)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 200.0)]
    pub y2: Option<f64>,
    /// Width of rectangular exclusion zone (perpendicular to edge, meters)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 50.0)]
    pub width: Option<f64>,
    /// Timestamp when the control value was last changed (ISO 8601 format)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime, read_only = true, example = "2025-01-15T10:30:00Z")]
    pub timestamp: Option<Timestamp>,
}

impl RadarControlValue {
    pub fn new(radar: &str, control: &Control, error: Option<String>) -> Self {
        RadarControlValue {
            path: format!("radars.{}.controls.{}", radar, control.item.control_id),
            radar_id: Some(radar.to_string()),
            control_id: Some(control.item.control_id),
            value: control.value(),
            units: control.item().units,
            auto: control.reported_auto(),
            auto_value: control.auto_value(),
            end_value: control.end_value(),
            start_distance: control.start_distance(),
            end_distance: control.end_distance(),
            enabled: control.enabled,
            allowed: control.allowed,
            error,
            x1: control.x1,
            y1: control.y1,
            x2: control.x2,
            y2: control.y2,
            width: control.width,
            timestamp: control.timestamp,
        }
    }

    /// Decode `path` into `radar_id` and `control_id`.
    ///
    /// The path is built by [`Self::new`] as `radars.<radar>.controls.<control>`.
    /// On success the matching fields on `self` are populated and the borrowed
    /// `radar_id` slice is returned so the caller can immediately look the
    /// radar up.
    pub fn parse_path(&mut self) -> Option<&str> {
        let mut path = self.path.as_str();
        if let Some(rest) = path.strip_prefix("radars.") {
            path = rest;
        }
        // Split on the canonical `.controls.` separator. Using `split('.')`
        // and taking the last segment as the radar id was wrong: it stored
        // the *control* name in `radar_id`, which broke multi-radar routing
        // because the caller in the Signal K stream handler then looked the
        // radar up by the control name and silently dropped the request.
        let (radar_id, control_name) = path.rsplit_once(".controls.")?;
        self.control_id = ControlId::from_str(control_name).ok();
        if self.control_id.is_some() {
            self.radar_id = Some(radar_id.to_string());
            return Some(radar_id);
        }

        None
    }
}

impl From<RadarControlValue> for ControlValue {
    fn from(rcv: RadarControlValue) -> Self {
        ControlValue {
            id: rcv.control_id.unwrap(),
            value: rcv.value,
            units: rcv.units,
            auto: rcv.auto,
            auto_value: rcv.auto_value,
            end_value: rcv.end_value,
            start_distance: rcv.start_distance,
            end_distance: rcv.end_distance,
            enabled: rcv.enabled,
            allowed: rcv.allowed,
            error: rcv.error,
            x1: rcv.x1,
            y1: rcv.y1,
            x2: rcv.x2,
            y2: rcv.y2,
            width: rcv.width,
            timestamp: rcv.timestamp,
        }
    }
}

/// Radar control value used by the Signal K REST API
///
/// Different control types use different fields:
/// - Simple controls: `value` (numeric or string)
/// - Auto-capable controls: `value`, `auto`, possibly `autoValue`
/// - sectors: `value` (angle start), `endValue` (angle end)
/// - zones: `value` (angle start), `endValue` (angle end), `startDistance`, `endDistance`, `enabled`
///
/// Numeric controls may send `units` when not in SI and control definition
/// has units specified.
///
#[derive(Deserialize, Serialize, Clone, Debug, ToSchema)]
#[serde(rename_all = "camelCase")]
#[schema(as = ControlValue, example = json!({
    "value": 50,
    "auto": false,
    "allowed": true
}))]
pub struct BareControlValue {
    /// The control value (numeric for most controls, string for some modes)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = json!(50))]
    pub value: Option<serde_json::Value>,
    /// Units for the value (internal use)
    #[serde(skip_serializing)]
    pub units: Option<Units>,
    /// Whether automatic mode is enabled (for Gain, Sea, Rain, etc.)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = false)]
    pub auto: Option<bool>,
    /// Adjustment of the auto algorithm when auto=true
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = -5.0)]
    pub auto_value: Option<f64>,
    /// End angle for sector and zone (radians)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 0.78593)]
    pub end_value: Option<f64>,
    /// Inner radius for zones (meters)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 100.0)]
    pub start_distance: Option<f64>,
    /// Outer radius for zones (meters)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 500.0)]
    pub end_distance: Option<f64>,
    /// Whether the user has enabled the control
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = true)]
    pub enabled: Option<bool>,
    /// Whether changing this control is currently allowed (read-only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(read_only = true, example = true)]
    pub allowed: Option<bool>,
    /// Error message if the control change failed (read-only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(read_only = true)]
    pub error: Option<String>,
    /// First corner X for rectangular exclusion zones (meters from radar, positive = east)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 100.0)]
    pub x1: Option<f64>,
    /// First corner Y for rectangular exclusion zones (meters from radar, positive = north)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 200.0)]
    pub y1: Option<f64>,
    /// Second corner X for rectangular exclusion zones (meters from radar, positive = east)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 300.0)]
    pub x2: Option<f64>,
    /// Second corner Y for rectangular exclusion zones (meters from radar, positive = north)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 200.0)]
    pub y2: Option<f64>,
    /// Width of rectangular exclusion zone (perpendicular to edge, meters)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::util::deserialize_optional_number"
    )]
    #[schema(example = 50.0)]
    pub width: Option<f64>,
    /// Timestamp when the control value was last changed (ISO 8601 format)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime, read_only = true, example = "2025-01-15T10:30:00Z")]
    pub timestamp: Option<Timestamp>,
}

impl BareControlValue {
    pub fn new_error(error: String) -> Self {
        BareControlValue {
            value: None,
            units: None,
            auto: None,
            auto_value: None,
            end_value: None,
            start_distance: None,
            end_distance: None,
            enabled: None,
            allowed: None,
            error: Some(error),
            x1: None,
            y1: None,
            x2: None,
            y2: None,
            width: None,
            timestamp: None,
        }
    }
}
impl From<RadarControlValue> for BareControlValue {
    fn from(rcv: RadarControlValue) -> Self {
        BareControlValue {
            value: rcv.value,
            units: rcv.units,
            auto: rcv.auto,
            auto_value: rcv.auto_value,
            end_value: rcv.end_value,
            start_distance: rcv.start_distance,
            end_distance: rcv.end_distance,
            enabled: rcv.enabled,
            allowed: rcv.allowed,
            error: rcv.error,
            x1: rcv.x1,
            y1: rcv.y1,
            x2: rcv.x2,
            y2: rcv.y2,
            width: rcv.width,
            timestamp: rcv.timestamp,
        }
    }
}

impl From<ControlValue> for BareControlValue {
    fn from(cv: ControlValue) -> Self {
        BareControlValue {
            value: cv.value,
            units: cv.units,
            auto: cv.auto,
            auto_value: cv.auto_value,
            end_value: cv.end_value,
            start_distance: cv.start_distance,
            end_distance: cv.end_distance,
            enabled: cv.enabled,
            allowed: cv.allowed,
            error: cv.error,
            x1: cv.x1,
            y1: cv.y1,
            x2: cv.x2,
            y2: cv.y2,
            width: cv.width,
            timestamp: cv.timestamp,
        }
    }
}

pub(crate) struct ControlBuilder {
    control: Control,
    frozen: bool,
}

impl ControlBuilder {
    pub(crate) fn read_only(mut self, is_read_only: bool) -> Self {
        self.control.item.is_read_only = is_read_only;

        self
    }

    /// Keep the control in mayara instead of sending it to the radar: on this
    /// radar mayara does what it asks. Settable on a replay too.
    pub(crate) fn applied_by_mayara(mut self) -> Self {
        self.control.item.applied_by_mayara = true;

        self
    }

    /// Show the control in another category than its id's own, for a radar
    /// where it does something else: Koden's pulse width is a setting.
    pub(crate) fn category(mut self, category: Category) -> Self {
        self.control.item.category = category;

        self
    }

    pub(crate) fn default_value(mut self, value: f64) -> Self {
        if self.frozen {
            panic!("{} already frozen", self.control.item.control_id);
        }
        self.control.item.default_value = Some(value);
        self.control.value = Some(value);
        self
    }

    /// The step in the units given by `wire_units`, which comes after it, for a
    /// control with no scale on the wire.
    pub(crate) fn step(mut self, step: f64) -> Self {
        self.control.item.step_value = Some(step);

        self
    }

    pub(crate) fn wire_scale_step(mut self, step: f64) -> Self {
        if self.frozen {
            panic!("{} already frozen", self.control.item.control_id);
        }
        self.control.item.step_value = Some(step);
        if self.control.item.wire_scale_factor.is_none() {
            self.control.item.wire_scale_factor = self.control.item.step_value.map(|s| 1. / s);
        }

        self
    }

    pub(crate) fn wire_scale_factor(mut self, wire_scale_factor: f64, with_step: bool) -> Self {
        if self.frozen {
            panic!("{} already frozen", self.control.item.control_id);
        }
        self.control.item.wire_scale_factor = Some(wire_scale_factor);
        if with_step {
            self.control.item.step_value = self.control.item.wire_scale_factor.map(|f| 1. / f);
        }

        self
    }

    pub(crate) fn wire_offset(mut self, wire_offset: f64) -> Self {
        if self.frozen {
            panic!("{} already frozen", self.control.item.control_id);
        }
        self.control.item.wire_offset = Some(wire_offset);

        self
    }

    pub(crate) fn wire_units(mut self, units: Units) -> Self {
        if self.frozen {
            panic!("{} already frozen", self.control.item.control_id);
        }
        self.control.item.wire_units = Some(units);
        self.control.item.units = Some(units.to_si(0.).0);
        if let Some(value) = self.control.item.min_value {
            self.control.item.min_value = Some(units.to_si(value).1);
        }
        if let Some(value) = self.control.item.max_value {
            self.control.item.max_value = Some(units.to_si(value).1);
        }
        if let Some(value) = self.control.item.step_value {
            self.control.item.step_value = Some(units.to_si(value).1);
        }
        if let Some(value) = self.control.item.default_value {
            self.control.item.default_value = Some(units.to_si(value).1);
        }
        // The control was seeded with the default before this conversion, and
        // everything that reads a control's value reads SI, so the seed has to
        // come along. Nothing else can have set a value yet: the builder is
        // frozen here.
        if let Some(value) = self.control.value {
            self.control.value = Some(units.to_si(value).1);
        }
        self.frozen = true;

        self
    }

    #[allow(dead_code)]
    pub(crate) fn send_always(mut self) -> Self {
        self.control.item.is_send_always = true;

        self
    }

    pub(crate) fn has_enabled(mut self) -> Self {
        self.control.item.has_enabled = true;

        self
    }

    pub(crate) fn set_valid_values(mut self, valid_values: Vec<i32>) -> Self {
        if self.frozen {
            panic!("{} already frozen", self.control.item.control_id);
        }
        self.control.set_valid_values(valid_values);

        self
    }

    pub(crate) fn build(self, controls: &mut HashMap<ControlId, Control>) {
        controls.insert(self.control.item.control_id, self.control);
    }

    pub(crate) fn take(self) -> (ControlId, Control) {
        (self.control.item.control_id, self.control)
    }
}

/// The `AutoStandby` list control: index is the wire value, the period is how
/// long nobody may watch the radar before it is let go; `None` is Off.
const AUTO_STANDBY_CHOICES: [(&str, Option<Duration>); 5] = [
    ("Off", None),
    ("1 min", Some(Duration::from_secs(60))),
    ("5 min", Some(Duration::from_secs(5 * 60))),
    ("15 min", Some(Duration::from_secs(15 * 60))),
    ("30 min", Some(Duration::from_secs(30 * 60))),
];
pub(crate) const DEFAULT_AUTO_STANDBY: usize = 1;

/// Spoke processing that fills the angles between the spokes sent: all but
/// Clean, which leaves them empty. Smooth draws far-apart spokes nicest.
pub(crate) const SPOKE_PROCESSING_SMOOTH: i32 = 3;
const SPOKE_PROCESSING_FILLED: [i32; 3] = [1, 2, SPOKE_PROCESSING_SMOOTH];

// RangeUnits values. Every brand with the control offers nautical and
// metric; statute miles and kiloyards only where the radar ranges in them.
pub(crate) const RANGE_UNITS_NAUTICAL: i32 = 0;
pub(crate) const RANGE_UNITS_METRIC: i32 = 1;
pub(crate) const RANGE_UNITS_STATUTE: i32 = 3;
pub(crate) const RANGE_UNITS_KILOYARDS: i32 = 4;

/// The RangeUnits labels, by value; 2 is Mixed, metric short ranges with
/// nautical long ones.
pub(crate) const RANGE_UNITS_NAMES: [&str; 5] =
    ["Nautical", "Metric", "Mixed", "Statute", "Kiloyards"];

/// The `AutoStandby` control, for brands whose receiver honours
/// [`RadarInfo::stand_down`](crate::radar::RadarInfo::stand_down); a brand
/// that does not must not offer the control.
pub(crate) fn new_auto_standby() -> ControlBuilder {
    let names: Vec<&str> = AUTO_STANDBY_CHOICES.iter().map(|(name, _)| *name).collect();
    new_list(ControlId::AutoStandby, &names).default_value(DEFAULT_AUTO_STANDBY as f64)
}

pub(crate) fn new_numeric(control_id: ControlId, min_value: f64, max_value: f64) -> ControlBuilder {
    let min_value = Some(min_value);
    let max_value = Some(max_value);
    let control = Control::new(ControlDefinition::new(
        control_id,
        ControlDataType::Number,
        // No default: the minimum is a bound, not a reading. Seeding it made
        // the control indistinguishable from one the radar had actually
        // reported — a Furuno dual-range B channel published range 0 with a
        // timestamp before it was ever activated.
        None,
        None,
        false,
        min_value,
        max_value,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    ControlBuilder {
        control,
        frozen: false,
    }
}

pub(crate) fn new_auto(
    control_id: ControlId,
    min_value: f64,
    max_value: f64,
    automatic: AutomaticValue,
) -> ControlBuilder {
    let min_value = Some(min_value);
    let max_value = Some(max_value);
    let control = Control::new(ControlDefinition::new(
        control_id,
        ControlDataType::Number,
        // See new_numeric: the minimum is a bound, not a reading.
        None,
        Some(automatic),
        false,
        min_value,
        max_value,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    ControlBuilder {
        control,
        frozen: false,
    }
}

pub(crate) fn new_list(control_id: ControlId, descriptions: &[&str]) -> ControlBuilder {
    let description_count = ((descriptions.len() as i32) - 1) as f64;
    let control = Control::new(ControlDefinition::new(
        control_id,
        ControlDataType::Enum,
        Some(0.),
        None,
        false,
        Some(0.),
        Some(description_count),
        None,
        None,
        None,
        None,
        Some(
            descriptions
                .iter()
                .enumerate()
                .map(|(i, n)| (i as i32, n.to_string()))
                .collect(),
        ),
        None,
        false,
        false,
    ));
    ControlBuilder {
        control,
        frozen: false,
    }
}

pub(crate) fn new_map(control_id: ControlId, descriptions: HashMap<i32, String>) -> ControlBuilder {
    let description_count = ((descriptions.len() as i32) - 1) as f64;
    let control = Control::new(ControlDefinition::new(
        control_id,
        ControlDataType::Enum,
        Some(0.),
        None,
        false,
        Some(0.),
        Some(description_count),
        None,
        None,
        None,
        None,
        Some(descriptions),
        None,
        false,
        false,
    ));
    ControlBuilder {
        control,
        frozen: false,
    }
}

pub(crate) fn new_string(control_id: ControlId) -> ControlBuilder {
    let control = Control::new(ControlDefinition::new(
        control_id,
        ControlDataType::String,
        None,
        None,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        true,
        false,
    ));
    ControlBuilder {
        control,
        frozen: false,
    }
}

pub(crate) fn new_button(control_id: ControlId) -> ControlBuilder {
    let control = Control::new(ControlDefinition::new(
        control_id,
        ControlDataType::Button,
        None,
        None,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    ControlBuilder {
        control,
        frozen: false,
    }
}

pub(crate) fn new_sector(control_id: ControlId, min_value: f64, max_value: f64) -> ControlBuilder {
    let min_value = Some(min_value);
    let max_value = Some(max_value);
    let control = Control::new(ControlDefinition::new(
        control_id,
        ControlDataType::Sector,
        min_value,
        None,
        true, // Sectors always have enabled
        min_value,
        max_value,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    ControlBuilder {
        control,
        frozen: false,
    }
}

/// Create a zone control with start/end angles and start/end distances.
/// Angles are in the specified range (typically -180..180 degrees).
/// Distances are in meters (0..max_distance).
pub(crate) fn new_zone(
    control_id: ControlId,
    min_angle: f64,
    max_angle: f64,
    max_distance: f64,
) -> ControlBuilder {
    let min_value = Some(min_angle);
    let max_value = Some(max_angle);
    let mut control = Control::new(ControlDefinition::new(
        control_id,
        ControlDataType::Zone,
        Some(0.),
        None,
        true, // Zones always have enabled
        min_value,
        max_value,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    control.item.max_distance = Some(max_distance);
    control.value = Some(0.);
    control.end_value = Some(0.);
    control.start_distance = Some(0.);
    control.end_distance = Some(0.);
    ControlBuilder {
        control,
        frozen: false,
    }
}

/// Create a rectangular exclusion zone control with north/south/east/west bounds.
/// All distances are in meters from the radar position.
pub(crate) fn new_rect(control_id: ControlId, max_distance: f64) -> ControlBuilder {
    let min_value = Some(0.);
    let max_value = Some(max_distance);
    let mut control = Control::new(ControlDefinition::new(
        control_id,
        ControlDataType::Rect,
        Some(0.),
        None,
        true, // Rects always have enabled
        min_value,
        max_value,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        false,
    ));
    control.item.max_distance = Some(max_distance);
    control.x1 = Some(0.);
    control.y1 = Some(0.);
    control.x2 = Some(0.);
    control.y2 = Some(0.);
    control.width = Some(0.);
    ControlBuilder {
        control,
        frozen: false,
    }
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Control {
    #[serde(flatten)]
    item: ControlDefinition,
    #[serde(skip)]
    pub value: Option<f64>,
    #[serde(skip)]
    pub auto_value: Option<f64>,
    #[serde(skip)]
    pub end_value: Option<f64>,
    #[serde(skip)]
    pub start_distance: Option<f64>,
    #[serde(skip)]
    pub end_distance: Option<f64>,
    #[serde(skip)]
    pub description: Option<String>,
    #[serde(skip)]
    pub auto: Option<bool>,
    #[serde(skip)]
    pub enabled: Option<bool>,
    #[serde(skip)]
    pub allowed: Option<bool>,
    #[serde(skip)]
    pub needs_refresh: bool, // True when it has been changed and client needs to know value (again)
    // Rectangular exclusion zone fields (corner-based, meters from radar position)
    #[serde(skip)]
    pub x1: Option<f64>,
    #[serde(skip)]
    pub y1: Option<f64>,
    #[serde(skip)]
    pub x2: Option<f64>,
    #[serde(skip)]
    pub y2: Option<f64>,
    #[serde(skip)]
    pub width: Option<f64>,
    /// Timestamp when the control value was last changed
    #[serde(skip)]
    pub timestamp: Option<Timestamp>,
}

impl Control {
    fn new(item: ControlDefinition) -> Self {
        let value = item.default_value;
        let timestamp = if value.is_some() {
            Some(Timestamp::now())
        } else {
            None
        };
        Control {
            item,
            value,
            auto_value: None,
            end_value: None,
            start_distance: None,
            end_distance: None,
            auto: None,
            enabled: None,
            description: None,
            allowed: None,
            needs_refresh: false,
            x1: None,
            y1: None,
            x2: None,
            y2: None,
            width: None,
            timestamp,
        }
    }

    /// Read-only access to the definition of the control
    pub fn item(&self) -> &ControlDefinition {
        &self.item
    }

    /// Whether this control has an automatic mode at all, as opposed to
    /// whether it is currently in one.
    pub fn has_auto(&self) -> bool {
        self.item.automatic.is_some()
    }

    /// Whether this control is switched on and off apart from its value.
    pub fn has_enabled(&self) -> bool {
        self.item.has_enabled
    }

    /// The `auto` flag as reported to clients. Auto-capable controls (those with
    /// an automatic mode — gain, sea, rain, ...) always report a flag,
    /// defaulting to `false` when the radar has not set one, so a client never
    /// has to treat a missing `auto` as "not in auto mode". Controls with no
    /// automatic mode report no flag (`None`).
    fn reported_auto(&self) -> Option<bool> {
        match self.auto {
            Some(_) => self.auto,
            None if self.item.automatic.is_some() => Some(false),
            None => None,
        }
    }

    pub(crate) fn set_valid_values(&mut self, values: Vec<i32>) {
        self.item.valid_values = Some(values);
    }

    pub(crate) fn set_valid_ranges(&mut self, ranges: &[Range]) {
        if ranges.is_empty() {
            return;
        }
        let mut values = Vec::new();
        let mut descriptions = HashMap::new();
        for range in ranges.iter() {
            values.push(range.distance());
            descriptions.insert(range.distance(), format!("{}", range));
        }

        self.item.min_value = Some(values[0] as f64);
        self.item.max_value = Some(values[values.len() - 1] as f64);
        self.item.step_value = None;
        self.item.valid_values = Some(values);
        self.item.descriptions = Some(descriptions);
    }

    pub fn set_allowed(&mut self, allowed: bool) {
        if self.allowed != Some(allowed) {
            self.allowed = Some(allowed);
            self.needs_refresh = true;
        }
    }

    fn to_number(&self, v: f64) -> Value {
        if let Some(n) = {
            if v == v as i32 as f64 {
                Number::from_i128(v as i128)
            } else {
                Number::from_f64(v)
            }
        } {
            Value::Number(n)
        } else {
            panic!("Cannot represent {:?} as number", self);
        }
    }

    fn to_f64(&self, v: f64) -> Option<f64> {
        Some(v)
    }

    pub fn value(&self) -> Option<Value> {
        if self.item.data_type == ControlDataType::String {
            return self.description.clone().map(Value::String);
        }

        self.value.map(|v| self.to_number(v))
    }

    pub fn auto_value(&self) -> Option<f64> {
        if self.item.data_type == ControlDataType::String {
            return None;
        }

        self.auto_value.and_then(|v| self.to_f64(v))
    }

    pub fn end_value(&self) -> Option<f64> {
        if self.item.data_type != ControlDataType::Sector
            && self.item.data_type != ControlDataType::Zone
        {
            return None;
        }

        self.end_value.and_then(|v| self.to_f64(v))
    }

    pub fn start_distance(&self) -> Option<f64> {
        if self.item.data_type != ControlDataType::Zone {
            return None;
        }

        self.start_distance
    }

    pub fn end_distance(&self) -> Option<f64> {
        if self.item.data_type != ControlDataType::Zone {
            return None;
        }

        self.end_distance
    }

    pub(crate) fn auto_as_f64(&self) -> Option<f64> {
        self.auto_value
    }

    pub(crate) fn end_as_f64(&self) -> Option<f64> {
        self.end_value
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        self.value
    }

    pub(crate) fn as_u16(&self) -> Option<u16> {
        match self.value {
            None => None,
            Some(n) => n.to_u16(),
        }
    }

    fn set_auto(&mut self, auto: bool) {
        self.needs_refresh = self.auto != Some(auto);
        log::debug!(
            "Setting {} auto {} changed: {}",
            self.item.control_id,
            auto,
            self.needs_refresh
        );
        self.auto = Some(auto);
    }

    ///
    /// Set a control from a wire value, so apply all transformations
    /// to convert it to a user visible value
    ///
    /// Set the control to a (maybe new) value + auto state
    ///
    /// Return Ok(Some(())) when the value changed or it always needs
    /// to be broadcast to listeners.
    ///
    /// Whether every value of this control is a whole number: the options of
    /// a list, or a unitless number between whole bounds that steps by one,
    /// such as gain. Ranges, numbers with units or a finer step, and angles in
    /// radians such as Garmin's bearing alignment take fractions.
    fn takes_whole_numbers_only(&self) -> bool {
        match self.item.data_type {
            ControlDataType::Enum => true,
            ControlDataType::Number => {
                let whole = |bound: Option<f64>| bound.is_none_or(|b| b.fract() == 0.);
                self.item.step_value.unwrap_or(1.0) == 1.0
                    && self.item.units.unwrap_or(Units::None) == Units::None
                    && self.item.valid_values.is_none()
                    && whole(self.item.min_value)
                    && whole(self.item.max_value)
            }
            _ => false,
        }
    }

    /// The nearest value this control will accept, or `value` unchanged
    /// when it accepts anything.
    fn snap_to_valid_value(&self, value: f64) -> f64 {
        let Some(valid) = self.item.valid_values.as_ref() else {
            return value;
        };
        let Some(nearest) = valid
            .iter()
            .min_by(|a, b| {
                let da = (**a as f64 - value).abs();
                let db = (**b as f64 - value).abs();
                // total_cmp rather than partial_cmp: an unorderable
                // distance must not be able to panic here.
                // Ties go to the lower value, so the choice is stable
                // rather than dependent on the order of the list.
                da.total_cmp(&db).then(a.cmp(b))
            })
            .map(|v| *v as f64)
        else {
            return value;
        };
        if nearest != value {
            log::debug!(
                "{}: snapped {} to the nearest settable value {}",
                self.item.control_id,
                value,
                nearest
            );
        }
        nearest
    }

    pub fn set(
        &mut self,
        mut value: f64,
        mut auto_value: Option<f64>,
        auto: Option<bool>,
        enabled: Option<bool>,
    ) -> Result<Option<()>, ControlError> {
        // SCALE MAPPING
        log::trace!(
            "{}: set(value={},auto_value={:?},auto={:?},enabled={:?}) with item {:?}",
            self.item.name,
            value,
            auto_value,
            auto,
            enabled,
            self.item
        );

        if let Some(wire_range) = self.item.wire_range {
            value = self.value_in_wire_range(wire_range, value);
            auto_value = auto_value.map(|v| self.value_in_wire_range(wire_range, v));
        }

        if let Some(wire_offset) = self.item.wire_offset
            && wire_offset > 0.0
        {
            value -= wire_offset;
        }

        if let Some(wire_scale_factor) = self.item.wire_scale_factor {
            // One of the reasons we use f64 is because Navico wire format for some things is
            // tenths of degrees. To make things uniform we map these to a float with .1 precision.

            log::debug!(
                "{} map value {} scale_factor {}",
                self.item.control_id,
                value,
                wire_scale_factor
            );
            value /= wire_scale_factor;

            auto_value = auto_value.map(|v| v / wire_scale_factor);
            log::debug!("{} map value to scaled {}", self.item.control_id, value);
        }

        let wire_value = value;
        let mut value = self
            .item
            .wire_units
            .map(|u| u.to_si(value).1)
            .unwrap_or(value);
        log::debug!(
            "value {} {} -> {} {}",
            wire_value,
            self.item.wire_units.unwrap_or(Units::None),
            value,
            self.item.units.unwrap_or(Units::None)
        );

        // A NaN passes every comparison below — it is neither below the
        // minimum nor above the maximum — so refuse it here rather than
        // let it settle into a control as a value nothing can reason about.
        if !value.is_finite() {
            return Err(ControlError::Invalid(
                self.item.control_id,
                format!("{}", value),
            ));
        }

        // A numeric control's valid_values are points on a continuum, so a
        // value between two of them means the nearest one. Radars report
        // ranges that are in no table at all — a Navico driving its range
        // from a chart overlay sweeps whatever suits the chart, 9888 m
        // between the 4 and 6 nm entries — and clients should not each
        // have to work out what that means. Snapped before the bounds are
        // checked, as they are the ends of the same list: a Navico 4G on
        // 50 m, with mayara showing its ranges in nautical miles, is on the
        // shortest of them, 1/32 nm, not below it (#773).
        //
        // Only for numbers. An Enum's valid_values are distinct options,
        // where "nearest" has no meaning: Power lists [1, 2] for Standby
        // and Transmit, and rounding a stray 4 to the closest entry would
        // start the radar transmitting.
        if self.item.data_type == ControlDataType::Number {
            value = self.snap_to_valid_value(value);
        }

        // RANGE MAPPING
        if let (Some(min_value), Some(max_value)) = (self.item.min_value, self.item.max_value) {
            if self.item.wire_offset.unwrap_or(0.) == -1.
                && value > max_value
                && value <= 2. * max_value
            {
                // debug!("{} value {} -> ", self.item.control_id, value);
                value -= 2. * max_value;
                // debug!("{} ..... {}", self.item.control_id, value);
            }

            if value < min_value {
                return Err(ControlError::TooLow(self.item.control_id, value, min_value));
            }
            if value > max_value {
                return Err(ControlError::TooHigh(
                    self.item.control_id,
                    value,
                    max_value,
                ));
            }
        }

        let step = self.item.step_value.unwrap_or(1.0);
        match step {
            0.1 => {
                value = (value * 10.) as i32 as f64 / 10.;
                auto_value = auto_value.map(|value| (value * 10.) as i32 as f64 / 10.);
            }
            1.0 => {
                value = value.round() as i32 as f64;
                auto_value = auto_value.map(|value| value.round() as i32 as f64);
            }
            _ => {
                value = (value / step).round() * step;
                auto_value = auto_value.map(|value| (value / step).round() * step);
            }
        }
        log::trace!("{} map value to rounded {}", self.item.control_id, value);

        if let Some(av) = auto_value {
            let si = self.item.wire_units.map(|u| u.to_si(av).1).unwrap_or(av);
            log::trace!(
                "auto value {} {} -> {} {}",
                av,
                self.item.wire_units.unwrap_or(Units::None),
                si,
                self.item.units.unwrap_or(Units::None)
            );
            auto_value = Some(si);
        }

        if auto.is_some() && self.item.automatic.is_none() {
            return Err(ControlError::NoAuto(self.item.control_id));
        }

        // A report that says nothing about a field leaves it as it was. `None`
        // here means "this message did not carry it", not "it is unknown": a
        // radar that reports a control's auto state in one message and its
        // value in the next would otherwise have the second wipe the first.
        // Clearing a flag is what `Some(false)` is for.
        let auto_changed = auto.is_some() && self.auto != auto;
        let auto_value_changed = auto_value.is_some() && self.auto_value != auto_value;
        let enabled_changed = enabled.is_some() && self.enabled != enabled;

        if self.value != Some(value) || auto_changed || auto_value_changed || enabled_changed {
            self.value = Some(value);
            if auto.is_some() {
                self.auto = auto;
            }
            if auto_value.is_some() {
                self.auto_value = auto_value;
            }
            if enabled.is_some() {
                self.enabled = enabled;
            }
            self.needs_refresh = false;
            self.timestamp = Some(Timestamp::now());

            Ok(Some(()))
        } else if self.needs_refresh || self.item.is_send_always {
            self.needs_refresh = false;
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    /// Switch auto or enabled on a control that has no number yet, which `set` would give it one.
    fn set_flags(
        &mut self,
        auto: Option<bool>,
        enabled: Option<bool>,
    ) -> Result<Option<()>, ControlError> {
        if auto.is_some() && self.item.automatic.is_none() {
            return Err(ControlError::NoAuto(self.item.control_id));
        }
        if auto.is_none() && enabled.is_none() {
            return Ok(None);
        }
        self.auto = auto.or(self.auto);
        self.enabled = enabled.or(self.enabled);
        self.needs_refresh = false;
        self.timestamp = Some(Timestamp::now());
        Ok(Some(()))
    }

    /// Set a sector control with start and end values
    ///
    /// The start value is stored in `value` and end value in `end_value`.
    /// Both values are in radians (SI units for angles).
    pub fn set_sector(
        &mut self,
        mut start: f64,
        mut end: f64,
        enabled: Option<bool>,
    ) -> Result<Option<()>, ControlError> {
        if self.item.data_type != ControlDataType::Sector {
            return Err(ControlError::NotSupported(self.item.control_id));
        }

        // Apply wire offset
        if let Some(wire_offset) = self.item.wire_offset
            && wire_offset > 0.0
        {
            start -= wire_offset;
            end -= wire_offset;
        }

        // Apply wire scale factor
        if let Some(wire_scale_factor) = self.item.wire_scale_factor {
            start /= wire_scale_factor;
            end /= wire_scale_factor;
        }

        // Convert to SI units
        start = self
            .item
            .wire_units
            .map(|u| u.to_si(start).1)
            .unwrap_or(start);
        end = self.item.wire_units.map(|u| u.to_si(end).1).unwrap_or(end);

        // Range validation for start
        if let (Some(min_value), Some(max_value)) = (self.item.min_value, self.item.max_value) {
            if self.item.wire_offset.unwrap_or(0.) == -1.
                && start > max_value
                && start <= 2. * max_value
            {
                start -= 2. * max_value;
            }
            if start < min_value {
                return Err(ControlError::TooLow(self.item.control_id, start, min_value));
            }
            if start > max_value {
                return Err(ControlError::TooHigh(
                    self.item.control_id,
                    start,
                    max_value,
                ));
            }

            // Range validation for end
            if self.item.wire_offset.unwrap_or(0.) == -1.
                && end > max_value
                && end <= 2. * max_value
            {
                end -= 2. * max_value;
            }
            if end < min_value {
                return Err(ControlError::TooLow(self.item.control_id, end, min_value));
            }
            if end > max_value {
                return Err(ControlError::TooHigh(self.item.control_id, end, max_value));
            }
        }

        // Apply step rounding
        let step = self.item.step_value.unwrap_or(1.0);
        match step {
            0.1 => {
                start = (start * 10.) as i32 as f64 / 10.;
                end = (end * 10.) as i32 as f64 / 10.;
            }
            1.0 => {
                start = start as i32 as f64;
                end = end as i32 as f64;
            }
            _ => {
                start = (start / step).round() * step;
                end = (end / step).round() * step;
            }
        }

        if self.value != Some(start) || self.end_value != Some(end) || self.enabled != enabled {
            self.value = Some(start);
            self.end_value = Some(end);
            self.enabled = enabled;
            self.needs_refresh = false;
            self.timestamp = Some(Timestamp::now());

            Ok(Some(()))
        } else if self.needs_refresh || self.item.is_send_always {
            self.needs_refresh = false;
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    /// Set a zone control with start/end angles and start/end distances
    ///
    /// Angles are in wire units (degrees) and will be converted to SI (radians).
    /// Distances are always in meters.
    /// Set a guard/exclusion zone. Each field is optional: a zone carries
    /// several coupled numbers and clients send only the one they changed
    /// (dragging the start angle sends that alone), so `None` means "leave
    /// as it is" rather than "set to zero". Merging here rather than in the
    /// caller keeps the read and the write inside one lock, and means only
    /// supplied values are converted from wire units.
    pub fn set_zone(
        &mut self,
        start_angle: Option<f64>,
        end_angle: Option<f64>,
        start_distance: Option<f64>,
        end_distance: Option<f64>,
        enabled: Option<bool>,
    ) -> Result<Option<()>, ControlError> {
        if self.item.data_type != ControlDataType::Zone {
            return Err(ControlError::NotSupported(self.item.control_id));
        }

        // Convert supplied angles to SI units (radians); retained ones are
        // already stored in SI and must not be converted a second time.
        let to_si = |angle: f64| {
            self.item
                .wire_units
                .map(|u| u.to_si(angle).1)
                .unwrap_or(angle)
        };
        let start_angle = start_angle.map(to_si).or(self.value);
        let end_angle = end_angle.map(to_si).or(self.end_value);
        let start_distance = start_distance.or(self.start_distance);
        let end_distance = end_distance.or(self.end_distance);
        let enabled = enabled.or(self.enabled);

        let changed = self.value != start_angle
            || self.end_value != end_angle
            || self.start_distance != start_distance
            || self.end_distance != end_distance
            || self.enabled != enabled;

        if changed {
            self.value = start_angle;
            self.end_value = end_angle;
            self.start_distance = start_distance;
            self.end_distance = end_distance;
            self.enabled = enabled;
            self.needs_refresh = false;
            self.timestamp = Some(Timestamp::now());

            Ok(Some(()))
        } else if self.needs_refresh || self.item.is_send_always {
            self.needs_refresh = false;
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    /// Set a rectangular exclusion zone with corner-based coordinates.
    /// x1,y1 and x2,y2 define one edge, width is perpendicular.
    /// Set a rectangular exclusion zone with corner-based coordinates.
    /// x1,y1 and x2,y2 define one edge, width is perpendicular. As with
    /// [`Self::set_zone`], `None` leaves a field untouched so a partial
    /// update cannot zero the corners it omitted.
    pub fn set_rect(
        &mut self,
        x1: Option<f64>,
        y1: Option<f64>,
        x2: Option<f64>,
        y2: Option<f64>,
        width: Option<f64>,
        enabled: Option<bool>,
    ) -> Result<Option<()>, ControlError> {
        if self.item.data_type != ControlDataType::Rect {
            return Err(ControlError::NotSupported(self.item.control_id));
        }

        let x1 = x1.or(self.x1);
        let y1 = y1.or(self.y1);
        let x2 = x2.or(self.x2);
        let y2 = y2.or(self.y2);
        let width = width.or(self.width);
        let enabled = enabled.or(self.enabled);

        let changed = self.x1 != x1
            || self.y1 != y1
            || self.x2 != x2
            || self.y2 != y2
            || self.width != width
            || self.enabled != enabled;

        if changed {
            self.x1 = x1;
            self.y1 = y1;
            self.x2 = x2;
            self.y2 = y2;
            self.width = width;
            self.enabled = enabled;
            self.needs_refresh = false;
            self.timestamp = Some(Timestamp::now());

            Ok(Some(()))
        } else if self.needs_refresh || self.item.is_send_always {
            self.needs_refresh = false;
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    pub fn set_string(&mut self, value: String) -> Option<()> {
        let value = Some(value);
        if self.description != value {
            self.description = value;
            self.needs_refresh = false;
            self.timestamp = Some(Timestamp::now());
            log::trace!("Set {} to {:?}", self.item.control_id, self.description);
            Some(())
        } else if self.needs_refresh {
            self.needs_refresh = false;
            Some(())
        } else {
            None
        }
    }

    /// Set the control's wire offset and scale
    ///
    /// Return Ok(Some(())) when the value changed or it always needs
    /// to be broadcast to listeners.
    ///
    pub(crate) fn set_wire_range(
        &mut self,
        min: f64,
        max: f64,
    ) -> Result<Option<()>, ControlError> {
        let max = Some(max - min);
        let min = if min != 0.0 { Some(min) } else { None };

        if min != self.item.wire_offset || max != self.item.wire_scale_factor {
            log::debug!(
                "{}: new wire offset {:?} and scale {:?}",
                self.item.name,
                min,
                max,
            );
            self.item.wire_offset = min;
            self.item.wire_scale_factor = max;
        }
        Ok(None)
    }

    fn map_wire_range(&mut self, wire_min: f64, wire_max: f64) -> Result<(), ControlError> {
        if self.item.min_value.is_none() || self.item.max_value.is_none() {
            return Err(ControlError::Invalid(
                self.item.control_id,
                "wire range on a control without min and max".to_string(),
            ));
        }
        // An empty range cannot be mapped; keep the conversion already in place.
        if wire_max <= wire_min {
            log::warn!(
                "{}: ignoring empty wire range {}..{}",
                self.item.control_id,
                wire_min,
                wire_max
            );
            return Ok(());
        }
        if self.item.wire_range != Some((wire_min, wire_max)) {
            log::debug!(
                "{}: wire range {}..{}",
                self.item.control_id,
                wire_min,
                wire_max
            );
            self.item.wire_range = Some((wire_min, wire_max));
            self.item.wire_offset = None;
            self.item.wire_scale_factor = None;
        }
        Ok(())
    }

    /// A raw value outside the advertised range is pinned to its nearest end:
    /// it is still the radar's own reading, and refusing it would also drop
    /// the auto or enabled state that arrives alongside it.
    fn value_in_wire_range(&self, (wire_min, wire_max): (f64, f64), raw: f64) -> f64 {
        let (min, max) = self.control_range();
        let fraction = (raw.clamp(wire_min, wire_max) - wire_min) / (wire_max - wire_min);
        min + fraction * (max - min)
    }

    fn wire_value(&self, value: f64) -> Option<f64> {
        let (wire_min, wire_max) = self.item.wire_range?;
        let (min, max) = self.control_range();
        let fraction = (value.clamp(min, max) - min) / (max - min);
        Some(wire_min + fraction * (wire_max - wire_min))
    }

    /// Only called once `map_wire_range` has checked both bounds are present.
    fn control_range(&self) -> (f64, f64) {
        (
            self.item.min_value.unwrap_or_default(),
            self.item.max_value.unwrap_or_default(),
        )
    }

    /// Look up the wire value (index) for an enum value by its string value or label
    /// Returns None if no match found or if not an enum control
    #[allow(dead_code)]
    pub(crate) fn enum_value_to_index(&self, value_str: &str) -> Option<usize> {
        if let Some(descriptions) = &self.item.descriptions {
            for (idx, label) in descriptions.iter() {
                if label.eq_ignore_ascii_case(value_str) {
                    return Some(*idx as usize);
                }
            }
        }
        None
    }

    /// Look up the string value for an enum by its index
    /// Returns the core definition's value if available, otherwise the label
    #[allow(dead_code)]
    pub(crate) fn index_to_enum_value(&self, index: usize) -> Option<String> {
        if let Some(descriptions) = &self.item.descriptions {
            return descriptions.get(&(index as i32)).cloned();
        }
        None
    }
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AutomaticValue {
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) has_auto: bool,
    //#[serde(skip)]
    //pub(crate) auto_values: i32,
    //#[serde(skip)]
    //pub(crate) auto_descriptions: Option<Vec<String>>,
    pub(crate) has_auto_adjustable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auto_adjust_min_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auto_adjust_max_value: Option<f64>,
}

/// The longest warm-up [`ControlId::WarmupTime`] can show, in seconds.
pub(crate) const WARMUP_TIME_MAX: f64 = 255.;

pub(crate) const HAS_AUTO_NOT_ADJUSTABLE: AutomaticValue = AutomaticValue {
    has_auto: true,
    has_auto_adjustable: false,
    auto_adjust_min_value: None,
    auto_adjust_max_value: None,
};

#[derive(Clone, Debug, Serialize, PartialEq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum ControlDataType {
    Number,
    Enum,
    String,
    Button,
    Sector,
    Zone,
    Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ControlDestination {
    ReadOnly,
    Internal,
    Command,
    Trail,
    Target,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ControlDefinition {
    /// The control's place in a list of controls: a display order, not an
    /// identifier. It changes when a release adds a control earlier in the
    /// list. Identify a control by its name, the key it is listed under.
    pub(crate) id: u8,
    #[serde(skip)]
    pub control_id: ControlId,
    name: &'static str,
    description: &'static str,
    category: Category,
    pub(crate) data_type: ControlDataType,
    //#[serde(skip)]
    //has_off: bool,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    automatic: Option<AutomaticValue>,
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) has_enabled: bool,
    #[serde(skip)]
    default_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) min_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    step_value: Option<f64>,
    #[serde(skip)]
    wire_scale_factor: Option<f64>,
    #[serde(skip)]
    wire_offset: Option<f64>,
    /// The raw `(min, max)` the radar itself advertises for this control,
    /// mapped linearly onto `min_value..max_value`. Takes the place of
    /// `wire_offset` and `wire_scale_factor` once set.
    #[serde(skip)]
    wire_range: Option<(f64, f64)>,
    #[serde(skip)]
    pub(crate) wire_units: Option<Units>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) units: Option<Units>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) descriptions: Option<HashMap<i32, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) valid_values: Option<Vec<i32>>,
    /// Read-only for a reason that will not change while mayara runs: the
    /// control is informational, or this is a replay. A radar that cannot
    /// currently be commanded also reads as read-only to clients, but that is
    /// derived at egress rather than stored here — see [`effective`].
    #[serde(skip_serializing_if = "is_false")]
    is_read_only: bool,
    #[serde(skip)]
    is_send_always: bool, // Whether the controlvalue is sent out to client in all state messages
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_distance: Option<f64>, // For Zone controls: maximum distance in meters
    /// mayara applies this control itself on this radar, where other radars
    /// send it to the radar: a Quantum's image resolution is resampled here,
    /// a Koden's is set in the radar.
    #[serde(skip)]
    applied_by_mayara: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl ControlDefinition {
    #[cfg(test)]
    pub(crate) fn is_read_only(&self) -> bool {
        self.is_read_only
    }

    #[allow(clippy::too_many_arguments)] // every field of ControlDefinition surfaces here; macro builders below depend on the shape
    fn new(
        control_id: ControlId,
        data_type: ControlDataType,
        default_value: Option<f64>,
        automatic: Option<AutomaticValue>,
        has_enabled: bool,
        min_value: Option<f64>,
        max_value: Option<f64>,
        step_value: Option<f64>,
        wire_scale_factor: Option<f64>,
        wire_offset: Option<f64>,
        wire_units: Option<Units>,
        descriptions: Option<HashMap<i32, String>>,
        valid_values: Option<Vec<i32>>,
        is_read_only: bool,
        is_send_always: bool,
    ) -> Self {
        let step_value =
            if data_type == ControlDataType::Number || data_type == ControlDataType::Enum {
                step_value.or(Some(1.0))
            } else {
                step_value
            };

        let units = wire_units.map(|u| u.to_si(0.0).0);

        ControlDefinition {
            id: control_id as u8,
            control_id,
            name: control_id.get_name(),
            description: control_id.get_description(),
            category: control_id.get_category(),
            data_type,
            automatic,
            has_enabled,
            default_value,
            min_value,
            max_value,
            step_value,
            wire_scale_factor,
            wire_offset,
            wire_range: None,
            units,
            wire_units,
            descriptions,
            valid_values,
            is_read_only,
            is_send_always,
            max_distance: None,
            applied_by_mayara: false,
        }
    }

    /// Where a client's request for this control goes.
    pub(crate) fn destination(&self) -> ControlDestination {
        if self.applied_by_mayara {
            ControlDestination::Internal
        } else {
            self.control_id.get_destination()
        }
    }
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum Category {
    Base,
    Targets,
    Trails,
    Advanced,
    Installation,
    Info,
}

#[derive(Error, Debug)]
pub enum ControlError {
    #[error("Control {0} not supported on this radar")]
    NotSupported(ControlId),
    #[error("Control {0} value {1} is lower than minimum value {2}")]
    TooLow(ControlId, f64, f64),
    #[error("Control {0} value {1} is higher than maximum value {2}")]
    TooHigh(ControlId, f64, f64),
    #[error("Control {0} value {1} is not a legal value")]
    Invalid(ControlId, String),
    #[error("Control {0} does not support Auto")]
    NoAuto(ControlId),
    #[error("Control {0} value '{1}' requires true heading input")]
    NoHeading(ControlId, &'static str),
    #[error("Control {0} value '{1}' requires a GNSS position")]
    NoPosition(ControlId, &'static str),
    #[error("Target tracking unavailable: {0}")]
    TrackingUnavailable(String),
}

impl<'de> Deserialize<'de> for ControlId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(ControlIdVisitor)
    }
}

struct ControlIdVisitor;

impl<'de> Visitor<'de> for ControlIdVisitor {
    type Value = ControlId;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a string containing a ControlId name or numeric discriminant")
    }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        parse_control_id(Cow::Borrowed(v))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        parse_control_id(Cow::Borrowed(v))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        parse_control_id(Cow::Owned(v))
    }
}

fn parse_control_id<E>(s: Cow<'_, str>) -> Result<ControlId, E>
where
    E: serde::de::Error,
{
    // Numeric discriminant encoded as string
    if let Ok(num) = s.parse::<u8>() {
        return match FromPrimitive::from_u8(num) {
            Some(ct) => Ok(ct),
            None => Err(E::custom("invalid ControlId discriminant")),
        };
    }

    // Case-insensitive name lookup (Strum)
    ControlId::from_str(&s).map_err(|_| E::custom("invalid ControlId name"))
}

impl Serialize for ControlId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match get_api_version() {
            ApiVersion::V3 => {
                // camelCase string, zero allocation
                let name: &'static str = (*self).into();
                log::debug!("Serializing V3 ControlId {:?} as string {}", self, name);

                serializer.serialize_str(name)
            }
            ApiVersion::V1 => {
                // numeric discriminant rendered as string
                let s = (*self as u8).to_string();

                log::debug!("Serializing V1 ControlId {:?} as number {}", self, s);
                serializer.serialize_str(&s)
            }
        }
    }
}

/// The control definitions announced on `sk_rx` so far, by control id, the
/// latest one for each.
#[cfg(test)]
pub(crate) fn announced_definitions(
    sk_rx: &mut tokio::sync::broadcast::Receiver<SignalKDelta>,
) -> HashMap<String, serde_json::Value> {
    use tokio::sync::broadcast::error::TryRecvError;

    let mut definitions = HashMap::new();
    loop {
        let delta = match sk_rx.try_recv() {
            Ok(delta) => delta,
            Err(TryRecvError::Lagged(_)) => continue,
            Err(_) => break,
        };
        let delta = serde_json::to_value(&delta).unwrap();
        for update in delta["updates"].as_array().into_iter().flatten() {
            for meta in update["meta"].as_array().into_iter().flatten() {
                let path = meta["path"].as_str().unwrap();
                let id = path.rsplit('.').next().unwrap().to_string();
                definitions.insert(id, meta["value"].clone());
            }
        }
    }
    definitions
}

/// Assert that `announced` holds every control of `controls`, as it stands.
#[cfg(test)]
pub(crate) fn assert_announced_as_they_stand(
    controls: &SharedControls,
    announced: &HashMap<String, serde_json::Value>,
) {
    let current = controls.get_controls();
    for (id, control) in &current {
        let id = id.to_string();
        let definition = serde_json::to_value(control.item()).unwrap();
        assert_eq!(announced.get(&id), Some(&definition), "{id}");
    }
    assert_eq!(announced.len(), current.len());
}

#[cfg(test)]
mod test {
    use clap::Parser;

    use super::*;

    /// Build a `RadarControlValue` with `path` set and every other field
    /// at its default — `parse_path` only touches `path` / `radar_id` /
    /// `control_id`, so the rest is irrelevant for these tests.
    fn rcv_with_path(path: &str) -> RadarControlValue {
        RadarControlValue {
            radar_id: None,
            control_id: None,
            path: path.to_string(),
            value: None,
            units: None,
            auto: None,
            auto_value: None,
            end_value: None,
            start_distance: None,
            end_distance: None,
            enabled: None,
            allowed: None,
            error: None,
            x1: None,
            y1: None,
            x2: None,
            y2: None,
            width: None,
            timestamp: None,
        }
    }

    #[test]
    fn reported_auto_defaults_false_for_auto_capable_controls() {
        // An auto-capable control (gain) whose auto state has never been set
        // still reports `auto: false`, so a client never sees a missing flag.
        let (_, gain) = new_auto(ControlId::Gain, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).take();
        assert_eq!(gain.reported_auto(), Some(false));

        // A control with no automatic mode reports no flag at all.
        let (_, range) = new_numeric(ControlId::Range, 0., 100_000.).take();
        assert_eq!(range.reported_auto(), None);
    }

    /// A radar that cannot be commanded must say so rather than accept sets
    /// that go nowhere: the controls it would send to the radar become
    /// read-only, and the ones mayara handles itself keep working.
    #[test]
    fn unreachable_radar_marks_only_command_controls_read_only() {
        let controls = test_controls();
        assert!(controls.command_reachable());

        assert!(controls.set_command_reachable(false, "on another subnet"));
        assert!(!controls.command_reachable());

        let all = controls.get_controls();
        let read_only = |id: &ControlId| all.get(id).map(|c| c.item().is_read_only);
        // Range is sent to the radar; a guard zone is evaluated inside mayara.
        assert_eq!(read_only(&ControlId::Range), Some(true));
        assert_eq!(read_only(&ControlId::GuardZone1), Some(false));
    }

    /// The sweep that drives this runs on every watchdog tick, so repeating a
    /// state must be free of side effects — no meta storm, no notification
    /// storm — while every real transition must reach clients exactly once.
    #[test]
    fn reachability_only_reports_transitions() {
        let (controls, mut sk_rx) = test_controls_with_deltas();

        // Already reachable: nothing changed, nothing sent.
        assert!(!controls.set_command_reachable(true, ""));
        assert!(sk_rx.try_recv().is_err());

        assert!(controls.set_command_reachable(false, "on another subnet"));
        let delta = sent_delta(&mut sk_rx);
        assert!(delta.contains("notifications.radar.test.unreachable"));
        assert!(delta.contains(r#""state":"alarm""#));
        assert!(delta.contains("on another subnet"));
        assert!(delta.contains(&format!("radars.test.controls.{}", ControlId::Range)));
        assert!(
            sk_rx.try_recv().is_err(),
            "a transition is a single delta, not one per control"
        );

        // Repeating the state says nothing at all.
        assert!(!controls.set_command_reachable(false, "on another subnet"));
        assert!(sk_rx.try_recv().is_err());

        // Clearing is the same path at state `normal` — that is how Signal K
        // retracts a notification, so the path alone proves nothing here.
        assert!(controls.set_command_reachable(true, ""));
        let delta = sent_delta(&mut sk_rx);
        assert!(delta.contains("notifications.radar.test.unreachable"));
        assert!(delta.contains(r#""state":"normal""#));
        assert!(delta.contains(&format!("radars.test.controls.{}", ControlId::Range)));
        assert!(sk_rx.try_recv().is_err());

        assert_eq!(
            controls
                .get_controls()
                .get(&ControlId::Range)
                .map(|c| c.item().is_read_only),
            Some(false),
            "controls must become settable again when the radar comes back"
        );
    }

    /// A control that is read-only by its own nature must stay read-only when
    /// the radar comes back: recovery lifts only what unreachability imposed.
    #[test]
    fn recovery_keeps_intrinsically_read_only_controls_read_only() {
        let (mut controls, _sk_rx) = test_controls_with_deltas();
        controls.update_definition(new_numeric(ControlId::Range, 0., 100_000.).read_only(true));

        let read_only = |controls: &SharedControls| {
            controls
                .get_controls()
                .get(&ControlId::Range)
                .map(|c| c.item().is_read_only)
        };
        assert_eq!(read_only(&controls), Some(true));

        controls.set_command_reachable(false, "on another subnet");
        assert_eq!(read_only(&controls), Some(true));
        controls.set_command_reachable(true, "");
        assert_eq!(read_only(&controls), Some(true));
    }

    /// A control added once clients may hold the control list reaches them,
    /// so they can show it without reconnecting.
    #[test]
    fn an_announced_control_reaches_clients() {
        let (mut controls, mut sk_rx) = test_controls_with_deltas();

        controls.add_announced(new_numeric(ControlId::Rain, 0., 100.));

        assert!(controls.get_controls().contains_key(&ControlId::Rain));
        let delta = sent_delta(&mut sk_rx);
        assert!(delta.contains(&format!("radars.test.controls.{}", ControlId::Rain)));
        assert!(delta.contains(r#""meta""#));
    }

    /// Controls added and reshaped in one step reach clients as they stand
    /// at its end, together with the ones they already had.
    #[test]
    fn announced_definitions_reach_clients_as_they_end_up() {
        let (mut controls, mut sk_rx) = test_controls_with_deltas();
        controls.add(new_list(ControlId::Mode, &["Custom", "Harbor", "Offshore"]));
        controls.set_valid_values_bitmask(&ControlId::Mode, 0b101);

        controls.announce_controls();

        let announced = announced_definitions(&mut sk_rx);
        assert_eq!(announced["mode"]["validValues"], serde_json::json!([0, 2]));
        assert_announced_as_they_stand(&controls, &announced);
    }

    /// A list starts out at 0, so a radar reporting 0 changes nothing: the
    /// value has to come with the definition.
    #[test]
    fn an_announced_list_comes_with_its_value() {
        let (mut controls, mut sk_rx) = test_controls_with_deltas();

        controls.add_announced(new_list(ControlId::AntiJamming, &["Off", "On"]));

        let delta: serde_json::Value = serde_json::from_str(&sent_delta(&mut sk_rx)).unwrap();
        let value = delta["updates"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|update| update["values"].as_array().into_iter().flatten())
            .find(|v| v["path"] == format!("radars.test.controls.{}", ControlId::AntiJamming))
            .expect("the value is sent");
        assert_eq!(value["value"]["value"], 0);
    }

    /// A control that turns up while the radar cannot be commanded must be
    /// born read-only, rather than looking settable until the next transition.
    #[test]
    fn controls_added_while_unreachable_are_read_only() {
        let (mut controls, _sk_rx) = test_controls_with_deltas();
        controls.set_command_reachable(false, "on another subnet");

        controls.add(new_numeric(ControlId::Rain, 0., 100.));
        assert_eq!(
            controls
                .get_controls()
                .get(&ControlId::Rain)
                .map(|c| c.item().is_read_only),
            Some(true)
        );
    }

    /// What a client would have received, as JSON — the delta's own fields are
    /// private, and the wire form is what these tests are about anyway.
    fn sent_delta(sk_rx: &mut tokio::sync::broadcast::Receiver<SignalKDelta>) -> String {
        serde_json::to_string(&sk_rx.try_recv().expect("a delta was sent")).unwrap()
    }

    fn test_controls() -> SharedControls {
        test_controls_with_deltas().0
    }

    /// A browser tab closed between asking and the radar's answer must not
    /// look like a failure to the radar's receiver, which stops on one.
    #[tokio::test]
    async fn an_answer_to_a_client_that_left_is_not_an_error() {
        let controls = test_controls();
        let cv = ControlValue::new(ControlId::Power, serde_json::json!(2));
        let error = RadarError::CannotSetControlId(ControlId::Power);

        let (reply_tx, reply_rx) = tokio::sync::mpsc::channel(1);
        drop(reply_rx);
        assert!(
            controls
                .send_error_to_client(reply_tx, &cv, &error)
                .await
                .is_ok()
        );

        let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel(1);
        let _ = controls.send_error_to_client(reply_tx, &cv, &error).await;
        assert!(reply_rx.recv().await.unwrap().error.is_some());
    }

    fn test_controls_with_deltas() -> (
        SharedControls,
        tokio::sync::broadcast::Receiver<SignalKDelta>,
    ) {
        let (sk_tx, sk_rx) = tokio::sync::broadcast::channel(16);
        let controls = SharedControls::new(
            "test".to_string(),
            sk_tx,
            &Cli::parse_from(["mayara-server"]),
            HashMap::new(),
        );
        (controls, sk_rx)
    }

    /// The `notifications.*` (path, state) pairs in `delta`, as a Signal K
    /// client sees them.
    fn notification_states(delta: &SignalKDelta) -> Vec<(String, String)> {
        let json = serde_json::to_value(delta).unwrap();
        let mut states = Vec::new();
        for update in json["updates"].as_array().into_iter().flatten() {
            for value in update["values"].as_array().into_iter().flatten() {
                states.push((
                    value["path"].as_str().unwrap().to_string(),
                    value["value"]["state"].as_str().unwrap().to_string(),
                ));
            }
        }
        states
    }

    fn pair(path: &str, state: &str) -> (String, String) {
        (path.to_string(), state.to_string())
    }

    /// An error was announced once, when it appeared, so a client that
    /// connected later never saw it (#1006).
    #[test]
    fn a_client_that_connects_later_is_told_of_the_errors_that_stand() {
        let (controls, _sk_rx) = test_controls_with_deltas();
        controls.send_radar_error_notification(0x12, Some("Zero bearing fault"), true);
        controls.send_radar_error_notification(0x34, None, true);
        controls.send_radar_error_notification(0x56, None, true);
        controls.send_radar_error_notification(0x34, None, false);

        let mut delta = SignalKDelta::new();
        controls.add_active_error_notifications(&mut delta);

        assert_eq!(
            notification_states(&delta),
            vec![
                pair("notifications.radar.test.error.0x12", "alarm"),
                pair("notifications.radar.test.error.0x56", "alarm"),
            ]
        );
        let json = serde_json::to_string(&delta).unwrap();
        assert!(json.contains("Radar error: Zero bearing fault"), "{json}");
    }

    #[test]
    fn a_client_is_told_nothing_when_no_error_stands() {
        let (controls, _sk_rx) = test_controls_with_deltas();

        let mut delta = SignalKDelta::new();
        controls.add_active_error_notifications(&mut delta);

        assert!(notification_states(&delta).is_empty());
    }

    /// The alarm of a radar that was forgotten while it reported an error
    /// used to stay raised: nothing was left to clear it (#1006).
    #[test]
    fn only_the_alarm_of_a_radar_error_is_a_radar_error_path() {
        assert!(is_radar_error_path(&radar_error_path("nav1034A", 0x12)));
        assert!(!is_radar_error_path(
            "notifications.radar.nav1034A.guardZone.1"
        ));
        assert!(!is_radar_error_path("notifications.radar.nav1034A.error"));
        assert!(!is_radar_error_path("radars.nav1034A.error.0x12"));
    }

    #[test]
    fn retiring_lowers_every_alarm_that_stands() {
        let (controls, mut sk_rx) = test_controls_with_deltas();
        controls.send_radar_error_notification(0x12, None, true);
        controls.send_radar_error_notification(0x56, None, true);
        while sk_rx.try_recv().is_ok() {}

        controls.retire_radar_error_notifications();

        let mut cleared = Vec::new();
        while let Ok(delta) = sk_rx.try_recv() {
            cleared.extend(notification_states(&delta));
        }
        assert_eq!(
            cleared,
            vec![
                pair("notifications.radar.test.error.0x12", "normal"),
                pair("notifications.radar.test.error.0x56", "normal"),
            ]
        );
        let mut delta = SignalKDelta::new();
        controls.add_active_error_notifications(&mut delta);
        assert!(notification_states(&delta).is_empty());
    }

    /// The receiver of a forgotten radar may still be handling a report.
    /// An error from it would raise an alarm that nothing clears.
    #[test]
    fn a_retired_radar_raises_no_alarm() {
        let (controls, mut sk_rx) = test_controls_with_deltas();
        controls.retire_radar_error_notifications();

        controls.send_radar_error_notification(0x12, None, true);

        assert!(sk_rx.try_recv().is_err());
        let mut delta = SignalKDelta::new();
        controls.add_active_error_notifications(&mut delta);
        assert!(notification_states(&delta).is_empty());
    }

    /// A client asking for a range the radar does not offer gets the
    /// nearest one it does. Nearly every control is forwarded to the radar
    /// rather than stored, so what matters is the value that leaves for
    /// the radar — the local control only changes when the radar reports
    /// back.
    #[test]
    fn a_client_request_for_an_unlisted_range_is_snapped() {
        let controls = test_controls();
        for v in [7408, 11112, 14816] {
            controls.add_valid_value(&ControlId::Range, v);
        }
        let mut sent = controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(8);

        // 9888 m: between 4 nm and 6 nm, and in no table.
        let cv = ControlValue::new(ControlId::Range, 9888.into());
        controls.process_client_request(cv, reply_tx).unwrap();

        let forwarded = sent.try_recv().expect("a request reaches the radar");
        let value = forwarded
            .control_value
            .value
            .and_then(|v| v.as_f64())
            .expect("with a value");
        assert_eq!(
            value, 11112.,
            "the radar is asked for the nearest settable range, not 9888"
        );
    }

    /// A radar set to kilometres, with ranges in both units.
    fn metric_controls_with_both_units() -> SharedControls {
        let mut controls = test_controls();
        controls.add(new_list(ControlId::RangeUnits, &["Nautical", "Metric"]));
        controls
            .set_value(&ControlId::RangeUnits, RANGE_UNITS_METRIC.into())
            .unwrap();
        let ranges = [463, 500, 926, 1000, 1389, 1500];
        controls.set_valid_ranges(&Ranges::new(
            ranges.iter().map(|&m| Range::new(m, 0)).collect(),
        ));
        controls
    }

    fn range_sent(controls: &SharedControls, plotter: bool, meters: i32) -> f64 {
        let mut sent = controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(8);
        let cv = ControlValue::new(ControlId::Range, meters.into());
        if plotter {
            controls.process_plotter_request(cv, reply_tx).unwrap();
        } else {
            controls.process_client_request(cv, reply_tx).unwrap();
        }
        let forwarded = sent.try_recv().expect("a request reaches the radar");
        forwarded.control_value.value.unwrap().as_f64().unwrap()
    }

    /// A plotter that steps in nautical miles gets those from a radar set
    /// to kilometres; held to 500 m its next step in would be 1/4 nm again.
    #[test]
    fn a_plotter_gets_the_range_it_asks_for_in_either_units() {
        let controls = metric_controls_with_both_units();

        assert_eq!(range_sent(&controls, true, 463), 463.);
        assert_eq!(range_sent(&controls, true, 1389), 1389.);
        assert_eq!(range_sent(&controls, true, 1000), 1000.);
        assert_eq!(range_sent(&controls, true, 1420), 1389.);
    }

    /// Mayara's own clients choose from the radar's list in its units.
    #[test]
    fn a_client_stays_within_the_radars_own_units() {
        let controls = metric_controls_with_both_units();

        assert_eq!(range_sent(&controls, false, 463), 500.);
    }

    /// A radar without a choice of units has one list for everybody.
    #[test]
    fn a_plotter_gets_the_nearest_range_of_a_radar_without_units() {
        let controls = test_controls();
        for v in [7408, 11112, 14816] {
            controls.add_valid_value(&ControlId::Range, v);
        }

        assert_eq!(range_sent(&controls, true, 9888), 11112.);
    }

    /// What a radar reports when its last revolution had no GPS position.
    const NO_POSITION: i32 = FIRST_UNAVAILABLE;
    const AVAILABLE: i32 = 0;
    const NO_MOTION: i32 = 1;

    fn controls_with_tracking(target_tracking: i32) -> SharedControls {
        let mut controls = test_controls();
        controls.add(new_list(ControlId::DopplerAutoTrack, &["Off", "On"]));
        controls
            .set_value(&ControlId::TargetTracking, target_tracking.into())
            .unwrap();
        controls
    }

    fn zone_request(id: ControlId, enabled: Option<bool>) -> ControlValue {
        ControlValue {
            end_value: Some(90.),
            start_distance: Some(0.),
            end_distance: Some(1000.),
            enabled,
            ..ControlValue::new(id, 0.into())
        }
    }

    fn request(controls: &SharedControls, cv: ControlValue) -> Result<(), RadarError> {
        let _sent = controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(8);
        controls.process_client_request(cv, reply_tx)
    }

    fn assert_refused(result: Result<(), RadarError>) {
        match result {
            Err(e @ RadarError::ControlError(ControlError::TrackingUnavailable(_))) => {
                assert_eq!(
                    e.to_string(),
                    "Target tracking unavailable: no GPS position"
                );
            }
            other => panic!("expected a refusal, got {:?}", other),
        }
    }

    #[test]
    fn target_tracking_is_offered_only_with_arpa() {
        let (sk_tx, _) = tokio::sync::broadcast::channel(16);
        let with = |targets: &str| {
            SharedControls::new(
                "test".to_string(),
                sk_tx.clone(),
                &Cli::parse_from(["mayara-server", "--targets", targets]),
                HashMap::new(),
            )
            .get(&ControlId::TargetTracking)
        };

        let control = with("arpa").expect("ARPA has a tracker");
        assert!(control.item().is_read_only());
        assert_eq!(control.value, None, "unknown until the first revolution");
        assert!(with("trails").is_none());
        assert!(with("none").is_none());
    }

    /// It is set every revolution; only a change may reach the clients.
    #[test]
    fn an_unchanged_target_tracking_is_not_rebroadcast() {
        let controls = controls_with_tracking(NO_POSITION);
        let mut client = controls.new_client_subscription();

        controls
            .set_value(&ControlId::TargetTracking, NO_POSITION.into())
            .unwrap();
        assert!(client.try_recv().is_err(), "the same value was sent again");

        controls
            .set_value(&ControlId::TargetTracking, AVAILABLE.into())
            .unwrap();
        assert!(client.try_recv().is_ok(), "a change reaches the clients");
    }

    #[test]
    fn target_tracking_cannot_be_set_by_a_client() {
        let controls = controls_with_tracking(NO_POSITION);
        let cv = ControlValue::new(ControlId::TargetTracking, AVAILABLE.into());
        assert!(matches!(
            request(&controls, cv),
            Err(RadarError::CannotSetControlId(ControlId::TargetTracking))
        ));
    }

    #[test]
    fn enabling_a_guard_zone_is_refused_without_tracking() {
        let controls = controls_with_tracking(NO_POSITION);
        for id in [ControlId::GuardZone1, ControlId::GuardZone2] {
            assert_refused(request(&controls, zone_request(id, Some(true))));
            assert_eq!(
                controls.guard_zone(&id).map(|z| z.enabled),
                Some(false),
                "a refused zone stays off"
            );
        }
    }

    #[test]
    fn a_disabled_guard_zone_can_still_be_edited_without_tracking() {
        let controls = controls_with_tracking(NO_POSITION);
        request(&controls, zone_request(ControlId::GuardZone1, Some(false))).unwrap();
        request(&controls, zone_request(ControlId::GuardZone1, None)).unwrap();
        assert_eq!(
            controls
                .guard_zone(&ControlId::GuardZone1)
                .map(|z| z.enabled),
            Some(false)
        );
    }

    /// A zone switched on while tracking worked can still be switched off,
    /// and reshaped, once it no longer does.
    #[test]
    fn an_enabled_guard_zone_can_be_disabled_without_tracking() {
        let controls = controls_with_tracking(AVAILABLE);
        request(&controls, zone_request(ControlId::GuardZone1, Some(true))).unwrap();
        controls
            .set_value(&ControlId::TargetTracking, NO_POSITION.into())
            .unwrap();

        request(&controls, zone_request(ControlId::GuardZone1, Some(true))).unwrap();
        request(&controls, zone_request(ControlId::GuardZone1, Some(false))).unwrap();
        assert_eq!(
            controls
                .guard_zone(&ControlId::GuardZone1)
                .map(|z| z.enabled),
            Some(false)
        );
    }

    /// The check reads the zone as it is when it changes, not a copy taken
    /// earlier: a zone another client has just switched off is off.
    #[test]
    fn set_zone_checks_the_live_zone() {
        let controls = controls_with_tracking(NO_POSITION);
        let zone = |enabled| {
            controls
                .set_zone(&ControlId::GuardZone1, None, None, None, None, enabled)
                .map_err(RadarError::ControlError)
        };

        assert_refused(zone(Some(true)).map(|_| ()));
        assert_eq!(
            controls
                .guard_zone(&ControlId::GuardZone1)
                .map(|z| z.enabled),
            Some(false),
            "a refused zone stays off"
        );
        zone(Some(false)).unwrap();
    }

    /// An exclusion zone masks echoes by spoke and distance alone, so it
    /// needs no tracking input.
    #[test]
    fn an_exclusion_zone_is_enabled_without_tracking() {
        let mut controls = controls_with_tracking(NO_POSITION);
        controls.add(new_zone(ControlId::ExclusionZone1, -180., 180., 100000.));
        controls
            .set_zone(
                &ControlId::ExclusionZone1,
                None,
                None,
                None,
                None,
                Some(true),
            )
            .unwrap();
    }

    #[test]
    fn doppler_auto_track_cannot_be_turned_on_without_tracking() {
        let controls = controls_with_tracking(NO_POSITION);
        for on in [serde_json::json!(1), serde_json::json!("On")] {
            let cv = ControlValue::new(ControlId::DopplerAutoTrack, on);
            assert_refused(request(&controls, cv));
        }
        let off = ControlValue::new(ControlId::DopplerAutoTrack, 0.into());
        request(&controls, off).unwrap();
    }

    /// Missing motion costs CPA/TCPA only, and an unknown state refuses
    /// nothing: the radar may simply not have transmitted yet.
    #[test]
    fn tracking_actions_are_allowed_unless_tracking_is_unavailable() {
        let mut unknown = test_controls();
        unknown.add(new_list(ControlId::DopplerAutoTrack, &["Off", "On"]));
        for controls in [
            controls_with_tracking(AVAILABLE),
            controls_with_tracking(NO_MOTION),
            unknown,
        ] {
            assert_eq!(controls.tracking_unavailable(), None);
            request(&controls, zone_request(ControlId::GuardZone1, Some(true))).unwrap();
            let on = ControlValue::new(ControlId::DopplerAutoTrack, 1.into());
            request(&controls, on).unwrap();
        }
    }

    /// MARPA acquisition asks this directly, as it is no control.
    #[test]
    fn require_tracking_refuses_only_unavailable_tracking() {
        assert_refused(
            controls_with_tracking(NO_POSITION)
                .require_tracking()
                .map_err(RadarError::ControlError),
        );
        assert!(controls_with_tracking(NO_MOTION).require_tracking().is_ok());
        assert!(test_controls().require_tracking().is_ok());
    }

    #[test]
    fn tracking_unavailable_gives_the_reason() {
        let reason = |value: i32| controls_with_tracking(value).tracking_unavailable();
        assert_eq!(reason(2).as_deref(), Some("no GPS position"));
        assert_eq!(reason(3).as_deref(), Some("no true heading"));
        assert_eq!(
            reason(4).as_deref(),
            Some("no GPS position or true heading")
        );
    }

    /// The same path must still refuse an enum value the control does not
    /// offer. Power lists Standby and Transmit; a request for Fault has no
    /// nearest neighbour worth guessing, and guessing would start the
    /// radar.
    #[test]
    fn a_client_request_for_an_unlisted_enum_is_refused() {
        let controls = test_controls();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(8);

        let cv = ControlValue::new(ControlId::Power, 4.into());
        let result = controls.process_client_request(cv, reply_tx);

        assert!(
            matches!(
                result,
                Err(RadarError::ControlError(ControlError::Invalid(
                    ControlId::Power,
                    _
                )))
            ),
            "a Fault request must be refused, not rounded to Transmit: {:?}",
            result
        );
    }

    /// A list control refuses a fraction instead of truncating it to one of
    /// its options: 1.5 for Power would otherwise be Standby, and 0.5 for an
    /// Off/On control Off. A whole number written with a fraction part of
    /// zero is still that number.
    #[test]
    fn a_client_request_with_a_fraction_for_a_list_control_is_refused() {
        let mut controls = test_controls();
        controls.add(new_list(ControlId::DopplerAutoTrack, &["Off", "On"]));

        // A number sent as text is read as that number, so it is refused too.
        for (id, value) in [
            (ControlId::Power, serde_json::json!(1.5)),
            (ControlId::Power, serde_json::json!("1.5")),
            (ControlId::DopplerAutoTrack, serde_json::json!(0.5)),
        ] {
            let result = request(&controls, ControlValue::new(id, value.clone()));
            assert!(
                matches!(
                    result,
                    Err(RadarError::ControlError(ControlError::Invalid(refused, _))) if refused == id
                ),
                "{id} {value}: {result:?}"
            );
        }
        for value in [
            serde_json::json!(1.0),
            serde_json::json!("1.0"),
            serde_json::json!("On"),
        ] {
            assert!(
                request(
                    &controls,
                    ControlValue::new(ControlId::DopplerAutoTrack, value.clone())
                )
                .is_ok(),
                "{value}"
            );
        }
    }

    /// A unitless number that steps by one, such as gain, refuses a fraction
    /// as well rather than rounding it.
    #[test]
    fn a_client_request_with_a_fraction_for_a_whole_number_control_is_refused() {
        let mut controls = test_controls();
        controls.add(new_numeric(ControlId::Gain, 0., 100.));

        let result = request(&controls, ControlValue::new(ControlId::Gain, 50.5.into()));
        assert!(
            matches!(
                result,
                Err(RadarError::ControlError(ControlError::Invalid(
                    ControlId::Gain,
                    _
                )))
            ),
            "{result:?}"
        );
        assert!(request(&controls, ControlValue::new(ControlId::Gain, 50.into())).is_ok());
    }

    /// A list refuses a fraction whatever units the request names.
    #[test]
    fn a_fraction_for_a_list_control_is_refused_with_units() {
        let controls = test_controls();
        let cv = ControlValue {
            units: Some(Units::Meters),
            ..ControlValue::new(ControlId::Power, 1.5.into())
        };
        assert!(matches!(
            request(&controls, cv),
            Err(RadarError::ControlError(ControlError::Invalid(
                ControlId::Power,
                _
            )))
        ));
    }

    /// Garmin keeps its bearing alignment in radians, without units: a
    /// fraction there is an ordinary angle.
    #[test]
    fn a_client_request_with_a_fraction_for_an_angle_in_radians_is_accepted() {
        use std::f64::consts::PI;
        let mut controls = test_controls();
        controls.add(
            new_numeric(ControlId::BearingAlignment, -PI, PI).wire_scale_factor(180. / PI, false),
        );
        let result = request(
            &controls,
            ControlValue::new(ControlId::BearingAlignment, 0.5.into()),
        );
        assert!(result.is_ok(), "{result:?}");
    }

    /// A range still takes a fraction, and is snapped to the nearest one the
    /// radar offers.
    #[test]
    fn a_client_request_with_a_fraction_for_a_range_is_accepted() {
        let controls = test_controls();
        controls.add_valid_value(&ControlId::Range, 1852);
        assert!(
            request(
                &controls,
                ControlValue::new(ControlId::Range, 1851.5.into())
            )
            .is_ok()
        );
    }

    /// Navico radars driving their range from a chart overlay sweep
    /// whatever suits the chart: 9888 m sits between the 4 nm and 6 nm
    /// entries and is in no table at all. Observed on a HALO24 — 2700,
    /// 4517, 6543, 9888, 12645 m and more, none of them settable.
    #[test]
    fn a_numeric_control_snaps_a_reported_value_to_the_nearest_settable_one() {
        let (_, mut range) = new_numeric(ControlId::Range, 57., 88896.).take();
        range.set_valid_values(vec![7408, 11112, 14816]);

        range.set(9888., None, None, None).unwrap();
        assert_eq!(range.value, Some(11112.), "9888 is nearest 11112");

        range.set(8000., None, None, None).unwrap();
        assert_eq!(range.value, Some(7408.), "8000 is nearest 7408");

        range.set(14816., None, None, None).unwrap();
        assert_eq!(range.value, Some(14816.), "a settable value is untouched");
    }

    /// A range the radar reports just outside the steps of the units mayara
    /// shows is on the nearest of them: a Navico 4G on 50 m, shown in
    /// nautical miles, is on 1/32 nm, not refused as below it (#773).
    #[test]
    fn a_reported_range_beyond_the_listed_steps_is_snapped_not_refused() {
        let mut controls = test_controls();
        controls.add(new_list(
            ControlId::RangeUnits,
            &["Nautical", "Metric", "Mixed"],
        ));
        let mut ranges = Ranges::from_range(50, 1852);
        ranges.nautical.retain(|r| r.distance() > 50);
        controls.set_valid_ranges(&ranges);
        controls
            .set_value(&ControlId::RangeUnits, Value::from(RANGE_UNITS_NAUTICAL))
            .unwrap();
        let range = |controls: &SharedControls| controls.get(&ControlId::Range).unwrap();
        assert_eq!(range(&controls).item.min_value, Some(57.));

        controls
            .set_value(&ControlId::Range, Value::from(50))
            .unwrap();

        assert_eq!(range(&controls).value, Some(57.));
    }

    /// Ties go to the lower value so the result does not depend on the
    /// order the radar happened to report its ranges in.
    #[test]
    fn snapping_breaks_ties_towards_the_lower_value() {
        let (_, mut range) = new_numeric(ControlId::Range, 0., 100000.).take();
        range.set_valid_values(vec![1000, 2000]);

        range.set(1500., None, None, None).unwrap();
        assert_eq!(range.value, Some(1000.));
    }

    /// An Enum's valid values are distinct options, where "nearest" means
    /// nothing. Power offers [1, 2] — Standby and Transmit — so rounding a
    /// stray Fault (4) to the closest entry would start the radar.
    #[test]
    fn an_enum_control_is_never_snapped() {
        let (_, mut power) = new_list(
            ControlId::Power,
            &["Off", "Standby", "Transmit", "Preparing", "Fault"],
        )
        .take();
        power.set_valid_values(vec![1, 2]);

        power.set(4., None, None, None).unwrap();
        assert_eq!(
            power.value,
            Some(4.),
            "a Fault report must stay a Fault, not become Transmit"
        );
    }

    /// A numeric control must start with no value at all. Seeding it with the
    /// minimum made "never reported" indistinguishable from "the radar says
    /// zero": a Furuno dual-range B channel published range 0, timestamped, on
    /// a channel that had never been activated. Clients then either drew that
    /// as a real range or, once a snap-to-nearest pass runs over reported
    /// values, rounded it up to the shortest settable range.
    #[test]
    fn numeric_controls_start_without_a_value() {
        let (_, range) = new_numeric(ControlId::Range, 0., 100_000.).take();
        assert_eq!(range.value, None, "range must not report a phantom 0");
        assert_eq!(
            range.timestamp, None,
            "and no timestamp — a stamped value is what made it look observed"
        );
        assert_eq!(
            range.item.min_value,
            Some(0.),
            "the minimum is still a bound"
        );

        let (_, gain) = new_auto(ControlId::Gain, 0., 100., HAS_AUTO_NOT_ADJUSTABLE).take();
        assert_eq!(gain.value, None, "auto-capable numerics too");
        assert_eq!(gain.timestamp, None);
        assert_eq!(gain.item.min_value, Some(0.), "its bound survives too");

        // Enum controls still seed 0 and are deliberately left alone here: for
        // an enum, 0 is usually a real option (the first list entry), so
        // dropping it is a separate judgement per control rather than the
        // clear-cut "a bound is not a reading" this change makes.
        let (_, mode) = new_list(ControlId::Mode, &["Harbor", "Offshore"]).take();
        assert_eq!(mode.value, Some(0.));
    }

    /// A guard zone dragged by its start angle arrives as that one field.
    /// The other three numbers and the enabled flag must survive, or the
    /// zone collapses to 0-0 and can never trigger.
    #[test]
    fn partial_zone_update_keeps_unsupplied_fields() {
        let (_, mut zone) = new_zone(
            ControlId::GuardZone1,
            -std::f64::consts::PI,
            std::f64::consts::PI,
            100_000.,
        )
        .take();

        zone.set_zone(Some(0.2), Some(1.9), Some(500.), Some(900.), Some(true))
            .unwrap();
        // The drag: start angle alone.
        zone.set_zone(Some(-0.96), None, None, None, None).unwrap();

        assert_eq!(zone.value, Some(-0.96));
        assert_eq!(zone.end_value, Some(1.9));
        assert_eq!(zone.start_distance, Some(500.));
        assert_eq!(zone.end_distance, Some(900.));
        assert_eq!(zone.enabled, Some(true));
    }

    /// Retained fields are already stored in SI, so they must not be run
    /// through the wire conversion a second time — that would inflate a
    /// kept angle by the degrees-to-radians factor on every partial update.
    #[test]
    fn partial_zone_update_does_not_reconvert_retained_angles() {
        let (_, mut zone) = new_zone(ControlId::GuardZone1, -180., 180., 100_000.)
            .wire_units(Units::Degrees)
            .take();

        // Supplied in wire units (degrees), stored as radians.
        zone.set_zone(Some(0.), Some(90.), Some(500.), Some(900.), Some(true))
            .unwrap();
        let kept_end = zone.end_value;
        assert_eq!(kept_end, Some(std::f64::consts::FRAC_PI_2));

        zone.set_zone(Some(-58.), None, None, None, None).unwrap();

        assert_eq!(zone.end_value, kept_end, "retained angle was reconverted");
        assert_eq!(zone.value, Some((-58f64).to_radians()));
    }

    /// A supplied field always wins over the stored one, including a
    /// deliberate zero — otherwise a zone could never be shrunk to nothing.
    #[test]
    fn partial_zone_update_does_not_override_supplied_fields() {
        let (_, mut zone) = new_zone(
            ControlId::GuardZone1,
            -std::f64::consts::PI,
            std::f64::consts::PI,
            100_000.,
        )
        .take();
        zone.set_zone(Some(0.2), Some(1.9), Some(500.), Some(900.), Some(true))
            .unwrap();

        zone.set_zone(None, None, Some(0.), None, Some(false))
            .unwrap();

        assert_eq!(zone.start_distance, Some(0.));
        assert_eq!(zone.enabled, Some(false));
        assert_eq!(zone.end_distance, Some(900.));
    }

    /// Same coupling for rectangular exclusion zones.
    #[test]
    fn partial_rect_update_keeps_unsupplied_corners() {
        let (_, mut rect) = new_rect(ControlId::ExclusionRect1, 100_000.).take();
        rect.set_rect(
            Some(10.),
            Some(20.),
            Some(30.),
            Some(40.),
            Some(50.),
            Some(true),
        )
        .unwrap();

        rect.set_rect(Some(11.), None, None, None, None, None)
            .unwrap();

        assert_eq!(rect.x1, Some(11.));
        assert_eq!(rect.y1, Some(20.));
        assert_eq!(rect.x2, Some(30.));
        assert_eq!(rect.y2, Some(40.));
        assert_eq!(rect.width, Some(50.));
        assert_eq!(rect.enabled, Some(true));
    }

    #[test]
    fn parse_path_canonical_form() {
        let mut rcv = rcv_with_path("radars.nav1034A.controls.gain");
        let radar_id = rcv.parse_path().unwrap().to_string();

        assert_eq!(radar_id, "nav1034A");
        assert_eq!(rcv.radar_id.as_deref(), Some("nav1034A"));
        assert_eq!(rcv.control_id, Some(ControlId::Gain));
    }

    #[test]
    fn parse_path_without_radars_prefix() {
        // Some clients omit the leading `radars.` segment.
        let mut rcv = rcv_with_path("nav1034A.controls.gain");
        let radar_id = rcv.parse_path().unwrap().to_string();

        assert_eq!(radar_id, "nav1034A");
        assert_eq!(rcv.radar_id.as_deref(), Some("nav1034A"));
        assert_eq!(rcv.control_id, Some(ControlId::Gain));
    }

    #[test]
    fn parse_path_unknown_control_returns_none() {
        let mut rcv = rcv_with_path("radars.nav1034A.controls.notARealControl");
        assert!(rcv.parse_path().is_none());
        assert!(rcv.control_id.is_none());
        // radar_id must NOT be populated on failure — the caller relies on the
        // return value, but defending the field too keeps callers honest.
        assert!(rcv.radar_id.is_none());
    }

    #[test]
    fn parse_path_missing_controls_separator_returns_none() {
        let mut rcv = rcv_with_path("radars.nav1034A.gain");
        assert!(rcv.parse_path().is_none());
        assert!(rcv.control_id.is_none());
        assert!(rcv.radar_id.is_none());
    }

    #[test]
    fn parse_path_radar_id_with_dots() {
        // Hypothetical multi-segment radar id — `rsplit_once` must split
        // on the right-most `.controls.` so the whole prefix is the radar.
        let mut rcv = rcv_with_path("radars.foo.bar.controls.gain");
        let radar_id = rcv.parse_path().unwrap().to_string();

        assert_eq!(radar_id, "foo.bar");
        assert_eq!(rcv.radar_id.as_deref(), Some("foo.bar"));
        assert_eq!(rcv.control_id, Some(ControlId::Gain));
    }

    #[test]
    fn normalize_value_label_resolves_to_map_key_not_iteration_index() {
        // Sparse i32 keys so the HashMap iteration index differs from the
        // key for every entry — that way any HashMap order picks a wrong
        // answer if `position` is used.
        let mut descriptions = HashMap::new();
        descriptions.insert(0, "Off".to_string());
        descriptions.insert(5, "Medium".to_string());
        descriptions.insert(10, "Fast".to_string());

        let (_id, control) = new_map(ControlId::Gain, descriptions).take();

        let result =
            SharedControls::normalize_value(&Value::String("Medium".to_string()), &control)
                .expect("normalize_value should succeed");
        assert_eq!(result, Value::Number(Number::from(5)));

        let result = SharedControls::normalize_value(&Value::String("Fast".to_string()), &control)
            .expect("normalize_value should succeed");
        assert_eq!(result, Value::Number(Number::from(10)));

        let result = SharedControls::normalize_value(&Value::String("Off".to_string()), &control)
            .expect("normalize_value should succeed");
        assert_eq!(result, Value::Number(Number::from(0)));
    }

    #[test]
    fn normalize_value_label_is_case_insensitive() {
        let mut descriptions = HashMap::new();
        descriptions.insert(0, "Off".to_string());
        descriptions.insert(7, "Medium".to_string());

        let (_id, control) = new_map(ControlId::Gain, descriptions).take();

        let result =
            SharedControls::normalize_value(&Value::String("medium".to_string()), &control)
                .expect("normalize_value should succeed");
        assert_eq!(result, Value::Number(Number::from(7)));
    }

    #[test]
    fn serialize_control_value() {
        // Check that the ControlValue serializes correctly
        let ct = ControlId::Gain;
        let cts = ct.to_string();
        assert_eq!(cts, "gain".to_string());
        println!("ControlId as string: {}", cts);
        match ControlId::parse_str(Cow::Owned(cts)) {
            Ok(c) => {
                assert_eq!(c, ct);
            }
            Err(e) => {
                panic!("Error {e}");
            }
        }

        // Check with optional fields and V3 ID
        let json = r#"{"id":"gain","value":"49","auto":true,"enabled":false}"#;

        match serde_json::from_str::<ControlValue>(json) {
            Ok(cv) => {
                assert_eq!(cv.id, ControlId::Gain);
                assert_eq!(cv.value, Some(Value::String("49".to_string())));
                assert_eq!(cv.auto, Some(true));
                assert_eq!(cv.enabled, Some(false));
            }
            Err(e) => {
                panic!("Error {e}");
            }
        }

        // Check without optional fields and with v1 ID
        let json = r#"{"id":"4","value":49}"#;

        match serde_json::from_str::<ControlValue>(json) {
            Ok(cv) => {
                assert_eq!(cv.id, ControlId::Gain);
                assert_eq!(
                    cv.value,
                    Some(Value::Number(Number::from_i128(49).unwrap()))
                );
                assert_eq!(cv.auto, None);
                assert_eq!(cv.enabled, None);
            }
            Err(e) => {
                panic!("Error {e}");
            }
        }

        // Check with illegal negative v1 ID
        let json = r#"{"id":"-1","value":"49"}"#;

        assert!(serde_json::from_str::<ControlValue>(json).is_err());
    }

    /// A control whose values start above zero can still have its auto state
    /// recorded. Garmin reports the transmit-channel mode on its own, with no
    /// channel beside it, and the channels are numbered from 1: offering a
    /// placeholder 0 has the whole update refused for being below the minimum,
    /// and the auto flag is discarded with it. Regression for #658.
    #[test]
    fn auto_state_is_recorded_for_a_control_whose_values_start_above_zero() {
        let controls = controls_with_auto_control();

        // How the mode used to be recorded: a placeholder value alongside the
        // flag. The value is refused, and the flag never lands.
        assert!(
            matches!(
                controls.set_value_auto(&ControlId::TransmitChannel, true, 0.),
                Err(ControlError::TooLow(..))
            ),
            "a channel of 0 is below the minimum of 1"
        );
        assert_eq!(
            controls.get(&ControlId::TransmitChannel).unwrap().auto,
            None,
            "the refused value took the auto flag with it"
        );

        // The mode on its own, which is all the radar reported.
        controls
            .set_auto_state(&ControlId::TransmitChannel, true)
            .unwrap();
        assert_eq!(
            controls.get(&ControlId::TransmitChannel).unwrap().auto,
            Some(true)
        );
    }

    /// A replay cannot send a command, but mayara's own target controls act
    /// on the recording. One a brand adds once the model is known, as Doppler
    /// Auto Track is, must stay settable like one made at discovery.
    #[test]
    fn a_target_control_added_on_a_replay_stays_settable() {
        let args = Cli::parse_from(["my_program", "--replay"]);
        let tx = tokio::sync::broadcast::Sender::new(10);
        let mut controls = SharedControls::new("ray1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_list(ControlId::DopplerAutoTrack, &["Off", "On"]));
        controls.add(new_list(ControlId::Doppler, &["Off", "On"]));

        assert!(
            !controls
                .get(&ControlId::DopplerAutoTrack)
                .unwrap()
                .item
                .is_read_only
        );
        assert!(controls.get(&ControlId::Doppler).unwrap().item.is_read_only);
    }

    /// A brand that applies a command control to the recording itself can
    /// let a replay's client set it; elsewhere the replay lock stays.
    #[test]
    fn a_replay_can_let_a_brand_handled_control_be_set() {
        let args = Cli::parse_from(["my_program", "--replay"]);
        let tx = tokio::sync::broadcast::Sender::new(10);
        let mut controls = SharedControls::new("fur1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_list(ControlId::Doppler, &["Off", "Target"]));
        controls.add(new_list(ControlId::BirdMode, &["Off", "Low"]));

        controls.settable_on_replay(&ControlId::Doppler);

        assert!(!controls.get(&ControlId::Doppler).unwrap().item.is_read_only);
        assert!(
            controls
                .get(&ControlId::BirdMode)
                .unwrap()
                .item
                .is_read_only
        );
    }

    /// A replay applies its replay-local controls to the recording, so they
    /// stay settable when the recorded radar's address is unreachable from
    /// here, while the other command controls still read as unreachable.
    #[test]
    fn a_replay_local_control_ignores_reachability() {
        let args = Cli::parse_from(["my_program", "--replay"]);
        let tx = tokio::sync::broadcast::Sender::new(10);
        let mut controls = SharedControls::new("fur1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_list(ControlId::Doppler, &["Off", "Target"]));
        controls.settable_on_replay(&ControlId::Doppler);

        assert!(controls.set_command_reachable(false, "on another subnet"));

        let all = controls.get_controls();
        let read_only = |id: &ControlId| all.get(id).map(|c| c.item().is_read_only);
        assert_eq!(read_only(&ControlId::Doppler), Some(false));
        assert_eq!(read_only(&ControlId::Range), Some(true));
    }

    fn controls_with_image_resolution(args: &[&str]) -> SharedControls {
        let args = Cli::parse_from(args);
        let tx = tokio::sync::broadcast::Sender::new(10);
        let mut controls = SharedControls::new("ray1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_list(ControlId::ImageResolution, &["Native", "Fine"]).applied_by_mayara());
        controls
    }

    /// A control mayara applies itself is set here, and the radar never
    /// hears of it.
    #[test]
    fn a_control_mayara_applies_is_kept_from_the_radar() {
        let controls = controls_with_image_resolution(&["mayara-server"]);
        let mut sent = controls.control_update_subscribe();
        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(8);

        let cv = ControlValue::new(ControlId::ImageResolution, 1.into());
        controls.process_client_request(cv, reply_tx).unwrap();

        assert!(sent.try_recv().is_err(), "nothing went to the radar");
        let value = controls.get(&ControlId::ImageResolution).unwrap().value;
        assert_eq!(value, Some(1.));
    }

    /// Neither a replay nor an unreachable radar stops what mayara does
    /// itself.
    #[test]
    fn a_control_mayara_applies_stays_settable() {
        for args in [&["mayara-server"][..], &["mayara-server", "--replay"]] {
            let controls = controls_with_image_resolution(args);
            controls.set_command_reachable(false, "on another subnet");

            let all = controls.get_controls();
            let image_resolution = all.get(&ControlId::ImageResolution).unwrap();
            assert!(!image_resolution.item().is_read_only, "{args:?}");
        }
    }

    /// Outside a replay the radar decides, so nothing is unlocked.
    #[test]
    fn settable_on_replay_leaves_a_live_radar_alone() {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(10);
        let mut controls = SharedControls::new("fur1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_list(ControlId::Doppler, &["Off", "Target"]).read_only(true));

        controls.settable_on_replay(&ControlId::Doppler);

        assert!(controls.get(&ControlId::Doppler).unwrap().item.is_read_only);
    }

    fn controls_with_auto_control() -> SharedControls {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(10);
        let mut controls = SharedControls::new("gar1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_auto(
            ControlId::TransmitChannel,
            1.,
            4.,
            AutomaticValue {
                has_auto: true,
                has_auto_adjustable: false,
                auto_adjust_min_value: None,
                auto_adjust_max_value: None,
            },
        ));
        controls
    }

    /// A radar that reports a control's auto state in one message and its value
    /// in the next must not have the second wipe the first. `None` on the auto
    /// parameter means "this message did not carry it", and a Fantom Pro sends
    /// exactly that pair: the transmit channel mode, then the channel.
    /// Regression for #661.
    #[test]
    fn a_value_only_report_keeps_the_auto_flag() {
        let controls = controls_with_auto_control();
        controls
            .set_auto_state(&ControlId::TransmitChannel, true)
            .unwrap();

        controls.set(&ControlId::TransmitChannel, 2., None).unwrap();

        let control = controls.get(&ControlId::TransmitChannel).unwrap();
        assert_eq!(control.auto, Some(true), "the flag survived the value");
        assert_eq!(control.value, Some(2.), "and the value landed");
    }

    /// Clearing the flag is what `Some(false)` is for, and it still works.
    #[test]
    fn a_manual_report_clears_the_auto_flag() {
        let controls = controls_with_auto_control();
        controls
            .set_auto_state(&ControlId::TransmitChannel, true)
            .unwrap();

        controls
            .set(&ControlId::TransmitChannel, 2., Some(false))
            .unwrap();

        assert_eq!(
            controls.get(&ControlId::TransmitChannel).unwrap().auto,
            Some(false)
        );
    }

    /// Leaving a field alone must not make every value-only report look like a
    /// change: a repeat of what the radar already said is still not news.
    #[test]
    fn a_repeated_value_only_report_is_not_broadcast() {
        let controls = controls_with_auto_control();
        controls
            .set_auto_state(&ControlId::TransmitChannel, true)
            .unwrap();
        controls.set(&ControlId::TransmitChannel, 2., None).unwrap();

        let mut client = controls.new_client_subscription();
        assert!(
            controls
                .set(&ControlId::TransmitChannel, 2., None)
                .unwrap()
                .is_none(),
            "nothing changed, so there is nothing to say"
        );
        assert!(
            client.try_recv().is_err(),
            "a repeat of what the radar already reported reached the clients"
        );
    }

    /// `auto_value` is carried on the same reports and follows the same rule.
    /// It is read back rather than asserted against a literal, because the
    /// value goes through the control's scaling on the way in.
    #[test]
    fn a_value_only_report_keeps_the_auto_value() {
        let controls = controls_with_auto_control();
        controls
            .set_auto_state(&ControlId::TransmitChannel, true)
            .unwrap();
        controls
            .set_value_with_many_auto(&ControlId::TransmitChannel, 2., 3.)
            .unwrap();

        let stored = controls
            .get(&ControlId::TransmitChannel)
            .unwrap()
            .auto_value;
        assert!(stored.is_some(), "the radar reported an auto value");

        let mut client = controls.new_client_subscription();
        assert!(
            controls
                .set(&ControlId::TransmitChannel, 2., None)
                .unwrap()
                .is_none(),
            "a report carrying neither auto nor auto value changes nothing"
        );

        assert_eq!(
            controls
                .get(&ControlId::TransmitChannel)
                .unwrap()
                .auto_value,
            stored,
            "the auto value survived a report that said nothing about it"
        );
        assert!(
            client.try_recv().is_err(),
            "and nothing was broadcast, because nothing changed"
        );
    }

    /// `enabled` is carried the same way and follows the same rule: a report
    /// that says nothing about it leaves it standing.
    #[test]
    fn a_value_only_report_keeps_the_enabled_flag() {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(10);
        let mut controls = SharedControls::new("nav1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_numeric(ControlId::NoTransmitSector1, -180., 180.).has_enabled());

        controls
            .set_value_auto_enabled(&ControlId::NoTransmitSector1, 10., None, Some(true))
            .unwrap();
        assert_eq!(
            controls.get(&ControlId::NoTransmitSector1).unwrap().enabled,
            Some(true)
        );

        controls
            .set(&ControlId::NoTransmitSector1, 20., None)
            .unwrap();

        let control = controls.get(&ControlId::NoTransmitSector1).unwrap();
        assert_eq!(control.enabled, Some(true), "the sector is still enabled");
        assert_eq!(control.value, Some(20.));
    }

    /// A radar reporting only that a control switched to (or out of) auto is
    /// news the clients rendering from the delta stream have no other way to
    /// learn: no value came with it, and nothing guarantees a later
    /// value-bearing report for that control. Regression for #600, where
    /// HALO's Sea auto flag changed on the radar and every subscriber kept
    /// showing the old state indefinitely.
    #[test]
    fn an_auto_only_change_reaches_the_clients() {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let mut controls = SharedControls::new("nav1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_auto(
            ControlId::Sea,
            0.,
            100.,
            AutomaticValue {
                has_auto: true,
                has_auto_adjustable: false,
                auto_adjust_min_value: None,
                auto_adjust_max_value: None,
            },
        ));
        let mut client = controls.new_client_subscription();

        controls.set_auto_state(&ControlId::Sea, true).unwrap();

        let sent = client
            .try_recv()
            .expect("an auto change has to be broadcast");
        assert_eq!(sent.id, ControlId::Sea);
        assert_eq!(sent.auto, Some(true));
    }

    /// The radar repeats its state in every report; only a change is news.
    #[test]
    fn an_unchanged_auto_state_is_not_rebroadcast() {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let mut controls = SharedControls::new("nav1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_auto(
            ControlId::Sea,
            0.,
            100.,
            AutomaticValue {
                has_auto: true,
                has_auto_adjustable: false,
                auto_adjust_min_value: None,
                auto_adjust_max_value: None,
            },
        ));
        let mut client = controls.new_client_subscription();

        controls.set_auto_state(&ControlId::Sea, true).unwrap();
        client.try_recv().expect("the change itself is broadcast");

        controls.set_auto_state(&ControlId::Sea, true).unwrap();
        assert!(
            client.try_recv().is_err(),
            "the same auto state repeated must not be sent again"
        );
    }

    /// Having broadcast the auto change, the pending refresh is spent: a later
    /// value-bearing set must not send the same news a second time.
    #[test]
    fn a_broadcast_auto_change_does_not_also_flush_later() {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let mut controls = SharedControls::new("nav1234".to_string(), tx, &args, HashMap::new());
        controls.add(new_auto(
            ControlId::Sea,
            0.,
            100.,
            AutomaticValue {
                has_auto: true,
                has_auto_adjustable: false,
                auto_adjust_min_value: None,
                auto_adjust_max_value: None,
            },
        ));

        controls.set_auto_state(&ControlId::Sea, true).unwrap();
        assert!(
            !controls.get(&ControlId::Sea).unwrap().needs_refresh,
            "the refresh was flushed by the broadcast"
        );
    }

    #[test]
    fn control_range_values() {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let controls = SharedControls::new("nav1234".to_string(), tx, &args, HashMap::new());

        assert!(controls.set(&ControlId::TargetTrails, 0., None).is_ok());
        assert_eq!(
            controls.set(&ControlId::TargetTrails, 6., None).unwrap(),
            Some(())
        );
        assert!(controls.set(&ControlId::TargetTrails, 7., None).is_err());
        assert!(controls.set(&ControlId::TargetTrails, -1., None).is_err());
        assert!(controls.set(&ControlId::TargetTrails, 0.3, None).is_ok());

        assert!(
            controls
                .set_value(&ControlId::TargetTrails, Value::String("3".to_string()))
                .is_ok()
        );
        assert_eq!(
            controls.get(&ControlId::TargetTrails).unwrap().value,
            Some(3.)
        );
    }

    /// Statute miles and kiloyards are Furuno's alone: Navico and the
    /// emulator keep nautical, metric and mixed, at the values saved
    /// settings hold them by.
    #[test]
    fn only_furuno_ranges_in_statute_miles_and_kiloyards() {
        let args = Cli::parse_from(["my_program"]);
        let others = crate::brand::navico::controls_for_every_model(&args)
            .into_iter()
            .chain(crate::brand::emulator::controls_for_every_model(&args));

        for controls in others {
            let item = controls.get(&ControlId::RangeUnits).unwrap().item;
            let descriptions = item.descriptions.unwrap();
            let mut values: Vec<_> = descriptions.iter().collect();
            values.sort();

            assert_eq!(
                values,
                [
                    (&0, &"Nautical".to_string()),
                    (&1, &"Metric".to_string()),
                    (&2, &"Mixed".to_string())
                ]
            );
            assert_eq!(item.max_value, Some(2.));
        }
    }

    #[test]
    fn add_valid_value_widens_power_and_is_idempotent() {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let controls = SharedControls::new("nav1234".to_string(), tx, &args, HashMap::new());

        // Power defaults to Standby(1)/Transmit(2); process_client_request
        // rejects anything outside valid_values, so Off(0) is not accepted.
        assert_eq!(
            controls.get(&ControlId::Power).unwrap().item.valid_values,
            Some(vec![1, 2])
        );

        controls.add_valid_value(&ControlId::Power, 0);
        assert_eq!(
            controls.get(&ControlId::Power).unwrap().item.valid_values,
            Some(vec![0, 1, 2]),
            "Off must be added and the list kept sorted"
        );

        // Adding again is a no-op.
        controls.add_valid_value(&ControlId::Power, 0);
        assert_eq!(
            controls.get(&ControlId::Power).unwrap().item.valid_values,
            Some(vec![0, 1, 2])
        );
    }

    /// The GUI builds a request from slider positions, which are strings. A
    /// control adjustment used to be refused outright over the quotes, so the
    /// whole request failed and the radar was never told anything.
    #[test]
    fn control_request_accepts_numbers_written_as_strings() {
        let quoted: BareControlValue =
            serde_json::from_str(r#"{"auto": true, "autoValue": "-26"}"#).unwrap();
        let bare: BareControlValue =
            serde_json::from_str(r#"{"auto": true, "autoValue": -26}"#).unwrap();

        assert_eq!(quoted.auto_value, Some(-26.));
        assert_eq!(quoted.auto_value, bare.auto_value);
        assert_eq!(quoted.auto, Some(true));
    }

    /// Guard zone geometry arrives from the same kind of form input, and is
    /// spread over several numeric fields that each have to give.
    #[test]
    fn control_request_accepts_string_geometry() {
        let zone: BareControlValue = serde_json::from_str(
            r#"{"value": "0.5", "endValue": "1.5", "startDistance": "100", "endDistance": "500"}"#,
        )
        .unwrap();

        assert_eq!(zone.end_value, Some(1.5));
        assert_eq!(zone.start_distance, Some(100.));
        assert_eq!(zone.end_distance, Some(500.));
        // `value` takes any JSON and is converted where it is read, so it is
        // left exactly as sent.
        assert_eq!(zone.value, Some(serde_json::json!("0.5")));
    }

    // ----- AutoStandby (issue #633) -----

    fn controls_with_auto_standby() -> SharedControls {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let mut controls = HashMap::new();
        new_auto_standby().build(&mut controls);
        SharedControls::new("nav1234".to_string(), tx, &args, controls)
    }

    #[test]
    fn auto_standby_defaults_to_one_minute() {
        let controls = controls_with_auto_standby();
        assert_eq!(controls.auto_standby_index(), Some(1));
        assert_eq!(controls.auto_standby(), Some(Duration::from_secs(60)));
    }

    #[test]
    fn auto_standby_maps_index_to_period() {
        let controls = controls_with_auto_standby();
        controls.set_auto_standby(0);
        assert_eq!(controls.auto_standby(), None, "index 0 is Off");
        controls.set_auto_standby(4);
        assert_eq!(controls.auto_standby(), Some(Duration::from_secs(30 * 60)));
        assert!(controls.set(&ControlId::AutoStandby, 5., None).is_err());
    }

    #[test]
    fn auto_standby_is_absent_on_a_brand_that_does_not_offer_it() {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let controls = SharedControls::new("kod1234".to_string(), tx, &args, HashMap::new());
        controls.set_auto_standby(0);
        assert_eq!(controls.auto_standby_index(), None);
        assert_eq!(controls.auto_standby(), None);
    }

    /// An RD radar advertises its own raw range for each level in its fixed
    /// report. The values below are from an E120-attached RD capture
    /// (`research/raymarine/captures/E120_classic`): gain 42..222, sea
    /// 119..190, with the status report showing gain 132 and sea 141.
    fn controls_with_rd_levels() -> SharedControls {
        let args = Cli::parse_from(["my_program"]);
        let tx = tokio::sync::broadcast::Sender::new(10);
        let mut controls = SharedControls::new("ray1234".to_string(), tx, &args, HashMap::new());
        let auto = || AutomaticValue {
            has_auto: true,
            has_auto_adjustable: false,
            auto_adjust_min_value: None,
            auto_adjust_max_value: None,
        };
        controls.add(new_auto(ControlId::Gain, 0., 100., auto()));
        controls.add(new_auto(ControlId::Sea, 0., 100., auto()).wire_scale_factor(255., false));
        controls
            .map_wire_range(&ControlId::Gain, 42., 222.)
            .unwrap();
        controls
            .map_wire_range(&ControlId::Sea, 119., 190.)
            .unwrap();
        controls
    }

    /// The advertised range maps onto 0..100, as radar_pi maps it, not onto
    /// 0..1. Regression for #729, where every level showed as 0 or 1.
    #[test]
    fn wire_range_maps_onto_the_control_range() {
        let controls = controls_with_rd_levels();

        controls
            .set_value_auto(&ControlId::Gain, false, 132.)
            .unwrap();
        assert_eq!(controls.get(&ControlId::Gain).unwrap().value, Some(50.));

        // The range replaces the generic 0..255 scale the control started with.
        controls
            .set_value_auto(&ControlId::Sea, false, 141.)
            .unwrap();
        assert_eq!(controls.get(&ControlId::Sea).unwrap().value, Some(31.));
    }

    /// A raw value below the advertised minimum used to be refused, and the
    /// auto flag beside it with it, so the GUI never showed what the radar was
    /// doing. Regression for #729.
    #[test]
    fn wire_value_outside_the_range_is_pinned_to_its_end() {
        let controls = controls_with_rd_levels();

        controls.set_value_auto(&ControlId::Gain, true, 0.).unwrap();
        let gain = controls.get(&ControlId::Gain).unwrap();
        assert_eq!(gain.value, Some(0.));
        assert_eq!(gain.auto, Some(true));

        controls
            .set_value_auto(&ControlId::Gain, false, 255.)
            .unwrap();
        assert_eq!(controls.get(&ControlId::Gain).unwrap().value, Some(100.));
    }

    #[test]
    fn wire_value_is_the_inverse_of_the_range_mapping() {
        let controls = controls_with_rd_levels();

        assert_eq!(controls.wire_value(&ControlId::Gain, 0.), Some(42.));
        assert_eq!(controls.wire_value(&ControlId::Gain, 50.), Some(132.));
        assert_eq!(controls.wire_value(&ControlId::Gain, 100.), Some(222.));
    }

    #[test]
    fn control_without_a_wire_range_has_no_wire_value() {
        let controls = controls_with_auto_control();

        assert_eq!(controls.wire_value(&ControlId::TransmitChannel, 2.), None);
    }

    /// An empty range cannot be mapped, so the control keeps the mapping it
    /// already has.
    #[test]
    fn empty_wire_range_is_ignored() {
        let controls = controls_with_rd_levels();
        controls.map_wire_range(&ControlId::Sea, 0., 0.).unwrap();

        assert_eq!(controls.wire_value(&ControlId::Sea, 50.), Some(154.5));
    }
}
