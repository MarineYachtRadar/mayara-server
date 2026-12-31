use anyhow::{Error, bail};
use deku::DekuRead;
use num_traits::FromPrimitive;
use std::cmp::min;
use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_graceful_shutdown::SubsystemHandle;

use super::Model;
use super::capabilities::NavicoCapabilities;
use super::command::Command;
use super::protocol::{
    SEA_AUTO_HARBOR, STATE_CONFIG, STATE_FEATURES, STATE_INSTALLATION, STATE_MODE,
    STATE_PROPERTIES, STATE_SETUP, STATE_SETUP_EXTENDED, VALID_SPOKE_STATUSES,
    opposite_bearing_alignment,
};
use super::{
    DYNAMIC_ALLOWED_CONTROLS, SPOKE_DATA_LENGTH, SPOKE_PIXEL_LEN, SPOKES_PER_FRAME, SPOKES_RAW,
};

use crate::Cli;
use crate::brand::navico::info::{HaloHeadingPacket, HaloNavigationPacket, Information};
use crate::brand::navico::{HALO_HEADING_INFO_ADDRESS, HaloMode};
use crate::network;
use crate::radar::MS_TO_KN;
use crate::radar::settings::{ControlError, ControlId, SharedControls, WARMUP_TIME_MAX};
use crate::radar::spoke::GenericSpoke;
use crate::radar::{
    BYTE_LOOKUP_LENGTH, CommonRadar, DopplerMode, Legend, Power, RadarError, RadarInfo,
    SharedRadars, SpokeBearing,
};
use crate::replay::RadarSocket;
use crate::util::PrintableSpoke;
use crate::util::{c_string, c_wide_string, decode_exact};

/*
 Heading on radar. Observed in field:
 - Hakan: BR24, no RI: 0x9234 = negative, with recognisable 1234 in hex?
 - Marcus: 3G, RI, true heading: 0x45be
 - Kees: 4G, RI, mag heading: 0x07d6 = 2006 = 176,6 deg
 - Kees: 4G, RI, no heading: 0x8000 = -1 = negative
 - Kees: Halo, true heading: 0x4xxx => true
 Known values for heading value:
*/
const HEADING_TRUE_FLAG: u16 = 0x4000;
const HEADING_MASK: u16 = SPOKES_RAW - 1;
fn is_heading_true(x: u16) -> bool {
    (x & HEADING_TRUE_FLAG) != 0
}
fn is_valid_heading_value(x: u16) -> bool {
    (x & !(HEADING_TRUE_FLAG | HEADING_MASK)) == 0
}
fn extract_heading_value(x: u16) -> Option<u16> {
    match is_valid_heading_value(x) && is_heading_true(x) {
        true => Some(x & HEADING_MASK),
        false => None,
    }
}

#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct GenBr24Header {
    header_len: u8,        // 0
    status: u8,            // 1
    _scan_number: [u8; 2], // 2..4
    _mark: [u8; 4],        // 4..8, on BR24 this is always 0x00, 0x44, 0x0d, 0x0e
    angle: u16,            // 8..10
    heading: u16,          // 10..12 heading with RI-10/11. See bitmask explanation above.
    range: u32,            // 12..16
    _u01: [u8; 2],         // 16..18 blank
    _u02: [u8; 2],         // 18..20
    _u03: [u8; 4],         // 20..24 blank
}

#[derive(DekuRead, Debug, Clone, Copy)]
#[deku(endian = "little")]
struct Gen3PlusHeader {
    header_len: u8,        // 0
    status: u8,            // 1
    _scan_number: [u8; 2], // 2..4, 1 byte (HALO and newer), 2 bytes (4G and older)
    _mark: [u8; 2],        // 4..6
    large_range: u16,      // 6..8, on 4G and up
    angle: u16,            // 8..10
    heading: u16,          // 10..12 heading with RI-10/11. See bitmask explanation above.
    small_range: u16,      // 12..14 or -1
    _rotation: [u8; 2],    // 14..16 or -1
    _u01: [u8; 4],         // 16..20 signed integer, always -1
    _u02: [u8; 4],         // 20..24 signed integer, mostly -1 (0x80 in last byte) or 0xa0
}

/// The 8 bytes of frame preamble before the first spoke.
const FRAME_HEADER_LENGTH: usize = 8;

/// Both header layouts are 24 bytes; the radar states its own header length in
/// the first byte, which `validate_*_header` checks against this.
const RADAR_LINE_HEADER_LENGTH: usize = 24;

const RADAR_LINE_LENGTH: usize = RADAR_LINE_HEADER_LENGTH + SPOKE_DATA_LENGTH;

/// A full data frame: the preamble plus [`SPOKES_PER_FRAME`] spokes.
const RADAR_FRAME_LENGTH: usize = FRAME_HEADER_LENGTH + SPOKES_PER_FRAME * RADAR_LINE_LENGTH;

// The LookupSpokeEnum is an index into an array, really
enum LookupDoppler {
    LowNormal = 0,
    LowBoth = 1,
    LowApproaching = 2,
    HighNormal = 3,
    HighBoth = 4,
    HighApproaching = 5,
}
const LOOKUP_DOPPLER_LENGTH: usize = (LookupDoppler::HighApproaching as usize) + 1;

// Navico spoke sample nibble values in Doppler mode: 0x00 is no echo,
// 0x01..=0x0d are plain intensity, and the top two are stolen for Doppler.
const WIRE_NO_ECHO: u8 = 0x00;
const WIRE_INTENSITY_MAX: u8 = 0x0d;
const WIRE_DOPPLER_RECEDING: u8 = 0x0e;
const WIRE_DOPPLER_APPROACHING: u8 = 0x0f;
// Intensities from here up take an extra +1 shift so the whole 0x01..=0x0d
// range spreads onto legend indices 2..=15, keeping the strongest at red.
const WIRE_INTENSITY_SPREAD_SPLIT: u8 = 0x08;

type WireToLegendTable = [[u8; BYTE_LOOKUP_LENGTH]; LOOKUP_DOPPLER_LENGTH];

fn wire_to_legend(legend: &Legend) -> WireToLegendTable {
    let mut lookup: WireToLegendTable = [[0; BYTE_LOOKUP_LENGTH]; LOOKUP_DOPPLER_LENGTH];
    // Cannot use for() in const expr, so use while instead
    let mut j: usize = 0;
    while j < BYTE_LOOKUP_LENGTH {
        let low: u8 = (j as u8) & 0x0f;
        let high: u8 = ((j as u8) >> 4) & 0x0f;

        lookup[LookupDoppler::LowNormal as usize][j] = low;
        lookup[LookupDoppler::HighNormal as usize][j] = high;

        if let Some((approaching_idx, _)) = legend.doppler_approaching {
            if let Some((receding_idx, _)) = legend.doppler_receding {
                // Doppler steals 0x0e/0x0f, so plain intensity only runs 0x00..0x0d.
                // Spread those across the full colour ramp (0x0d -> top red index)
                // so strong returns still peak at red, but keep no-echo (0)
                // transparent instead of bumping it onto a visible colour.
                lookup[LookupDoppler::LowBoth as usize][j] = match low {
                    WIRE_DOPPLER_APPROACHING => approaching_idx,
                    WIRE_DOPPLER_RECEDING => receding_idx,
                    WIRE_NO_ECHO => 0,
                    WIRE_INTENSITY_SPREAD_SPLIT..=WIRE_INTENSITY_MAX => low + 2,
                    _ => low + 1,
                };
                lookup[LookupDoppler::HighBoth as usize][j] = match high {
                    WIRE_DOPPLER_APPROACHING => approaching_idx,
                    WIRE_DOPPLER_RECEDING => receding_idx,
                    WIRE_NO_ECHO => 0,
                    WIRE_INTENSITY_SPREAD_SPLIT..=WIRE_INTENSITY_MAX => high + 2,
                    _ => high + 1,
                };
            }
            lookup[LookupDoppler::LowApproaching as usize][j] = match low {
                WIRE_DOPPLER_APPROACHING => approaching_idx,
                WIRE_NO_ECHO => 0,
                _ => low + 1,
            };

            lookup[LookupDoppler::HighApproaching as usize][j] = match high {
                WIRE_DOPPLER_APPROACHING => approaching_idx,
                WIRE_NO_ECHO => 0,
                _ => high + 1,
            };
        }
        j += 1;
    }
    lookup
}

pub(crate) struct NavicoReportReceiver {
    common: CommonRadar,
    report_buf: Vec<u8>,
    report_socket: Option<RadarSocket>,
    info_buf: Vec<u8>,
    info_socket: Option<RadarSocket>,
    model: Model,
    capabilities: Option<NavicoCapabilities>,
    /// True when we've seen 0xC403 with a HALO model byte but haven't
    /// received 0xC409 yet. Controls/ranges are deferred until capabilities arrive.
    awaiting_capabilities: bool,
    command_sender: Option<Command>,
    info_sender: Option<Information>,
    info_send_timeout: Instant,
    report_request_timeout: Instant,
    reported_unknown: [bool; 256],
    reported_setup_ext_oversize: bool,
    has_use_mode_from_ext: bool,

    /// Active radar error codes (NRP eRadarErrorType) from the 0xC611 report.
    active_errors: BTreeSet<u32>,
    /// Power state last reported via the 0xC4xx state-mode report, kept so the
    /// fault override (active errors -> [`Power::Fault`]) can be lifted once the
    /// errors clear without waiting for the next state-mode report.
    reported_power: Power,
    /// Whether the last report-request tick left out the stay-alive, so the
    /// transition is logged once rather than every 5 s.
    stood_down: bool,

    // For data (spokes)
    data_buf: Vec<u8>,
    data_socket: Option<RadarSocket>,
    doppler: DopplerMode,
    wire_to_legend: WireToLegendTable,
}

// Every 5 seconds we ask the radar for reports, so we can update our controls
const REPORT_REQUEST_INTERVAL: Duration = Duration::from_millis(5000);

