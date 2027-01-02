use std::io;
use std::net::SocketAddrV4;
use std::time::Duration;
use tokio::time::{Instant, sleep_until};
use tokio_graceful_shutdown::SubsystemHandle;

use super::command::Command;
use super::protocol::*;
use crate::Cli;
use crate::network::{SocketType, create_udp_listen};
use crate::radar::range::Ranges;
use crate::radar::settings::ControlId;
use crate::radar::{CommonRadar, Power, RadarError, RadarInfo, SharedRadars};
use crate::replay::RadarSocket;

/// The chartplotter polls the radar once a second.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// The radar never says when it is warm. The K-ASTRAL counts down this long
/// from the moment it starts talking to the radar, however long the radar
/// has been on, so Mayara does the same.
const WARMUP: Duration = Duration::from_secs(100);

pub(crate) struct OnwaReportReceiver {
    common: CommonRadar,
    command_sender: Option<Command>,
    /// From the latest state report or range echo; spokes do not say.
    range_index: Option<u8>,
    /// A chartplotter's zoom mode, which a spoke does not tell either.
    zoom: bool,
    /// Pixels to blank at the centre: a KRA-1009 keeps the setting but sends
    /// its main bang all the same.
    main_bang_pixels: usize,
    prev_angle: Option<u16>,
    warmup: Warmup,
}

/// Mayara's own warm-up countdown, since the radar reports none.
#[derive(Default)]
struct Warmup {
    /// When the warm-up ends; `None` once the radar is known to be warm.
    warm_at: Option<Instant>,
    /// Whether a state report has arrived, so first contact counts once.
    seen: bool,
}

impl Warmup {
    /// Every state report: the first starts the countdown unless the radar
    /// is already transmitting, and a transmitting radar ends it. Returns
    /// the time left.
    fn on_report(&mut self, transmitting: bool, now: Instant) -> Duration {
        if !self.seen {
            self.seen = true;
            if !transmitting {
                self.restart(now);
            }
        }
        if transmitting {
            self.warm_at = None;
        }
        let remaining = self
            .warm_at
            .map_or(Duration::ZERO, |t| t.saturating_duration_since(now));
        if remaining.is_zero() {
            self.warm_at = None;
        }
        remaining
    }

    /// The radar has just powered up.
    fn restart(&mut self, now: Instant) {
        self.warm_at = Some(now + WARMUP);
    }
}

/// Whole seconds left, rounded up so the countdown reads 100 to 1 and never
/// shows 0 while still warming up.
fn countdown_seconds(remaining: Duration) -> f64 {
    remaining.as_secs_f64().ceil()
}

impl OnwaReportReceiver {
    pub(crate) fn new(args: &Cli, radars: SharedRadars, info: RadarInfo) -> Self {
        let key = info.key();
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
        // One spoke arrives per datagram; batch ~1/32 of a revolution per
        // broadcast so compression and framing are not paid per spoke.
        let target = common.info.spokes_per_revolution.div_ceil(32) as usize;
        common.set_spoke_batch_threshold(target);

        OnwaReportReceiver {
            common,
            command_sender,
            range_index: None,
            zoom: false,
            main_bang_pixels: 0,
            prev_angle: None,
            warmup: Warmup::default(),
        }
    }

