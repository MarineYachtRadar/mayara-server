use anyhow::{Error, bail};
use deku::DekuRead;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddrV4;
use std::time::Duration;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_graceful_shutdown::SubsystemHandle;

use super::GarminRadarType;
use super::capabilities::GarminCapabilities;
use super::command::Command;
use super::discovery::{
    CDM_CONTROL_PORT, MSG_CDM_PRODUCT_DATA, build_product_data_request, parse_product_data,
};
use super::protocol::*;
use super::range_table;
use crate::Cli;
use crate::brand::CommandSender;
use crate::network;
use crate::radar::settings::{ControlId, ControlUpdate, ControlValue};
use crate::radar::spoke::GenericSpoke;
use crate::radar::{
    BYTE_LOOKUP_LENGTH, CommandOutcome, CommonRadar, DUAL_RANGE_A, DUAL_RANGE_B, DopplerMode,
    Legend, Power, RadarError, RadarInfo, SharedRadars, requested_power,
    transmit_claim_after_report, transmit_claim_after_request,
};
use crate::replay::RadarSocket;
use crate::util::{c_string, decode_head};
use serde_json::Value;

/// How often the receiver checks whether the radar should stand down; the
/// watchdog that decides it ticks at the same rate.
const STAND_DOWN_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// A silence after which a setting may have changed unheard: an HD radar
/// reports its state every five seconds, so it missed at least two.
const HD_SILENCE_LIMIT: Duration = Duration::from_secs(15);

/// A scalar setting report: the 8-byte GMN header followed by the value.
///
/// The radar sends the same logical setting as one, two or four bytes, and it
/// is the header's length field that says which — not the opcode. A packet
/// whose payload is shorter than the length it declares fails to decode
/// rather than reading past the end of the datagram.
#[derive(DekuRead, Debug, PartialEq)]
#[deku(endian = "little")]
struct ScalarReport {
    header: GmnHeader,
    #[deku(ctx = "header.payload_len")]
    value: ScalarValue,
}

#[derive(DekuRead, Debug, PartialEq)]
#[deku(
    ctx = "endian: deku::ctx::Endian, payload_len: u32",
    endian = "endian",
    id = "payload_len"
)]
enum ScalarValue {
    #[deku(id = "1")]
    U8(u8),
    #[deku(id = "2")]
    U16(u16),
    #[deku(id = "4")]
    U32(u32),
    /// A width we have no layout for. Reported as zero, as it always has been.
    #[deku(id_pat = "_")]
    Unknown,
}

impl ScalarValue {
    fn as_u32(&self) -> u32 {
        match *self {
            ScalarValue::U8(v) => v as u32,
            ScalarValue::U16(v) => v as u32,
            ScalarValue::U32(v) => v,
            ScalarValue::Unknown => 0,
        }
    }
}

/// The 36-byte header of an enhanced-protocol spoke; the samples follow it.
///
/// `scan_length` and `scan_length_i` repeat the sample count the radar is
/// about to send, and nothing explains why there are three of them; only
/// `scan_length_bytes` is used.
#[derive(DekuRead, Debug, PartialEq)]
#[deku(endian = "little")]
struct EnhancedSpokeHeader {
    _packet_type: u32,      //  0..4
    _payload_len: u32,      //  4..8
    _fill_1: [u8; 2],       //  8..10
    _scan_length: u16,      // 10..12
    angle: u16,             // 12..14, eighths of a degree
    _fill_2: [u8; 2],       // 14..16
    range_meters: u32,      // 16..20
    _display_meters: u32,   // 20..24
    range_indicator: u8,    // 24, 1 selects Range B on a dual-range radar
    _fill_3: u8,            // 25
    scan_length_bytes: u16, // 26..28
    _fills_4: [u8; 2],      // 28..30
    _scan_length_i: u32,    // 30..34
    _fills_5: [u8; 2],      // 34..36
}

/// The 52-byte header of an HD spoke packet, which carries
/// [`HD_SPOKES_PER_PACKET`] spokes' worth of 1-bit samples after it.
#[derive(DekuRead, Debug, PartialEq)]
#[deku(endian = "little")]
struct HdSpokeHeader {
    _packet_type: u32,    //  0..4
    _payload_len: u32,    //  4..8
    angle: u16,           //  8..10
    scan_length: u16,     // 10..12
    _u00: [u8; 4],        // 12..16
    settings: HdSettings, // 16..52
}

/// The 20-byte HD state report (`0x02A5`), of which the last 8 bytes are
/// measurements mayara does not use.
#[derive(DekuRead, Debug, PartialEq)]
#[deku(endian = "little")]
struct HdStateReport {
    _packet_type: u32,  //  0..4
    _payload_len: u32,  //  4..8
    scanner_state: u16, //  8..10
    /// Seconds left of the warm-up, or the error code in the fault state
    countdown_or_error: u8, // 10
}

/// The 48-byte HD settings report (`0x02A7`).
#[derive(DekuRead, Debug, PartialEq)]
#[deku(endian = "little")]
struct HdSettingsReport {
    _packet_type: u32,    //  0..4
    _payload_len: u32,    //  4..8
    status: u16,          //  8..10, `HD_SETTINGS_VALID` once the rest counts
    _u00: [u8; 2],        // 10..12
    settings: HdSettings, // 12..48
}

/// The settings of an HD radar, which it sends in its settings report and
/// again in the header of every spoke packet.
#[derive(DekuRead, Debug, PartialEq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
struct HdSettings {
    range_meters: u32,   //  0..4, one less than the range it means
    gain_level: u8,      //  4
    gain_auto: u8,       //  5
    _u00: [u8; 2],       //  6..8
    sea_level: u8,       //  8
    sea_mode: u8,        //  9, 0 = manual, 1..=3 = auto calm, moderate, rough
    _u01: [u8; 2],       // 10..12
    rain_level: u8,      // 12
    _u02: [u8; 3],       // 13..16
    front_of_boat: i16,  // 16..18, half degrees, 0..720 or signed
    ftc: u8,             // 18
    crosstalk_onoff: u8, // 19
    _u04: [u8; 8],       // 20..28
    scan_speed: u8,      // 28
    _u05: [u8; 7],       // 29..36
}

impl HdSettings {
    fn range_meters(&self) -> Result<u32, Error> {
        match self.range_meters.checked_add(1) {
            Some(range) => Ok(range),
            None => bail!("HD range out of bounds: {}", self.range_meters),
        }
    }

    /// The bearing alignment in half degrees, -360 to +360.
    fn bearing_alignment(&self) -> i16 {
        const FULL_CIRCLE: i16 = HD_SPOKES_PER_REVOLUTION as i16;

        if self.front_of_boat >= FULL_CIRCLE / 2 {
            self.front_of_boat - FULL_CIRCLE
        } else {
            self.front_of_boat
        }
    }
}

/// Lookup table for converting raw wire pixel values to legend indices.
/// For xHD, values are halved to make room for special legend entries.
type WireToLegendTable = [u8; BYTE_LOOKUP_LENGTH];

/// An enhanced-protocol angle in degrees, to the radar's own 1/32°.
fn xhd_degrees(raw: i32) -> f64 {
    f64::from(raw) / f64::from(DEGREE_SCALE)
}

fn wire_to_legend(legend: &Legend, is_xhd: bool, doppler: bool) -> WireToLegendTable {
    let mut lookup = [0u8; BYTE_LOOKUP_LENGTH];

    if is_xhd {
        if doppler {
            // Fantom with MotionScope: the 256 wire values are split:
            //   0x00–0xEF (0–239)   → normal intensity, halved to 0–119
            //   0xF0–0xF7 (240–247) → receding, 4 legend indices
            //   0xF8–0xFF (248–255) → approaching, 4 legend indices
            let (appr_start, appr_count) = legend.doppler_approaching.unwrap_or((0, 0));
            let (recv_start, recv_count) = legend.doppler_receding.unwrap_or((0, 0));
            for (j, slot) in lookup.iter_mut().enumerate() {
                let jb = j as u8;
                *slot = if jb >= DOPPLER_APPROACHING_START {
                    // Approaching band: map 8 wire sub-levels to `appr_count`
                    // legend entries via integer division.
                    let sub = jb - DOPPLER_APPROACHING_START;
                    let idx = if appr_count > 0 {
                        sub * appr_count / 8
                    } else {
                        0
                    };
                    appr_start + idx
                } else if jb >= DOPPLER_RECEDING_START {
                    // Receding band: 8 wire sub-levels → `recv_count` entries.
                    let sub = jb - DOPPLER_RECEDING_START;
                    let idx = if recv_count > 0 {
                        sub * recv_count / 8
                    } else {
                        0
                    };
                    recv_start + idx
                } else {
                    // Normal intensity, halved.
                    jb / 2
                };
            }
        } else {
            // without Doppler: divide by 2 to make room for legend values
            for (j, slot) in lookup.iter_mut().enumerate() {
                *slot = (j / 2) as u8;
            }
        }
    } else {
        // HD: binary data, no transformation needed
        for (j, slot) in lookup.iter_mut().enumerate() {
            *slot = j as u8;
        }
    }

    lookup
}

/// The Doppler mode for a reported MotionScope value. MotionScope is on or
/// off; on marks approaching and receding echoes alike.
fn motionscope_mode(value: u32) -> DopplerMode {
    if value == 1 {
        DopplerMode::Both
    } else {
        DopplerMode::None
    }
}

/// Per-range mutable state. In single-range mode there's one of these;
/// in dual-range mode there's one for Range A and one for Range B.
struct RangeState {
    range_meters: u32,
    doppler: DopplerMode,
    gain_level: u32,
    gain_auto: bool,
    wire_to_legend: WireToLegendTable,
}

impl RangeState {
    /// Take the MotionScope mode the radar reported for this range. A new
    /// mode rebuilds the lookup table, so spoke data in the 0xF0–0xFF
    /// Doppler range maps to the right legend entries. Returns whether the
    /// mode changed.
    fn set_doppler(&mut self, mode: DopplerMode, legend: &Legend, is_xhd: bool) -> bool {
        if mode == self.doppler {
            return false;
        }
        self.doppler = mode;
        self.wire_to_legend = wire_to_legend(legend, is_xhd, mode != DopplerMode::None);
        true
    }
}

/// A transmit command of ours that the radar's reports may not reflect yet.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Unconfirmed {
    /// We stopped the radar and it has not reported that it did. A transmit
    /// it reported before is not a plotter's.
    Standby,
    /// We started the radar again before that report, so it may still come.
    Restart,
}

pub(crate) struct GarminReportReceiver {
    common: CommonRadar,
    common_b: Option<CommonRadar>,
    command_sender_b: Option<Command>,
    radar_type: GarminRadarType,
    report_socket: Option<RadarSocket>,
    data_socket: Option<RadarSocket>,
    /// Asks the radar for its product data, which carries its model name;
    /// closed once the answer is in.
    cdm_socket: Option<tokio::net::UdpSocket>,
    command_sender: Option<Command>,
    reported_unknown: HashMap<u32, bool>,
    /// The dual-range id a client asked to Transmit through mayara,
    /// while that transmit is still ours to stand down. A Garmin radar keeps
    /// transmitting until a client tells it to stop and does nothing on losing
    /// its CDM peers but stop broadcasting spokes (research/garmin/
    /// gmr-xhd-firmware.md), so standing down means sending Standby ourselves,
    /// and only for a transmit that was ours: an MFD's transmit is never
    /// touched. Both ranges share the scanner, so this is one fact for it.
    transmit_is_ours: Option<i32>,
    /// The scanner's last reported transmit state and whether it runs both
    /// ranges (`MSG_RANGE_MODE`). The radar reports transmit once for the
    /// whole scanner, so Range B's power is derived from the two.
    reported_power: Option<Power>,
    /// Whether the radar has transmit switched on (`MSG_TRANSMIT_MODE`). This
    /// follows a command at once; the scanner state takes a moment.
    transmit_is_on: bool,
    unconfirmed: Option<Unconfirmed>,
    dual_range: bool,
    /// Whether mayara switched the radar to dual range, and so has to switch
    /// it back. A plotter's dual range is left alone, unless a client stops
    /// Range B itself.
    dual_range_is_ours: bool,

    range_a: RangeState,
    range_b: Option<RangeState>,

    /// Capability bitmap for the connected radar.
    capabilities: GarminCapabilities,
    capabilities_seen: bool,

    /// Whether the radar's broadcast range table has been applied.
    range_table_seen: bool,

    /// Whether an HD radar has told us its settings, and whether to ask for
    /// them now. It sends them only when they change or when asked.
    hd_settings_seen: bool,
    hd_settings_wanted: bool,
    /// The error code an HD radar in its fault state reports
    hd_error: Option<u8>,

    // No-transmit sector state (antenna-level, not per-range).
    no_tx_1: PendingNoTxSector,
    no_tx_2: PendingNoTxSector,
}

/// Per-zone aggregation state for the no-transmit sector messages.
#[derive(Default)]
struct PendingNoTxSector {
    enabled: Option<bool>,
    start: Option<f64>,
    end: Option<f64>,
}

/// Selector for the two no-transmit zones. Zone 1 (`0x093f..0x0941`)
/// is supported by every xHD; zone 2 (`0x096a..0x096c`) only by Fantom
/// Pro and other multi-zone radars that advertise capability bit
/// `cap::NO_TX_ZONE_2_MODE` in `0x09B1`.
#[derive(Copy, Clone, Debug)]
enum NoTxZone {
    One,
    Two,
}

impl NoTxZone {
    fn number(self) -> u8 {
        match self {
            NoTxZone::One => 1,
            NoTxZone::Two => 2,
        }
    }