// When another MFD or sender is broadcasting INFO reports, we suppress our
// own transmission for this long after each received packet. radar_pi uses
// 10 seconds.
const INFO_BY_OTHERS_TIMEOUT: Duration = Duration::from_secs(10);

// How often the info send loop wakes up. The actual per-packet rates are
// rate-limited inside `Information::send_info_packets()`: heading at 100 ms,
// navigation and speed at 250 ms.
const INFO_BY_US_INTERVAL: Duration = Duration::from_millis(100);

/// 0xC401 StateMode — fixed 18 bytes.
#[derive(DekuRead, Debug)]
#[deku(magic = b"\x01\xc4")]
#[deku(endian = "little")]
struct StateMode {
    status: u8,          // 2
    _u00: [u8; 7],       // 3..10
    warmup_seconds: u32, // 10..14, counted down while warming up
    _u01: [u8; 4],       // 14..18
}

impl StateMode {
    /// The seconds until the radar is ready, which it reports only while it
    /// warms up.
    fn warmup_left(&self) -> Option<u32> {
        (self.status == STATUS_WARMING_UP).then_some(self.warmup_seconds)
    }
}

/// 0xC402 StateSetup — fixed 99 bytes.
#[derive(DekuRead, Debug)]
#[deku(endian = "little", magic = b"\x02\xc4")]
struct StateSetup {
    range: i32,                 // 2..6
    _u00: u8,                   // 6
    mode: u8,                   // 7
    gain_auto: u8,              // 8
    _u01: [u8; 3],              // 9..12
    gain: u8,                   // 12
    sea_auto: u8,               // 13 = sea_auto, 0 = off, 1 = harbor, 2 = offshore
    _u02: [u8; 3],              // 14..17
    sea: i32,                   // 17..21
    _u03: u8,                   // 21
    rain: u8,                   // 22
    _u04: [u8; 11],             // 23..34
    interference_rejection: u8, // 34
    _u05: [u8; 3],              // 35..38
    target_expansion: u8,       // 38
    _u06: [u8; 3],              // 39..42
    target_boost: u8,           // 42
    _u07: [u8; 56],             // 43..99
}

/// 0xC403 StateProperties — fixed 129 bytes.
#[derive(DekuRead, Debug)]
#[deku(endian = "little", magic = b"\x03\xc4")]
struct StateProperties {
    _u00: [u8; 12],               //   2..14
    feature_flags: u8,            //  14  bit0=FeaturesReport, bit1=IsDownMast
    _u01: u8,                     //  15
    sw_build: u16,                //  16..18  SW version 3rd field
    _u02: [u8; 12],               //  18..30
    scanner_type: u32,            //  30..34  eScannerType (0..23)
    transmit_time: u32,           //  34..38  operating hours
    warmup_time: u32,             //  38..42
    max_range: u32,               //  42..46  max range in decimeters
    _u03: [u8; 4],                //  46..50
    sw_version_major: u32,        //  50..54
    sw_version_minor: u32,        //  54..58
    build_date: [u8; 32],         //  58..90  UTF-16LE, 16 chars
    build_time: [u8; 32],         //  90..122 UTF-16LE, 16 chars
    radar_protocol_version: u32,  // 122..126
    scanner_detail_supported: u8, // 126
    _u04: u8,                     // 127
    _flag: u8,                    // 128 (zeroed when scanner_type ≤ 9)
}

impl StateProperties {
    /// A 2 kW pulse radar is scanner type 0, which is also what a field left
    /// empty reads as, so it has to report its longest range too.
    fn model(&self) -> Model {
        match Model::from_scanner_type(self.scanner_type) {
            Model::Pulse2kW if self.max_range == 0 => Model::Unknown,
            model => model,
        }
    }
}

/// The model a radar gives in `report`, if that is its 0xC403.
pub(super) fn reported_model(report: &[u8]) -> Option<Model> {
    decode_exact::<StateProperties>(report)
        .ok()
        .map(|properties| properties.model())
}

/// 0xC404 StateConfig — fixed 66 bytes.
#[derive(DekuRead, Debug)]
#[deku(endian = "little", magic = b"\x04\xc4")]
struct StateConfig {
    _u00: [u8; 4],                       // 2..6
    bearing_alignment: i16,              // 6..8
    _u01: [u8; 2],                       // 8..10
    antenna_height: i32,                 // 10..14 = Antenna height in mm
    _u02: [u8; 5],                       // 14..19
    accent_light: u8,                    // 19 = Accent light
    antenna_forward: i16,                // 20..22 = Antenna forward offset in mm
    _u03a: u8,                           // 22
    antenna_starboard: i16,              // 23..25 = Antenna starboard offset in mm
    _u03b: [u8; 9],                      // 25..34
    blanking: [SectorBlankingReport; 4], // 34..54
    _u04: [u8; 12],                      // 54..66
}

#[derive(DekuRead, Debug)]
#[deku(ctx = "endian: deku::ctx::Endian", endian = "endian")]
struct SectorBlankingReport {
    enabled: u8,
    start_angle: i16,
    end_angle: i16,
}

/// Sea State from the sea auto byte of `0xC402`: the automatic setting, or
/// nothing on manual, where the radar keeps the setting it last had.
fn sea_state_of(sea_auto: u8) -> Option<f64> {
    sea_auto
        .checked_sub(SEA_AUTO_HARBOR)
        .map(|sea_state| sea_state as f64)
}

/// The reported alignment as mayara's control has it, in tenths of a degree.
fn reported_alignment(report: &StateConfig) -> f64 {
    opposite_bearing_alignment(report.bearing_alignment as i32) as f64
}

/// Take the no-transmit sectors a radar reports. A radar without them, such
/// as a 4G, still fills in the fields but has no controls for them, so they
/// are passed over rather than refused on every report (#774).
fn set_reported_sectors(
    controls: &SharedControls,
    blanking: &[SectorBlankingReport; 4],
) -> Result<(), ControlError> {
    for (i, sector) in super::BLANKING_SECTORS {
        if !controls.contains_key(&sector) {
            continue;
        }
        let blanking = &blanking[i];
        controls.set_sector(
            &sector,
            blanking.start_angle as f64,
            blanking.end_angle as f64,
            Some(blanking.enabled > 0),
        )?;
    }
    Ok(())
}

// 0xC406 StateInstallation is TLV-encoded (not fixed-layout).
// After the 2-byte opcode prefix, each entry has a 4-byte header:
//   u16 tag (LE), u16 length (LE), then `length` bytes of data.
mod installation_tag {
    pub(crate) const NAME: u16 = 0x0000;
    pub(crate) const ANTENNA_GEOMETRY: u16 = 0x0001;
    pub(crate) const SECTOR_BLANKING: u16 = 0x0003;
    pub(crate) const CABLE_CALIBRATION: u16 = 0x0004;
}

// 0xC408 StateSetupExtended — variable length, parsed sequentially like the
// SRX firmware's tDataParser. Offsets after the 2-byte opcode header:
//
//   0..16  (16 bytes) control block:
//          [0] stc_curve  [1] local_interference  [2] scan_speed
//          [3] sls_auto   [4..6] unknown          [7] sidelobe_value
//          [8..9] unknown (u16)  [10] noise_reject [11] target_sep
//          [12] sea_clutter  [13] auto_sea_clutter  [14] anti_clutter_mode
//          [15] unknown
//   16..19 (3 bytes) doppler: state(u8) + speed(u16 LE)
//   19     (1 byte)  unknown
//   20..22 (2 bytes) tUseMode: mode(u8) + variant(u8)
const SETUP_EXT_HEADER: usize = 2;
const SETUP_EXT_CONTROLS: usize = 16;
const SETUP_EXT_DOPPLER: usize = 3;
const SETUP_EXT_UNKNOWN: usize = 1;
const SETUP_EXT_USE_MODE: usize = 2;
const SETUP_EXT_MIN_LEN: usize = SETUP_EXT_HEADER + SETUP_EXT_CONTROLS;
const SETUP_EXT_MAX_KNOWN: usize =
    SETUP_EXT_MIN_LEN + SETUP_EXT_DOPPLER + SETUP_EXT_UNKNOWN + SETUP_EXT_USE_MODE; // 24
const SETUP_EXT_MAX_SEEN: usize = 32; // Observed in the field, log a warning if we see more than this

impl NavicoReportReceiver {
    pub(crate) fn new(
        args: &Cli,
        info: RadarInfo, // Quick access to our own RadarInfo
        radars: SharedRadars,
    ) -> NavicoReportReceiver {
        let key = info.key();

        let replay = args.is_replay();
        log::debug!(
            "{}: Creating NavicoReportReceiver with args {:?}",
            key,
            args
        );
        // If we are in replay mode, we don't need a command sender, as we will not send any commands
        let command_sender = if !replay {
            log::debug!("{}: Starting command sender", key);
            Some(Command::new(args.fake_errors, info.clone()))
        } else {
            log::debug!("{}: No command sender, replay mode", key);
            None
        };
        let info_sender = if !replay {
            log::debug!("{}: Starting info sender", key);
            Some(Information::new(key.clone(), &info))
        } else {
            log::debug!("{}: No info sender, replay mode", key);
            None
        };

        let control_update_rx = info.control_update_subscribe();
        let arpa_tx = radars.get_arpa_tx();

        let wire_to_legend = wire_to_legend(&info.get_legend());

        let common = CommonRadar::new(args, key, info, radars, control_update_rx, replay, arpa_tx);

        let now = Instant::now();
        NavicoReportReceiver {
            common,
            report_buf: Vec::with_capacity(1000),
            report_socket: None,
            info_buf: Vec::with_capacity(::core::mem::size_of::<HaloHeadingPacket>()),
            info_socket: None,
            model: Model::Unknown,
            capabilities: None,
            awaiting_capabilities: false,
            command_sender,
            info_sender,
            info_send_timeout: now,
            report_request_timeout: now,
            reported_unknown: [false; 256],
            reported_setup_ext_oversize: false,
            has_use_mode_from_ext: false,
            active_errors: BTreeSet::new(),
            reported_power: Power::Standby,
            stood_down: false,
            data_buf: Vec::with_capacity(RADAR_FRAME_LENGTH),
            data_socket: None,
            doppler: DopplerMode::None,
            wire_to_legend,
        }
    }

