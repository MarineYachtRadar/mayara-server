use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::{Instant, sleep_until};
use tokio_graceful_shutdown::SubsystemHandle;

use super::command::Command;
use super::protocol::*;
use crate::Cli;
use crate::network::{SocketType, create_connected_unicast, create_udp_listen};
use crate::radar::CommonRadar;
use crate::radar::SharedRadars;
use crate::radar::SpokeBearing;
use crate::radar::range::Ranges;
use crate::radar::settings::ControlId;
use crate::radar::{Power, RadarError, RadarInfo};
use crate::util::PrintableSlice;

/// Receive on the connected socket, or never if there is none (a replay).
async fn recv_unicast(
    socket: Option<&UdpSocket>,
    buf: &mut Vec<u8>,
) -> std::io::Result<(usize, SocketAddr)> {
    match socket {
        Some(socket) => socket.recv_buf_from(buf).await,
        None => std::future::pending().await,
    }
}

/// A spoke's samples: 4-bit, two to a byte, low nibble first, of which the
/// first `pixels` are the spoke. Only 0-7 occur; anything above is clamped
/// to the strongest level.
fn unpack_spoke(data: &[u8], pixels: usize) -> Vec<u8> {
    data.iter()
        .flat_map(|b| [b & 0x0F, b >> 4])
        .take(pixels)
        .map(|v| v.min(PIXEL_VALUES - 1))
        .collect()
}

pub(crate) struct KodenReportReceiver {
    common: CommonRadar,
    command_sender: Option<Command>,
    /// Whether the last keep-alive tick left the packet out, so the
    /// transition is logged once rather than every 10 s.
    stood_down: bool,
    /// Whether the radar has reported its model code.
    model_known: bool,
    /// Ask the startup questions again: a radar found while transmitting
    /// answers nothing until it goes to standby.
    startup_due: bool,
    /// The alignment the no-transmit sector is shown with, as a wire angle.
    sector_alignment: u16,
}

impl KodenReportReceiver {
    pub(crate) fn new(args: &Cli, radars: SharedRadars, info: RadarInfo) -> Self {
        let key = info.key();
        let sector_alignment = wire_alignment(&info.controls);
        let command_sender = if args.is_replay() {
            None
        } else {
            Some(Command::new(&info))
        };

        let control_update_rx = info.control_update_subscribe();
        let arpa_tx = radars.get_arpa_tx();

        let mut common = CommonRadar::new(
            args,
            key,
            info,
            radars,
            control_update_rx,
            args.is_replay(),
            arpa_tx,
        );
        // Coalesce ~1/32 of a revolution of spokes per broadcast so each
        // compression / WebSocket-framing cycle amortises across the
        // batch instead of firing per spoke.
        let target = common.info.spokes_per_revolution.div_ceil(32) as usize;
        common.set_spoke_batch_threshold(target);

        KodenReportReceiver {
            common,
            command_sender,
            stood_down: false,
            model_known: false,
            startup_due: false,
            sector_alignment,
        }
    }