    pub(crate) async fn run(mut self, subsys: &mut SubsystemHandle) -> Result<(), RadarError> {
        loop {
            if let Err(e) = self.data_loop(subsys).await {
                log::error!("{}: data loop error: {}, restarting", self.common.key, e);
            }
            if subsys.is_shutdown_requested() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    fn listen(&self, addr: &SocketAddrV4) -> io::Result<RadarSocket> {
        create_udp_listen(addr, &self.common.info.nic_addr, SocketType::Broadcast)
    }

    async fn data_loop(&mut self, subsys: &SubsystemHandle) -> Result<(), RadarError> {
        let mut spokes = self.listen(&SPOKE_ADDRESS).map_err(RadarError::Io)?;
        let mut states = self.listen(&STATE_ADDRESS).map_err(RadarError::Io)?;
        let mut replies = self.listen(&REPLY_ADDRESS).map_err(RadarError::Io)?;
        let mut devices = self.listen(&DEVICE_ADDRESS).map_err(RadarError::Io)?;

        let mut spoke_buf = Vec::with_capacity(2048);
        let mut state_buf = Vec::with_capacity(2048);
        let mut reply_buf = Vec::with_capacity(2048);
        let mut device_buf = Vec::with_capacity(2048);
        let mut next_keepalive = Instant::now();

        loop {
            tokio::select! {
                _ = subsys.on_shutdown_requested() => return Ok(()),

                _ = sleep_until(next_keepalive), if self.command_sender.is_some() => {
                    next_keepalive = Instant::now() + KEEPALIVE_INTERVAL;
                    // A failed send already drops the command socket for a
                    // fresh one next time; restarting the loop would only
                    // stop the radar's picture and reports in the meantime.
                    if let Some(cmd) = self.command_sender.as_mut()
                        && let Err(e) = cmd.send_keepalive().await
                    {
                        log::warn!("{}: keepalive failed: {}", self.common.key, e);
                    }
                }

                r = spokes.recv_buf_from(&mut spoke_buf) => {
                    r.map_err(RadarError::Io)?;
                    self.process_spoke(&spoke_buf);
                    spoke_buf.clear();
                }

                r = states.recv_buf_from(&mut state_buf) => {
                    r.map_err(RadarError::Io)?;
                    self.process_state(&state_buf);
                    state_buf.clear();
                }

                r = replies.recv_buf_from(&mut reply_buf) => {
                    r.map_err(RadarError::Io)?;
                    self.process_reply(&reply_buf);
                    reply_buf.clear();
                }

                r = devices.recv_buf_from(&mut device_buf) => {
                    r.map_err(RadarError::Io)?;
                    if let Some(model) = parse_device_model(&device_buf) {
                        let _ = self.common.info.controls.set_string(&ControlId::ModelName, model.to_string());
                    }
                    device_buf.clear();
                }

                r = self.common.control_update_rx.recv() => {
                    if let Ok(cv) = r {
                        self.common.process_control_update(cv, &mut self.command_sender).await?;
                    }
                }
            }
        }
    }

    fn process_spoke(&mut self, data: &[u8]) {
        let Some(spoke) = parse_spoke(data, self.zoom) else {
            return;
        };
        let Some(range) = self.range_index.and_then(range_meters) else {
            return;
        };

        // Every spoke is sent twice, and the angle now and then steps back a
        // few tenths of a degree. Only a spoke ahead of the last one is new;
        // anything behind it would read as a new revolution.
        if let Some(prev) = self.prev_angle {
            let behind = (prev as usize + SPOKES - spoke.angle as usize) % SPOKES;
            if behind < SPOKES / 2 {
                return;
            }
        }
        self.prev_angle = Some(spoke.angle);

        // The strongest of the samples that make one pixel, so that a small
        // echo stays
        let samples_per_pixel = if self.zoom { ZOOM_SAMPLES } else { 1 };
        let mut pixels: Vec<u8> = spoke
            .samples
            .chunks(samples_per_pixel)
            .map(|samples| samples.iter().max().unwrap_or(&0) >> 1)
            .collect();
        let main_bang = self.main_bang_pixels.min(pixels.len());
        pixels[..main_bang].fill(0);

        // The radar knows no heading; the spoke takes the navigation heading.
        self.common.new_spoke_message();
        self.common
            .add_spoke(range as u32, self.angle_from_bow(spoke.angle), None, pixels);
        self.common.send_spoke_message();
    }

    /// The bearing from the bow of an angle the radar gives, both in tenths of
    /// a degree. The radar cannot be told how it is mounted, so mayara turns
    /// its picture and its dead sector.
    fn angle_from_bow(&self, angle: u16) -> u16 {
        let alignment = self.common.info.controls.mayara_bearing_alignment();
        (angle + tenths(alignment.unwrap_or(0.))) % SPOKES as u16
    }

    fn process_state(&mut self, data: &[u8]) {
        // The radar is alive while it reports, transmitting or not.
        self.common.info.mark_input();
        if let Some(state) = parse_state(data) {
            self.apply_state(&state);
        } else if let Some(gains) = parse_gains(data) {
            let controls = &self.common.info.controls;
            let _ = controls.set(&ControlId::Gain, gains.gain, None);
            let _ = controls.set(&ControlId::Sea, gains.sea, None);
            let _ = controls.set(&ControlId::Rain, gains.rain, None);
        }
    }

    fn apply_state(&mut self, state: &State) {
        self.set_range(state.range_index);
        self.zoom = state.zoom;
        let remaining = self.warmup.on_report(state.transmit, Instant::now());
        self.common.set_value_enabled(
            &ControlId::WarmupTime,
            countdown_seconds(remaining),
            (!remaining.is_zero()) as u8,
        );
        let power = if state.transmit {
            Power::Transmit
        } else if !remaining.is_zero() {
            Power::Preparing
        } else {
            Power::Standby
        };
        let controls = &self.common.info.controls;
        let _ = controls.set(&ControlId::Power, power as u32 as f64, None);
        let _ = controls.set(&ControlId::TargetExpansion, state.echo_stretch as f64, None);
        let _ = controls.set(
            &ControlId::InterferenceRejection,
            state.interference_rejection as f64,
            None,
        );
        let _ = controls.set(
            &ControlId::NoiseRejection,
            state.noise_rejection as f64,
            None,
        );
        let _ = controls.set(&ControlId::DisplayTiming, state.sweep_timing as f64, None);
        let _ = controls.set(
            &ControlId::Tune,
            state.manual_tune as f64,
            Some(state.tune_auto),
        );
        let _ = controls.set(&ControlId::WeakEchoes, state.sampling_range as f64, None);
        self.main_bang_pixels = state.main_bang_suppression as usize;
        let _ = controls.set(
            &ControlId::MainBangSuppression,
            state.main_bang_suppression as f64,
            None,
        );
        // Its level is in the gains report
        let _ = controls.set_auto_state(&ControlId::Sea, state.sea_auto);
        let (start, end) = state.dead_sector;
        self.common.set_sector(
            &ControlId::NoTransmitSector1,
            self.angle_from_bow(start) as f64,
            self.angle_from_bow(end) as f64,
            Some(state.dead_sector_on),
        );
    }

    fn set_range(&mut self, index: u8) {
        let Some(meters) = range_meters(index) else {
            log::debug!("{}: unknown range index {}", self.common.key, index);
            return;
        };
        self.offer_ranges_up_to(index);
        self.range_index = Some(index);
        let _ = self
            .common
            .info
            .controls
            .set(&ControlId::Range, meters as f64, None);
    }

    /// A radar that is on a range beyond the usual ones has that range and
    /// the shorter ones, so clients may choose them from now on.
    fn offer_ranges_up_to(&mut self, index: u8) {
        let needed = index as usize + 1;
        if needed <= self.common.info.ranges.len() {
            return;
        }
        self.common
            .set_ranges(Ranges::new_by_distance(&RANGES[..needed]));
        if let Some(command) = self.command_sender.as_mut() {
            command.set_ranges_offered(needed);
        }
        // A client keeps the list it was given when it first saw the radar
        self.common.info.controls.announce_controls();
    }

    fn process_reply(&mut self, data: &[u8]) {
        let Some((name, args)) = parse_reply(data) else {
            return;
        };
        match name {
            "RDACK" => {
                if let Some(index) = acked_range(args) {
                    self.set_range(index);
                }
                if let Some(zoom) = acked_zoom(args) {
                    self.zoom = zoom;
                }
            }
            "RDREST" => {
                log::info!("{}: radar powered up, warming up", self.common.key);
                self.warmup.restart(Instant::now());
            }
            "ANTFV" => {
                let _ = self
                    .common
                    .info
                    .controls
                    .set_string(&ControlId::FirmwareVersion, args.to_string());
            }
            _ => log::trace!("{}: reply {} {}", self.common.key, name, args),
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::broadcast;

    use super::*;
    use crate::stream::SignalKDelta;

    fn receiver() -> OnwaReportReceiver {
        receiver_with_client().0
    }

    /// A receiver, and what a client connected to it gets.
    fn receiver_with_client() -> (OnwaReportReceiver, broadcast::Receiver<SignalKDelta>) {
        use clap::Parser;
        let args = Cli::parse_from(["mayara-server", "--replay"]);
        let mut client = None;
        let mut info = crate::radar::ui_strings::radar_info(crate::Brand::Onwa, &args, |id, tx| {
            client = Some(tx.subscribe());
            super::super::settings::new(id, tx, &args)
        });
        info.set_ranges(Ranges::new_by_distance(&RANGES[..RANGES_ALWAYS_OFFERED]));
        let receiver = OnwaReportReceiver::new(&args, SharedRadars::new(), info);
        (receiver, client.unwrap())
    }

    /// The range shown and the longest one offered, in metres.
    fn ranges(receiver: &OnwaReportReceiver) -> (Option<f64>, Option<i32>) {
        let range = receiver
            .common
            .info
            .controls
            .get(&ControlId::Range)
            .unwrap();
        let longest = range.item().valid_values.as_ref().unwrap().last().copied();
        (range.value, longest)
    }

    /// A KRA-1009 ends at 36 NM, a larger radar at up to 72, and nothing but
    /// the range it is on tells them apart.
    #[test]
    fn a_longer_range_is_offered_once_the_radar_is_on_it() {
        let mut receiver = receiver();
        receiver.process_reply(b"#ACMD,$RDACK,$TXRNG,14*\r\n");
        assert_eq!(
            ranges(&receiver),
            (Some(RANGES[14] as f64), Some(RANGES[14]))
        );

        receiver.process_reply(b"#ACMD,$RDACK,$TXRNG,16*\r\n");
        assert_eq!(
            ranges(&receiver),
            (Some(RANGES[16] as f64), Some(RANGES[16]))
        );

        receiver.process_reply(b"#ACMD,$RDACK,$TXRNG,3*\r\n");
        assert_eq!(
            ranges(&receiver),
            (Some(RANGES[3] as f64), Some(RANGES[16]))
        );
    }

    /// A GUI that is open when the chartplotter selects 64 NM has no such range
    /// yet, and would step from there to the shortest one.
    #[test]
    fn a_connected_client_is_told_of_a_longer_range() {
        use crate::radar::settings::announced_definitions;

        let (mut receiver, mut client) = receiver_with_client();
        receiver.process_reply(b"#ACMD,$RDACK,$TXRNG,16*\r\n");
        let announced = announced_definitions(&mut client);
        let offered = announced["range"]["validValues"].as_array().unwrap();
        assert_eq!(
            offered.last().unwrap().as_f64(),
            ranges(&receiver).1.map(f64::from)
        );
        assert_eq!(offered.len(), 17);
    }

    /// The pixels up to the level set are blank, and the next one is not.
    #[test]
    fn main_bang_suppression_blanks_the_centre() {
        use crate::protos::RadarMessage::RadarMessage;
        use protobuf::Message;

        const SPOKE_BYTES: usize = 1000;
        const HEADER: usize = 4;
        let mut receiver = receiver();
        receiver.common.set_spoke_batch_threshold(0);
        let mut picture = receiver.common.info.message_tx.subscribe();
        receiver.process_reply(b"#ACMD,$RDACK,$TXRNG,3*\r\n");
        for (angle, suppressed) in [(10u16, 0), (11, 12), (12, 255)] {
            receiver.main_bang_pixels = suppressed;
            let mut spoke = vec![200; SPOKE_BYTES];
            spoke[..HEADER].fill(0);
            spoke[..2].copy_from_slice(&angle.to_le_bytes());
            receiver.process_spoke(&spoke);
            let message = RadarMessage::parse_from_bytes(&picture.try_recv().unwrap()).unwrap();
            let data = &message.spokes[0].data;
            assert_eq!(data.len(), SPOKE_LEN);
            assert_eq!(data.iter().position(|&p| p > 0), Some(suppressed));
        }
    }

    /// A chartplotter's zoom mode spreads the selected range over twice as
    /// many samples. An echo halfway the range stays halfway the picture.
    #[test]
    fn an_echo_keeps_its_distance_when_a_chartplotter_zooms() {
        use crate::protos::RadarMessage::RadarMessage;
        use protobuf::Message;

        const SPOKE_BYTES: usize = 1000;
        const HEADER: usize = 4;
        let mut receiver = receiver();
        receiver.common.set_spoke_batch_threshold(0);
        let mut picture = receiver.common.info.message_tx.subscribe();
        receiver.process_reply(b"#ACMD,$RDACK,$TXRNG,3*\r\n");
        let mut echo_at = |receiver: &mut OnwaReportReceiver, angle: u16, sample: usize| {
            let mut spoke = vec![0; SPOKE_BYTES];
            spoke[..2].copy_from_slice(&angle.to_le_bytes());
            spoke[HEADER + sample] = 200;
            receiver.process_spoke(&spoke);
            let message = RadarMessage::parse_from_bytes(&picture.try_recv().unwrap()).unwrap();
            let data = &message.spokes[0].data;
            (data.len(), data.iter().position(|&p| p > 0))
        };

        let halfway = (SPOKE_LEN, Some(160));
        assert_eq!(echo_at(&mut receiver, 10, 160), halfway);
        receiver.process_reply(b"#ACMD,$RDACK,$SETZM,1*\r\n");
        assert_eq!(echo_at(&mut receiver, 11, 320), halfway);
        assert_eq!(echo_at(&mut receiver, 12, 321), halfway);
        receiver.process_reply(b"#ACMD,$RDACK,$SETZM,0*\r\n");
        assert_eq!(echo_at(&mut receiver, 13, 160), halfway);
    }

    /// The level a KRA-1009 came with, 12.15 V, must not be read as 12: it
    /// would be put back as 12 by whoever restores it.
    #[test]
    fn the_tune_level_keeps_its_hundredths() {
        let args = <Cli as clap::Parser>::parse_from(["mayara-server"]);
        let controls = super::super::settings::controls_for_every_model(&args).remove(0);
        for hundredths in [500., 1215., 3000.] {
            controls
                .set(&ControlId::Tune, hundredths, Some(true))
                .unwrap();
            let volts = controls.get(&ControlId::Tune).unwrap().value.unwrap();
            assert_eq!(
                manual_tune_command(volts),
                format!("$MANTU,{hundredths}*\r\n").into_bytes()
            );
        }
    }

    /// A receiver whose radar stands this far clockwise of the bow.
    fn aligned_receiver(degrees: f64) -> OnwaReportReceiver {
        let receiver = receiver();
        let controls = &receiver.common.info.controls;
        controls.set_mayara_bearing_alignment(degrees);
        receiver
    }

    #[test]
    fn the_alignment_turns_an_angle_clockwise() {
        for (degrees, angle, from_bow) in [
            (0., 450, 450),
            (24.5, 450, 695),
            (24.5, 3500, 145),
            (-24.5, 450, 205),
            (-24.5, 100, 3455),
            (180., 1800, 0),
        ] {
            let receiver = aligned_receiver(degrees);
            assert_eq!(
                receiver.angle_from_bow(angle),
                from_bow,
                "{angle} at {degrees}°"
            );
        }
    }

    /// The picture and the dead sector turn together, so the sector stays over
    /// the echoes it hides.
    #[test]
    fn the_picture_and_the_dead_sector_turn_by_the_alignment() {
        use crate::protos::RadarMessage::RadarMessage;
        use protobuf::Message;

        const SPOKE_BYTES: usize = 1000;
        let mut receiver = aligned_receiver(-10.);
        receiver.common.set_spoke_batch_threshold(0);
        let mut picture = receiver.common.info.message_tx.subscribe();
        receiver.process_reply(b"#ACMD,$RDACK,$TXRNG,3*\r\n");
        let mut spoke = vec![7; SPOKE_BYTES];
        spoke[..2].copy_from_slice(&450u16.to_le_bytes());

        receiver.process_spoke(&spoke);
        receiver.apply_state(&State {
            mac: [0; 6],
            netmask: std::net::Ipv4Addr::UNSPECIFIED,
            dead_sector: (50, 1808),
            dead_sector_on: true,
            range_index: 3,
            echo_stretch: 0,
            interference_rejection: 0,
            noise_rejection: 0,
            sweep_timing: 0,
            sampling_range: 0,
            main_bang_suppression: 0,
            zoom: false,
            sea_auto: false,
            tune_auto: true,
            manual_tune: 1215,
            transmit: true,
        });

        let message = RadarMessage::parse_from_bytes(&picture.try_recv().unwrap()).unwrap();
        assert_eq!(message.spokes[0].angle, 350);
        let controls = &receiver.common.info.controls;
        let sector = controls.get(&ControlId::NoTransmitSector1).unwrap();
        let degrees = |v: Option<f64>| (v.unwrap().to_degrees() * 10.).round() / 10.;
        assert_eq!(degrees(sector.value), -5.);
        assert_eq!(degrees(sector.end_value), 170.8);
    }

    #[test]
    fn first_contact_in_standby_counts_down() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        assert_eq!(w.on_report(false, t0), WARMUP);
        assert_eq!(
            w.on_report(false, t0 + Duration::from_secs(40)),
            Duration::from_secs(60)
        );
        assert_eq!(w.on_report(false, t0 + WARMUP), Duration::ZERO);
    }

    #[test]
    fn a_transmitting_radar_is_warm() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        assert_eq!(w.on_report(true, t0), Duration::ZERO);
        assert_eq!(
            w.on_report(false, t0),
            Duration::ZERO,
            "no countdown later either"
        );

        let mut w = Warmup::default();
        w.on_report(false, t0);
        assert_eq!(
            w.on_report(true, t0 + Duration::from_secs(10)),
            Duration::ZERO,
            "transmitting ends the countdown"
        );
        assert_eq!(
            w.on_report(false, t0 + Duration::from_secs(11)),
            Duration::ZERO
        );
    }

    #[test]
    fn countdown_never_shows_zero_while_warming_up() {
        assert_eq!(countdown_seconds(WARMUP), 100.0);
        assert_eq!(countdown_seconds(Duration::from_millis(99_400)), 100.0);
        assert_eq!(countdown_seconds(Duration::from_millis(500)), 1.0);
        assert_eq!(countdown_seconds(Duration::ZERO), 0.0);
    }

    #[test]
    fn a_reboot_restarts_the_countdown() {
        let t0 = Instant::now();
        let mut w = Warmup::default();
        w.on_report(false, t0);
        let later = t0 + Duration::from_secs(300);
        assert_eq!(w.on_report(false, later), Duration::ZERO);
        w.restart(later);
        assert_eq!(w.on_report(false, later), WARMUP);
    }
}