    pub(super) async fn run(mut self, subsys: &mut SubsystemHandle) -> Result<(), RadarError> {
        self.start_report_socket()?;
        loop {
            match self.socket_loop(subsys).await {
                Ok(()) => {
                    break Ok(());
                }
                Err(e) => {
                    log::error!("{}: trying to recover from error {}", self.common.key, e);
                }
            }
            sleep(Duration::from_millis(2000)).await;
        }
    }

    fn start_report_socket(&mut self) -> io::Result<()> {
        match network::create_udp_listen(
            &self.common.info.report_addr,
            &self.common.info.nic_addr,
            network::SocketType::Multicast,
        ) {
            Ok(socket) => {
                self.report_socket = Some(socket);
                log::debug!(
                    "{}: {} via {}: listening for reports",
                    self.common.key,
                    self.common.info.report_addr,
                    self.common.info.nic_addr
                );
                Ok(())
            }
            Err(e) => {
                log::debug!(
                    "{}: {} via {}: create multicast failed: {}",
                    self.common.key,
                    self.common.info.report_addr,
                    self.common.info.nic_addr,
                    e
                );
                Err(e)
            }
        }
    }

    fn start_info_socket(&mut self) -> io::Result<()> {
        if self.info_socket.is_some() {
            return Ok(()); // Already started
        }
        match network::create_udp_listen(
            &HALO_HEADING_INFO_ADDRESS,
            &self.common.info.nic_addr,
            network::SocketType::Multicast,
        ) {
            Ok(socket) => {
                self.info_socket = Some(socket);
                log::debug!(
                    "{}: {} via {}: listening for info reports",
                    self.common.key,
                    self.common.info.report_addr,
                    self.common.info.nic_addr
                );
                Ok(())
            }
            Err(e) => {
                log::debug!(
                    "{}: {} via {}: create multicast failed: {}",
                    self.common.key,
                    self.common.info.report_addr,
                    self.common.info.nic_addr,
                    e
                );
                Err(e)
            }
        }
    }

    fn start_data_socket(&mut self) -> io::Result<()> {
        if self.data_socket.is_some() {
            return Ok(()); // Already started
        }
        match network::create_udp_listen(
            &self.common.info.spoke_data_addr,
            &self.common.info.nic_addr,
            network::SocketType::Multicast,
        ) {
            Ok(sock) => {
                self.data_socket = Some(sock);
                log::debug!(
                    "{} via {}: listening for spoke data",
                    self.common.info.spoke_data_addr,
                    self.common.info.nic_addr
                );
                Ok(())
            }
            Err(e) => {
                log::debug!(
                    "{} via {}: create multicast failed: {}",
                    self.common.info.spoke_data_addr,
                    self.common.info.nic_addr,
                    e
                );
                Err(e)
            }
        }
    }

    //
    // Process reports coming in from the radar on self.sock and commands from the
    // controller (= user) on self.common.info.command_tx.
    //
    async fn socket_loop(&mut self, subsys: &SubsystemHandle) -> Result<(), RadarError> {
        log::debug!("{}: listening for reports", self.common.key);

        loop {
            if !self.common.replay {
                self.start_info_socket()?;
            }
            self.start_data_socket()?;

            let timeout = min(self.report_request_timeout, self.info_send_timeout);

            tokio::select! {
                _ = subsys.on_shutdown_requested() => {
                    log::debug!("{}: shutdown", self.common.key);
                    return Ok(());
                },

                _ = sleep_until(timeout) => {
                    let now = Instant::now();
                    if self.report_request_timeout <= now {
                        self.send_report_requests().await?;
                    }
                    if self.info_send_timeout <= now {
                        // If no other device sends these packets, send them ourselves.
                        // This enables Doppler returns from the HALO radars.
                        self.send_info_packets().await?;
                    }
                },

                r = self.report_socket.as_mut().unwrap().recv_buf_from(&mut self.report_buf)  => {
                    match r {
                        Ok((_len, _addr)) => {
                            self.common.info.mark_input();
                            if let Err(e) = self.process_report().await {
                                log::error!("{}: {}", self.common.key, e);
                            }
                            self.report_buf.clear();
                        }
                        Err(e) => {
                            log::error!("{}: receive error: {}", self.common.key, e);
                            return Err(RadarError::Io(e));
                        }
                    }
                },

                Some(r) = Self::conditional_receive(&mut self.info_socket, &mut self.info_buf) => {
                    match r {
                        Ok((_len, addr)) => {
                            self.process_info(&addr);
                            self.info_buf.clear();
                        }
                        Err(e) => {
                            log::error!("{}: receive info error: {}", self.common.key, e);
                            return Err(RadarError::Io(e));
                        }
                    }
                },

                r = self.data_socket.as_mut().unwrap().recv_buf_from(&mut self.data_buf)  => {
                    match r {
                        Ok(_) => {
                            self.process_frame();
                            self.data_buf.clear();
                        },
                        Err(e) => {
                            return Err(RadarError::Io(e));
                        }
                    }
                },

                r = self.common.control_update_rx.recv() => {
                    if let Ok(cu) = r {let _ = self.common.process_control_update(cu, &mut self.command_sender).await;}
                }


            }
        }
    }

    async fn conditional_receive(
        socket: &mut Option<RadarSocket>,
        buf: &mut Vec<u8>,
    ) -> Option<io::Result<(usize, SocketAddr)>> {
        match socket {
            Some(s) => Some(s.recv_buf_from(buf).await),
            None => None,
        }
    }

    fn process_frame(&mut self) {
        // The data socket opens before 0xC403 reports the model, so spokes can
        // arrive while the header layout is still unknown. A BR24 header is
        // indistinguishable from a Gen3+ one by length and status, so guessing
        // would emit bogus ranges rather than fail.
        if self.model == Model::Unknown {
            return;
        }

        if self.data_buf.len() < FRAME_HEADER_LENGTH + RADAR_LINE_LENGTH {
            log::warn!(
                "UDP data frame with even less than one spoke, len {} dropped",
                self.data_buf.len()
            );
            return;
        }

        let spokes_in_frame = (self.data_buf.len() - FRAME_HEADER_LENGTH) / RADAR_LINE_LENGTH;

        log::trace!("Received UDP frame with {} spokes", spokes_in_frame);

        self.common.new_spoke_message();

        let mut offset: usize = FRAME_HEADER_LENGTH;
        for scanline in 0..spokes_in_frame {
            let header_slice = &self.data_buf[offset..offset + RADAR_LINE_HEADER_LENGTH];
            let spoke_slice = &self.data_buf[offset + RADAR_LINE_HEADER_LENGTH
                ..offset + RADAR_LINE_HEADER_LENGTH + SPOKE_DATA_LENGTH];

            if let Some((range, angle, heading)) =
                Self::validate_header(self.model, header_slice, scanline)
            {
                log::trace!("range {} angle {} heading {:?}", range, angle, heading);
                log::trace!(
                    "Received  {:04} spoke {}",
                    scanline,
                    PrintableSpoke::new(spoke_slice)
                );

                self.common
                    .add_spoke(range, angle, heading, self.process_spoke(spoke_slice));
            } else {
                log::warn!("Invalid spoke: header {:02X?}", header_slice);
            }

            offset += RADAR_LINE_LENGTH;
        }
        self.common.send_spoke_message();
    }

    fn process_spoke(&self, spoke: &[u8]) -> GenericSpoke {
        let wire_to_legend = &self.wire_to_legend;

        // Convert the spoke data to bytes
        let mut generic_spoke: Vec<u8> = Vec::with_capacity(SPOKE_PIXEL_LEN);
        let low_nibble_index = (match self.doppler {
            DopplerMode::None => LookupDoppler::LowNormal,
            DopplerMode::Both => LookupDoppler::LowBoth,
            DopplerMode::Approaching => LookupDoppler::LowApproaching,
        }) as usize;
        let high_nibble_index = (match self.doppler {
            DopplerMode::None => LookupDoppler::HighNormal,
            DopplerMode::Both => LookupDoppler::HighBoth,
            DopplerMode::Approaching => LookupDoppler::HighApproaching,
        }) as usize;

        for pixel in spoke {
            let pixel = *pixel as usize;
            generic_spoke.push(wire_to_legend[low_nibble_index][pixel]);
            generic_spoke.push(wire_to_legend[high_nibble_index][pixel]);
        }

        generic_spoke
    }

    /// Set the HALO operating mode and update dynamic control permissions.
    /// Non-custom modes lock certain controls to read-only.
    fn set_halo_mode(&mut self, mode: i32) {
        if let Some(hm) = HaloMode::from_i32(mode) {
            self.common.set_value(&ControlId::Mode, mode as f64);
            let allowed = hm == HaloMode::Custom;
            for ct in &DYNAMIC_ALLOWED_CONTROLS {
                self.common.info.controls.set_allowed(ct, allowed);
            }
        } else {
            log::error!("{}: Unsupported HALO mode {}", self.common.key, mode);
        }
    }

    async fn send_report_requests(&mut self) -> Result<(), RadarError> {
        if let Some(command_sender) = &mut self.command_sender {
            let stand_down = self.common.info.stand_down();
            if stand_down != self.stood_down {
                self.stood_down = stand_down;
                if stand_down {
                    log::info!(
                        "{}: nobody watching, dropping stay-alive so the radar can stand down",
                        self.common.key
                    );
                } else {
                    log::info!("{}: client connected, resuming stay-alive", self.common.key);
                }
            }
            command_sender.send_report_requests(!stand_down).await?;
        }
        self.report_request_timeout += REPORT_REQUEST_INTERVAL;
        Ok(())
    }

    async fn send_info_packets(&mut self) -> Result<(), RadarError> {
        if let Some(info_sender) = &mut self.info_sender {
            info_sender.send_info_packets().await?;
        }
        self.info_send_timeout += INFO_BY_US_INTERVAL;
        Ok(())
    }

