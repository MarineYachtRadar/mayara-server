use async_trait::async_trait;
use std::net::SocketAddrV4;
use std::sync::Arc;
use tokio::net::UdpSocket;

use super::protocol::*;
use crate::brand::CommandSender;
use crate::radar::settings::{ControlId, ControlValue, SharedControls};
use crate::radar::{Power, RadarError, RadarInfo};

/// Gain, STC and FTC go on the wire as 0-99, the same as the radar
/// reports them in its image header; an MDS-51R takes 0x63 for anything
/// above.
fn level(value: f64) -> u8 {
    value.round().clamp(0.0, MAX_LEVEL) as u8
}

/// How long the radar stands by to take a new image resolution. It took one
/// sent 5 s after standby; a second is a guess that held on an MDS-51R.
const RESOLUTION_STANDBY: std::time::Duration = std::time::Duration::from_secs(1);

pub(crate) struct Command {
    key: String,
    /// The radar itself: commands go to it by unicast, so the route to its
    /// subnet picks the card. A limited broadcast would leave through the
    /// default route's card instead, which need not be the radar's.
    dest: SocketAddrV4,
    socket: Option<Arc<UdpSocket>>,
    /// The alignment, as a wire angle, that turns the no-transmit sector into
    /// the radar's own angles. The report receiver sets it to the one it
    /// shows the sector with: read from the control here, a change in between
    /// would leave the two apart.
    pub(super) sector_alignment: u16,
}

impl Command {
    pub(crate) fn new(info: &RadarInfo) -> Self {
        Command {
            key: info.key(),
            dest: info.send_command_addr,
            socket: None,
            sector_alignment: wire_alignment(&info.controls),
        }
    }

    pub(crate) fn set_socket(&mut self, socket: Arc<UdpSocket>) {
        self.socket = Some(socket);
    }

    #[cfg(test)]
    pub(super) fn set_destination(&mut self, radar: std::net::SocketAddr) {
        let std::net::SocketAddr::V4(radar) = radar else {
            unreachable!("bound to an IPv4 address")
        };
        self.dest = radar;
    }

    /// Send a raw byte slice to the radar.
    async fn send_raw(&self, data: &[u8]) -> Result<(), RadarError> {
        match &self.socket {
            Some(s) => {
                s.send_to(data, self.dest).await.map_err(RadarError::Io)?;
                Ok(())
            }
            None => Err(RadarError::NotConnected),
        }
    }

    /// Send a 4-byte SetByte command: `& cmd value \r`
    async fn set_byte(&self, cmd: u8, value: u8) -> Result<(), RadarError> {
        self.set_byte_with(CONTROL_PREFIX, cmd, value).await
    }

    /// A SetByte command with the `$` prefix Coastal Explorer uses for gain,
    /// STC and tuning: `$ cmd value \r`.
    async fn set_dollar_byte(&self, cmd: u8, value: u8) -> Result<(), RadarError> {
        self.set_byte_with(DOLLAR_PREFIX, cmd, value).await
    }

    async fn set_byte_with(&self, prefix: u8, cmd: u8, value: u8) -> Result<(), RadarError> {
        let packet = [prefix, cmd, value, PACKET_END];
        log::trace!(
            "{}: SetByte cmd=0x{:02X} val=0x{:02X}",
            self.key,
            cmd,
            value
        );
        self.send_raw(&packet).await
    }

    /// Send a 5-byte SetWord command: `& cmd hi lo \r`
    async fn set_word(&self, cmd: u8, value: u16) -> Result<(), RadarError> {
        let packet = [
            CONTROL_PREFIX,
            cmd,
            (value >> 8) as u8,
            (value & 0xFF) as u8,
            PACKET_END,
        ];
        log::trace!(
            "{}: SetWord cmd=0x{:02X} val=0x{:04X}",
            self.key,
            cmd,
            value
        );
        self.send_raw(&packet).await
    }

    /// Send the startup info request sequence.
    pub(crate) async fn send_startup(&self) -> Result<(), RadarError> {
        log::debug!("{}: Sending startup info request", self.key);
        self.send_raw(&STARTUP_REQUEST).await
    }