    pub(crate) async fn run(mut self, subsys: &mut SubsystemHandle) -> Result<(), RadarError> {
        loop {
            if let Err(e) = self.data_loop(subsys).await {
                log::error!("{}: Data loop error: {}, restarting", self.common.key, e);
            }
            if subsys.is_shutdown_requested() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn data_loop(&mut self, subsys: &SubsystemHandle) -> Result<(), RadarError> {
        // One socket on the radar's port, from the address the radar was
        // found on and connected to the radar, both sends to the radar and
        // receives what it sends back. The radar answers its last client by
        // unicast; every interface's listen socket shares that port, and only
        // a connected socket is sure to get the answers.
        let mut unicast: Option<Arc<UdpSocket>> = None;
        if let Some(ref mut cmd) = self.command_sender {
            let socket = create_connected_unicast(
                &self.common.info.nic_addr,
                RADAR_PORT,
                &self.common.info.send_command_addr,
            )
            .map_err(RadarError::Io)?;
            let socket = Arc::new(socket);
            cmd.set_socket(socket.clone());
            unicast = Some(socket);

            // Send startup request
            cmd.send_startup().await?;
        }
        // Until the model is known, offer every range in the table: the
        // radar takes the next one it has.
        if self.common.info.ranges.is_empty() {
            self.common
                .set_ranges(Ranges::new_by_distance(&range_table_meters(u8::MAX)));
        }
        let mut unicast_buf = Vec::with_capacity(4096);

        // The locator holds the Koden port on every interface, so this socket
        // has to share it.
        let mut recv_socket = create_udp_listen(
            &BROADCAST_ADDRESS,
            &self.common.info.nic_addr,
            SocketType::Broadcast,
        )
        .map_err(RadarError::Io)?;

        let mut buf = Vec::with_capacity(4096);
        let mut next_keepalive = Instant::now() + Duration::from_secs(KEEPALIVE_INTERVAL_SECS);

        loop {
            tokio::select! {
                _ = subsys.on_shutdown_requested() => {
                    return Ok(());
                }

                _ = sleep_until(next_keepalive) => {
                    next_keepalive = Instant::now() + Duration::from_secs(KEEPALIVE_INTERVAL_SECS);
                    if let Some(ref cmd) = self.command_sender {
                        // The keep-alive is what holds the radar up for us, so it
                        // is left out while nobody is watching and the radar
                        // may stand down. Another controller keeps it up with
                        // its own.
                        let stand_down = self.common.info.stand_down();
                        if stand_down != self.stood_down {
                            self.stood_down = stand_down;
                            if stand_down {
                                log::info!(
                                    "{}: nobody watching, dropping keep-alive so the radar can stand down",
                                    self.common.key
                                );
                            } else {
                                log::info!("{}: client connected, resuming keep-alive", self.common.key);
                            }
                        }
                        if stand_down {
                            // Still ask something that only reads, or the
                            // radar, which says nothing unasked once warm,
                            // goes silent and is taken for off.
                            cmd.send_mac_request().await?;
                        } else {
                            cmd.send_keepalive().await?;
                        }
                    }
                }

                result = recv_unicast(unicast.as_deref(), &mut unicast_buf) => {
                    match result {
                        Ok((_len, from)) => {
                            self.process_datagram(&unicast_buf, &from);
                            unicast_buf.clear();
                            self.send_startup_if_due().await?;
                        }
                        Err(e) => {
                            log::error!("{}: recv error: {}", self.common.key, e);
                            return Err(RadarError::Io(e));
                        }
                    }
                }

                result = recv_socket.recv_buf_from(&mut buf) => {
                    match result {
                        Ok((_len, from)) => {
                            self.process_datagram(&buf, &from);
                            buf.clear();
                            self.send_startup_if_due().await?;
                        }
                        Err(e) => {
                            log::error!("{}: recv error: {}", self.common.key, e);
                            return Err(RadarError::Io(e));
                        }
                    }
                }

                r = self.common.control_update_rx.recv() => {
                    match r {
                        Err(_) => {},
                        Ok(cv) => {
                            self.turn_sector_with_alignment();
                            self.common.process_control_update(cv, &mut self.command_sender).await?;
                        },
                    }
                }
            }
        }
    }

    async fn send_startup_if_due(&mut self) -> Result<(), RadarError> {
        if std::mem::take(&mut self.startup_due)
            && let Some(ref cmd) = self.command_sender
        {
            cmd.send_startup().await?;
        }
        Ok(())
    }

    /// The radar port is shared with the locator and with any other Koden
    /// radar on the network, so only this radar's own datagrams are its
    /// input. Without marking it, the watchdog decays the power state to Off
    /// between status reports.
    fn process_datagram(&mut self, data: &[u8], from: &SocketAddr) {
        if from.ip() != IpAddr::V4(*self.common.info.addr.ip()) {
            return;
        }
        self.common.info.mark_input();
        self.turn_sector_with_alignment();
        self.process_packet(data);
    }

    fn process_packet(&mut self, data: &[u8]) {
        if data.len() < 3 {
            return;
        }

        match data[0] {
            CONTROL_PREFIX => self.process_control_response(data),
            STATUS_PREFIX => self.process_status_response(data),
            b'{' => {
                if data.len() >= IMG_MIN_SIZE && data[0..4] == IMAGE_MARKER {
                    self.process_image_data(data);
                }
            }
            _ => {
                log::trace!(
                    "{}: Unknown packet start 0x{:02X}",
                    self.common.key,
                    data[0]
                );
            }
        }
    }

    /// The radar is past its warm-up: no time is left of it.
    fn warmed_up(&mut self) {
        self.common.set_value_enabled(&ControlId::WarmupTime, 0, 0);
    }

    fn process_control_response(&mut self, data: &[u8]) {
        if data.len() < 3 || data[data.len() - 1] != PACKET_END {
            return;
        }

        match data[1] {
            RESP_WARMUP => {
                // Without a value, the byte read would be the packet's end.
                if data.len() < RESP_WARMUP_LENGTH {
                    return;
                }
                let seconds = data[2];
                if seconds == WARMUP_COMPLETE {
                    log::info!("{}: Warmup complete, standby", self.common.key);
                    self.warmed_up();
                    let _ = self.common.info.controls.set(
                        &ControlId::Power,
                        Power::Standby as u32 as f64,
                        None,
                    );
                } else {
                    log::debug!(
                        "{}: Warming up: {}:{:02}",
                        self.common.key,
                        seconds / 60,
                        seconds % 60
                    );
                    self.common
                        .set_value_enabled(&ControlId::WarmupTime, seconds, 1);
                    let _ = self.common.info.controls.set(
                        &ControlId::Power,
                        Power::Preparing as u32 as f64,
                        None,
                    );
                }
            }
            RESP_POWER => {
                log::info!("{}: Power on", self.common.key);
                let _ = self.common.info.controls.set(
                    &ControlId::Power,
                    Power::Preparing as u32 as f64,
                    None,
                );
            }
            RESP_ERROR => {
                if data.len() >= 4 {
                    log::warn!("{}: Radar error code: 0x{:02X}", self.common.key, data[2]);
                }
            }
            _ => {
                log::trace!(
                    "{}: Unknown control response: {}",
                    self.common.key,
                    PrintableSlice::new(data)
                );
            }
        }
    }

    /// The settings the image header carries. Unchanged values are not sent
    /// on to clients.
    fn settings_from_image_header(&self, data: &[u8]) {
        let controls = &self.common.info.controls;
        let level = |i: usize| (data[i] as f64).min(MAX_LEVEL);
        let _ = controls.set(&ControlId::Gain, level(IMG_GAIN), None);
        let _ = controls.set(&ControlId::Rain, level(IMG_FTC), None);
        let _ = controls.set(&ControlId::Sea, level(IMG_STC), None);
        self.sea_mode(data[IMG_STC_MODE]);
        if data[IMG_PULSE_LENGTH] <= 1 {
            let _ = controls.set(&ControlId::PulseWidth, data[IMG_PULSE_LENGTH] as f64, None);
        }
        if data[IMG_INTERFERENCE_REJECTION] <= 3 {
            let ir = data[IMG_INTERFERENCE_REJECTION] as f64;
            let _ = controls.set(&ControlId::InterferenceRejection, ir, None);
        }
        let expansion = if data[IMG_TARGET_EXPANSION] == 0 {
            1.
        } else {
            0.
        };
        let _ = controls.set(&ControlId::TargetExpansion, expansion, None);
    }

    /// Sea's Auto and Sea State from the STC mode the radar reports.
    fn sea_mode(&self, mode: u8) {
        let Some((auto, state)) = sea_from_stc_mode(mode) else {
            return;
        };
        let controls = &self.common.info.controls;
        let _ = controls.set_auto_state(&ControlId::Sea, auto);
        if let Some(state) = state {
            let _ = controls.set(&ControlId::SeaState, state, None);
        }
    }

    /// A warm radar says nothing of its state unasked: one heard answering,
    /// that Mayara still has as off, is up, so at least in standby. A 0x74
    /// status or image data says whether it transmits.
    fn at_least_standby(&self) {
        let controls = &self.common.info.controls;
        if controls.get(&ControlId::Power).and_then(|c| c.value) == Some(Power::Off as u32 as f64) {
            log::info!("{}: answering, so standby", self.common.key);
            let _ = controls.set(&ControlId::Power, Power::Standby as u32 as f64, None);
        }
    }

    fn process_status_response(&mut self, data: &[u8]) {
        if data.len() < 3 || data[data.len() - 1] != PACKET_END {
            return;
        }

        let cmd = data[1];
        match cmd {
            CMD_GAIN => {
                if data.len() == 4 {
                    let val = (data[2] as f64).min(MAX_LEVEL);
                    let _ = self.common.info.controls.set(&ControlId::Gain, val, None);
                }
            }
            CMD_STC => {
                if data.len() == 4 {
                    let val = (data[2] as f64).min(MAX_LEVEL);
                    let _ = self.common.info.controls.set(&ControlId::Sea, val, None);
                }
            }
            CMD_FTC => {
                if data.len() == 4 {
                    let val = (data[2] as f64).min(MAX_LEVEL);
                    let _ = self.common.info.controls.set(&ControlId::Rain, val, None);
                }
            }
            CMD_AUTO_GAIN_MODE => {
                if data.len() == 4 {
                    let auto = data[2] == WIRE_TRUE;
                    let _ = self.common.info.controls.set(
                        &ControlId::Gain,
                        self.common
                            .info
                            .controls
                            .get(&ControlId::Gain)
                            .and_then(|c| c.value)
                            .unwrap_or(0.),
                        Some(auto),
                    );
                }
            }
            CMD_TARGET_EXPANSION => {
                if data.len() == 4 {
                    // Wire: 0x00=on, 0x11=off (inverted)
                    let val = if data[2] == WIRE_FALSE { 0. } else { 1. };
                    let _ = self
                        .common
                        .info
                        .controls
                        .set(&ControlId::TargetExpansion, val, None);
                }
            }
            CMD_AUTO_STC_MODE => {
                if data.len() == 4 {
                    self.sea_mode(data[2]);
                }
            }
            CMD_PULSE_LENGTH => {
                if data.len() == 4 {
                    let _ =
                        self.common
                            .info
                            .controls
                            .set(&ControlId::PulseWidth, data[2] as f64, None);
                }
            }
            CMD_INTERFERENCE_REJECTION => {
                if data.len() == 4 {
                    let val = match data[2] {
                        0x00 => 0.,
                        0x11 => 1.,
                        0x22 => 2.,
                        0x33 => 3.,
                        _ => 0.,
                    };
                    let _ =
                        self.common
                            .info
                            .controls
                            .set(&ControlId::InterferenceRejection, val, None);
                }
            }
            CMD_TRANSMISSION_MODE => {
                if data.len() == 4 {
                    // The radar may have said so in a packet that was lost.
                    self.warmed_up();
                    if data[2] == WIRE_TRUE {
                        log::info!("{}: Transmitting", self.common.key);
                        let _ = self.common.info.controls.set(
                            &ControlId::Power,
                            Power::Transmit as u32 as f64,
                            None,
                        );
                    } else {
                        log::info!("{}: Standby", self.common.key);
                        // While transmitting it answered nothing; now it will.
                        self.startup_due = !self.model_known;
                        let _ = self.common.info.controls.set(
                            &ControlId::Power,
                            Power::Standby as u32 as f64,
                            None,
                        );
                    }
                }
            }
            CMD_MODEL_INFO => {
                if let Some((rom, software, serial)) = model_info(data) {
                    log::info!(
                        "{}: ROM version {}, software version {}, serial number {}",
                        self.common.key,
                        rom,
                        software,
                        serial
                    );
                    let controls = &self.common.info.controls;
                    let _ = controls.set_string(&ControlId::SerialNumber, serial.to_string());
                    let _ = controls.set_string(
                        &ControlId::FirmwareVersion,
                        format!("{}{:03}", rom, software),
                    );
                }
            }
            CMD_MAC_ADDRESS => {
                self.at_least_standby();
                if data.len() >= 9 {
                    log::info!(
                        "{}: MAC address: {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                        self.common.key,
                        data[2],
                        data[3],
                        data[4],
                        data[5],
                        data[6],
                        data[7]
                    );
                }
            }
            CMD_MODEL_CODE => {
                if data.len() == 4 {
                    let name = model_name(data[2]);
                    self.model_known = true;
                    self.common
                        .set_ranges(Ranges::new_by_distance(&range_table_meters(data[2])));
                    log::info!("{}: Model code {}: {}", self.common.key, data[2], name);
                    let _ = self
                        .common
                        .info
                        .controls
                        .set_string(&ControlId::ModelName, name.to_string());
                }
            }
            CMD_KEEPALIVE_ACK => {
                log::trace!("{}: Keep-alive ACK", self.common.key);
                self.at_least_standby();
            }
            CMD_TUNING_MODE => {
                if data.len() == 4 {
                    let auto = data[2] == WIRE_AUTO;
                    let _ = self
                        .common
                        .info
                        .controls
                        .set_auto_state(&ControlId::Tune, auto);
                }
            }
            CMD_COARSE_TUNING => {
                if data.len() == 4 {
                    let _ = self
                        .common
                        .info
                        .controls
                        .set(&ControlId::Tune, data[2] as f64, None);
                }
            }
            CMD_FINE_TUNING => {
                if data.len() == 4 {
                    let _ =
                        self.common
                            .info
                            .controls
                            .set(&ControlId::TuneFine, data[2] as f64, None);
                }
            }
            CMD_TRIGGER_DELAY => {
                if data.len() == 4 {
                    let _ = self.common.info.controls.set(
                        &ControlId::DisplayTiming,
                        data[2] as f64,
                        None,
                    );
                }
            }
            CMD_ANTENNA_SPEED => {
                if data.len() == 4 {
                    let _ =
                        self.common
                            .info
                            .controls
                            .set(&ControlId::ScanSpeed, data[2] as f64, None);
                }
            }
            CMD_BLANKING_SECTOR => {
                if data.len() == 7 {
                    let start = (data[2] as u16) << 8 | data[3] as u16;
                    let end = (data[4] as u16) << 8 | data[5] as u16;
                    let enabled = start != end;
                    // An empty sector is one turned off: it keeps the angles
                    // it had, to turn on again.
                    let (start, end) = if enabled {
                        // Counted from the radar's front; shown from the bow
                        let alignment = self.sector_alignment;
                        (
                            (start + alignment) % WIRE_TURN,
                            (end + alignment) % WIRE_TURN,
                        )
                    } else {
                        self.configured_sector().unwrap_or((start, end))
                    };
                    self.common.set_sector(
                        &ControlId::NoTransmitSector1,
                        start as f64,
                        end as f64,
                        Some(enabled),
                    );
                }
            }
            CMD_PARK_ANGLE => {
                if data.len() == 5 {
                    let wire = ((data[2] as u16) << 8 | data[3] as u16) as f64;
                    let _ = self
                        .common
                        .info
                        .controls
                        .set(&ControlId::ParkPosition, wire, None);
                }
            }
            _ => {
                log::trace!(
                    "{}: Status cmd=0x{:02X} len={}",
                    self.common.key,
                    cmd,
                    data.len()
                );
            }
        }
    }

    /// After a change of the alignment the radar's sector is still where it
    /// was on the antenna, so it is shown turned along with the picture. The
    /// radar itself reports its sector only in standby.
    fn turn_sector_with_alignment(&mut self) {
        let alignment = wire_alignment(&self.common.info.controls);
        let turn = (alignment + WIRE_TURN - self.sector_alignment) % WIRE_TURN;
        if turn == 0 {
            return;
        }
        self.sector_alignment = alignment;
        if let Some(ref mut command) = self.command_sender {
            command.sector_alignment = alignment;
        }
        let controls = &self.common.info.controls;
        let enabled = controls
            .get(&ControlId::NoTransmitSector1)
            .and_then(|sector| sector.enabled);
        if let Some((start, end)) = self.configured_sector().filter(|(start, end)| start != end) {
            self.common.set_sector(
                &ControlId::NoTransmitSector1,
                ((start + turn) % WIRE_TURN) as f64,
                ((end + turn) % WIRE_TURN) as f64,
                enabled,
            );
        }
    }

    /// The no-transmit sector's angles as the control holds them, on the
    /// wire's 0-1023 a turn.
    fn configured_sector(&self) -> Option<(u16, u16)> {
        let control = self
            .common
            .info
            .controls
            .get(&ControlId::NoTransmitSector1)?;
        Some((
            radians_to_koden_angle(control.value?),
            radians_to_koden_angle(control.end_value?),
        ))
    }

    fn process_image_data(&mut self, data: &[u8]) {
        let transfer_type = data[IMG_TRANSFER_TYPE];

        // Only handle normal (2) and rotated ('R') transfers
        if transfer_type != TRANSFER_NORMAL && transfer_type != TRANSFER_ROTATED {
            return;
        }

        self.warmed_up();
        // Mark as transmitting
        let _ =
            self.common
                .info
                .controls
                .set(&ControlId::Power, Power::Transmit as u32 as f64, None);

        let range_index = data[IMG_RANGE_INDEX];
        let range_meters = range_index_to_meters(range_index) as u32;
        let num_spokes = data[IMG_NUM_SPOKES] as u16;
        let samples_per_spoke =
            (data[IMG_SAMPLES_PER_SPOKE_HI] as u16) << 8 | data[IMG_SAMPLES_PER_SPOKE_LO] as u16;
        let total_spokes =
            (data[IMG_TOTAL_SPOKES_HI] as u16) << 8 | data[IMG_TOTAL_SPOKES_LO] as u16;
        let start_angle = (data[IMG_START_ANGLE_HI] as u16) << 8 | data[IMG_START_ANGLE_LO] as u16;

        // Mayara asks for one of the six resolutions; anything else is not a
        // frame to draw, and a small spoke count would fan each spoke out
        // over thousands.
        let actual_pixels = actual_spoke_pixels(samples_per_spoke);
        let Some(index) = resolution_index(samples_per_spoke, total_spokes) else {
            return;
        };
        if actual_pixels == 0 || num_spokes == 0 {
            return;
        }
        let _ = self
            .common
            .info
            .controls
            .set(&ControlId::ImageResolution, index as f64, None);

        let spoke_data_offset = if transfer_type == TRANSFER_ROTATED {
            IMG_SPOKE_DATA_ROTATED
        } else {
            IMG_SPOKE_DATA
        };

        // Update range
        let _ = self
            .common
            .info
            .controls
            .set(&ControlId::Range, range_meters as f64, None);
        self.settings_from_image_header(data);

        // A Koden sends no heading of its own: the spoke takes navdata's,
        // and standby must not mistake it for the radar's.
        let heading: Option<u16> = None;

        // Process each spoke in this frame
        let stride = spoke_stride(samples_per_spoke);
        let pixels = actual_pixels as usize;
        let alignment = spoke_alignment(&self.common.info.controls);

        self.common.new_spoke_message();

        for spoke_idx in 0..num_spokes {
            let angle_raw = start_angle.wrapping_add(spoke_idx) % total_spokes;

            // Map to our internal spoke count
            let angle: SpokeBearing =
                (angle_raw as u32 * SPOKES as u32 / total_spokes as u32) as u16;

            let spoke_offset = spoke_data_offset + (spoke_idx as usize) * stride;
            let spoke_end = spoke_offset + stride;
            if spoke_end > data.len() {
                break;
            }

            let mut scaled = unpack_spoke(&data[spoke_offset..spoke_end], pixels);
            // Past the echoes the radar repeats a stale buffer.
            let echoes = echo_samples(samples_per_spoke).min(scaled.len());
            scaled[echoes..].fill(0);
            // With fewer spokes than SPOKES, each fills the angles up to the
            // next.
            for i in 0..(SPOKES as u16 / total_spokes) {
                let from_bow = (angle + i + alignment) % SPOKES as u16;
                self.common
                    .add_spoke(range_meters, from_bow, heading, scaled.clone());
            }
        }

        self.common.send_spoke_message();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protos::RadarMessage::RadarMessage;
    use clap::Parser;
    use protobuf::Message;

    const QUIET: Duration = Duration::from_millis(50);
    const STATUS: [u8; 3] = [STATUS_PREFIX, CMD_MAC_ADDRESS, PACKET_END];

    fn receiver() -> KodenReportReceiver {
        let args = Cli::parse_from(["mayara-server", "--replay"]);
        let info = crate::radar::ui_strings::radar_info(crate::Brand::Koden, &args, |id, tx| {
            super::super::settings::new(id, tx, &args)
        });
        KodenReportReceiver::new(&args, SharedRadars::new(), info)
    }

    #[test]
    fn the_warm_up_time_left_is_reported_while_the_radar_warms_up() {
        let mut receiver = receiver();
        let controls = receiver.common.info.controls.clone();
        let warmup = || controls.get(&ControlId::WarmupTime).unwrap();
        let power = || controls.get(&ControlId::Power).unwrap().value;

        receiver.process_control_response(&[CONTROL_PREFIX, RESP_WARMUP, 115, PACKET_END]);
        assert_eq!(warmup().value, Some(115.));
        assert_eq!(warmup().enabled, Some(true));
        assert_eq!(power(), Some(Power::Preparing as u32 as f64));

        receiver.process_control_response(&[
            CONTROL_PREFIX,
            RESP_WARMUP,
            WARMUP_COMPLETE,
            PACKET_END,
        ]);
        assert_eq!(warmup().value, Some(0.));
        assert_eq!(warmup().enabled, Some(false));
        assert_eq!(power(), Some(Power::Standby as u32 as f64));
    }

    #[test]
    fn a_warm_up_report_without_a_time_is_ignored() {
        let mut receiver = receiver();
        let controls = receiver.common.info.controls.clone();
        let before = controls.get(&ControlId::WarmupTime).unwrap().enabled;

        receiver.process_control_response(&[CONTROL_PREFIX, RESP_WARMUP, PACKET_END]);
        assert_eq!(
            controls.get(&ControlId::WarmupTime).unwrap().enabled,
            before
        );
    }

    #[test]
    fn a_radar_that_transmits_is_past_its_warm_up() {
        let mut receiver = receiver();
        let controls = receiver.common.info.controls.clone();
        receiver.process_control_response(&[CONTROL_PREFIX, RESP_WARMUP, 115, PACKET_END]);

        // The report that ends the warm-up was lost.
        receiver.process_status_response(&[
            STATUS_PREFIX,
            CMD_TRANSMISSION_MODE,
            WIRE_TRUE,
            PACKET_END,
        ]);
        let warmup = controls.get(&ControlId::WarmupTime).unwrap();
        assert_eq!(warmup.value, Some(0.));
        assert_eq!(warmup.enabled, Some(false));
    }

    /// An MDS-51R's ranges: 1/8 NM rounded down so it is not taken as 1/4,
    /// and nothing past 36 NM.
    #[test]
    fn mds_51r_ranges() {
        let r = range_table_meters(1);
        assert_eq!(r.len(), 16);
        assert_eq!(r[0], 231);
        assert_eq!(*r.last().unwrap(), 66_672);
        assert_eq!(range_table_meters(9).len(), 20);
    }

    /// The geometries an MDS-51R sent, as `& 0xAD` indexes.
    #[test]
    fn resolutions() {
        assert_eq!(resolution_index(256, 2048), Some(0));
        assert_eq!(resolution_index(512, 4096), Some(3));
        assert_eq!(resolution_index(1024, 4096), Some(5));
        assert_eq!(resolution_index(1024, 1000), None);
        assert_eq!(RESOLUTIONS.len(), 6);
        assert_eq!(echo_samples(1024), 682);
        assert_eq!(echo_samples(512), 480);
    }

    /// The model info an MDS-51R sent.
    #[test]
    fn serial_number() {
        let reply = [0x23, 0x4E, 0x43, 0x00, 0x03, 0x36, 0x0D];
        assert_eq!(model_info(&reply), Some(('C', 0, 822)));
        assert_eq!(model_info(&reply[..4]), None);
    }

    /// The STC modes an MDS-51R reported, in its header and as a status.
    #[test]
    fn stc_modes() {
        assert_eq!(sea_from_stc_mode(0), Some((false, None)));
        assert_eq!(sea_from_stc_mode(1), Some((true, Some(0.))));
        assert_eq!(sea_from_stc_mode(0x22), Some((true, Some(1.))));
        assert_eq!(sea_from_stc_mode(7), None);
        assert_eq!(stc_mode_wire(0), 0x11);
        assert_eq!(stc_mode_wire(1), 0x22);
    }

    /// The range packet an MDS-51R took as 1 NM: 1500 m.
    #[test]
    fn range_is_sent_in_metres() {
        assert_eq!(range_packet(1500), [0x26, 0x20, 0x05, 0xDC, 0x0D]);
        assert_eq!(range_packet(177_792), [0x26, 0x22, 0xB6, 0x80, 0x0D]);
    }

    /// An MDS-51R spoke as captured: low nibble first, so `10 21 22 33`
    /// is the rising 0,1,1,2,2,2,3,3, not the jagged 1,0,2,1,2,2,3,3.
    #[test]
    fn spoke_samples_are_nibbles_low_first() {
        let data = [0x10, 0x21, 0x22, 0x33, 0x77, 0xF9];
        assert_eq!(
            unpack_spoke(&data, 11),
            vec![0, 1, 1, 2, 2, 2, 3, 3, 7, 7, 7]
        );
        assert_eq!(unpack_spoke(&data, 12)[11], 7, "above 7 clamps");
    }

    /// An image frame as an MDS-51R sends it: header, then `spokes` spokes
    /// of `samples` 4-bit samples from `start` on a turn of `total`.
    fn image_frame(samples: u16, total: u16, start: u16, spokes: u8) -> Vec<u8> {
        let mut frame = vec![0u8; IMG_SPOKE_DATA];
        frame[..4].copy_from_slice(&IMAGE_MARKER);
        frame[IMG_TRANSFER_TYPE] = TRANSFER_NORMAL;
        frame[IMG_NUM_SPOKES] = spokes;
        frame[IMG_SAMPLES_PER_SPOKE_LO..=IMG_SAMPLES_PER_SPOKE_HI]
            .copy_from_slice(&samples.to_le_bytes());
        frame[IMG_TOTAL_SPOKES_LO..=IMG_TOTAL_SPOKES_HI].copy_from_slice(&total.to_le_bytes());
        frame[IMG_START_ANGLE_LO..=IMG_START_ANGLE_HI].copy_from_slice(&start.to_le_bytes());
        for _ in 0..spokes {
            let mut spoke = vec![0u8; spoke_stride(samples)];
            spoke[0] = 0x21;
            frame.extend(spoke);
        }
        frame
    }

    fn decode_frame(frame: &[u8]) -> Option<RadarMessage> {
        let mut receiver = receiver();
        receiver.common.set_spoke_batch_threshold(0);
        let mut rx = receiver.common.info.message_tx.subscribe();
        receiver.process_packet(frame);
        rx.try_recv()
            .ok()
            .map(|bytes| RadarMessage::parse_from_bytes(&bytes).expect("RadarMessage"))
    }

    /// On a 2048-spoke turn each spoke also fills the angle after it, at
    /// twice its own index, with its samples unpacked low nibble first.
    #[test]
    fn an_image_frame_becomes_spokes() {
        let message = decode_frame(&image_frame(512, 2048, 10, 2)).expect("spokes");

        let angles: Vec<u32> = message.spokes.iter().map(|s| s.angle).collect();
        assert_eq!(angles, vec![20, 21, 22, 23]);
        assert!(message.spokes.iter().all(|s| s.data[..2] == [1, 2]));
    }

    /// A radar that stands clockwise of the bow has its picture turned
    /// clockwise; past a full turn the angle starts again. The test radar has
    /// half the spokes of a real one, so the angles stay below 2048.
    #[test]
    fn the_alignment_turns_the_picture() {
        for (degrees, start, first) in [(45., 520, 1552), (-45., 520, 528), (90., 2000, 928)] {
            let mut receiver = receiver();
            receiver.common.set_spoke_batch_threshold(0);
            let controls = &receiver.common.info.controls;
            controls.set_mayara_bearing_alignment(degrees);
            let mut picture = receiver.common.info.message_tx.subscribe();

            receiver.process_packet(&image_frame(512, 2048, start, 2));

            let message = RadarMessage::parse_from_bytes(&picture.try_recv().unwrap()).unwrap();
            let angles: Vec<u32> = message.spokes.iter().map(|s| s.angle).collect();
            assert_eq!(angles, [first, first + 1, first + 2, first + 3]);
        }
    }

    /// The radar reports no sector while it transmits, so a changed alignment
    /// has to move the one shown: on the antenna it is still the same.
    #[test]
    fn the_alignment_turns_the_sector_shown() {
        let mut receiver = receiver();
        let radar = SocketAddr::V4(receiver.common.info.addr);
        let controls = receiver.common.info.controls.clone();
        let shown = || {
            let sector = controls.get(&ControlId::NoTransmitSector1).unwrap();
            let degrees = |radians: Option<f64>| radians.unwrap().to_degrees().round();
            (
                degrees(sector.value),
                degrees(sector.end_value),
                sector.enabled,
            )
        };
        receiver.process_datagram(&blanking_report(0x100, 0x180), &radar);
        assert_eq!(shown(), (90., 135., Some(true)));

        controls.set_mayara_bearing_alignment(-45.);
        receiver.process_datagram(&STATUS, &radar);
        assert_eq!(shown(), (45., 90., Some(true)));

        receiver.process_datagram(&blanking_report(0x100, 0x180), &radar);
        assert_eq!(shown(), (45., 90., Some(true)));

        // Turned off, it keeps its place on the antenna too
        receiver.process_datagram(&blanking_report(0, 0), &radar);
        controls.set_mayara_bearing_alignment(0.);
        receiver.process_datagram(&STATUS, &radar);
        assert_eq!(shown(), (90., 135., Some(false)));
    }

    /// The sector goes out with the alignment it is shown with, so a change
    /// while one is being sent cannot leave the two apart.
    #[tokio::test]
    async fn a_sector_is_sent_with_the_alignment_it_is_shown_with() {
        use crate::brand::CommandSender;
        use crate::radar::settings::ControlValue;

        let args = Cli::parse_from(["mayara-server"]);
        let info = crate::radar::ui_strings::radar_info(crate::Brand::Koden, &args, |id, tx| {
            super::super::settings::new(id, tx, &args)
        });
        let mut receiver = KodenReportReceiver::new(&args, SharedRadars::new(), info);
        let controls = receiver.common.info.controls.clone();
        let radar = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mayara = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let command = receiver.command_sender.as_mut().unwrap();
        command.set_socket(Arc::new(mayara));
        command.set_destination(radar.local_addr().unwrap());
        let mut sector = ControlValue::new(ControlId::NoTransmitSector1, 90.into());
        sector.end_value = Some(180.);
        sector.enabled = Some(true);

        controls.set_mayara_bearing_alignment(45.);
        command.set_control(&sector, &controls).await.unwrap();

        // Sent and shown for an alignment of 0, as the receiver knew it
        let mut packet = [0; 7];
        radar.recv(&mut packet).await.unwrap();
        assert_eq!(
            packet,
            [CONTROL_PREFIX, CMD_BLANKING_SECTOR, 1, 0, 2, 0, PACKET_END]
        );

        // Then the one shown turns with the picture, and the next is sent so
        receiver.turn_sector_with_alignment();
        let shown = controls.get(&ControlId::NoTransmitSector1).unwrap();
        assert_eq!(shown.value.unwrap().to_degrees().round(), 135.);
        let command = receiver.command_sender.as_mut().unwrap();
        command.set_control(&sector, &controls).await.unwrap();
        radar.recv(&mut packet).await.unwrap();
        assert_eq!(packet[2..6], [0, 0x80, 1, 0x80]);
    }

    /// A geometry Mayara never asks for is no image: one spoke a turn
    /// would fan each spoke out over the whole circle.
    #[test]
    fn an_unknown_geometry_is_dropped() {
        assert!(decode_frame(&image_frame(512, 1, 0, 2)).is_none());
        assert!(decode_frame(&image_frame(300, 2048, 0, 2)).is_none());
    }

    fn blanking_report(start: u16, end: u16) -> [u8; 7] {
        let [start_hi, start_lo] = start.to_be_bytes();
        let [end_hi, end_lo] = end.to_be_bytes();
        [
            STATUS_PREFIX,
            CMD_BLANKING_SECTOR,
            start_hi,
            start_lo,
            end_hi,
            end_lo,
            PACKET_END,
        ]
    }

    /// The radar reports a sector turned off as empty; the angles it had
    /// stay, so it can be turned on again.
    #[test]
    fn a_reported_empty_sector_keeps_its_angles() {
        let mut receiver = receiver();
        receiver.process_packet(&blanking_report(0x100, 0x200));

        receiver.process_packet(&blanking_report(0, 0));

        let sector = receiver
            .common
            .info
            .controls
            .get(&ControlId::NoTransmitSector1)
            .expect("sector");
        assert_eq!(sector.enabled, Some(false));
        assert_eq!(sector.value, Some(90f64.to_radians()));
        assert_eq!(sector.end_value, Some(180f64.to_radians()));
    }

    /// The watchdog decays a silent radar's power to Off, so every packet
    /// must count as input, not only the image frames.
    #[test]
    fn a_status_packet_from_the_radar_counts_as_input() {
        let mut receiver = receiver();
        let radar = SocketAddr::V4(receiver.common.info.addr);
        std::thread::sleep(QUIET);

        receiver.process_datagram(&STATUS, &radar);

        assert!(receiver.common.info.input_silence() < QUIET);
    }

    /// Another radar on the shared port must not keep this one alive.
    #[test]
    fn a_packet_from_another_address_is_not_input() {
        let mut receiver = receiver();
        let other = "10.0.0.99:10001".parse().unwrap();
        std::thread::sleep(QUIET);

        receiver.process_datagram(&STATUS, &other);

        assert!(receiver.common.info.input_silence() >= QUIET);
    }
}