    fn process_info(&mut self, addr: &SocketAddr) {
        if let SocketAddr::V4(addr) = addr {
            if addr.ip() == &self.common.info.nic_addr {
                log::trace!(
                    "{}: Ignoring info from ourselves ({})",
                    self.common.key,
                    addr
                );
            } else {
                log::trace!(
                    "{}: {} is sending information updates",
                    self.common.key,
                    addr
                );
                self.info_send_timeout = Instant::now() + INFO_BY_OTHERS_TIMEOUT;

                if self.info_buf.len() >= ::core::mem::size_of::<HaloNavigationPacket>() {
                    if self.info_buf[36] == 0x02 {
                        if let Ok(report) = HaloNavigationPacket::transmute(&self.info_buf) {
                            let sog = u16::from_le_bytes(report.sog) as f64 * 0.01 * MS_TO_KN;
                            let cog = u16::from_le_bytes(report.cog) as f64 * 360.0 / 63488.0;
                            log::trace!(
                                "{}: Halo sog={sog} cog={cog} from navigation report {:?}",
                                self.common.key,
                                report
                            );
                        }
                    } else if let Ok(report) = HaloHeadingPacket::transmute(&self.info_buf) {
                        log::trace!("{}: Halo heading report {:?}", self.common.key, report);
                    }
                }
            }
        }
    }

    async fn process_report(&mut self) -> Result<(), Error> {
        let data = &self.report_buf;

        if data.len() < 2 {
            bail!("UDP report len {} dropped", data.len());
        }

        if data[1] != 0xc4 {
            if data[1] == 0xc6 {
                match data[0] {
                    0x11 => {
                        return self.process_radar_errors();
                    }
                    _ => {
                        log::trace!("Unknown report 0x{:02x} 0xc6: {:02X?}", data[0], data);
                    }
                }
            } else {
                log::trace!("Unknown report {:02X?} dropped", data)
            }
            return Ok(());
        }
        let sub_opcode = data[0];
        let ready = self.model != Model::Unknown && !self.awaiting_capabilities;

        match sub_opcode {
            // These two identify the model and set ranges — always process
            STATE_PROPERTIES => {
                return self.process_state_properties().await;
            }
            STATE_FEATURES => {
                return self.process_state_features().await;
            }
            // Everything else is gated on model and controls being fully set up
            STATE_MODE if ready => {
                return self.process_state_mode().await;
            }
            STATE_SETUP if ready => {
                return self.process_state_setup().await;
            }
            STATE_CONFIG if ready => {
                return self.process_state_config().await;
            }
            STATE_INSTALLATION if ready => {
                return self.process_state_installation().await;
            }
            STATE_SETUP_EXTENDED if ready => {
                return self.process_state_setup_extended().await;
            }
            _ => {
                if ready && !self.reported_unknown[sub_opcode as usize] {
                    self.reported_unknown[sub_opcode as usize] = true;
                    log::trace!(
                        "Unknown state sub_opcode 0x{:02X} len {} data {:02X?} dropped",
                        sub_opcode,
                        data.len(),
                        data
                    );
                }
            }
        }
        Ok(())
    }

    async fn process_state_mode(&mut self) -> Result<(), Error> {
        let report: StateMode = decode_exact(&self.report_buf)?;

        log::debug!("{}: report {:?}", self.common.key, report);

        let warmup = report.warmup_left();
        self.common.set_value_enabled(
            &ControlId::WarmupTime,
            warmup.unwrap_or(0).min(WARMUP_TIME_MAX as u32),
            warmup.is_some() as u8,
        );
        self.set_status(report.status)
    }

    fn set_status(&mut self, status: u8) -> Result<(), Error> {
        let Some(power) = power_of_status(status) else {
            bail!("{}: Unknown radar status {}", self.common.key, status);
        };
        self.reported_power = power;
        self.publish_power();
        Ok(())
    }

    /// Publish the effective power state: [`Power::Fault`] while any radar
    /// error is active, otherwise the last state reported by the radar.
    fn publish_power(&mut self) {
        let power = if self.active_errors.is_empty() {
            self.reported_power
        } else {
            Power::Fault
        };
        self.common
            .set_value(&ControlId::Power, power as i32 as f64);
    }

    /// Process the 0xC611 active-error list report. An empty list means
    /// "no active errors".
    fn process_radar_errors(&mut self) -> Result<(), Error> {
        let active = parse_radar_errors(&self.report_buf)
            .map_err(|e| anyhow::anyhow!("{}: {}", self.common.key, e))?;
        self.apply_radar_errors(active);
        Ok(())
    }

    /// Diff the newly reported active-error set against the previous one,
    /// raise/clear a Signal K notification per changed error, and refresh the
    /// power state so it reflects [`Power::Fault`] while any error is active.
    fn apply_radar_errors(&mut self, active: BTreeSet<u32>) {
        if active == self.active_errors {
            return;
        }
        let controls = &self.common.info.controls;
        for code in active.difference(&self.active_errors) {
            let name = error_name(*code);
            match name {
                Some(name) => {
                    log::warn!(
                        "{}: radar error active: {} ({:#x})",
                        self.common.key,
                        name,
                        code
                    )
                }
                None => log::warn!("{}: radar error active: code {:#x}", self.common.key, code),
            }
            controls.send_radar_error_notification(*code, name, true);
        }
        for code in self.active_errors.difference(&active) {
            log::info!("{}: radar error cleared: {:#x}", self.common.key, code);
            controls.send_radar_error_notification(*code, error_name(*code), false);
        }
        self.active_errors = active;
        self.publish_power();
    }

    async fn process_state_setup(&mut self) -> Result<(), Error> {
        let report: StateSetup = decode_exact(&self.report_buf)?;

        log::trace!("{}: report {:?}", self.common.key, report);

        let mode = report.mode as i32;
        let range = report.range;
        let gain_auto: u8 = report.gain_auto;
        let gain = report.gain as i32;
        let sea_auto = report.sea_auto;
        let sea = report.sea;
        let rain = report.rain as i32;
        let interference_rejection = report.interference_rejection as i32;
        let target_expansion = report.target_expansion as i32;
        let target_boost = report.target_boost as i32;

        self.common.set_value(&ControlId::Range, range as f64);
        if self.model.is_halo() && !self.has_use_mode_from_ext {
            // 0xC402 only carries the mode byte without variant, so it can't
            // distinguish Bird from Bird+. Once 0xC408 provides the full
            // tUseMode (with variant), we skip mode updates from 0xC402.
            self.set_halo_mode(mode);
        }
        self.common
            .set_value_auto(&ControlId::Gain, gain as f64, gain_auto);
        if !self.model.is_halo() {
            self.common
                .set_value_auto(&ControlId::Sea, sea as f64, sea_auto);
            if self.model.has_sea_auto_modes()
                && let Some(sea_state) = sea_state_of(sea_auto)
            {
                self.common.set_value(&ControlId::SeaState, sea_state);
            }
        } else {
            self.common
                .info
                .controls
                .set_auto_state(&ControlId::Sea, sea_auto > 0)
                .unwrap(); // Only crashes if control not supported which would be an internal bug
        }
        self.common.set_value(&ControlId::Rain, rain as f64);
        self.common.set_value(
            &ControlId::InterferenceRejection,
            interference_rejection as f64,
        );
        self.common
            .set_value(&ControlId::TargetExpansion, target_expansion as f64);
        if self
            .common
            .info
            .controls
            .contains_key(&ControlId::TargetBoost)
        {
            self.common
                .set_value(&ControlId::TargetBoost, target_boost as f64);
        }

        Ok(())
    }

    async fn process_state_properties(&mut self) -> Result<(), Error> {
        let report: StateProperties = decode_exact(&self.report_buf)?;

        log::trace!("{}: report {:?}", self.common.key, report);

        let scanner_type = report.scanner_type;
        let transmit_time = report.transmit_time;
        let warmup_time = report.warmup_time;
        let max_range_dm = report.max_range;
        let sw_major = report.sw_version_major;
        let sw_minor = report.sw_version_minor;
        let sw_build = report.sw_build;
        let build_date = c_wide_string(&report.build_date);
        let build_time = c_wide_string(&report.build_time);
        let protocol_version = report.radar_protocol_version;
        let scanner_detail_supported = report.scanner_detail_supported;
        let model = report.model();

        if model == Model::Unknown {
            if !self.reported_unknown[scanner_type as usize & 0xFF] {
                self.reported_unknown[scanner_type as usize & 0xFF] = true;
                log::error!(
                    "{}: Unknown scanner type {} in 0xC403",
                    self.common.key,
                    scanner_type
                );
            }
        } else if self.model != model {
            let max_range_m = max_range_dm / 10;
            log::info!(
                "{}: Radar is model {} (scanner type {}, firmware {}.{}.{} {} {}, \
                 protocol v{}, max range {}m, transmit {}h, warmup {}s, features 0x{:02x}, details supported {})",
                self.common.key,
                model,
                scanner_type,
                sw_major,
                sw_minor,
                sw_build,
                build_date,
                build_time,
                protocol_version,
                max_range_m,
                transmit_time,
                warmup_time,
                report.feature_flags,
                scanner_detail_supported,
            );
            self.model = model;
            if let Some(cs) = &mut self.command_sender {
                cs.set_model(model);
            }

            if model.is_halo() {
                if let Some(caps) = &self.capabilities {
                    // 0xC409 arrived before 0xC403; consume cached capabilities now
                    let caps = caps.clone();
                    self.finalize_halo(&caps);
                } else {
                    // HALO: defer control and range setup until 0xC409 capabilities arrive
                    self.awaiting_capabilities = true;
                }
            } else {
                // Non-HALO (BR24/3G/4G): finalize controls and ranges immediately
                let info2 = self.common.info.clone();
                super::settings::update_when_model_known(
                    &mut self.common.info.controls,
                    model,
                    &info2,
                );
                let ranges = crate::radar::range::Ranges::from_range(50, max_range_m as i32);
                self.common.set_ranges(ranges);
                self.common.update();
            }
        }

        let firmware = format!(
            "{}.{}.{} {} {}",
            sw_major, sw_minor, sw_build, build_date, build_time
        );
        self.common
            .set_value(&ControlId::TransmitTime, transmit_time as f64);
        self.common
            .set_string(&ControlId::FirmwareVersion, firmware);
        log::trace!(
            "{}: warmup={}s protocol=v{}",
            self.common.key,
            warmup_time,
            protocol_version,
        );

        Ok(())
    }