    fn control_id(self) -> ControlId {
        match self {
            NoTxZone::One => ControlId::NoTransmitSector1,
            NoTxZone::Two => ControlId::NoTransmitSector2,
        }
    }
}

impl GarminReportReceiver {
    pub(crate) fn new(args: &Cli, info: RadarInfo, radars: SharedRadars) -> GarminReportReceiver {
        let key = info.key();

        let replay = args.is_replay();
        log::debug!(
            "{}: Creating GarminReportReceiver with args {:?}",
            key,
            args
        );

        // Detect radar type from spoke count
        let radar_type = if info.spokes_per_revolution > 720 {
            GarminRadarType::XHD
        } else {
            GarminRadarType::HD
        };

        let command_sender = Some(Command::new(radar_type, info.send_command_addr));

        let control_update_rx = info.control_update_subscribe();
        let arpa_tx = radars.get_arpa_tx();

        let wire_to_legend = wire_to_legend(
            &info.get_legend(),
            radar_type == GarminRadarType::XHD,
            false,
        );

        let mut common =
            CommonRadar::new(args, key, info, radars, control_update_rx, replay, arpa_tx);
        // Coalesce ~1/32 of a revolution of spokes per broadcast.
        // Garmin Fantom is 1 spoke / UDP and xHD is 4 spokes / UDP, so
        // batching cuts compression / WebSocket-framing cycles by a
        // factor matching `spokes_per_revolution.div_ceil(32)`.
        let target = common.info.spokes_per_revolution.div_ceil(32) as usize;
        common.set_spoke_batch_threshold(target);

        let capabilities = match radar_type {
            GarminRadarType::HD => GarminCapabilities::for_legacy_hd(),
            _ => GarminCapabilities::empty(),
        };

        GarminReportReceiver {
            common,
            common_b: None,
            command_sender_b: None,
            radar_type,
            report_socket: None,
            data_socket: None,
            cdm_socket: None,
            command_sender,
            reported_unknown: HashMap::new(),
            transmit_is_ours: None,
            reported_power: None,
            transmit_is_on: false,
            unconfirmed: None,
            dual_range: false,
            dual_range_is_ours: false,
            range_a: RangeState {
                range_meters: 0,
                doppler: DopplerMode::None,
                gain_level: 0,
                gain_auto: false,
                wire_to_legend,
            },
            range_b: None,
            capabilities,
            capabilities_seen: matches!(radar_type, GarminRadarType::HD),
            range_table_seen: false,
            hd_settings_seen: false,
            hd_settings_wanted: false,
            hd_error: None,
            no_tx_1: PendingNoTxSector::default(),
            no_tx_2: PendingNoTxSector::default(),
        }
    }

    /// Attach a Range B receiver for dual-range mode. Called by the
    /// locator after constructing the second RadarInfo.
    pub(crate) fn set_range_b(&mut self, args: &Cli, info: RadarInfo, radars: SharedRadars) {
        let key = info.key();
        let replay = args.is_replay();
        let control_update_rx = info.control_update_subscribe();
        let arpa_tx = radars.get_arpa_tx();
        let wire_to_legend = wire_to_legend(
            &info.get_legend(),
            self.radar_type == GarminRadarType::XHD,
            false,
        );
        let command_sender_b = Some(Command::new_range_b(
            self.radar_type,
            info.send_command_addr,
        ));

        let mut common_b =
            CommonRadar::new(args, key, info, radars, control_update_rx, replay, arpa_tx);
        let target = common_b.info.spokes_per_revolution.div_ceil(32) as usize;
        common_b.set_spoke_batch_threshold(target);
        self.common_b = Some(common_b);
        self.command_sender_b = command_sender_b;
        self.range_b = Some(RangeState {
            range_meters: 0,
            doppler: DopplerMode::None,
            gain_level: 0,
            gain_auto: false,
            wire_to_legend,
        });
        self.publish_range_b_power();
    }