    /// Ask the radar for its MAC: a request that only reads, which it
    /// answers, so a radar left to stand down is still heard.
    pub(crate) async fn send_mac_request(&self) -> Result<(), RadarError> {
        self.send_raw(&MAC_ADDRESS_REQUEST).await
    }

    /// The image resolution chosen, sent before each transmit.
    fn resolution(controls: &SharedControls) -> u8 {
        controls
            .get(&ControlId::ImageResolution)
            .and_then(|c| c.value)
            .map(|v| v as u8)
            .unwrap_or(DEFAULT_RESOLUTION)
    }

    /// Start transmitting in image resolution `resolution`. Expedition sends
    /// the resolution right before the transmit, the only time an MDS-51R
    /// takes it. Transfer mode (0x69) 0x22 is the image transfer setting, so
    /// the images come once it transmits.
    async fn transmit(&self, resolution: u8) -> Result<(), RadarError> {
        self.set_byte(CMD_RESOLUTION, resolution).await?;
        self.set_byte(CMD_TRANSFER_MODE, 0x22).await?;
        self.set_byte(CMD_TRANSMISSION_MODE, WIRE_TRUE).await
    }

    /// Send a keep-alive packet.
    pub(crate) async fn send_keepalive(&self) -> Result<(), RadarError> {
        log::trace!("{}: Sending keep-alive", self.key);
        self.send_raw(&KEEPALIVE_PACKET).await
    }
}