    async fn process_state_features(&mut self) -> Result<(), Error> {
        let data = &self.report_buf;
        if data.len() < 4 {
            return Ok(());
        }

        // Skip the 2-byte opcode header (0xC409)
        let caps = NavicoCapabilities::parse(&data[2..]);

        // If we were waiting for capabilities before finalizing HALO controls, do it now
        if self.awaiting_capabilities {
            self.finalize_halo(&caps);
        }

        self.capabilities = Some(caps);
        Ok(())
    }

    /// Finalize HALO controls and ranges from 0xC409 capabilities.
    /// Called either when 0xC409 arrives after 0xC403, or when 0xC403
    /// arrives and cached capabilities are already available.
    fn finalize_halo(&mut self, caps: &NavicoCapabilities) {
        self.awaiting_capabilities = false;

        let model = self.model;
        log::info!(
            "{}: Capabilities received for {} (doppler={})",
            self.common.key,
            model,
            model.has_doppler(),
        );

        let info2 = self.common.info.clone();
        super::settings::update_when_model_known(&mut self.common.info.controls, model, &info2);
        self.common.info.set_doppler(model.has_doppler());
        self.wire_to_legend = wire_to_legend(&self.common.info.get_legend());
        super::settings::update_from_capabilities(&mut self.common.info.controls, caps);

        if caps.instrumented_range_max_dm > 0 {
            let ranges =
                crate::radar::range::Ranges::from_range(caps.range_min_m(), caps.range_max_m());
            self.common.set_ranges(ranges);
        }
        self.common.update();
    }

    async fn process_state_config(&mut self) -> Result<(), Error> {
        let report: StateConfig = decode_exact(&self.report_buf)?;

        log::trace!("{}: report {:?}", self.common.key, report);

        self.common
            .set_value(&ControlId::BearingAlignment, reported_alignment(&report));
        self.common
            .set_value(&ControlId::AntennaHeight, report.antenna_height as f64);
        if self.model.is_halo() {
            self.common
                .set_value(&ControlId::AccentLight, report.accent_light as f64);
        }

        self.common
            .set_value(&ControlId::AntennaForward, report.antenna_forward as f64);
        self.common.set_value(
            &ControlId::AntennaStarboard,
            report.antenna_starboard as f64,
        );

        set_reported_sectors(&self.common.info.controls, &report.blanking)?;

        Ok(())
    }

    /// 0xC406 StateInstallation — TLV-encoded.
    /// Tags: 0=name, 1=antenna geometry, 3=sector blanking, 4=cable cal, 6=HS craft.
    /// Antenna offsets and sector blanking are also delivered via 0xC404 StateConfig,
    /// so we only parse the name and cable calibration here.
    async fn process_state_installation(&mut self) -> Result<(), Error> {
        let data = &self.report_buf;
        if data.len() < 4 {
            return Ok(());
        }

        // Skip 2-byte opcode prefix, then walk TLV entries
        let mut offset = 2usize;
        while offset + 4 <= data.len() {
            let tag = u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap());
            let len = u16::from_le_bytes(data[offset + 2..offset + 4].try_into().unwrap()) as usize;
            offset += 4;

            if offset + len > data.len() {
                log::warn!(
                    "{}: 0xC406 TLV tag {} truncated at offset {}",
                    self.common.key,
                    tag,
                    offset
                );
                break;
            }

            let payload = &data[offset..offset + len];
            offset += len;

            match tag {
                installation_tag::NAME => {
                    // The radar reports its name with a trailing ';' marker; strip
                    // it (and surrounding whitespace). Store the cleaned name so
                    // radars sharing the same name can be disambiguated globally.
                    if let Some(name) = c_string(payload) {
                        let base = name.trim().trim_end_matches(';').trim();
                        if !base.is_empty()
                            && self.common.info.reported_name.as_deref() != Some(base)
                        {
                            self.common.info.reported_name = Some(base.to_string());
                            self.common.update();
                            self.common.refresh_user_names();
                        }
                    }
                }
                installation_tag::ANTENNA_GEOMETRY if payload.len() >= 14 => {
                    // Offsets within tag data: 6-7 = forward, 10-11 = starboard (i16 LE, mm)
                    let forward = i16::from_le_bytes(payload[6..8].try_into().unwrap());
                    let starboard = i16::from_le_bytes(payload[10..12].try_into().unwrap());
                    self.common
                        .set_value(&ControlId::AntennaForward, forward as f64);
                    self.common
                        .set_value(&ControlId::AntennaStarboard, starboard as f64);
                }
                installation_tag::SECTOR_BLANKING if !payload.is_empty() => {
                    let count = payload[0] as usize;
                    let mut pos = 1;
                    for (i, sector) in super::BLANKING_SECTORS {
                        if i >= count || pos + 5 > payload.len() {
                            break;
                        }
                        let enabled = Some(payload[pos] > 0);
                        let start =
                            i16::from_le_bytes(payload[pos + 1..pos + 3].try_into().unwrap());
                        let end = i16::from_le_bytes(payload[pos + 3..pos + 5].try_into().unwrap());
                        let _ = self.common.info.controls.set_sector(
                            &sector,
                            start as f64,
                            end as f64,
                            enabled,
                        );
                        pos += 5;
                    }
                }
                installation_tag::CABLE_CALIBRATION if payload.len() >= 12 => {
                    let cable_length = i32::from_le_bytes(payload[4..8].try_into().unwrap());
                    log::trace!("{}: cable length {} mm", self.common.key, cable_length);
                }
                _ => {
                    log::trace!(
                        "{}: 0xC406 unknown tag {} len {}",
                        self.common.key,
                        tag,
                        len
                    );
                }
            }
        }

        Ok(())
    }

    async fn process_state_setup_extended(&mut self) -> Result<(), Error> {
        let data = &self.report_buf;
        let len = data.len();

        if len < SETUP_EXT_MIN_LEN {
            bail!(
                "{}: StateSetupExtended (0xC408) too short: {} bytes",
                self.common.key,
                len
            );
        }
        if len > SETUP_EXT_MAX_SEEN && !self.reported_setup_ext_oversize {
            self.reported_setup_ext_oversize = true;
            log::warn!(
                "{}: StateSetupExtended (0xC408) {} bytes, expected at most {}",
                self.common.key,
                len,
                SETUP_EXT_MAX_SEEN
            );
        }

        // Parse the 16-byte control block at offset 2
        let ctl = &data[SETUP_EXT_HEADER..];
        let sea_state = ctl[0];
        let local_interference_rejection = ctl[1];
        let scan_speed = ctl[2];
        let sls_auto = ctl[3];
        let sidelobe_suppression = ctl[7];
        let noise_rejection = ctl[10];
        let target_sep = ctl[11];
        let sea_clutter = ctl[12];
        let auto_sea_clutter = ctl[13] as i8;

        // Doppler block (3 bytes) at offset 18
        if len >= SETUP_EXT_MIN_LEN + SETUP_EXT_DOPPLER {
            let dop = &data[SETUP_EXT_MIN_LEN..];
            let doppler_state = dop[0];
            let doppler_speed = u16::from_le_bytes([dop[1], dop[2]]);

            match doppler_state.try_into() {
                Ok(doppler_mode) => {
                    log::debug!(
                        "{}: doppler mode={} speed={}",
                        self.common.key,
                        doppler_mode,
                        doppler_speed
                    );
                    self.doppler = doppler_mode;
                }
                Err(_) => {
                    bail!(
                        "{}: Unknown doppler state {}",
                        self.common.key,
                        doppler_state
                    );
                }
            }
            self.common
                .set_value(&ControlId::Doppler, doppler_state as f64);
            self.common
                .set_value(&ControlId::DopplerSpeedThreshold, doppler_speed as f64);
        }

        // tUseMode (2 bytes) at offset 22, after 1 unknown byte.
        // Bird Plus = bird mode (5) with variant 1; mapped to HaloMode::BirdPlus (6).
        if len >= SETUP_EXT_MAX_KNOWN && self.model.is_halo() {
            let um = &data[SETUP_EXT_MAX_KNOWN - SETUP_EXT_USE_MODE..];
            let mode = um[0];
            let variant = um[1];

            self.has_use_mode_from_ext = true;
            // Bird Plus = bird mode (5) with variant 1
            let halo_mode = if mode == HaloMode::Bird as u8 && variant == 1 {
                HaloMode::BirdPlus as i32
            } else {
                mode as i32
            };
            self.set_halo_mode(halo_mode);
        }

        if self.model.is_halo() {
            self.common
                .set_value(&ControlId::SeaState, sea_state as f64);
            self.common.set_value_with_many_auto(
                &ControlId::Sea,
                sea_clutter as f64,
                auto_sea_clutter as f64,
            );
        }
        if self
            .common
            .info
            .controls
            .contains_key(&ControlId::LocalInterferenceRejection)
        {
            self.common.set_value(
                &ControlId::LocalInterferenceRejection,
                local_interference_rejection as f64,
            );
        }
        self.common
            .set_value(&ControlId::ScanSpeed, scan_speed as f64);
        self.common.set_value_auto(
            &ControlId::SideLobeSuppression,
            sidelobe_suppression as f64,
            sls_auto,
        );
        self.common
            .set_value(&ControlId::NoiseRejection, noise_rejection as f64);
        if self.model.is_halo() || self.model == Model::Gen4 {
            self.common
                .set_value(&ControlId::TargetSeparation, target_sep as f64);
        }

        Ok(())
    }

    fn validate_header(
        model: Model,
        header_slice: &[u8],
        scanline: usize,
    ) -> Option<(u32, SpokeBearing, Option<u16>)> {
        match model {
            Model::Unknown => None,
            Model::BR24 | Model::Pulse2kW => match decode_exact::<GenBr24Header>(header_slice) {
                Ok(header) => {
                    log::trace!("Received {:04} header {:?}", scanline, header);

                    Self::validate_br24_header(&header)
                }
                Err(e) => {
                    log::warn!("Illegible spoke: {} header {:02X?}", e, header_slice);
                    None
                }
            },
            _ => match decode_exact::<Gen3PlusHeader>(header_slice) {
                Ok(header) => {
                    log::trace!("Received {:04} header {:?}", scanline, header);

                    Self::validate_4g_header(&header)
                }
                Err(e) => {
                    log::warn!("Illegible spoke: {} header {:02X?}", e, header_slice);
                    None
                }
            },
        }
    }

    /// The distance a 3G+ spoke covers, from its two range fields. With the
    /// divisor at 512 (a quarter meter per unit of `small_range`) every echo
    /// sat 2.4% too close: a fixed echo that a Garmin radar and plotter put at
    /// 1125 m was drawn at 1133 m by a B&G plotter from a 4G's spokes, and
    /// read as 1107 m from the same spokes here.
    fn validate_4g_header(header: &Gen3PlusHeader) -> Option<(u32, SpokeBearing, Option<u16>)> {
        if header.header_len != (RADAR_LINE_HEADER_LENGTH as u8) {
            log::warn!(
                "Spoke with illegal header length ({}) ignored",
                header.header_len
            );
            return None;
        }
        if !VALID_SPOKE_STATUSES.contains(&header.status) {
            log::warn!(
                "Spoke with unknown or invalid status (0x{:x}) ignored",
                header.status
            );
            return None;
        }

        let heading = header.heading;
        let angle = header.angle / 2;

        let range = if header.large_range == SMALL_RANGE_ONLY && header.small_range == NO_RANGE {
            0
        } else {
            (header.large_range as u32) * (header.small_range as u32) / SPOKE_RANGE_DIVISOR
        };

        // Navico encodes heading in SPOKES_RAW (4096) units; halve to bring it
        // into the SPOKES_PER_REVOLUTION (2048) space `to_protobuf_spoke`
        // stores. Matches the `angle / 2` normalization above.
        let heading = extract_heading_value(heading).map(|h| h / 2);
        Some((range, angle, heading))
    }

    fn validate_br24_header(header: &GenBr24Header) -> Option<(u32, SpokeBearing, Option<u16>)> {
        if header.header_len != (RADAR_LINE_HEADER_LENGTH as u8) {
            log::warn!(
                "Spoke with illegal header length ({}) ignored",
                header.header_len
            );
            return None;
        }
        if !VALID_SPOKE_STATUSES.contains(&header.status) {
            log::warn!(
                "Spoke with unknown or invalid status (0x{:x}) ignored",
                header.status
            );
            return None;
        }

        let heading = header.heading;
        let angle = header.angle / 2;
        const BR24_RANGE_FACTOR: f64 = 10.0 / 1.414; // 10 m / sqrt(2)
        let range = ((header.range & 0xffffff) as f64 * BR24_RANGE_FACTOR) as u32;

        // BR24 encodes heading in SPOKES_RAW (4096) units like 4G+; halve
        // to bring it into the SPOKES_PER_REVOLUTION (2048) space
        // `to_protobuf_spoke` stores. Matches the `angle / 2` above.
        let heading = extract_heading_value(heading).map(|h| h / 2);

        Some((range, angle, heading))
    }
}