    async fn start_sockets(&mut self) -> io::Result<()> {
        // Report socket (239.254.2.0:50100)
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
            }
            Err(e) => {
                log::debug!(
                    "{}: {} via {}: create multicast failed: {}",
                    self.common.key,
                    self.common.info.report_addr,
                    self.common.info.nic_addr,
                    e
                );
                return Err(e);
            }
        }

        // uses a separate data socket
        if self.radar_type == GarminRadarType::XHD {
            match network::create_udp_listen(
                &self.common.info.spoke_data_addr,
                &self.common.info.nic_addr,
                network::SocketType::Multicast,
            ) {
                Ok(socket) => {
                    self.data_socket = Some(socket);
                    log::debug!(
                        "{}: {} via {}: listening for data",
                        self.common.key,
                        self.common.info.spoke_data_addr,
                        self.common.info.nic_addr
                    );
                }
                Err(e) => {
                    log::debug!(
                        "{}: {} via {}: create data multicast failed: {}",
                        self.common.key,
                        self.common.info.spoke_data_addr,
                        self.common.info.nic_addr,
                        e
                    );
                    return Err(e);
                }
            }
        }

        self.request_product_data().await;

        Ok(())
    }

    /// Ask the radar for its product data. It multicasts that only while
    /// booting; a radar that is already up answers a request on the unicast
    /// CDM port, and only there.
    async fn request_product_data(&mut self) {
        if crate::replay::is_active() {
            return;
        }
        let local = SocketAddrV4::new(self.common.info.nic_addr, CDM_CONTROL_PORT);
        let radar = SocketAddrV4::new(*self.common.info.addr.ip(), CDM_CONTROL_PORT);
        let socket = match connected_cdm_socket(local, radar) {
            Ok(socket) => socket,
            Err(e) => {
                log::debug!("{}: cannot ask the radar its name: {}", self.common.key, e);
                return;
            }
        };
        if let Err(e) = socket.send(&build_product_data_request()).await {
            log::debug!("{}: cannot ask the radar its name: {}", self.common.key, e);
            return;
        }
        self.cdm_socket = Some(socket);
    }

    /// Ask an HD radar for its settings report.
    async fn request_hd_settings(&mut self) {
        if crate::replay::is_active() {
            return;
        }
        if let Some(sender) = self.command_sender.as_mut()
            && let Err(e) = sender.request_settings_hd().await
        {
            log::debug!("{}: cannot ask for settings: {}", self.common.key, e);
        }
    }

    /// Take the radar's model name from its product data. True once it is in.
    fn process_cdm_reply(&mut self, packet: &[u8]) -> bool {
        let Some(name) = model_name_in_cdm_reply(packet) else {
            return false;
        };
        log::info!("{}: the radar calls itself '{}'", self.common.key, name);
        if let Some(cb) = self.common_b.as_mut() {
            rename(cb, format!("{} B", name));
        }
        rename(&mut self.common, name);
        true
    }

    async fn socket_loop(&mut self, subsys: &SubsystemHandle) -> Result<(), RadarError> {
        log::debug!(
            "{}: listening for reports (type={}, report_socket={}, data_socket={})",
            self.common.key,
            self.radar_type,
            self.report_socket.is_some(),
            self.data_socket.is_some()
        );
        let mut report_buf = Vec::with_capacity(10000);
        let mut data_buf = Vec::with_capacity(10000);
        let mut stand_down_check = Instant::now() + STAND_DOWN_CHECK_INTERVAL;

        loop {
            tokio::select! {
                _ = subsys.on_shutdown_requested() => {
                    log::debug!("{}: shutdown", self.common.key);
                    return Err(RadarError::Shutdown);
                },
                _ = sleep_until(stand_down_check) => {
                    stand_down_check = Instant::now() + STAND_DOWN_CHECK_INTERVAL;
                    if self.common.info.stand_down() {
                        self.stand_down_our_transmit().await;
                    }
                },
                r = async {
                    if let Some(sock) = self.report_socket.as_mut() {
                        sock.recv_buf_from(&mut report_buf).await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    match r {
                        Ok((_len, _addr)) => {
                            // The report stream is shared by both ranges of a
                            // dual-range radar, so a report keeps both alive.
                            self.note_silence(self.common.info.input_silence());
                            self.common.info.mark_input();
                            if let Some(ref cb) = self.common_b {
                                cb.info.mark_input();
                            }
                            if let Err(e) = self.process_report(&report_buf) {
                                log::error!("{}: {}", self.common.key, e);
                            }
                            report_buf.clear();
                            if std::mem::take(&mut self.hd_settings_wanted) {
                                self.request_hd_settings().await;
                            }
                        }
                        Err(e) => {
                            log::error!("{}: receive error: {}", self.common.key, e);
                            return Err(RadarError::Io(e));
                        }
                    }
                },
                r = async {
                    if let Some(sock) = self.data_socket.as_mut() {
                        sock.recv_buf_from(&mut data_buf).await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    match r {
                        Ok((_len, _addr)) => {
                            if let Err(e) = self.process_data(&data_buf) {
                                log::error!("{}: {}", self.common.key, e);
                            }
                            data_buf.clear();
                        }
                        Err(e) => {
                            log::error!("{}: receive error: {}", self.common.key, e);
                            return Err(RadarError::Io(e));
                        }
                    }
                },
                r = async {
                    if let Some(sock) = self.cdm_socket.as_ref() {
                        let mut buf = [0u8; CDM_REPLY_MAX];
                        sock.recv(&mut buf).await.map(|len| buf[..len].to_vec())
                    } else {
                        std::future::pending().await
                    }
                } => {
                    match r {
                        Ok(packet) => {
                            if self.process_cdm_reply(&packet) {
                                self.cdm_socket = None;
                            }
                        }
                        Err(_) => self.cdm_socket = None,
                    }
                },
                r = self.common.control_update_rx.recv() => {
                    match r {
                        Err(_) => {},
                        Ok(cv) => {
                            self.process_range_a_request(cv).await;
                        },
                    }
                },
                Some(r) = conditional_recv(&mut self.common_b) => {
                    match r {
                        Err(_) => {},
                        Ok(cv) => {
                            self.process_range_b_request(cv).await;
                        },
                    }
                }
            }
        }
    }

    async fn process_range_a_request(&mut self, request: ControlUpdate) {
        let power = requested_power(&request.control_value);
        let claim = transmit_claim_after_request(
            self.transmit_is_ours,
            DUAL_RANGE_A,
            &request.control_value,
        );
        let outcome = self
            .common
            .process_control_update(request, &mut self.command_sender)
            .await;
        if !matches!(outcome, Ok(CommandOutcome::Done)) {
            return;
        }
        if let Some(power) = power {
            self.note_requested_transmit(power == Power::Transmit);
        }
        self.transmit_is_ours = claim;
        if power.is_some_and(|p| p != Power::Transmit) {
            self.end_our_dual_range().await;
        }
    }

    async fn process_range_b_request(&mut self, request: ControlUpdate) {
        let (Some(common_b), Some(sender)) = (&mut self.common_b, &mut self.command_sender_b)
        else {
            return;
        };
        // The radar reports one transmit for both ranges. It is Range A's
        // unless it was started for Range B, or is one we just stopped.
        let range_a_transmits = self.unconfirmed != Some(Unconfirmed::Standby)
            && match self.transmit_is_ours {
                Some(range) => range == DUAL_RANGE_A,
                None => self.transmit_is_on,
            };
        let claim = if range_a_transmits {
            self.transmit_is_ours
        } else {
            transmit_claim_after_request(
                self.transmit_is_ours,
                DUAL_RANGE_B,
                &request.control_value,
            )
        };
        sender.range_a_transmits = range_a_transmits;
        let outcome = common_b
            .process_control_update(request, &mut self.command_sender_b)
            .await;
        // Even of a request that failed, a command may have been sent.
        let sent = self
            .command_sender_b
            .as_mut()
            .map(|sender| std::mem::take(&mut sender.sent))
            .unwrap_or_default();
        if let Some(on) = sent.transmit {
            self.note_requested_transmit(on);
        }
        match sent.dual_range {
            Some(true) => self.dual_range_is_ours |= !self.dual_range,
            Some(false) => self.note_requested_single_range(),
            None => {}
        }
        if !matches!(outcome, Ok(CommandOutcome::Done)) {
            return;
        }
        self.transmit_is_ours = claim;
    }

    /// We sent the radar a transmit command. One already in standby does not
    /// confirm that it stopped, so there is nothing to wait for then.
    fn note_requested_transmit(&mut self, on: bool) {
        let may_transmit = self.transmit_is_on || self.transmit_is_ours.is_some();
        self.unconfirmed = match (on, self.unconfirmed) {
            (false, None) if !may_transmit => None,
            (false, _) => Some(Unconfirmed::Standby),
            (true, Some(_)) => Some(Unconfirmed::Restart),
            (true, None) => None,
        };
    }

    /// The radar reports that it transmits, which ends the wait for a restart.
    fn note_restarted(&mut self) {
        if self.unconfirmed == Some(Unconfirmed::Restart) {
            self.unconfirmed = None;
        }
    }

    /// We sent the radar to single range. Its report of that may come after
    /// a client has started Range B again, and must not end that dual range.
    fn note_requested_single_range(&mut self) {
        self.dual_range_is_ours = false;
        self.dual_range = false;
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
            Ok(()) => self.note_requested_single_range(),
            Err(e) => log::warn!("{}: single range request failed: {}", self.common.key, e),
        }
    }

    pub(super) async fn run(mut self, subsys: &mut SubsystemHandle) -> Result<(), RadarError> {
        loop {
            if let Err(e) = self.start_sockets().await {
                log::warn!("{}: Failed to start sockets: {}", self.common.key, e);
                sleep(Duration::from_millis(1000)).await;
                continue;
            }

            match self.socket_loop(subsys).await {
                Err(RadarError::Shutdown) => {
                    return Ok(());
                }
                _ => self.drop_sockets(),
            }

            sleep(Duration::from_millis(1000)).await;
        }
    }

    /// Forgets the connection, and with it that an HD radar told us its
    /// settings: a change made while we were not listening went unheard.
    fn drop_sockets(&mut self) {
        self.report_socket = None;
        self.data_socket = None;
        self.cdm_socket = None;
        self.hd_settings_seen = false;
    }

    /// Has an HD radar tell its settings again when it was silent for long
    /// before this report: it lost power, or we lost the network.
    fn note_silence(&mut self, silence: Duration) {
        if silence >= HD_SILENCE_LIMIT {
            self.hd_settings_seen = false;
        }
    }

    fn process_report(&mut self, data: &[u8]) -> Result<(), Error> {
        if data.len() < GMN_HEADER_LEN {
            bail!("Report too short: {} bytes", data.len());
        }

        let header: GmnHeader = decode_head(data)?;

        log::trace!(
            "{}: Report packet_type={:04X} len={}",
            self.common.key,
            header.packet_type,
            header.payload_len
        );

        match header.packet_type {
            // HD spoke data (on same port as reports)
            MSG_HD_SPOKE if self.radar_type == GarminRadarType::HD => {
                self.process_hd_spoke(data)?;
            }
            MSG_HD_STATE if self.radar_type == GarminRadarType::HD => {
                self.process_hd_state(data)?;
            }
            MSG_HD_SETTINGS if self.radar_type == GarminRadarType::HD => {
                self.process_hd_settings(data)?;
            }
            // status reports
            MSG_RPM_MODE => self.process_scan_speed(data)?,
            // 0x0918 (current transmit mode) and 0x0919 (set transmit mode)
            // both report the radar's transmit state. Treat them
            // identically — the radar broadcasts both, and the MFD
            // pulls the same handler off either ID.
            MSG_TRANSMIT_MODE | MSG_TRANSMIT_MODE_CURRENT => self.process_transmit_state(data)?,
            MSG_DITHER_MODE => self.process_dither_mode(data)?,
            MSG_RANGE_MODE => self.process_range_mode(data)?,
            MSG_RANGE_A => self.process_range(data)?,
            MSG_AFC_MODE => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: AFC mode: {}", self.common.key, v);
                // 0=manual, 1=auto → map to Tune auto flag
                self.common
                    .set_value_auto(&ControlId::Tune, 0.0, if v == 1 { 1 } else { 0 });
            }
            MSG_AFC_SETTING => self.process_afc_setting(data)?,
            MSG_AFC_COARSE => self.process_afc_coarse(data)?,
            MSG_AFC_TUNING_MODE => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: AFC tuning mode: {}", self.common.key, v);
            }
            MSG_AFC_PROGRESS => self.process_afc_progress(data)?,
            MSG_PARK_POSITION => {
                let v = self.extract_xhd_value(data)? as i32;
                let degrees = xhd_degrees(v);
                log::debug!("{}: park position: {} deg", self.common.key, degrees);
                self.common.set_value(&ControlId::ParkPosition, degrees);
            }
            MSG_ANTENNA_SIZE => self.process_antenna_size(data)?,
            MSG_TRANSMIT_POWER => self.process_transmit_power(data)?,
            MSG_INPUT_VOLTAGE => self.process_input_voltage(data)?,
            MSG_HEATER_VOLTAGE => self.process_heater_voltage(data)?,
            MSG_HIGH_VOLTAGE => self.process_high_voltage(data)?,
            MSG_TRANSMIT_CURRENT => self.process_transmit_current(data)?,
            MSG_SYSTEM_TEMPERATURE => self.process_system_temperature(data)?,
            MSG_OPERATION_TIME => self.process_operation_time(data)?,
            MSG_MODULATOR_TIME => self.process_modulator_time(data)?,
            MSG_TRANSMIT_TIME => self.process_transmit_time_total(data)?,
            MSG_RANGE_A_GAIN_MODE => self.process_gain_mode(data)?,
            MSG_RANGE_A_GAIN => self.process_gain_level(data)?,
            MSG_RANGE_A_AUTO_LEVEL => self.process_gain_auto_level(data)?,
            MSG_BEARING_ALIGNMENT => self.process_bearing_alignment(data)?,
            MSG_NOISE_BLANKER => self.process_crosstalk(data)?,
            MSG_RANGE_A_RAIN_MODE => self.process_rain_mode(data)?,
            MSG_RANGE_A_RAIN_GAIN => self.process_rain_level(data)?,
            MSG_RANGE_A_SEA_MODE => self.process_sea_mode(data)?,
            MSG_RANGE_A_SEA_GAIN => self.process_sea_level(data)?,
            MSG_RANGE_A_SEA_STATE => self.process_sea_auto_level(data)?,
            MSG_NO_TX_ZONE_1_MODE => self.process_no_tx_1_mode(data)?,
            MSG_NO_TX_ZONE_1_START => self.process_no_tx_1_start(data)?,
            MSG_NO_TX_ZONE_1_STOP => self.process_no_tx_1_stop(data)?,
            MSG_NO_TX_ZONE_2_MODE => self.process_no_tx_2_mode(data)?,
            MSG_NO_TX_ZONE_2_START => self.process_no_tx_2_start(data)?,
            MSG_NO_TX_ZONE_2_STOP => self.process_no_tx_2_stop(data)?,
            // Range B per-range reports — route to common_b / range_b
            MSG_RANGE_B => self.process_range_b_range(data)?,
            MSG_RANGE_B_GAIN_MODE => self.process_range_b_gain_mode(data)?,
            MSG_RANGE_B_GAIN => self.process_range_b_gain_level(data)?,
            MSG_RANGE_B_RADAR_MODE => self.process_range_b_gain_auto_level(data)?,
            MSG_RANGE_B_RAIN_MODE => self.process_range_b_rain_mode(data)?,
            MSG_RANGE_B_RAIN_GAIN => self.process_range_b_rain_level(data)?,
            MSG_RANGE_B_SEA_MODE => self.process_range_b_sea_mode(data)?,
            MSG_RANGE_B_SEA_GAIN => self.process_range_b_sea_level(data)?,
            MSG_RANGE_B_SEA_STATE => self.process_range_b_sea_auto_level(data)?,
            MSG_RANGE_A_DOPPLER_MODE => self.process_scan_mode(data)?,
            MSG_RANGE_B_DOPPLER_MODE => self.process_range_b_scan_mode(data)?,
            MSG_RANGE_A_DOPPLER_SENSITIVITY => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: doppler sensitivity A: {}", self.common.key, v);
                self.common
                    .set_value(&ControlId::DopplerSensitivity, v as f64);
            }
            MSG_RANGE_B_DOPPLER_SENSITIVITY => {
                self.with_range_b(data, |common, _rs, d| {
                    let v = Self::extract_value(d)?;
                    log::debug!("{}: doppler sensitivity B: {}", common.key, v);
                    common.set_value(&ControlId::DopplerSensitivity, v as f64);
                    Ok(())
                })?;
            }
            MSG_DEFAULT_DOPPLER_SENSITIVITY => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: default doppler sensitivity: {}", self.common.key, v);
            }
            // Transmit channel (Fantom Pro)
            MSG_TRANSMIT_CHANNEL_MODE => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: transmit channel mode: {}", self.common.key, v);
                // 0=manual, 1=auto. The mode arrives without a channel beside
                // it, and the channel numbers start at 1, so setting the auto
                // flag through a value-bearing call would offer 0 and have the
                // whole update refused for being below the minimum. The channel
                // itself comes from MSG_TRANSMIT_CHANNEL_SELECT below.
                let _ = self
                    .common
                    .info
                    .controls
                    .set_auto_state(&ControlId::TransmitChannel, v == 1);
            }
            MSG_TRANSMIT_CHANNEL_SELECT => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: transmit channel select: {}", self.common.key, v);
                self.common.set_value(&ControlId::TransmitChannel, v as f64);
            }
            MSG_TRANSMIT_CHANNEL_MAX => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: transmit channel max: {}", self.common.key, v);
            }
            // Pulse expansion (xHD2+)
            MSG_RANGE_A_PULSE_EXPANSION => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: pulse expansion A: {}", self.common.key, v);
                self.common.set_value(&ControlId::TargetExpansion, v as f64);
            }
            MSG_RANGE_B_PULSE_EXPANSION => {
                self.with_range_b(data, |common, _rs, d| {
                    let v = Self::extract_value(d)?;
                    log::debug!("{}: pulse expansion B: {}", common.key, v);
                    common.set_value(&ControlId::TargetExpansion, v as f64);
                    Ok(())
                })?;
            }
            // Target size mode (xHD2/Fantom)
            MSG_RANGE_A_TARGET_SIZE => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: target size A: {}", self.common.key, v);
                self.common.set_value(&ControlId::TargetBoost, v as f64);
            }
            MSG_RANGE_B_TARGET_SIZE => {
                self.with_range_b(data, |common, _rs, d| {
                    let v = Self::extract_value(d)?;
                    log::debug!("{}: target size B: {}", common.key, v);
                    common.set_value(&ControlId::TargetBoost, v as f64);
                    Ok(())
                })?;
            }
            // Scan average (xHD3/Fantom Pro)
            MSG_RANGE_A_SCAN_AVERAGE_MODE => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: scan average mode A: {}", self.common.key, v);
                self.common.set_value(&ControlId::ScanAverageMode, v as f64);
            }
            MSG_RANGE_B_SCAN_AVERAGE_MODE => {
                self.with_range_b(data, |common, _rs, d| {
                    let v = Self::extract_value(d)?;
                    log::debug!("{}: scan average mode B: {}", common.key, v);
                    common.set_value(&ControlId::ScanAverageMode, v as f64);
                    Ok(())
                })?;
            }
            MSG_RANGE_A_SCAN_AVERAGE_SENSITIVITY => {
                let v = self.extract_xhd_value(data)?;
                log::debug!("{}: scan average sensitivity A: {}", self.common.key, v);
                self.common
                    .set_value(&ControlId::ScanAverageSensitivity, v as f64);
            }
            MSG_RANGE_B_SCAN_AVERAGE_SENSITIVITY => {
                self.with_range_b(data, |common, _rs, d| {
                    let v = Self::extract_value(d)?;
                    log::debug!("{}: scan average sensitivity B: {}", common.key, v);
                    common.set_value(&ControlId::ScanAverageSensitivity, v as f64);
                    Ok(())
                })?;
            }
            MSG_SENTRY_MODE => self.process_timed_idle_mode(data)?,
            MSG_SENTRY_STANDBY_TIME => self.process_timed_idle_time(data)?,
            MSG_SENTRY_TRANSMIT_TIME => self.process_timed_run_time(data)?,
            MSG_SCANNER_STATE => self.process_scanner_state(data)?,
            MSG_STATE_CHANGE => self.process_state_change(data)?,
            MSG_ERROR_MESSAGE => self.process_message(data)?,
            MSG_CAPABILITY => self.process_capability(data)?,
            MSG_RANGE_TABLE => self.process_range_table(data)?,
            _ => {
                if !self.reported_unknown.contains_key(&header.packet_type) {
                    log::debug!(
                        "{}: Unknown report packet_type={:04X} len={}",
                        self.common.key,
                        header.packet_type,
                        header.payload_len
                    );
                    self.reported_unknown.insert(header.packet_type, true);
                }
            }
        }

        Ok(())
    }

    fn process_data(&mut self, data: &[u8]) -> Result<(), Error> {
        let header: EnhancedSpokeHeader = decode_head(data)?;

        // In dual-range mode, the range indicator selects which CommonRadar /
        // RangeState receives the spoke.
        if header.range_indicator == 1 {
            if let (Some(common_b), Some(rs)) = (&mut self.common_b, &mut self.range_b) {
                Self::process_spoke_for(common_b, rs, &header, data)?;
            }
        } else {
            Self::process_spoke_for(&mut self.common, &mut self.range_a, &header, data)?;
        }

        Ok(())
    }

    fn process_hd_spoke(&mut self, data: &[u8]) -> Result<(), Error> {
        if data.len() < HD_SPOKE_HEADER_SIZE + 4 {
            bail!("HD spoke packet too short: {} bytes", data.len());
        }

        let header: HdSpokeHeader = decode_head(data)?;
        let angle = header.angle;
        let scan_length = header.scan_length as usize;
        let range_meters = header.settings.range_meters()?;

        log::trace!(
            "{}: HD spoke: angle={} scan_length={} range={}m data_len={}",
            self.common.key,
            angle,
            scan_length,
            range_meters,
            data.len()
        );

        // HD packs 4 spokes per packet
        let spoke_data = &data[HD_SPOKE_HEADER_SIZE..];
        let bytes_per_spoke = scan_length / HD_SPOKES_PER_PACKET;

        if spoke_data.len() < scan_length {
            log::warn!(
                "{}: HD spoke data too short: {} < {}",
                self.common.key,
                spoke_data.len(),
                scan_length
            );
            return Ok(());
        }

        self.apply_hd_settings(&header.settings, range_meters);

        self.common.new_spoke_message();

        for i in 0..HD_SPOKES_PER_PACKET {
            let spokes = self.common.info.spokes_per_revolution;
            let spoke_angle = (angle * 2 + i as u16) % spokes;
            let start = i * bytes_per_spoke;
            let end = start + bytes_per_spoke;

            if end > spoke_data.len() {
                break;
            }

            let packed_data = &spoke_data[start..end];

            // Unpack 1-bit samples to 8-bit
            let samples = unpack_hd_spoke(packed_data, &self.range_a.wire_to_legend);

            self.common
                .add_spoke(range_meters, spoke_angle, None, samples);
        }

        self.common.send_spoke_message();
        Ok(())
    }

    /// Process an enhanced-protocol spoke, routing it to the given
    /// CommonRadar and RangeState. This is a static method so that it
    /// can be called for either Range A or Range B without borrowing
    /// `self` mutably twice.
    fn process_spoke_for(
        common: &mut CommonRadar,
        rs: &mut RangeState,
        header: &EnhancedSpokeHeader,
        data: &[u8],
    ) -> Result<(), Error> {
        let angle = header.angle;
        let range_meters = header.range_meters;
        let scan_length_bytes = header.scan_length_bytes as usize;

        // Validate packet has enough data
        if data.len() < SPOKE_HEADER_SIZE + scan_length_bytes {
            log::warn!(
                "{}: spoke packet incomplete: {} < {} + {}",
                common.key,
                data.len(),
                SPOKE_HEADER_SIZE,
                scan_length_bytes
            );
            return Ok(());
        }

        // Angle is in 1/8 degree units (0-11519 for 0-1439.875 degrees)
        let spokes = common.info.spokes_per_revolution;
        let spoke_angle = (angle / ANGLE_UNITS_PER_SPOKE) % spokes;

        log::trace!(
            "{}: spoke: angle={} spoke_angle={} range={}m data_len={} scan_len={}",
            common.key,
            angle,
            spoke_angle,
            range_meters,
            data.len(),
            scan_length_bytes
        );

        if rs.range_meters != range_meters {
            rs.range_meters = range_meters;
            common.set_value(&ControlId::Range, range_meters as f64);
        }

        let spoke_data = &data[SPOKE_HEADER_SIZE..];
        if spoke_data.is_empty() {
            return Ok(());
        }

        common.new_spoke_message();

        // 8-bit samples, map wire values to legend indices
        let samples: GenericSpoke = spoke_data
            .iter()
            .map(|&v| rs.wire_to_legend[v as usize])
            .collect();

        common.add_spoke(range_meters, spoke_angle, None, samples);
        common.send_spoke_message();
        Ok(())
    }

    fn process_hd_state(&mut self, data: &[u8]) -> Result<(), Error> {
        let report: HdStateReport = decode_head(data)?;
        let error = (report.scanner_state == HD_STATE_FAULT).then_some(report.countdown_or_error);
        let warmup = if error.is_some() {
            0
        } else {
            report.countdown_or_error
        };

        log::debug!(
            "{}: HD state={} warmup={} error={:?}",
            self.common.key,
            report.scanner_state,
            warmup,
            error
        );
        self.note_hd_error(error);

        let power = match report.scanner_state {
            HD_STATE_WARMING_UP
            | HD_STATE_SENTRY_WARMING_UP
            | HD_STATE_SPINNING_UP
            | HD_STATE_SENTRY_SPINNING_UP => Power::Preparing,
            HD_STATE_STANDBY | HD_STATE_SENTRY_STANDBY => Power::Standby,
            HD_STATE_TRANSMIT | HD_STATE_SENTRY_TRANSMIT => Power::Transmit,
            HD_STATE_FAULT => Power::Fault,
            _ => Power::Off,
        };
        // An HD radar has no transmit report of its own.
        if power == Power::Transmit {
            self.note_restarted();
        }
        self.note_reported_power(power);

        self.common
            .set_value_enabled(&ControlId::WarmupTime, warmup as f64, warmup);

        // Repeat the request with every state report until the radar answers,
        // as a plotter does: it may still be booting.
        self.hd_settings_wanted = !self.hd_settings_seen;

        Ok(())
    }

    /// Raise an alarm for the error code an HD radar reports in its fault
    /// state, and clear it once the code changes or the fault is over. What
    /// the codes mean is not known; the code is for the owner to quote.
    fn note_hd_error(&mut self, error: Option<u8>) {
        if error == self.hd_error {
            return;
        }
        let controls = &self.common.info.controls;
        if let Some(old) = self.hd_error {
            log::info!("{}: radar error {} cleared", self.common.key, old);
            controls.send_radar_error_notification(old as u32, None, false);
        }
        if let Some(new) = error {
            log::warn!("{}: radar reports error {}", self.common.key, new);
            controls.send_radar_error_notification(new as u32, None, true);
        }
        self.hd_error = error;
    }

    fn process_hd_settings(&mut self, data: &[u8]) -> Result<(), Error> {
        let report: HdSettingsReport = decode_head(data)?;

        log::debug!("{}: HD settings: {:?}", self.common.key, report);
        if report.status == HD_SETTINGS_VALID {
            let range_meters = report.settings.range_meters()?;
            self.apply_hd_settings(&report.settings, range_meters);
        }

        Ok(())
    }

    fn apply_hd_settings(&mut self, settings: &HdSettings, range_meters: u32) {
        self.hd_settings_seen = true;

        self.range_a.range_meters = range_meters;
        self.common
            .set_value(&ControlId::Range, range_meters as f64);
        self.common.set_value_auto(
            &ControlId::Gain,
            settings.gain_level as f64,
            (settings.gain_auto != 0) as u8,
        );
        self.common.set_value_auto(
            &ControlId::Sea,
            settings.sea_level as f64,
            (settings.sea_mode != 0) as u8,
        );
        self.common
            .set_value(&ControlId::Rain, settings.rain_level as f64);
        self.common
            .set_value(&ControlId::BearingAlignment, settings.bearing_alignment());
        self.common.set_value(&ControlId::Ftc, settings.ftc as f64);
        self.common.set_value(
            &ControlId::InterferenceRejection,
            settings.crosstalk_onoff as f64,
        );
        self.common
            .set_value(&ControlId::ScanSpeed, settings.scan_speed as f64);
    }

    // status handlers
    fn process_scan_speed(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: scan speed: {}", self.common.key, value >> 1);
        self.common
            .set_value(&ControlId::ScanSpeed, (value >> 1) as f64);
        Ok(())
    }

    fn process_transmit_state(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: transmit state: {}", self.common.key, value);
        self.transmit_is_on = value == 1;
        if self.transmit_is_on {
            self.note_restarted();
        }
        let power = if self.transmit_is_on {
            Power::Transmit
        } else {
            Power::Standby
        };
        self.note_reported_power(power);
        Ok(())
    }

    fn process_range(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: range: {} m", self.common.key, value);
        self.range_a.range_meters = value;
        self.common.set_value(&ControlId::Range, value as f64);
        Ok(())
    }

    fn process_gain_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: gain mode: {}", self.common.key, value);
        // 0 = manual, 2 = auto.
        self.range_a.gain_auto = value == 2;
        self.publish_gain();
        Ok(())
    }

    fn process_gain_level(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        let scaled = value / GAIN_SCALE as u32;
        log::debug!("{}: gain level: {}", self.common.key, scaled);
        self.range_a.gain_level = scaled;
        self.publish_gain();
        Ok(())
    }

    fn process_gain_auto_level(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: gain auto level: {}", self.common.key, value);
        // 0 = auto low, 1 = auto high. Not yet surfaced as a control.
        Ok(())
    }

    /// Push Range A gain state to ControlId::Gain.
    fn publish_gain(&mut self) {
        Self::publish_gain_for(&mut self.common, &self.range_a);
    }

    fn process_bearing_alignment(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)? as i32;
        let degrees = xhd_degrees(value);
        log::debug!("{}: bearing alignment: {} deg", self.common.key, degrees);
        self.common.set_value(&ControlId::BearingAlignment, degrees);
        Ok(())
    }

    fn process_crosstalk(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: crosstalk: {}", self.common.key, value);
        self.common
            .set_value(&ControlId::InterferenceRejection, value as f64);
        Ok(())
    }

    fn process_rain_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: rain mode: {}", self.common.key, value);
        let enabled = if value == 1 { 1u8 } else { 0u8 };
        self.common
            .set_value_enabled(&ControlId::Rain, 0.0, enabled);
        Ok(())
    }

    fn process_rain_level(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        let scaled = value / GAIN_SCALE as u32;
        log::debug!("{}: rain level: {}", self.common.key, scaled);
        self.common.set_value(&ControlId::Rain, scaled as f64);
        Ok(())
    }

    fn process_sea_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: sea mode: {}", self.common.key, value);
        let auto = if value == 2 { 1u8 } else { 0u8 };
        self.common.set_value_auto(&ControlId::Sea, 0.0, auto);
        Ok(())
    }

    fn process_sea_level(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        let scaled = value / GAIN_SCALE as u32;
        log::debug!("{}: sea level: {}", self.common.key, scaled);
        self.common.set_value(&ControlId::Sea, scaled as f64);
        Ok(())
    }

    fn process_sea_auto_level(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: sea auto level: {}", self.common.key, value);
        // Just log for now
        Ok(())
    }

    // -----------------------------------------------------------------
    // Range B report handlers — thin wrappers targeting common_b
    // -----------------------------------------------------------------

    fn with_range_b<F>(&mut self, data: &[u8], f: F) -> Result<(), Error>
    where
        F: FnOnce(&mut CommonRadar, &mut RangeState, &[u8]) -> Result<(), Error>,
    {
        if let (Some(common_b), Some(rs)) = (&mut self.common_b, &mut self.range_b) {
            f(common_b, rs, data)
        } else {
            Ok(()) // Silently ignore if no Range B attached
        }
    }

    fn process_range_b_range(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with_range_b(data, |common, rs, d| {
            let value = Self::extract_value(d)?;
            log::debug!("{}: range B: {} m", common.key, value);
            rs.range_meters = value;
            common.set_value(&ControlId::Range, value as f64);
            Ok(())
        })
    }

    fn process_range_b_gain_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with_range_b(data, |common, rs, d| {
            let value = Self::extract_value(d)?;
            log::debug!("{}: range B gain mode: {}", common.key, value);
            rs.gain_auto = value == 2;
            Self::publish_gain_for(common, rs);
            Ok(())
        })
    }

    fn process_range_b_gain_level(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with_range_b(data, |common, rs, d| {
            let value = Self::extract_value(d)?;
            let scaled = value / GAIN_SCALE as u32;
            log::debug!("{}: range B gain level: {}", common.key, scaled);
            rs.gain_level = scaled;
            Self::publish_gain_for(common, rs);
            Ok(())
        })
    }

    fn process_range_b_gain_auto_level(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with_range_b(data, |common, _rs, d| {
            let value = Self::extract_value(d)?;
            log::debug!("{}: range B gain auto level: {}", common.key, value);
            Ok(())
        })
    }

    fn process_range_b_rain_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with_range_b(data, |common, _rs, d| {
            let value = Self::extract_value(d)?;
            log::debug!("{}: range B rain mode: {}", common.key, value);
            let enabled = if value == 1 { 1u8 } else { 0u8 };
            common.set_value_enabled(&ControlId::Rain, 0.0, enabled);
            Ok(())
        })
    }

    fn process_range_b_rain_level(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with_range_b(data, |common, _rs, d| {
            let value = Self::extract_value(d)?;
            let scaled = value / GAIN_SCALE as u32;
            log::debug!("{}: range B rain level: {}", common.key, scaled);
            common.set_value(&ControlId::Rain, scaled as f64);
            Ok(())
        })
    }

    fn process_range_b_sea_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with_range_b(data, |common, _rs, d| {
            let value = Self::extract_value(d)?;
            log::debug!("{}: range B sea mode: {}", common.key, value);
            let auto = if value == 2 { 1u8 } else { 0u8 };
            common.set_value_auto(&ControlId::Sea, 0.0, auto);
            Ok(())
        })
    }

    fn process_range_b_sea_level(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with_range_b(data, |common, _rs, d| {
            let value = Self::extract_value(d)?;
            let scaled = value / GAIN_SCALE as u32;
            log::debug!("{}: range B sea level: {}", common.key, scaled);
            common.set_value(&ControlId::Sea, scaled as f64);
            Ok(())
        })
    }

    fn process_range_b_sea_auto_level(&mut self, data: &[u8]) -> Result<(), Error> {
        self.with_range_b(data, |common, _rs, d| {
            let value = Self::extract_value(d)?;
            log::debug!("{}: range B sea auto level: {}", common.key, value);
            Ok(())
        })
    }

    fn process_range_b_scan_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        let is_xhd = self.radar_type == GarminRadarType::XHD;
        self.with_range_b(data, |common, rs, d| {
            let value = Self::extract_value(d)?;
            log::debug!("{}: range B doppler mode: {}", common.key, value);
            let mode = motionscope_mode(value);
            rs.set_doppler(mode, &common.info.get_legend(), is_xhd);
            common.set_value(&ControlId::Doppler, mode as i32 as f64);
            Ok(())
        })
    }

    fn process_no_tx_1_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        self.process_no_tx_mode(data, NoTxZone::One)
    }

    fn process_no_tx_1_start(&mut self, data: &[u8]) -> Result<(), Error> {
        self.process_no_tx_start(data, NoTxZone::One)
    }

    fn process_no_tx_1_stop(&mut self, data: &[u8]) -> Result<(), Error> {
        self.process_no_tx_stop(data, NoTxZone::One)
    }

    fn process_no_tx_2_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        self.process_no_tx_mode(data, NoTxZone::Two)
    }

    fn process_no_tx_2_start(&mut self, data: &[u8]) -> Result<(), Error> {
        self.process_no_tx_start(data, NoTxZone::Two)
    }

    fn process_no_tx_2_stop(&mut self, data: &[u8]) -> Result<(), Error> {
        self.process_no_tx_stop(data, NoTxZone::Two)
    }

    fn process_no_tx_mode(&mut self, data: &[u8], zone: NoTxZone) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        let enabled = value == 1;
        log::debug!(
            "{}: no-TX zone {} mode: {} (enabled={})",
            self.common.key,
            zone.number(),
            value,
            enabled
        );
        self.pending_no_tx_mut(zone).enabled = Some(enabled);
        self.try_set_no_tx_sector(zone);
        Ok(())
    }

    fn process_no_tx_start(&mut self, data: &[u8], zone: NoTxZone) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)? as i32;
        let degrees = xhd_degrees(value);
        log::debug!(
            "{}: no-TX zone {} start: {} deg",
            self.common.key,
            zone.number(),
            degrees
        );
        self.pending_no_tx_mut(zone).start = Some(degrees);
        self.try_set_no_tx_sector(zone);
        Ok(())
    }

    fn process_no_tx_stop(&mut self, data: &[u8], zone: NoTxZone) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)? as i32;
        let degrees = xhd_degrees(value);
        log::debug!(
            "{}: no-TX zone {} stop: {} deg",
            self.common.key,
            zone.number(),
            degrees
        );
        self.pending_no_tx_mut(zone).end = Some(degrees);
        self.try_set_no_tx_sector(zone);
        Ok(())
    }

    fn pending_no_tx_mut(&mut self, zone: NoTxZone) -> &mut PendingNoTxSector {
        match zone {
            NoTxZone::One => &mut self.no_tx_1,
            NoTxZone::Two => &mut self.no_tx_2,
        }
    }

    /// Try to set the no-transmit sector for the given zone if all three
    /// fragments (mode, start, stop) have arrived.
    fn try_set_no_tx_sector(&mut self, zone: NoTxZone) {
        let pending = self.pending_no_tx_mut(zone);
        let (Some(enabled), Some(start), Some(end)) = (pending.enabled, pending.start, pending.end)
        else {
            return;
        };
        let control = zone.control_id();
        log::debug!(
            "{}: Setting no-TX zone {}: enabled={} start={} end={}",
            self.common.key,
            zone.number(),
            enabled,
            start,
            end
        );
        self.common.set_sector(&control, start, end, Some(enabled));
    }

    fn process_timed_idle_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: sentry mode: {}", self.common.key, value);
        // 0x0942: 0=off, 1=on. Surface to TimedIdle as a list value.
        self.common.set_value(&ControlId::TimedIdle, value as f64);
        Ok(())
    }

    fn process_timed_idle_time(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: sentry standby time: {} s", self.common.key, value);
        // 0x0943 is the standby period — we expose only the transmit
        // period (TimedRun) for now, since mayara's API has no second
        // sentry-period control.
        Ok(())
    }

    fn process_timed_run_time(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: sentry transmit time: {} s", self.common.key, value);
        self.common.set_value(&ControlId::TimedRun, value as f64);
        Ok(())
    }

    fn process_scanner_state(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: scanner state: {}", self.common.key, value);

        let power = match value {
            STATE_WARMING_UP => Power::Preparing,
            STATE_STANDBY => Power::Standby,
            STATE_SPINNING_UP | STATE_STARTING => Power::Preparing,
            STATE_TRANSMIT => Power::Transmit,
            STATE_STOPPING | STATE_SPINNING_DOWN => Power::Preparing,
            _ => Power::Off,
        };
        self.note_reported_power(power);
        Ok(())
    }

    /// Publish the power the radar reported and let a stop or Off end our
    /// claim on the transmit, whoever is behind it.
    fn note_reported_power(&mut self, power: Power) {
        // A scanner that still has to start, or one that rests between timed
        // transmits, reports Standby while transmit is on. After a restart,
        // Standby is the answer to the stop before it.
        let is_restarting = self.unconfirmed == Some(Unconfirmed::Restart);
        if !(power == Power::Standby && (self.transmit_is_on || is_restarting)) {
            self.transmit_is_ours = transmit_claim_after_report(self.transmit_is_ours, power);
        }
        let has_stopped = matches!(power, Power::Standby | Power::Off) && !self.transmit_is_on;
        if has_stopped && self.unconfirmed == Some(Unconfirmed::Standby) {
            self.unconfirmed = None;
        }
        self.common
            .set_value(&ControlId::Power, power as i32 as f64);
        self.reported_power = Some(power);
        self.publish_range_b_power();
    }

    /// Range B transmits only while the scanner transmits in dual-range mode.
    fn publish_range_b_power(&mut self) {
        let (Some(common_b), Some(power)) = (&mut self.common_b, self.reported_power) else {
            return;
        };
        let power = if power == Power::Transmit && !self.dual_range {
            Power::Standby
        } else {
            power
        };
        common_b.set_value(&ControlId::Power, power as i32 as f64);
    }

    /// Nobody is watching: if the radar is transmitting on our behalf, put it
    /// in Standby, and in single range if dual range was ours. The radar itself
    /// never stands down on losing a client, so this is the only way an
    /// unwatched Garmin radar stops. A send failure is logged and retried on
    /// the next tick; the claim stays until the radar reports Standby.
    async fn stand_down_our_transmit(&mut self) {
        if self.transmit_is_ours.is_some()
            && let Some(sender) = &mut self.command_sender
        {
            log::info!(
                "{}: nobody watching and the radar transmits for us, sending standby",
                self.common.key
            );
            let standby = ControlValue::new(ControlId::Power, Value::from(Power::Standby as i32));
            if let Err(e) = sender
                .set_control(&standby, &self.common.info.controls)
                .await
            {
                log::warn!("{}: standby request failed: {}", self.common.key, e);
                return;
            }
            self.note_requested_transmit(false);
        }
        self.end_our_dual_range().await;
    }

    fn process_state_change(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        let seconds = value / 1000;
        log::debug!("{}: state change in {} s", self.common.key, seconds);
        self.common.set_value_enabled(
            &ControlId::WarmupTime,
            seconds as f64,
            seconds.min(u8::MAX as u32) as u8,
        );
        Ok(())
    }

    fn process_message(&mut self, data: &[u8]) -> Result<(), Error> {
        if data.len() < 16 + 64 {
            return Ok(());
        }

        let info: [u8; 64] = data[16..16 + 64].try_into().unwrap();
        if let Some(msg) = c_string(&info) {
            log::debug!("{}: message: \"{}\"", self.common.key, msg);
        }
        Ok(())
    }

    // -----------------------------------------------------------------
    // Telemetry / informational status handlers
    //
    // Most of these surface as read-only controls in /api/v1/radars; a
    // few are still log-only because no matching ControlId exists yet.
    // -----------------------------------------------------------------

    fn process_dither_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: dither mode: {}", self.common.key, value);
        Ok(())
    }

    fn process_range_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        // 0=single, 1=dual.
        log::debug!("{}: range mode: {}", self.common.key, value);
        let dual_range = value == 1;
        if self.dual_range && !dual_range {
            self.dual_range_is_ours = false;
        }
        self.dual_range = dual_range;
        self.publish_range_b_power();
        Ok(())
    }

    fn process_afc_setting(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: AFC setting: {}", self.common.key, value);
        Ok(())
    }

    fn process_afc_coarse(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: AFC coarse: {}", self.common.key, value);
        Ok(())
    }

    fn process_afc_progress(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: AFC tuning progress: {}%", self.common.key, value);
        Ok(())
    }

    fn process_antenna_size(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: antenna size: {}", self.common.key, value);
        Ok(())
    }

    fn process_transmit_power(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: transmit power: {}", self.common.key, value);
        Ok(())
    }

    fn process_input_voltage(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: input voltage raw: {}", self.common.key, value);
        self.common
            .set_value(&ControlId::SupplyVoltage, value as f64);
        Ok(())
    }

    fn process_heater_voltage(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: heater voltage raw: {}", self.common.key, value);
        Ok(())
    }

    fn process_high_voltage(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: high voltage raw: {}", self.common.key, value);
        Ok(())
    }

    fn process_transmit_current(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: transmit current raw: {}", self.common.key, value);
        // Surface as MagnetronCurrent so it shows up in the API.
        self.common
            .set_value(&ControlId::MagnetronCurrent, value as f64);
        Ok(())
    }

    fn process_system_temperature(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: system temperature raw: {}", self.common.key, value);
        self.common
            .set_value(&ControlId::DeviceTemperature, value as f64);
        Ok(())
    }

    fn process_operation_time(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: operation time: {} s", self.common.key, value);
        self.common
            .set_value(&ControlId::OperatingTime, value as f64);
        Ok(())
    }

    fn process_modulator_time(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: modulator time: {} s", self.common.key, value);
        Ok(())
    }

    fn process_transmit_time_total(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: transmit time: {} s", self.common.key, value);
        self.common
            .set_value(&ControlId::TransmitTime, value as f64);
        Ok(())
    }

    /// Handle the Range A scan mode / MotionScope (0x0960).
    fn process_scan_mode(&mut self, data: &[u8]) -> Result<(), Error> {
        let value = self.extract_xhd_value(data)?;
        log::debug!("{}: scan mode (Doppler): {}", self.common.key, value);

        let mode = motionscope_mode(value);
        if self.range_a.set_doppler(
            mode,
            &self.common.info.get_legend(),
            self.radar_type == GarminRadarType::XHD,
        ) {
            log::info!(
                "{}: MotionScope mode changed to {:?}",
                self.common.key,
                mode
            );
        }

        self.common
            .set_value(&ControlId::Doppler, mode as i32 as f64);
        Ok(())
    }

    /// Parse the broadcast range table (`0x09B2`) and replace the
    /// hardcoded fallback in `RadarInfo::ranges` with what the radar
    /// actually supports. We only do this on first receipt; subsequent
    /// `0x09B2` messages are ignored unless the table is observed to
    /// change (which doesn't happen in any observed capture).
    fn process_range_table(&mut self, data: &[u8]) -> Result<(), Error> {
        if self.range_table_seen {
            return Ok(());
        }
        let payload = &data[GMN_HEADER_LEN..];
        match range_table::parse(payload) {
            Some(ranges) => {
                log::info!(
                    "{}: range table received: {} entries",
                    self.common.key,
                    ranges.all.len(),
                );
                self.common.set_ranges(ranges);
                self.range_table_seen = true;
            }
            None => {
                log::warn!(
                    "{}: malformed range table message ({} bytes)",
                    self.common.key,
                    payload.len()
                );
            }
        }
        Ok(())
    }

    /// Parse the capability bitmap (`0x09B1`). The radar broadcasts
    /// this once per session at warmup completion; we use it to know which
    /// features the radar supports for control gating in later phases.
    fn process_capability(&mut self, data: &[u8]) -> Result<(), Error> {
        // Skip the 8-byte GMN header so the parser sees the same payload
        // layout as `feature-detection.md` documents.
        let payload = &data[GMN_HEADER_LEN..];
        match GarminCapabilities::parse(payload) {
            Some(caps) => {
                if !self.capabilities_seen {
                    log::info!(
                        "{}: capabilities received: dual_range={} motionscope={} \
                         echo_trails={} pulse_expansion={} no_tx_zone_2={} sentry={} fantom={}",
                        self.common.key,
                        caps.has_dual_range(),
                        caps.has_motionscope(),
                        caps.has_echo_trails(),
                        caps.has_pulse_expansion(),
                        caps.has_no_tx_zone_2(),
                        caps.has_sentry_mode(),
                        caps.is_fantom(),
                    );
                }
                self.capabilities = caps;
                self.capabilities_seen = true;
            }
            None => {
                log::warn!(
                    "{}: capability message too short: {} bytes",
                    self.common.key,
                    payload.len()
                );
            }
        }
        Ok(())
    }

    /// Extract value from status packet based on length (instance method).
    fn extract_xhd_value(&self, data: &[u8]) -> Result<u32, Error> {
        Self::extract_value(data)
    }

    /// Extract value from status packet based on length (static).
    fn extract_value(data: &[u8]) -> Result<u32, Error> {
        let report: ScalarReport = decode_head(data)?;

        // A width we have no layout for still has to be on the wire. Without
        // this, a header claiming three bytes while carrying none would read
        // as zero, and a caller would publish that as a setting.
        let declared = GMN_HEADER_LEN + report.header.payload_len as usize;
        if data.len() < declared {
            bail!(
                "scalar report declares {} payload bytes, datagram carries {}",
                report.header.payload_len,
                data.len() - GMN_HEADER_LEN
            );
        }

        Ok(report.value.as_u32())
    }

    /// Push combined gain state to a CommonRadar (static version for
    /// use by both Range A and Range B handlers).
    fn publish_gain_for(common: &mut CommonRadar, rs: &RangeState) {
        let auto = if rs.gain_auto { 1u8 } else { 0u8 };
        common.set_value_auto(&ControlId::Gain, rs.gain_level as f64, auto);
    }
}