#[async_trait]
impl CommandSender for Command {
    async fn set_control(
        &mut self,
        cv: &ControlValue,
        controls: &SharedControls,
    ) -> Result<(), RadarError> {
        let value = match cv.as_i32() {
            Ok(v) => v,
            Err(_) if cv.auto.is_some() && cv.value.is_none() => controls
                .get(&cv.id)
                .and_then(|c| c.value)
                .map(|v| v as i32)
                .unwrap_or(0),
            Err(e) => return Err(e),
        };
        let value_f64 = cv.as_f64().unwrap_or(value as f64);

        match cv.id {
            ControlId::Power => {
                // Coastal Explorer's "Send Transmission Mode" builds
                // `& 0x74 v \r`, v 0x11 to transmit and 0x00 for standby; the
                // radar reports the same in its 0x74 status. Transfer mode
                // (0x69) 0x22 is its separate image transfer setting, sent
                // first so the images come once it transmits.
                if value == Power::Transmit as u32 as i32 {
                    self.transmit(Self::resolution(controls)).await
                } else if value == Power::Standby as u32 as i32 {
                    self.set_byte(CMD_TRANSMISSION_MODE, WIRE_FALSE).await
                } else {
                    Ok(())
                }
            }
            // Taken only from standby: while transmitting, stand by for a
            // moment and transmit again in the new resolution.
            ControlId::ImageResolution => {
                let index = value.clamp(0, RESOLUTIONS.len() as i32 - 1) as u8;
                let _ = controls.set(&cv.id, index as f64, None);
                let transmitting = controls
                    .get(&ControlId::Power)
                    .and_then(|c| c.value)
                    .is_some_and(|v| v as i32 == Power::Transmit as u32 as i32);
                if transmitting {
                    self.set_byte(CMD_TRANSMISSION_MODE, WIRE_FALSE).await?;
                    tokio::time::sleep(RESOLUTION_STANDBY).await;
                    self.transmit(index).await
                } else {
                    Ok(())
                }
            }
            ControlId::Range => self.send_raw(&range_packet(value.max(0) as u32)).await,
            ControlId::Gain => {
                if cv.auto.unwrap_or(false) {
                    self.set_dollar_byte(CMD_AUTO_GAIN_MODE, WIRE_TRUE).await
                } else {
                    self.set_dollar_byte(CMD_AUTO_GAIN_MODE, WIRE_FALSE).await?;
                    self.set_dollar_byte(CMD_GAIN, level(value_f64)).await
                }
            }
            ControlId::Sea => {
                // Auto is an STC mode, the one Sea State holds; manual is
                // STC mode off and the level.
                let auto = cv
                    .auto
                    .or_else(|| controls.get(&ControlId::Sea).and_then(|c| c.auto))
                    .unwrap_or(false);
                if auto {
                    let state = controls
                        .get(&ControlId::SeaState)
                        .and_then(|c| c.value)
                        .unwrap_or(0.) as i32;
                    self.set_dollar_byte(CMD_AUTO_STC_MODE, stc_mode_wire(state))
                        .await
                } else {
                    self.set_dollar_byte(CMD_AUTO_STC_MODE, WIRE_FALSE).await?;
                    self.set_dollar_byte(CMD_STC, level(value_f64)).await
                }
            }
            ControlId::Rain => self.set_byte(CMD_FTC, level(value_f64)).await,
            // Choosing an automatic mode also turns Sea's Auto on.
            ControlId::SeaState => {
                self.set_dollar_byte(CMD_AUTO_STC_MODE, stc_mode_wire(value))
                    .await
            }
            ControlId::PulseWidth => self.set_byte(CMD_PULSE_LENGTH, value as u8).await,
            ControlId::InterferenceRejection => {
                let wire_val = match value {
                    0 => 0x00,
                    1 => 0x11,
                    2 => 0x22,
                    3 => 0x33,
                    _ => 0x00,
                };
                self.set_byte(CMD_INTERFERENCE_REJECTION, wire_val).await
            }
            ControlId::TargetExpansion => {
                // Koden wire protocol: 0x00=expansion ON, 0x11=OFF
                let wire_val = if value == 0 { WIRE_TRUE } else { WIRE_FALSE };
                self.set_byte(CMD_TARGET_EXPANSION, wire_val).await
            }
            // Tuning is in no header byte and gets no reply while the radar
            // transmits, so it is recorded as sent.
            ControlId::Tune => {
                let auto = cv.auto.unwrap_or(false);
                if auto {
                    self.set_dollar_byte(CMD_TUNING_MODE, WIRE_AUTO).await?;
                } else {
                    self.set_dollar_byte(CMD_TUNING_MODE, WIRE_FALSE).await?;
                    self.set_dollar_byte(CMD_COARSE_TUNING, value as u8).await?;
                }
                let _ = controls.set(&cv.id, value_f64, Some(auto));
                Ok(())
            }
            ControlId::TuneFine => {
                self.set_byte(CMD_FINE_TUNING, value as u8).await?;
                let _ = controls.set(&cv.id, value_f64, None);
                Ok(())
            }
            // The radar reports these only from standby, and not in its image
            // header: they show as sent until it does.
            ControlId::DisplayTiming => {
                self.set_byte(CMD_TRIGGER_DELAY, value as u8).await?;
                let _ = controls.set(&cv.id, value_f64, None);
                Ok(())
            }
            ControlId::ScanSpeed => {
                self.set_byte(CMD_ANTENNA_SPEED, value as u8).await?;
                let _ = controls.set(&cv.id, value_f64, None);
                Ok(())
            }
            ControlId::NoTransmitSector1 => {
                // Blanking sector: 7 bytes [0x26, 0x9C, start_hi, start_lo, end_hi, end_lo, 0x0D]
                // Wire angles: 0-1023 for 0-360 degrees
                // Values come in degrees, the controls' wire units. A sector
                // turned off is sent empty, start and end the same, but keeps
                // its angles for when it is turned on again.
                let configured = (
                    degrees_to_koden_angle(value_f64),
                    degrees_to_koden_angle(cv.end_as_f64().unwrap_or(0.)),
                );
                let on = cv.enabled != Some(false) && configured.0 != configured.1;
                let (start, end) = if on {
                    // The radar counts from its own front, which the
                    // alignment puts that much clockwise of the bow.
                    let alignment = self.sector_alignment;
                    (
                        (configured.0 + WIRE_TURN - alignment) % WIRE_TURN,
                        (configured.1 + WIRE_TURN - alignment) % WIRE_TURN,
                    )
                } else {
                    (0, 0)
                };
                let packet = [
                    CONTROL_PREFIX,
                    CMD_BLANKING_SECTOR,
                    (start >> 8) as u8,
                    (start & 0xFF) as u8,
                    (end >> 8) as u8,
                    (end & 0xFF) as u8,
                    PACKET_END,
                ];
                self.send_raw(&packet).await?;
                // Not reported while transmitting, nor in the image header.
                let _ =
                    controls.set_sector(&cv.id, configured.0 as f64, configured.1 as f64, Some(on));
                Ok(())
            }
            ControlId::ParkPosition => {
                let wire = degrees_to_koden_angle(value_f64);
                self.set_word(CMD_PARK_ANGLE, wire).await?;
                let _ = controls.set(&cv.id, wire as f64, None);
                Ok(())
            }
            _ => {
                log::debug!(
                    "{}: Unhandled control {:?} = {:?}",
                    self.key,
                    cv.id,
                    cv.value
                );
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::json;

    /// A command sender whose radar is a socket on loopback, and the
    /// controls it keeps.
    async fn command() -> (Command, SharedControls, UdpSocket) {
        let args = crate::Cli::parse_from(["mayara-server"]);
        let info = crate::radar::ui_strings::radar_info(crate::Brand::Koden, &args, |id, tx| {
            super::super::settings::new(id, tx, &args)
        });
        let radar = UdpSocket::bind("127.0.0.1:0").await.expect("radar");
        let mut command = Command::new(&info);
        command.set_destination(radar.local_addr().expect("radar address"));
        command.set_socket(Arc::new(
            UdpSocket::bind("127.0.0.1:0").await.expect("mayara"),
        ));
        (command, info.controls, radar)
    }

    async fn received(radar: &UdpSocket) -> Vec<u8> {
        let mut buf = [0u8; 64];
        let len = radar.recv(&mut buf).await.expect("a packet");
        buf[..len].to_vec()
    }

    fn sector(start: f64, end: f64, enabled: bool) -> ControlValue {
        let mut cv = ControlValue::new(ControlId::NoTransmitSector1, json!(start));
        cv.end_value = Some(end);
        cv.enabled = Some(enabled);
        cv
    }

    /// Turning a sector off sends it empty, but the GUI must still show the
    /// angles it had, or turning it on again would send an empty sector.
    #[tokio::test]
    async fn a_sector_turned_off_keeps_its_angles() {
        let (mut command, controls, radar) = command().await;

        command
            .set_control(&sector(90., 180., false), &controls)
            .await
            .expect("sent");

        assert_eq!(
            received(&radar).await,
            [CONTROL_PREFIX, CMD_BLANKING_SECTOR, 0, 0, 0, 0, PACKET_END]
        );
        let stored = controls.get(&ControlId::NoTransmitSector1).expect("sector");
        assert_eq!(stored.enabled, Some(false));
        assert_eq!(stored.value, Some(90f64.to_radians()));
        assert_eq!(stored.end_value, Some(180f64.to_radians()));
    }

    /// A radar that stands 45 degrees clockwise of the bow is sent a sector
    /// 45 degrees less, and the GUI keeps the angles from the bow.
    #[tokio::test]
    async fn a_sector_is_sent_from_the_front_of_an_aligned_radar() {
        for (alignment, start, end) in [(45., 0x0080u16, 0x0180u16), (-45., 0x0180, 0x0280)] {
            let (mut command, controls, radar) = command().await;
            command.sector_alignment = degrees_to_koden_angle(alignment);

            command
                .set_control(&sector(90., 180., true), &controls)
                .await
                .expect("sent");

            let packet = received(&radar).await;
            assert_eq!(packet[2..4], start.to_be_bytes(), "{alignment}");
            assert_eq!(packet[4..6], end.to_be_bytes(), "{alignment}");
            let stored = controls.get(&ControlId::NoTransmitSector1).expect("sector");
            assert_eq!(stored.value, Some(90f64.to_radians()));
            assert_eq!(stored.end_value, Some(180f64.to_radians()));
        }
    }

    /// A sector turned on goes out at its angles, 0-1023 a turn.
    #[tokio::test]
    async fn a_sector_turned_on_is_sent_at_its_angles() {
        let (mut command, controls, radar) = command().await;

        command
            .set_control(&sector(90., 180., true), &controls)
            .await
            .expect("sent");

        assert_eq!(
            received(&radar).await,
            [
                CONTROL_PREFIX,
                CMD_BLANKING_SECTOR,
                0x01,
                0x00,
                0x02,
                0x00,
                PACKET_END
            ]
        );
        let stored = controls.get(&ControlId::NoTransmitSector1).expect("sector");
        assert_eq!(stored.enabled, Some(true));
    }
}