/// `large_range` of a spoke whose range needs `small_range` alone.
const SMALL_RANGE_ONLY: u16 = 0x80;
/// `small_range` of a spoke that has no range.
const NO_RANGE: u16 = 0xffff;
/// A 3G+ spoke covers `large_range * small_range / 500` meters.
const SPOKE_RANGE_DIVISOR: u32 = 500;

/// Parse the body of a 0xC611 active-error list report into the set of active
/// NRP `eRadarErrorType` codes. Layout:
/// `[0x11 0xc6][u8 count][count x u32 errorType (little-endian)]`.
fn parse_radar_errors(data: &[u8]) -> Result<BTreeSet<u32>, Error> {
    if data.len() < 3 {
        bail!("radar error list too short: {:02X?}", data);
    }
    let count = data[2] as usize;
    let expected = 3 + count * 4;
    if data.len() != expected {
        bail!(
            "bad radar error list (count {}, expected len {}, got {}): {:02X?}",
            count,
            expected,
            data.len(),
            data
        );
    }
    Ok((0..count)
        .map(|i| {
            let off = 3 + i * 4;
            u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
        })
        .collect())
}

/// Human-readable name for an NRP `eRadarErrorType` code, or `None` when the
/// code is unrecognised. The enum grows in newer firmware and not every code's
/// name is known, so callers must handle `None` (the raw code is still
/// surfaced). See `research/navico/radar-error-reporting.md`.
fn error_name(code: u32) -> Option<&'static str> {
    Some(match code {
        0x0_0001 => "Persistence corrupt",
        0x1_0001 => "Zero bearing fault",
        0x1_0002 => "Bearing pulse fault",
        0x1_0003 => "Motor not running",
        0x1_0004 => "Comms not active",
        0x1_0005 => "Magnetron heater voltage",
        0x1_0006 => "Modulation voltage",
        0x1_0007 => "Trigger fault",
        0x1_0008 => "Video fault",
        0x1_0009 => "Fan fault",
        0x1_000A => "Scanner config fault",
        0x1_000B => "Power supply transient",
        0x1_000C => "Scanner detect fail",
        0x1_000D => "PA soft overheat",
        0x1_000E => "PA hard overheat",
        0x1_000F => "Gateway datapath error",
        0x1_0010 => "PSU overheat",
        0x1_0011 => "PSU voltage",
        0x1_0012 => "PSU power",
        0x1_0013 => "PSU hardware fault",
        0x1_0014 => "PSU comms fault",
        0x1_0015 => "Mechanical fault",
        0x1_0016 => "LED fault",
        0x1_0017 => "Scanner fail",
        0x1_0018 => "Radar interface fault",
        0x1_0019 => "Low battery",
        0x1_001A => "Motor stall",
        0x1_001B => "Safety switch",
        0x1_001C => "Doppler fail",
        0x1_001D => "Install cache mismatch",
        0x1_001E => "Tracking unavailable",
        _ => return None,
    })
}

/// A radar says 3 while it warms up and 5 while it looks for its scanner.
const STATUS_WARMING_UP: u8 = 3;
const STATUS_DETECTING_SCANNER: u8 = 5;