/// Largest CDM reply read; a `0x0392` is 124 bytes.
const CDM_REPLY_MAX: usize = 512;

/// A socket on our CDM port, connected to the radar's. Each Garmin radar's
/// receiver binds that same port, which only address reuse permits, and only
/// a connected socket is sure to be handed its own radar's replies.
fn connected_cdm_socket(
    local: SocketAddrV4,
    radar: SocketAddrV4,
) -> io::Result<tokio::net::UdpSocket> {
    let socket = network::new_socket()?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&local.into())?;
    socket.connect(&radar.into())?;
    tokio::net::UdpSocket::from_std(socket.into())
}

/// The model name in a CDM reply, if it is product data that carries one.
fn model_name_in_cdm_reply(packet: &[u8]) -> Option<String> {
    let header = decode_head::<GmnHeader>(packet).ok()?;
    if header.packet_type != MSG_CDM_PRODUCT_DATA {
        return None;
    }
    parse_product_data(&packet[GMN_HEADER_LEN..])
        .map(|pd| pd.device_name)
        .filter(|name| !name.is_empty())
}

/// Give a radar the model name it reported, and the user name with it
/// unless the user chose their own.
fn rename(common: &mut CommonRadar, model: String) {
    let controls = &common.info.controls;
    if let Some(user_name) = user_name_after_rename(
        &controls.user_name(),
        controls.model_name().as_deref(),
        &model,
    ) {
        let _ = controls.set_string(&ControlId::UserName, user_name);
    }
    let _ = controls.set_string(&ControlId::ModelName, model);
    common.update();
}