pub(crate) fn power_of_status(status: u8) -> Option<Power> {
    match status {
        0 => Some(Power::Off),
        1 => Some(Power::Standby),
        2 => Some(Power::Transmit),
        STATUS_WARMING_UP | STATUS_DETECTING_SCANNER => Some(Power::Preparing),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LookupDoppler, Model, NavicoReportReceiver, STATUS_DETECTING_SCANNER, STATUS_WARMING_UP,
        StateConfig, StateMode, StateProperties, StateSetup, error_name, parse_radar_errors,
        power_of_status, reported_alignment, reported_model, sea_state_of, set_reported_sectors,
        wire_to_legend,
    };
    use crate::radar::Legend;
    use crate::radar::Power;
    use crate::radar::settings::{ControlId, new_sector};
    use crate::radar::units::Units;
    use crate::util::{c_wide_string, decode_exact};

    fn state_report(sub_opcode: u8, len: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        bytes[0] = sub_opcode;
        bytes[1] = 0xc4;
        bytes
    }

    #[test]
    fn a_radar_that_warms_up_or_looks_for_its_scanner_is_preparing() {
        assert_eq!(power_of_status(STATUS_WARMING_UP), Some(Power::Preparing));
        assert_eq!(
            power_of_status(STATUS_DETECTING_SCANNER),
            Some(Power::Preparing)
        );
        assert_eq!(power_of_status(2), Some(Power::Transmit));
        assert_eq!(power_of_status(4), None);
    }

    #[test]
    fn state_mode_decodes_status() {
        let mut bytes = state_report(0x01, 18);
        bytes[2] = 2;
        let report: StateMode = decode_exact(&bytes).unwrap();
        assert_eq!(report.status, 2);
    }

    /// A 4G reports its automatic sea clutter setting in byte 13 (#950):
    /// Harbor is Sea State 0, Offshore 1, and manual leaves Sea State alone.
    #[test]
    fn state_setup_sea_auto_reads_as_sea_state() {
        let sea_state = |sea_auto| {
            let mut bytes = state_report(0x02, 99);
            bytes[13] = sea_auto;
            let report: StateSetup = decode_exact(&bytes).unwrap();
            sea_state_of(report.sea_auto)
        };

        assert_eq!(sea_state(0), None, "manual");
        assert_eq!(sea_state(1), Some(0.), "harbor");
        assert_eq!(sea_state(2), Some(1.), "offshore");
    }

    #[test]
    fn state_report_of_wrong_length_is_rejected() {
        assert!(decode_exact::<StateMode>(&state_report(0x01, 17)).is_err());
        assert!(decode_exact::<StateMode>(&state_report(0x01, 19)).is_err());
    }

    #[test]
    fn state_report_with_other_sub_opcode_is_rejected() {
        assert!(decode_exact::<StateSetup>(&state_report(0x03, 99)).is_err());
    }

    #[test]
    fn state_setup_decodes_fields_at_their_offsets() {
        let mut bytes = state_report(0x02, 99);
        bytes[2..6].copy_from_slice(&1852i32.to_le_bytes());
        bytes[7] = 1;
        bytes[8] = 1;
        bytes[12] = 200;
        bytes[13] = 2;
        bytes[17..21].copy_from_slice(&(-5i32).to_le_bytes());
        bytes[22] = 77;
        bytes[34] = 2;
        bytes[38] = 3;
        bytes[42] = 1;

        let report: StateSetup = decode_exact(&bytes).unwrap();

        assert_eq!(report.range, 1852);
        assert_eq!(report.mode, 1);
        assert_eq!(report.gain_auto, 1);
        assert_eq!(report.gain, 200);
        assert_eq!(report.sea_auto, 2);
        assert_eq!(report.sea, -5);
        assert_eq!(report.rain, 77);
        assert_eq!(report.interference_rejection, 2);
        assert_eq!(report.target_expansion, 3);
        assert_eq!(report.target_boost, 1);
    }

    #[test]
    fn state_properties_decodes_fields_at_their_offsets() {
        let mut bytes = state_report(0x03, 129);
        bytes[14] = 0x01;
        bytes[16..18].copy_from_slice(&321u16.to_le_bytes());
        bytes[30..34].copy_from_slice(&23u32.to_le_bytes());
        bytes[34..38].copy_from_slice(&1234u32.to_le_bytes());
        bytes[42..46].copy_from_slice(&740_800u32.to_le_bytes());
        bytes[50..54].copy_from_slice(&3u32.to_le_bytes());
        bytes[54..58].copy_from_slice(&1u32.to_le_bytes());
        bytes[58] = b'J';
        bytes[122..126].copy_from_slice(&7u32.to_le_bytes());
        bytes[126] = 1;

        let report: StateProperties = decode_exact(&bytes).unwrap();

        assert_eq!(report.feature_flags, 0x01);
        assert_eq!(report.sw_build, 321);
        assert_eq!(report.scanner_type, 23);
        assert_eq!(report.transmit_time, 1234);
        assert_eq!(report.max_range, 740_800);
        assert_eq!(report.sw_version_major, 3);
        assert_eq!(report.sw_version_minor, 1);
        assert_eq!(report.build_date[0], b'J');
        assert_eq!(report.radar_protocol_version, 7);
        assert_eq!(report.scanner_detail_supported, 1);
    }

    /// 0xC403 of an RDR1021MD with a 2 kW radome (#1141).
    const PULSE_2KW_PROPERTIES: [u8; 129] = [
        0x03, 0xc4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x13, 0x14, 0x04, 0x00, 0x00, 0x18,
        0x02, 0x00, 0x00, 0x0b, 0x00, 0x00, 0x00, 0x02, 0x00, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x29, 0x00, 0x00, 0x00, 0x90, 0x5f, 0x01, 0x00, 0x00, 0x0b, 0x09,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x41, 0x00,
        0x70, 0x00, 0x72, 0x00, 0x20, 0x00, 0x20, 0x00, 0x38, 0x00, 0x20, 0x00, 0x32, 0x00, 0x30,
        0x00, 0x30, 0x00, 0x38, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x31, 0x00, 0x37, 0x00, 0x3a, 0x00, 0x34, 0x00, 0x30, 0x00, 0x3a, 0x00, 0x30, 0x00, 0x33,
        0x00, 0x20, 0x00, 0x31, 0x00, 0x39, 0x00, 0x34, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn a_2kw_pulse_radar_is_known_by_its_properties() {
        assert_eq!(reported_model(&PULSE_2KW_PROPERTIES), Some(Model::Pulse2kW));
        let report: StateProperties = decode_exact(&PULSE_2KW_PROPERTIES).unwrap();
        assert_eq!(report.max_range, 592_640, "32 nautical miles");
        assert_eq!((report.sw_version_major, report.sw_version_minor), (1, 7));
    }

    #[test]
    fn properties_left_empty_are_no_2kw_pulse_radar() {
        assert_eq!(
            reported_model(&state_report(0x03, 129)),
            Some(Model::Unknown)
        );
        assert_eq!(reported_model(&state_report(0x01, 18)), None);
    }

    /// The first spoke of the capture in #1141, with the radar on 1389 m. A
    /// spoke of a BR24 covers as much more than the range set.
    #[test]
    fn a_2kw_pulse_spoke_reads_as_a_br24_one() {
        let header = [
            0x18, 0x02, 0x20, 0x0e, 0x00, 0x44, 0x0d, 0x0e, 0x38, 0x05, 0x34, 0x92, 0x5b, 0x01,
            0x00, 0x01, 0xb4, 0x02, 0xe0, 0x56, 0x00, 0x80, 0x2b, 0xf3,
        ];
        let spoke = NavicoReportReceiver::validate_header(Model::Pulse2kW, &header, 0);
        assert_eq!(spoke, Some((2454, 668, None)));
        assert_eq!(
            spoke,
            NavicoReportReceiver::validate_header(Model::BR24, &header, 0)
        );
    }

    #[test]
    fn state_config_decodes_signed_offsets_and_blanking_sectors() {
        let mut bytes = state_report(0x04, 66);
        bytes[6..8].copy_from_slice(&(-15i16).to_le_bytes());
        bytes[10..14].copy_from_slice(&4500i32.to_le_bytes());
        bytes[19] = 3;
        bytes[20..22].copy_from_slice(&(-300i16).to_le_bytes());
        bytes[23..25].copy_from_slice(&150i16.to_le_bytes());
        // Third sector: 34 + 2 * 5
        bytes[44] = 1;
        bytes[45..47].copy_from_slice(&(-900i16).to_le_bytes());
        bytes[47..49].copy_from_slice(&900i16.to_le_bytes());

        let report: StateConfig = decode_exact(&bytes).unwrap();

        assert_eq!(report.bearing_alignment, -15);
        assert_eq!(report.antenna_height, 4500);
        assert_eq!(report.accent_light, 3);
        assert_eq!(report.antenna_forward, -300);
        assert_eq!(report.antenna_starboard, 150);
        assert_eq!(report.blanking[2].enabled, 1);
        assert_eq!(report.blanking[2].start_angle, -900);
        assert_eq!(report.blanking[2].end_angle, 900);
        assert_eq!(report.blanking[1].enabled, 0);
    }

    /// The time is read where a Navico plotter reads it, and in that status
    /// only: the bytes mean nothing to the plotter in any other.
    #[test]
    fn the_warm_up_time_is_read_while_the_radar_warms_up() {
        let mut bytes = HALO24_STATE_MODE;
        bytes[10..14].copy_from_slice(&25u32.to_le_bytes());
        let standby: StateMode = decode_exact(&bytes).unwrap();
        assert_eq!(standby.warmup_left(), None);

        bytes[2] = STATUS_WARMING_UP;
        let warming: StateMode = decode_exact(&bytes).unwrap();
        assert_eq!(warming.warmup_left(), Some(25));
    }

    // State reports captured from a HALO24 (testdata/pcap/navico-halo24.pcap.gz).
    const HALO24_STATE_MODE: [u8; 18] = [
        0x01, 0xc4, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x01,
    ];
    const HALO24_STATE_SETUP: [u8; 99] = [
        0x02, 0xc4, 0x16, 0x12, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x80, 0x01, 0x00,
        0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    const HALO24_STATE_PROPERTIES: [u8; 129] = [
        0x03, 0xc4, 0x01, 0x00, 0x07, 0x00, 0x1c, 0x00, 0x09, 0x00, 0x78, 0xc0, 0x00, 0x00, 0x05,
        0x58, 0x00, 0x00, 0x6f, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x10, 0x00, 0x00, 0x00, 0xf9, 0x0e, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x80, 0x90, 0x0d,
        0x00, 0x01, 0x00, 0x97, 0x00, 0x07, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x4f, 0x00,
        0x63, 0x00, 0x74, 0x00, 0x20, 0x00, 0x32, 0x00, 0x34, 0x00, 0x20, 0x00, 0x32, 0x00, 0x30,
        0x00, 0x32, 0x00, 0x35, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x30, 0x00, 0x30, 0x00, 0x3a, 0x00, 0x31, 0x00, 0x38, 0x00, 0x3a, 0x00, 0x32, 0x00, 0x37,
        0x00, 0x20, 0x00, 0x32, 0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
    ];
    const HALO24_STATE_CONFIG: [u8; 66] = [
        0x04, 0xc4, 0x00, 0x00, 0x00, 0x00, 0xde, 0x0d, 0x00, 0x00, 0x40, 0x1f, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0xf2, 0x03, 0x00, 0x54, 0x0b, 0x00, 0x14, 0x00, 0x00, 0x00,
        0xb4, 0x00, 0x00, 0x00, 0x01, 0x78, 0x0a, 0x7c, 0x0b, 0x00, 0x06, 0x0e, 0x0a, 0x00, 0x00,
        0xd4, 0x08, 0x50, 0x05, 0x00, 0xc8, 0x05, 0xe6, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn captured_halo24_state_mode_is_standby() {
        let report: StateMode = decode_exact(&HALO24_STATE_MODE).unwrap();
        assert_eq!(report.status, 1);
    }

    #[test]
    fn captured_halo24_state_setup_decodes() {
        let report: StateSetup = decode_exact(&HALO24_STATE_SETUP).unwrap();

        assert_eq!(report.range, 4630);
        assert_eq!(report.mode, 0);
        assert_eq!(report.gain_auto, 1);
        assert_eq!(report.gain, 128);
        assert_eq!(report.sea_auto, 1);
        assert_eq!(report.sea, 64);
        assert_eq!(report.rain, 0);
        assert_eq!(report.interference_rejection, 2);
        assert_eq!(report.target_expansion, 1);
        assert_eq!(report.target_boost, 0);
    }

    #[test]
    fn captured_halo24_state_properties_identify_the_radar() {
        let report: StateProperties = decode_exact(&HALO24_STATE_PROPERTIES).unwrap();

        assert_eq!(Model::from_scanner_type(report.scanner_type), Model::Halo24);
        assert_eq!(report.feature_flags, 0x05);
        assert_eq!(report.transmit_time, 3833);
        assert_eq!(report.warmup_time, 1);
        assert_eq!(report.max_range, 888_960);
        assert_eq!(
            (
                report.sw_version_major,
                report.sw_version_minor,
                report.sw_build
            ),
            (7, 2, 0)
        );
        assert_eq!(c_wide_string(&report.build_date), "Oct 24 2025");
        assert_eq!(c_wide_string(&report.build_time), "00:18:27 23");
        assert_eq!(report.radar_protocol_version, 2);
        assert_eq!(report.scanner_detail_supported, 0);
    }

    /// A radar without no-transmit sectors, such as a 4G, has its reported
    /// sector fields passed over instead of refused on every report, while a
    /// radar that has them still takes them.
    #[test]
    fn reported_sectors_without_controls_are_passed_over() {
        let report: StateConfig = decode_exact(&HALO24_STATE_CONFIG).unwrap();
        let args = clap::Parser::parse_from(["mayara-server"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let mut controls = super::super::settings::new("nav1234".to_string(), tx, &args, None);
        assert!(!controls.contains_key(&ControlId::NoTransmitSector1));

        set_reported_sectors(&controls, &report.blanking).unwrap();

        controls.add(
            new_sector(ControlId::NoTransmitSector1, -180., 180.)
                .wire_scale_factor(10., true)
                .wire_offset(-1.)
                .wire_units(Units::Degrees)
                .has_enabled(),
        );
        set_reported_sectors(&controls, &report.blanking).unwrap();
        let sector = controls.get(&ControlId::NoTransmitSector1).unwrap();
        assert_eq!(sector.enabled, Some(true));
    }

    /// The radar counts the alignment the other way round from mayara: a 4G
    /// turned its picture anticlockwise when it went up, a Fantom when it went
    /// down.
    #[test]
    fn a_reported_alignment_reads_the_other_way_round() {
        let args = clap::Parser::parse_from(["mayara-server"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let controls = super::super::settings::new("nav1234".to_string(), tx, &args, None);
        let mut report: StateConfig = decode_exact(&HALO24_STATE_CONFIG).unwrap();

        for (reported, expected) in [(0, 0.0), (3550, 5.0), (107, -10.7), (-15, 1.5)] {
            report.bearing_alignment = reported;
            controls
                .set_value(
                    &ControlId::BearingAlignment,
                    reported_alignment(&report).into(),
                )
                .unwrap();

            let shown = controls.get(&ControlId::BearingAlignment).unwrap();
            let degrees = shown.value.unwrap().to_degrees();
            assert!((degrees - expected).abs() < 1e-6, "{reported}: {degrees}");
        }
    }

    #[test]
    fn captured_halo24_state_config_decodes_installation() {
        let report: StateConfig = decode_exact(&HALO24_STATE_CONFIG).unwrap();

        assert_eq!(report.bearing_alignment, 3550);
        assert_eq!(report.antenna_height, 8000);
        assert_eq!(report.accent_light, 0);
        assert_eq!(report.antenna_forward, 1010);
        assert_eq!(report.antenna_starboard, 2900);
        let sectors: Vec<_> = report
            .blanking
            .iter()
            .map(|s| (s.enabled, s.start_angle, s.end_angle))
            .collect();
        assert_eq!(
            sectors,
            [
                (1, 2680, 2940),
                (0, 3590, 10),
                (0, 2260, 1360),
                (0, 1480, 230)
            ]
        );
    }

    /// Real spoke headers captured from a Broadband 3G dome, one per range the
    /// operator selected. A 3G uses the Gen3+ (4G-style) header, so
    /// `large_range` is 0x80 and the range lives in `small_range` at offset 12.
    const GEN3_SPOKE_HEADERS: [([u8; 24], u32); 3] = [
        (
            [
                0x18, 0x02, 0x98, 0x06, 0x00, 0x44, 0x80, 0x00, 0x2c, 0x0d, 0x00, 0x80, 0x84, 0x03,
                0xb6, 0x83, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0xa0,
            ],
            230,
        ),
        (
            [
                0x18, 0x02, 0xe7, 0x08, 0x00, 0x44, 0x80, 0x00, 0x71, 0x0c, 0x00, 0x80, 0x0c, 0x07,
                0x08, 0xa2, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0xa0,
            ],
            461,
        ),
        (
            [
                0x18, 0x02, 0xff, 0x0e, 0x00, 0x44, 0x80, 0x00, 0xa1, 0x08, 0x00, 0x80, 0xa0, 0x0c,
                0x05, 0xa7, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0xa0,
            ],
            827,
        ),
    ];

    #[test]
    fn gen3_spoke_header_decodes_real_range() {
        for (header, expected_range) in GEN3_SPOKE_HEADERS {
            let (range, _angle, _heading) =
                NavicoReportReceiver::validate_header(Model::Gen3, &header, 0)
                    .expect("3G spoke header must be accepted");
            assert_eq!(range, expected_range, "header {header:02x?}");
        }
    }

    /// Until 0xC403 reports the model there is no way to tell a BR24 header
    /// from a Gen3+ one, so no layout may be assumed.
    #[test]
    fn unknown_model_decodes_no_spoke() {
        for (header, _) in GEN3_SPOKE_HEADERS {
            assert!(
                NavicoReportReceiver::validate_header(Model::Unknown, &header, 0).is_none(),
                "header {header:02x?}"
            );
        }
    }

    /// Beyond what `small_range` holds, `large_range` scales it up: twice the
    /// `large_range` is twice the distance.
    #[test]
    fn large_range_scales_the_spoke_range() {
        let (mut header, range) = GEN3_SPOKE_HEADERS[0];
        header[6..8].copy_from_slice(&(2 * super::SMALL_RANGE_ONLY).to_le_bytes());
        let (doubled, _, _) =
            NavicoReportReceiver::validate_header(Model::Gen3, &header, 0).unwrap();
        assert_eq!(doubled, 460);
        assert_eq!(doubled / 2, range);
    }

    /// A 3G must not be decoded with the BR24 layout: that reads `small_range`
    /// and `rotation` as one 24-bit range, yielding ranges thousands of
    /// kilometres out that also change every spoke.
    #[test]
    fn gen3_is_not_decoded_as_br24() {
        for (header, expected_range) in GEN3_SPOKE_HEADERS {
            let (br24_range, _, _) =
                NavicoReportReceiver::validate_header(Model::BR24, &header, 0).unwrap();
            assert_ne!(br24_range, expected_range);
            assert!(br24_range > 1_000_000, "header {header:02x?}");
        }
    }

    fn doppler_legend() -> Legend {
        Legend {
            doppler_approaching: Some((20, 1)),
            doppler_receding: Some((21, 1)),
            doppler_rain: None,
            history_start: 22,
            low_return: 1,
            medium_return: 5,
            strong_return: 10,
            pixel_colors: 16,
            pixels: Vec::new(),
            static_background: None,
        }
    }

    #[test]
    fn doppler_wire_map_keeps_no_echo_transparent() {
        let lut = wire_to_legend(&doppler_legend());

        // No-echo (nibble 0) must map to legend index 0 (transparent), not a
        // visible colour — otherwise the whole background is painted.
        assert_eq!(lut[LookupDoppler::LowBoth as usize][0x00], 0);
        assert_eq!(lut[LookupDoppler::HighBoth as usize][0x00], 0);
        assert_eq!(lut[LookupDoppler::LowApproaching as usize][0x00], 0);
        assert_eq!(lut[LookupDoppler::HighApproaching as usize][0x00], 0);
    }

    #[test]
    fn doppler_wire_map_spreads_intensity_and_redirects_doppler() {
        let lut = wire_to_legend(&doppler_legend());

        // Intensities spread across the ramp so the strongest (0x0d) reaches
        // the top normal colour (index 15 = red), not a mid-ramp olive.
        assert_eq!(lut[LookupDoppler::LowBoth as usize][0x01], 2);
        assert_eq!(lut[LookupDoppler::LowBoth as usize][0x0d], 15);
        // 0x0e = receding, 0x0f = approaching, taken from the legend indices.
        assert_eq!(lut[LookupDoppler::LowBoth as usize][0x0e], 21);
        assert_eq!(lut[LookupDoppler::LowBoth as usize][0x0f], 20);
        // The high nibble carries the value in the top four bits.
        assert_eq!(lut[LookupDoppler::HighBoth as usize][0x10], 2);
        assert_eq!(lut[LookupDoppler::HighBoth as usize][0xd0], 15);
        assert_eq!(lut[LookupDoppler::HighBoth as usize][0xe0], 21);
        assert_eq!(lut[LookupDoppler::HighBoth as usize][0xf0], 20);

        // Approaching-only mode: 0x0f is approaching, and 0x0e (receding shown
        // as plain intensity) is the strongest normal colour, index 15.
        assert_eq!(lut[LookupDoppler::LowApproaching as usize][0x0f], 20);
        assert_eq!(lut[LookupDoppler::LowApproaching as usize][0x0e], 15);
        assert_eq!(lut[LookupDoppler::HighApproaching as usize][0xf0], 20);
        assert_eq!(lut[LookupDoppler::HighApproaching as usize][0xe0], 15);
    }

    #[test]
    fn empty_error_list_is_all_clear() {
        // The healthy steady state seen in every capture: 0xC611 count 0.
        let active = parse_radar_errors(&[0x11, 0xc6, 0x00]).unwrap();
        assert!(active.is_empty());
    }

    #[test]
    fn parses_active_error_codes() {
        // count 2: MotorNotRunning (0x10003) and PSUVoltage (0x10011), LE.
        let data = [
            0x11, 0xc6, 0x02, 0x03, 0x00, 0x01, 0x00, 0x11, 0x00, 0x01, 0x00,
        ];
        let active = parse_radar_errors(&data).unwrap();
        assert_eq!(active.len(), 2);
        assert!(active.contains(&0x1_0003));
        assert!(active.contains(&0x1_0011));
    }

    #[test]
    fn rejects_length_mismatch() {
        // count says 1 but no record bytes follow.
        assert!(parse_radar_errors(&[0x11, 0xc6, 0x01]).is_err());
        // truncated below the count byte.
        assert!(parse_radar_errors(&[0x11, 0xc6]).is_err());
    }

    #[test]
    fn known_and_unknown_error_names() {
        assert_eq!(error_name(0x1_0003), Some("Motor not running"));
        assert_eq!(error_name(0x0_0001), Some("Persistence corrupt"));
        assert_eq!(error_name(0x1_001E), Some("Tracking unavailable"));
        // Codes beyond the known enum (newer firmware) have no name.
        assert_eq!(error_name(0x1_001F), None);
        assert_eq!(error_name(0xDEAD), None);
    }
}