/// A user name still equal to the previous model name was never chosen by
/// the user, so it follows the model.
fn user_name_after_rename(
    user_name: &str,
    previous_model: Option<&str>,
    model: &str,
) -> Option<String> {
    (previous_model == Some(user_name)).then(|| model.to_string())
}

/// Receive a control update from an optional CommonRadar. Returns
/// `None` (which makes the `tokio::select!` branch dormant) when
/// the CommonRadar is absent.
async fn conditional_recv(
    common: &mut Option<CommonRadar>,
) -> Option<Result<crate::radar::settings::ControlUpdate, tokio::sync::broadcast::error::RecvError>>
{
    match common {
        Some(c) => Some(c.control_update_rx.recv().await),
        None => std::future::pending::<Option<_>>().await,
    }
}

/// Unpack HD 1-bit packed spoke data to 8-bit values
fn unpack_hd_spoke(packed: &[u8], wire_to_legend: &WireToLegendTable) -> GenericSpoke {
    let mut samples = Vec::with_capacity(packed.len() * 8);
    for byte in packed {
        for bit in 0..8 {
            let value = if (byte >> bit) & 1 == 1 { 255u8 } else { 0u8 };
            samples.push(wire_to_legend[value as usize]);
        }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brand::garmin::discovery::tests::FANTOM_18X_PRODUCT_DATA;
    use crate::brand::garmin::tests::{RADAR, garmin_radar_at};
    use clap::Parser;

    fn cdm_packet(packet_type: u32, payload: &[u8]) -> Vec<u8> {
        let header = GmnHeader {
            packet_type,
            payload_len: payload.len() as u32,
        };
        let mut packet = crate::util::encode(&header);
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn the_model_name_is_taken_from_product_data() {
        let reply = cdm_packet(MSG_CDM_PRODUCT_DATA, &FANTOM_18X_PRODUCT_DATA);
        assert_eq!(
            model_name_in_cdm_reply(&reply),
            Some("Fantom Dome 18x".to_string())
        );
    }

    #[test]
    fn a_cdm_reply_other_than_product_data_names_nothing() {
        let reply = cdm_packet(MSG_CDM_PRODUCT_DATA + 1, &FANTOM_18X_PRODUCT_DATA);
        assert_eq!(model_name_in_cdm_reply(&reply), None);
    }

    #[test]
    fn product_data_without_a_name_names_nothing() {
        let mut nameless = FANTOM_18X_PRODUCT_DATA;
        nameless[8] = 0;
        let reply = cdm_packet(MSG_CDM_PRODUCT_DATA, &nameless);
        assert_eq!(model_name_in_cdm_reply(&reply), None);
    }

    /// Two radars on one boat: each receiver must get its own radar's reply.
    /// Windows makes no promise which of two sockets on a port gets a datagram.
    #[cfg(unix)]
    #[tokio::test]
    async fn each_cdm_socket_on_the_shared_port_gets_its_own_radars_reply() {
        use std::net::Ipv4Addr;

        let radar_a = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let radar_b = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let v4 = |addr: std::net::SocketAddr| match addr {
            std::net::SocketAddr::V4(addr) => addr,
            other => panic!("expected an IPv4 address, got {other}"),
        };
        let free_port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let local = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port);

        let ours_a = connected_cdm_socket(local, v4(radar_a.local_addr().unwrap())).unwrap();
        let ours_b = connected_cdm_socket(local, v4(radar_b.local_addr().unwrap())).unwrap();
        radar_a.send_to(b"a", local).await.unwrap();
        radar_b.send_to(b"b", local).await.unwrap();

        let mut buf = [0u8; 1];
        ours_a.recv(&mut buf).await.unwrap();
        assert_eq!(&buf, b"a");
        ours_b.recv(&mut buf).await.unwrap();
        assert_eq!(&buf, b"b");
    }

    #[test]
    fn a_default_user_name_follows_the_reported_model() {
        assert_eq!(
            user_name_after_rename("Garmin Fantom", Some("Garmin Fantom"), "Fantom Dome 18x"),
            Some("Fantom Dome 18x".to_string())
        );
    }

    #[test]
    fn a_user_chosen_name_is_kept() {
        assert_eq!(
            user_name_after_rename("Bow Radar", Some("Garmin Fantom"), "Fantom Dome 18x"),
            None
        );
    }

    /// A scalar setting report: the GMN header, then `payload` as the value.
    /// `declared_len` is written into the header's length field, which is what
    /// picks the value's width — it is not always `payload.len()`.
    fn scalar_packet(declared_len: u32, payload: &[u8]) -> Vec<u8> {
        let mut packet = Vec::new();
        packet.extend_from_slice(&MSG_RPM_MODE.to_le_bytes());
        packet.extend_from_slice(&declared_len.to_le_bytes());
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn scalar_report_reads_the_width_the_header_declares() {
        let one = scalar_packet(1, &[0x2a]);
        let two = scalar_packet(2, &0x1234u16.to_le_bytes());
        let four = scalar_packet(4, &0xdead_beefu32.to_le_bytes());

        assert_eq!(GarminReportReceiver::extract_value(&one).unwrap(), 0x2a);
        assert_eq!(GarminReportReceiver::extract_value(&two).unwrap(), 0x1234);
        assert_eq!(
            GarminReportReceiver::extract_value(&four).unwrap(),
            0xdead_beef
        );
    }

    /// A width we have no layout for reads as zero, as it always has.
    #[test]
    fn scalar_report_of_an_unknown_width_reads_as_zero() {
        let odd = scalar_packet(3, &[0x01, 0x02, 0x03]);

        assert_eq!(GarminReportReceiver::extract_value(&odd).unwrap(), 0);
    }

    /// ... but only when the packet actually carries that width. Reading a
    /// width we cannot decode must not turn a truncated datagram into a
    /// setting worth publishing.
    #[test]
    fn scalar_report_of_an_unknown_width_must_still_carry_it() {
        assert!(GarminReportReceiver::extract_value(&scalar_packet(3, &[])).is_err());
        assert!(GarminReportReceiver::extract_value(&scalar_packet(3, &[0x01, 0x02])).is_err());
    }

    /// The radar sends one setting per packet, but a datagram may carry more
    /// bytes than the value; they are not part of it.
    #[test]
    fn scalar_report_ignores_bytes_after_the_value() {
        let padded = scalar_packet(1, &[0x2a, 0xff, 0xff, 0xff]);

        assert_eq!(GarminReportReceiver::extract_value(&padded).unwrap(), 0x2a);
    }

    /// A packet whose payload is shorter than the width it declares must fail
    /// to decode. Reading the declared width out of the datagram regardless
    /// used to panic and take the report receiver down with it.
    #[test]
    fn scalar_report_shorter_than_its_declared_width_is_an_error() {
        let claims_four_has_one = scalar_packet(4, &[0x2a]);
        let claims_two_has_one = scalar_packet(2, &[0x2a]);
        let header_only = scalar_packet(1, &[]);

        assert!(GarminReportReceiver::extract_value(&claims_four_has_one).is_err());
        assert!(GarminReportReceiver::extract_value(&claims_two_has_one).is_err());
        assert!(GarminReportReceiver::extract_value(&header_only).is_err());
        assert!(GarminReportReceiver::extract_value(&[]).is_err());
    }

    /// An enhanced spoke header with the fields written at the offsets the
    /// old hand-written parser read them from.
    fn enhanced_spoke_header(
        angle: u16,
        range_meters: u32,
        scan_length_bytes: u16,
        range_indicator: u8,
    ) -> [u8; SPOKE_HEADER_SIZE] {
        let mut header = [0u8; SPOKE_HEADER_SIZE];
        header[12..14].copy_from_slice(&angle.to_le_bytes());
        header[16..20].copy_from_slice(&range_meters.to_le_bytes());
        header[SPOKE_RANGE_INDICATOR_OFFSET] = range_indicator;
        header[26..28].copy_from_slice(&scan_length_bytes.to_le_bytes());
        header
    }

    #[test]
    fn enhanced_spoke_header_reads_its_fields() {
        let bytes = enhanced_spoke_header(11519, 1852, 1024, 1);

        let header: EnhancedSpokeHeader = decode_head(&bytes).unwrap();

        assert_eq!(header.angle, 11519);
        assert_eq!(header.range_meters, 1852);
        assert_eq!(header.scan_length_bytes, 1024);
        assert_eq!(header.range_indicator, 1);
    }

    /// The header must fill its 36 bytes; samples follow it and are not part
    /// of it.
    #[test]
    fn enhanced_spoke_header_needs_its_full_length() {
        let bytes = enhanced_spoke_header(8, 1852, 4, 0);

        assert!(decode_head::<EnhancedSpokeHeader>(&bytes[..SPOKE_HEADER_SIZE - 1]).is_err());

        let mut with_samples = bytes.to_vec();
        with_samples.extend_from_slice(&[1, 2, 3, 4]);
        let header: EnhancedSpokeHeader = decode_head(&with_samples).unwrap();
        assert_eq!(header.angle, 8);
    }

    #[test]
    fn hd_spoke_header_reads_its_fields() {
        let mut bytes = [0u8; HD_SPOKE_HEADER_SIZE];
        bytes[0..4].copy_from_slice(&MSG_HD_SPOKE.to_le_bytes());
        bytes[8..10].copy_from_slice(&359u16.to_le_bytes());
        bytes[10..12].copy_from_slice(&1008u16.to_le_bytes());
        // The wire carries one less than the range it means.
        bytes[16..20].copy_from_slice(&5555u32.to_le_bytes());

        let header: HdSpokeHeader = decode_head(&bytes).unwrap();

        assert_eq!(header.angle, 359);
        assert_eq!(header.scan_length, 1008);
        assert_eq!(header.settings.range_meters().unwrap(), 5556);
    }

    #[test]
    fn hd_state_report_reads_its_fields() {
        let bytes = HD_STATE;

        let report: HdStateReport = decode_head(&bytes).unwrap();

        assert_eq!(report.scanner_state, HD_STATE_TRANSMIT);
        assert_eq!(report.countdown_or_error, 0);
    }

    /// A GMR 18 HD's settings report, sent when its plotter switched to 6 NM.
    const HD_SETTINGS: [u8; 48] = [
        0xa7, 0x02, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00, // header
        0x02, 0x00, 0x4b, 0xb1, 0x67, 0x2b, 0x00, 0x00, // status, range
        0x41, 0x01, 0x00, 0x00, 0x21, 0x01, 0xe7, 0x31, // gain, sea
        0x00, 0x00, 0x84, 0x33, 0x1a, 0x00, 0x00, 0x01, // rain, bearing
        0x01, 0x00, 0x00, 0x00, 0x00, 0x05, 0x0f, 0x00, //
        0x00, 0xa8, 0x4b, 0x31, 0x52, 0x06, 0x01, 0x00, // scan speed
    ];

    /// The same radar's state report while transmitting.
    const HD_STATE: [u8; 20] = [
        0xa5, 0x02, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00, // header
        0x04, 0x00, 0x00, 0x00, 0x1b, 0x00, 0x4c, 0x02, 0xf2, 0x07, 0x90, 0x01,
    ];

    fn hd_receiver() -> GarminReportReceiver {
        let args = Cli::parse_from(["mayara-server"]);
        let radars = SharedRadars::new();
        let info = garmin_radar_at(&radars, &args, RADAR);
        GarminReportReceiver::new(&args, info, radars)
    }

    const DUAL: (u32, u8) = (MSG_RANGE_MODE, 1);
    const SINGLE: (u32, u8) = (MSG_RANGE_MODE, 0);
    const TRANSMIT: (u32, u8) = (MSG_TRANSMIT_MODE, 1);
    const STANDBY: (u32, u8) = (MSG_TRANSMIT_MODE, 0);

    /// A Fantom's receiver with both ranges, and the socket its commands
    /// arrive on.
    struct DualRangeRadar {
        receiver: GarminReportReceiver,
        radar: std::net::UdpSocket,
        radars: SharedRadars,
    }

    impl DualRangeRadar {
        fn new() -> Self {
            use crate::brand::garmin::capabilities::tests::FANTOM_18X_0X09B1_BODY;
            use crate::brand::garmin::settings;

            let radar = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            radar
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let std::net::SocketAddr::V4(addr) = radar.local_addr().unwrap() else {
                unreachable!("bound to IPv4");
            };
            let args = Cli::parse_from(["mayara-server"]);
            let radars = SharedRadars::new();
            let caps = GarminCapabilities::parse(&FANTOM_18X_0X09B1_BODY).unwrap();
            let xhd = GarminRadarType::XHD;
            let range = |dual: &str| {
                RadarInfo::new(
                    &radars,
                    &args,
                    crate::Brand::Garmin,
                    None,
                    Some("0fd4c900"),
                    Some(dual),
                    xhd.pixel_values(),
                    xhd.spokes_per_revolution(),
                    xhd.max_spoke_len(),
                    addr,
                    std::net::Ipv4Addr::LOCALHOST,
                    addr,
                    addr,
                    addr,
                    |id, tx| settings::new(id, tx, &args, xhd, &caps, dual == "B"),
                    true,
                    false,
                )
            };
            let (a, mut b) = (range("A"), range("B"));
            // As the locator registers the two
            b.shares_transmitter = true;
            let a = radars.add(a).unwrap();
            let b = radars.add(b).unwrap();
            let mut receiver = GarminReportReceiver::new(&args, a, radars.clone());
            receiver.set_range_b(&args, b, radars.clone());
            let mut this = DualRangeRadar {
                receiver,
                radar,
                radars,
            };
            this.reports(STATE_STANDBY, false);
            this
        }

        /// The radar reports its scanner state and range mode.
        fn reports(&mut self, state: u32, dual_range: bool) {
            let transmit = state == STATE_TRANSMIT;
            self.reports_starting(transmit, state, dual_range);
        }

        fn reports_starting(&mut self, transmit: bool, state: u32, dual_range: bool) {
            for (message, value) in [
                (MSG_RANGE_MODE, dual_range as u32),
                (MSG_TRANSMIT_MODE, transmit as u32),
                (MSG_SCANNER_STATE, state),
            ] {
                let packet = cdm_packet(message, &[value as u8]);
                self.receiver.process_report(&packet).unwrap();
            }
        }

        /// A client asks a range for a power state; returns what reached the
        /// radar.
        async fn asks(&mut self, range: i32, power: Power) -> Vec<(u32, u8)> {
            let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(8);
            let control_value = ControlValue::new(ControlId::Power, Value::from(power as i32));
            let request = ControlUpdate {
                reply_tx,
                control_value,
            };
            if range == DUAL_RANGE_A {
                self.receiver.process_range_a_request(request).await;
            } else {
                self.receiver.process_range_b_request(request).await;
            }
            self.sent()
        }

        /// The commands that reached the radar since the last call. A packet
        /// of our own marks the end, as the last ones may still be under way.
        fn sent(&self) -> Vec<(u32, u8)> {
            const END: [u8; 1] = [0];
            let addr = self.radar.local_addr().unwrap();
            self.radar.send_to(&END, addr).unwrap();
            let mut buf = [0u8; 16];
            let mut sent = Vec::new();
            loop {
                let len = self.radar.recv(&mut buf).unwrap();
                if len == END.len() {
                    return sent;
                }
                assert_eq!(len, 9);
                let message = u32::from_le_bytes(buf[..4].try_into().unwrap());
                sent.push((message, buf[8]));
            }
        }

        fn range_b_fails_to_send(&mut self, command: Option<(u32, u8)>) {
            self.receiver
                .command_sender_b
                .as_mut()
                .unwrap()
                .fails_to_send = command;
        }

        fn shown(&self) -> [Option<Power>; 2] {
            let b = self.receiver.common_b.as_ref().unwrap();
            [&self.receiver.common, b].map(|c| c.info.controls.get_status())
        }
    }

    /// Range B alone: the radar goes to dual range for it, and stops and goes
    /// back to single range with it. Range A shows that it transmits too.
    #[tokio::test]
    async fn range_b_brings_dual_range_with_it() {
        let mut fantom = DualRangeRadar::new();

        let sent = fantom.asks(DUAL_RANGE_B, Power::Transmit).await;
        assert_eq!(sent, [DUAL, TRANSMIT]);
        // A Fantom's scanner still reports standby once after it accepts
        fantom.reports_starting(true, STATE_STANDBY, true);
        fantom.reports(STATE_TRANSMIT, true);
        assert_eq!(fantom.shown(), [Some(Power::Transmit); 2]);

        let sent = fantom.asks(DUAL_RANGE_B, Power::Standby).await;
        assert_eq!(sent, [STANDBY, SINGLE]);
    }

    /// `--transmit` has every radar in standby asked to transmit. Range B
    /// stands by whenever the radar runs a single range, and asking it to
    /// transmit would switch the radar to dual range, which nobody asked.
    #[tokio::test]
    async fn range_b_is_not_started_by_the_transmit_option() {
        let mut fantom = DualRangeRadar::new();
        assert_eq!(fantom.shown(), [Some(Power::Standby); 2]);
        fantom.radars.request_transmit_all();
        let a = &mut fantom.receiver.common;
        assert!(a.control_update_rx.try_recv().is_ok());
        let b = fantom.receiver.common_b.as_mut().unwrap();
        assert!(b.control_update_rx.try_recv().is_err());

        fantom.reports(STATE_TRANSMIT, false);
        assert_eq!(
            fantom.shown(),
            [Some(Power::Transmit), Some(Power::Standby)]
        );
        fantom.radars.request_transmit_all();
        let b = fantom.receiver.common_b.as_mut().unwrap();
        assert!(b.control_update_rx.try_recv().is_err());
    }

    /// Range A keeps transmitting when Range B stops, whether A was started
    /// by a client, by a plotter, or after B.
    #[tokio::test]
    async fn stopping_range_b_leaves_range_a_on() {
        let mut client_first = DualRangeRadar::new();
        client_first.asks(DUAL_RANGE_A, Power::Transmit).await;
        client_first.asks(DUAL_RANGE_B, Power::Transmit).await;

        let mut plotter_first = DualRangeRadar::new();
        plotter_first.reports(STATE_TRANSMIT, false);
        plotter_first.asks(DUAL_RANGE_B, Power::Transmit).await;

        let mut b_first = DualRangeRadar::new();
        b_first.asks(DUAL_RANGE_B, Power::Transmit).await;
        b_first.reports(STATE_TRANSMIT, true);
        b_first.asks(DUAL_RANGE_A, Power::Transmit).await;

        for mut fantom in [client_first, plotter_first, b_first] {
            fantom.reports(STATE_TRANSMIT, true);
            let sent = fantom.asks(DUAL_RANGE_B, Power::Standby).await;
            assert_eq!(sent, [SINGLE]);

            fantom.reports(STATE_TRANSMIT, false);
            assert_eq!(
                fantom.shown(),
                [Some(Power::Transmit), Some(Power::Standby)]
            );
        }
    }

    /// Stopping Range A stops the radar. It ends dual range only if mayara
    /// began it: a plotter that did gets to keep it.
    #[tokio::test]
    async fn stopping_range_a_ends_only_our_dual_range() {
        let mut ours = DualRangeRadar::new();
        ours.asks(DUAL_RANGE_A, Power::Transmit).await;
        ours.asks(DUAL_RANGE_B, Power::Transmit).await;
        ours.reports(STATE_TRANSMIT, true);
        let sent = ours.asks(DUAL_RANGE_A, Power::Standby).await;
        assert_eq!(sent, [STANDBY, SINGLE]);

        let mut plotters = DualRangeRadar::new();
        plotters.reports(STATE_TRANSMIT, true);
        plotters.asks(DUAL_RANGE_B, Power::Transmit).await;
        let sent = plotters.asks(DUAL_RANGE_A, Power::Standby).await;
        assert_eq!(sent, [STANDBY]);
    }

    /// A plotter's transmit is Range A's as soon as it is switched on, also
    /// while the scanner spins up or rests between timed transmits.
    #[tokio::test]
    async fn a_plotters_transmit_is_not_ours_before_the_scanner_runs() {
        for state in [STATE_SPINNING_UP, STATE_STANDBY] {
            let mut fantom = DualRangeRadar::new();
            fantom.reports_starting(true, state, false);
            fantom.asks(DUAL_RANGE_B, Power::Transmit).await;
            let sent = fantom.asks(DUAL_RANGE_B, Power::Standby).await;
            assert_eq!(sent, [SINGLE], "scanner state {state}");
        }
    }

    /// A range stopped and Range B started before the radar has reported the
    /// stop: the transmit is ours, whatever the late reports say.
    #[tokio::test]
    async fn range_b_started_right_after_a_stop_is_ours() {
        for first in [DUAL_RANGE_A, DUAL_RANGE_B] {
            for late_reports in [false, true] {
                for stands_down in [false, true] {
                    let mut fantom = DualRangeRadar::new();
                    fantom.asks(first, Power::Transmit).await;
                    fantom.reports(STATE_TRANSMIT, first == DUAL_RANGE_B);
                    fantom.asks(first, Power::Standby).await;
                    fantom.asks(DUAL_RANGE_B, Power::Transmit).await;
                    if late_reports {
                        fantom.reports(STATE_STANDBY, false);
                        fantom.reports(STATE_TRANSMIT, true);
                    }
                    let sent = if stands_down {
                        fantom.receiver.stand_down_our_transmit().await;
                        fantom.sent()
                    } else {
                        fantom.asks(DUAL_RANGE_B, Power::Standby).await
                    };
                    let case = format!("{first} {late_reports} {stands_down}");
                    assert_eq!(sent, [STANDBY, SINGLE], "{case}");
                }
            }
        }
    }

    /// Once the radar has confirmed our stop, or was in standby already and
    /// has nothing to confirm, a transmit is a plotter's again.
    #[tokio::test]
    async fn a_plotter_may_transmit_after_our_stop() {
        let mut confirmed = DualRangeRadar::new();
        confirmed.asks(DUAL_RANGE_A, Power::Transmit).await;
        confirmed.reports(STATE_TRANSMIT, false);
        confirmed.asks(DUAL_RANGE_A, Power::Standby).await;
        confirmed.reports(STATE_STANDBY, false);

        let mut was_in_standby = DualRangeRadar::new();
        for range in [DUAL_RANGE_A, DUAL_RANGE_B] {
            was_in_standby.asks(range, Power::Standby).await;
        }

        for mut fantom in [confirmed, was_in_standby] {
            fantom.reports(STATE_TRANSMIT, false);
            fantom.asks(DUAL_RANGE_B, Power::Transmit).await;
            let sent = fantom.asks(DUAL_RANGE_B, Power::Standby).await;
            assert_eq!(sent, [SINGLE]);
        }
    }

    /// The radar went to dual range for us, but the transmit command that
    /// follows was not sent: standing down still ends dual range.
    #[tokio::test]
    async fn dual_range_is_ours_even_if_transmit_fails() {
        let mut fantom = DualRangeRadar::new();
        fantom.range_b_fails_to_send(Some(TRANSMIT));

        assert_eq!(fantom.asks(DUAL_RANGE_B, Power::Transmit).await, [DUAL]);
        assert_eq!(fantom.receiver.transmit_is_ours, None);
        fantom.receiver.stand_down_our_transmit().await;
        assert_eq!(fantom.sent(), [SINGLE]);
    }

    /// The radar was stopped for us, but the single-range command that
    /// follows was not sent: a restart is ours, also after the late report.
    #[tokio::test]
    async fn a_restart_is_ours_even_if_single_range_failed() {
        let mut fantom = DualRangeRadar::new();
        fantom.asks(DUAL_RANGE_B, Power::Transmit).await;
        fantom.reports(STATE_TRANSMIT, true);
        fantom.range_b_fails_to_send(Some(SINGLE));
        assert_eq!(fantom.asks(DUAL_RANGE_B, Power::Standby).await, [STANDBY]);

        fantom.range_b_fails_to_send(None);
        fantom.asks(DUAL_RANGE_B, Power::Transmit).await;
        fantom.reports(STATE_STANDBY, true);
        fantom.reports(STATE_TRANSMIT, true);
        let sent = fantom.asks(DUAL_RANGE_B, Power::Standby).await;
        assert_eq!(sent, [STANDBY, SINGLE]);
    }

    /// An HD radar stopped and started again keeps the transmit ours through
    /// the late report of that stop, but not through a plotter's stop.
    #[tokio::test]
    async fn a_restarted_hd_radar_is_ours_until_it_is_stopped() {
        let mut receiver = hd_receiver();
        let mut standby = HD_STATE;
        standby[GMN_HEADER_LEN] = HD_STATE_STANDBY as u8;
        receiver.process_report(&HD_STATE).unwrap();
        receiver.transmit_is_ours = Some(DUAL_RANGE_A);
        receiver.note_requested_transmit(false);
        receiver.note_requested_transmit(true);

        receiver.process_report(&standby).unwrap();
        assert_eq!(receiver.transmit_is_ours, Some(DUAL_RANGE_A), "late");
        receiver.process_report(&HD_STATE).unwrap();
        receiver.process_report(&standby).unwrap();
        assert_eq!(receiver.transmit_is_ours, None, "a plotter's stop");
        receiver.process_report(&HD_STATE).unwrap();
        assert_eq!(receiver.transmit_is_ours, None, "a plotter's transmit");
    }

    /// With nobody watching, mayara undoes what it did and no more.
    #[tokio::test]
    async fn standing_down_undoes_only_what_was_ours() {
        let mut all_ours = DualRangeRadar::new();
        all_ours.asks(DUAL_RANGE_B, Power::Transmit).await;
        all_ours.reports(STATE_TRANSMIT, true);
        all_ours.receiver.stand_down_our_transmit().await;
        assert_eq!(all_ours.sent(), [STANDBY, SINGLE]);

        let mut plotter_transmits = DualRangeRadar::new();
        plotter_transmits.reports(STATE_TRANSMIT, false);
        plotter_transmits.asks(DUAL_RANGE_B, Power::Transmit).await;
        plotter_transmits.receiver.stand_down_our_transmit().await;
        assert_eq!(plotter_transmits.sent(), [SINGLE]);

        let mut plotter_dual_range = DualRangeRadar::new();
        plotter_dual_range.reports(STATE_STANDBY, true);
        plotter_dual_range.asks(DUAL_RANGE_B, Power::Transmit).await;
        plotter_dual_range.receiver.stand_down_our_transmit().await;
        assert_eq!(plotter_dual_range.sent(), [STANDBY]);
    }

    /// A GMR 18 HD's state report in its fault state, with error code 6.
    const HD_STATE_FAULT_6: [u8; 20] = [
        0xa5, 0x02, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00, // header
        0x06, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    #[tokio::test]
    async fn an_hd_fault_raises_its_error_code_until_it_clears() {
        let args = Cli::parse_from(["mayara-server"]);
        let radars = SharedRadars::new();
        let mut deltas = radars.new_sk_client_subscription();
        let info = garmin_radar_at(&radars, &args, RADAR);
        let mut receiver = GarminReportReceiver::new(&args, info, radars);
        let controls = receiver.common.info.controls.clone();
        let mut notifications = move || {
            std::iter::from_fn(|| deltas.try_recv().ok())
                .map(|d| serde_json::to_string(&d).unwrap())
                .filter(|d| d.contains("notifications.radar."))
                .collect::<Vec<_>>()
        };

        receiver.process_report(&HD_STATE_FAULT_6).unwrap();
        let raised = notifications();
        assert_eq!(raised.len(), 1, "{raised:?}");
        assert!(raised[0].contains(".error.0x6") && raised[0].contains("alarm"));
        assert_eq!(
            controls.get(&ControlId::Power).unwrap().value,
            Some(Power::Fault as i32 as f64)
        );
        assert_eq!(
            controls.get(&ControlId::WarmupTime).unwrap().value,
            Some(0.),
            "the error code is not a countdown"
        );

        receiver.process_report(&HD_STATE_FAULT_6).unwrap();
        assert!(notifications().is_empty(), "raised once");

        receiver.process_report(&HD_STATE).unwrap();
        let cleared = notifications();
        assert_eq!(cleared.len(), 1, "{cleared:?}");
        assert!(cleared[0].contains(".error.0x6") && cleared[0].contains("normal"));
    }

    #[tokio::test]
    async fn an_hd_radar_is_asked_for_its_settings_again_after_a_lost_connection() {
        let mut receiver = hd_receiver();
        receiver.process_report(&HD_STATE).unwrap();
        assert!(receiver.hd_settings_wanted);

        receiver.process_report(&HD_SETTINGS).unwrap();
        receiver.process_report(&HD_STATE).unwrap();
        assert!(!receiver.hd_settings_wanted, "it told us already");

        receiver.drop_sockets();
        receiver.process_report(&HD_STATE).unwrap();
        assert!(receiver.hd_settings_wanted);
    }

    #[tokio::test]
    async fn an_hd_radar_is_asked_for_its_settings_again_after_a_silence() {
        let mut receiver = hd_receiver();
        receiver.process_report(&HD_SETTINGS).unwrap();

        receiver.note_silence(Duration::from_secs(5));
        receiver.process_report(&HD_STATE).unwrap();
        assert!(!receiver.hd_settings_wanted, "the usual pace of reports");

        receiver.note_silence(HD_SILENCE_LIMIT);
        receiver.process_report(&HD_STATE).unwrap();
        assert!(receiver.hd_settings_wanted);

        receiver.process_report(&HD_SETTINGS).unwrap();
        receiver.process_report(&HD_STATE).unwrap();
        assert!(!receiver.hd_settings_wanted, "it answered");
    }

    #[tokio::test]
    async fn an_unchanged_hd_range_still_answers_a_client() {
        let mut receiver = hd_receiver();
        receiver.process_report(&HD_SETTINGS).unwrap();
        let controls = receiver.common.info.controls.clone();
        controls.set_refresh(&ControlId::Range);

        receiver.process_report(&HD_SETTINGS).unwrap();

        let range = controls.get(&ControlId::Range).unwrap();
        assert_eq!(range.value, Some(6. * 1852.));
        assert!(!range.needs_refresh, "the client still waits for the range");
    }

    #[tokio::test]
    async fn an_impossible_hd_range_is_refused() {
        let mut receiver = hd_receiver();
        let mut bytes = HD_SETTINGS;
        bytes[12..16].copy_from_slice(&u32::MAX.to_le_bytes());

        assert!(receiver.process_report(&bytes).is_err());
        assert!(!receiver.hd_settings_seen);
    }

    #[tokio::test]
    async fn an_hd_spoke_tells_the_settings_unless_it_is_cut_short() {
        const SCAN_LENGTH: u16 = 1008;
        let mut receiver = hd_receiver();
        let mut spoke = vec![0u8; HD_SPOKE_HEADER_SIZE + SCAN_LENGTH as usize];
        spoke[0..4].copy_from_slice(&MSG_HD_SPOKE.to_le_bytes());
        spoke[10..12].copy_from_slice(&SCAN_LENGTH.to_le_bytes());
        // A spoke header ends in the same settings as the settings report.
        spoke[16..HD_SPOKE_HEADER_SIZE].copy_from_slice(&HD_SETTINGS[12..]);

        receiver
            .process_hd_spoke(&spoke[..spoke.len() - 1])
            .unwrap();
        assert!(!receiver.hd_settings_seen);

        receiver.process_hd_spoke(&spoke).unwrap();
        assert!(receiver.hd_settings_seen);
    }

    #[tokio::test]
    async fn another_kind_of_garmin_ignores_hd_reports() {
        let mut receiver = hd_receiver();
        receiver.radar_type = GarminRadarType::XHD;
        receiver.process_report(&HD_STATE).unwrap();
        receiver.process_report(&HD_SETTINGS).unwrap();

        assert!(!receiver.hd_settings_wanted);
        assert!(!receiver.hd_settings_seen);
    }

    /// A Fantom that accepts transmit reports its scanner in standby once more
    /// before that starts. The transmit is still ours to stand down then, and
    /// until the radar has transmit switched off.
    #[tokio::test]
    async fn a_scanner_yet_to_start_keeps_the_transmit_ours() {
        let mut receiver = hd_receiver();
        receiver.radar_type = GarminRadarType::XHD;
        receiver.transmit_is_ours = Some(DUAL_RANGE_A);
        let mut claim_after = |message: u32, value: u32| {
            let report = cdm_packet(message, &[value as u8]);
            receiver.process_report(&report).unwrap();
            receiver.transmit_is_ours
        };

        assert_eq!(claim_after(MSG_TRANSMIT_MODE, 1), Some(DUAL_RANGE_A));
        for state in [STATE_STANDBY, STATE_SPINNING_UP, STATE_TRANSMIT] {
            assert_eq!(claim_after(MSG_SCANNER_STATE, state), Some(DUAL_RANGE_A));
        }
        assert_eq!(claim_after(MSG_TRANSMIT_MODE, 0), None);
    }

    #[test]
    fn hd_settings_report_reads_its_fields() {
        let bytes = HD_SETTINGS;

        let report: HdSettingsReport = decode_head(&bytes).unwrap();

        assert_eq!(report.status, HD_SETTINGS_VALID);
        let settings = report.settings;
        assert_eq!(settings.range_meters().unwrap(), 6 * 1852);
        assert_eq!((settings.gain_level, settings.gain_auto), (65, 1));
        assert_eq!((settings.sea_level, settings.sea_mode), (33, 1));
        assert_eq!(settings.rain_level, 0);
        assert_eq!(settings.bearing_alignment(), 26);
        assert_eq!(settings.ftc, 0);
        assert_eq!(settings.crosstalk_onoff, 1);
        assert_eq!(settings.scan_speed, 0);
        assert!(decode_head::<HdSettingsReport>(&bytes[..47]).is_err());
    }

    /// A Fantom Pro's no-transmit zone of 99.9°–277.9°, as it reports it. A
    /// negative angle is not rounded towards zero.
    #[test]
    fn an_xhd_angle_keeps_its_fraction() {
        for (wire, degrees) in [(3197, 99.906_25), (-2627, -82.093_75), (-16, -0.5)] {
            assert_eq!(xhd_degrees(wire), degrees, "{wire}");
        }
    }

    /// An alignment to port comes as a negative number or as one past half a
    /// revolution.
    #[test]
    fn hd_bearing_alignment_is_in_half_degrees() {
        for (wire, half_degrees) in [(0i16, 0), (26, 26), (-30, -30), (690, -30)] {
            let mut bytes = [0u8; 48];
            bytes[28..30].copy_from_slice(&wire.to_le_bytes());
            let report: HdSettingsReport = decode_head(&bytes).unwrap();
            assert_eq!(report.settings.bearing_alignment(), half_degrees, "{wire}");
        }
    }

    fn identity_lookup() -> WireToLegendTable {
        let mut lookup = [0u8; BYTE_LOOKUP_LENGTH];
        for (j, slot) in lookup.iter_mut().enumerate() {
            *slot = j as u8;
        }
        lookup
    }

    /// Build a minimal `Legend` for tests.
    fn empty_legend() -> Legend {
        Legend {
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
        }
    }

    #[test]
    fn unpack_hd_spoke_expands_each_bit() {
        // Two bytes = 16 bits = 16 samples. Bit 0 (LSB) of byte 0 first.
        let packed = [0b1010_1010, 0b0000_1111];
        let samples = unpack_hd_spoke(&packed, &identity_lookup());
        assert_eq!(samples.len(), 16);
        // Byte 0: 10101010 → LSB first → 0,1,0,1,0,1,0,1
        assert_eq!(&samples[..8], &[0, 255, 0, 255, 0, 255, 0, 255]);
        // Byte 1: 00001111 → LSB first → 1,1,1,1,0,0,0,0
        assert_eq!(&samples[8..], &[255, 255, 255, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn unpack_hd_spoke_empty_input() {
        let samples = unpack_hd_spoke(&[], &identity_lookup());
        assert!(samples.is_empty());
    }

    #[test]
    fn wire_to_legend_xhd_halves_intensity() {
        let lookup = wire_to_legend(&empty_legend(), true, false);
        assert_eq!(lookup[0], 0);
        assert_eq!(lookup[2], 1);
        assert_eq!(lookup[200], 100);
        assert_eq!(lookup[254], 127);
        assert_eq!(lookup[255], 127);
    }

    #[test]
    fn wire_to_legend_hd_passes_through() {
        let lookup = wire_to_legend(&empty_legend(), false, false);
        assert_eq!(lookup[0], 0);
        assert_eq!(lookup[1], 1);
        assert_eq!(lookup[128], 128);
        assert_eq!(lookup[255], 255);
    }

    /// Both ranges of a dual-range radar show MotionScope once the radar
    /// reports it on. Range B's table was never rebuilt, so its Doppler
    /// echoes were drawn, and handed to ARPA, as ordinary ones.
    #[test]
    fn a_reported_motionscope_mode_maps_the_doppler_bands() {
        let mut legend = empty_legend();
        legend.doppler_approaching = Some((128, 4));
        legend.doppler_receding = Some((132, 4));
        let mut range = RangeState {
            range_meters: 0,
            doppler: DopplerMode::None,
            gain_level: 0,
            gain_auto: false,
            wire_to_legend: wire_to_legend(&legend, true, false),
        };
        assert_eq!(range.wire_to_legend[0xF0], 120);

        assert!(range.set_doppler(DopplerMode::Both, &legend, true));
        assert_eq!(range.wire_to_legend[0xF0], 132);
        assert_eq!(range.wire_to_legend[0xF8], 128);
        assert!(!range.set_doppler(DopplerMode::Both, &legend, true));

        assert!(range.set_doppler(DopplerMode::None, &legend, true));
        assert_eq!(range.wire_to_legend, wire_to_legend(&legend, true, false));
    }

    /// A radar with MotionScope on reports 1, which the control shows as On.
    #[test]
    fn motionscope_is_on_or_off() {
        assert_eq!(motionscope_mode(0), DopplerMode::None);
        assert_eq!(motionscope_mode(1), DopplerMode::Both);
        assert_eq!(DopplerMode::Both as i32, 1);
    }

    #[test]
    fn wire_to_legend_xhd_doppler_maps_bands() {
        // Build a minimal legend with 4 Doppler entries per direction.
        // The approaching band starts at index 120, receding at 124.
        let mut legend = empty_legend();
        legend.doppler_approaching = Some((120, 4));
        legend.doppler_receding = Some((124, 4));
        let lookup = wire_to_legend(&legend, true, true);

        // Normal intensity: 0x00–0xEF halved.
        assert_eq!(lookup[0x00], 0, "zero stays zero");
        assert_eq!(lookup[0x02], 1, "low normal → 1");
        assert_eq!(lookup[0xEF], 0xEF / 2, "top of normal band");

        // Receding band: 0xF0–0xF7 → 4 legend indices.
        // 8 wire sub-levels mapped to 4 legend entries via sub*4/8:
        // sub 0,1 → idx 0; sub 2,3 → idx 1; sub 4,5 → idx 2; sub 6,7 → idx 3
        assert_eq!(lookup[0xF0], 124);
        assert_eq!(lookup[0xF1], 124);
        assert_eq!(lookup[0xF2], 125);
        assert_eq!(lookup[0xF3], 125);
        assert_eq!(lookup[0xF6], 127);
        assert_eq!(lookup[0xF7], 127);

        // Approaching band: 0xF8–0xFF → 4 legend indices.
        assert_eq!(lookup[0xF8], 120);
        assert_eq!(lookup[0xF9], 120);
        assert_eq!(lookup[0xFE], 123);
        assert_eq!(lookup[0xFF], 123);
    }
}
