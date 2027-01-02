use async_trait::async_trait;
use std::net::{Ipv4Addr, SocketAddrV4};
use tokio::net::UdpSocket;

use super::protocol::*;
use crate::brand::CommandSender;
use crate::network::create_connected_send;
use crate::radar::settings::{ControlId, ControlValue, SharedControls};
use crate::radar::{Power, RadarError, RadarInfo};

pub(crate) struct Command {
    key: String,
    radar_addr: SocketAddrV4,
    nic_addr: Ipv4Addr,
    socket: Option<UdpSocket>,
    timer: u32,
    /// How many of [`RANGES`] the radar is known to have, as clients can
    /// choose from.
    ranges_offered: usize,
}

impl Command {
    pub(crate) fn new(info: &RadarInfo) -> Self {
        Command {
            key: info.key(),
            radar_addr: info.send_command_addr,
            nic_addr: info.nic_addr,
            socket: None,
            timer: 0,
            ranges_offered: info.ranges.len(),
        }
    }

    pub(crate) fn set_ranges_offered(&mut self, offered: usize) {
        self.ranges_offered = offered;
    }

    async fn send(&mut self, packet: &[u8]) -> Result<(), RadarError> {
        if self.socket.is_none() {
            let socket =
                create_connected_send(&self.radar_addr, &self.nic_addr).map_err(RadarError::Io)?;
            self.socket = Some(socket);
        }
        log::trace!("{}: sending {}", self.key, String::from_utf8_lossy(packet));
        let socket = self.socket.as_ref().expect("socket was just created");
        if let Err(e) = socket.send(packet).await {
            // A fresh socket is tried on the next send, in case the
            // interface came back with a different setup.
            self.socket = None;
            return Err(RadarError::Io(e));
        }
        Ok(())
    }

    async fn send_all(&mut self, packets: &[Vec<u8>]) -> Result<(), RadarError> {
        for packet in packets {
            self.send(packet).await?;
        }
        Ok(())
    }

    /// What the chartplotter sends every second.
    pub(crate) async fn send_keepalive(&mut self) -> Result<(), RadarError> {
        self.timer = self.timer.wrapping_add(1);
        self.send_all(&keepalive_commands(self.timer)).await
    }
}

#[async_trait]
impl CommandSender for Command {
    async fn set_control(
        &mut self,
        cv: &ControlValue,
        controls: &SharedControls,
    ) -> Result<(), RadarError> {
        match cv.id {
            ControlId::Power => {
                let transmit = cv.as_i32()? == Power::Transmit as u32 as i32;
                // The K-ASTRAL refuses to transmit until its countdown ends,
                // and so does Mayara; whether the radar would refuse is
                // untested.
                let warming_up = controls
                    .get(&ControlId::Power)
                    .and_then(|c| c.value)
                    .is_some_and(|p| p as u32 == Power::Preparing as u32);
                if transmit && warming_up {
                    return Err(RadarError::WarmingUp);
                }
                self.send_all(&power_commands(transmit)).await
            }
            ControlId::Range => {
                let current = controls
                    .get(&ControlId::Range)
                    .and_then(|c| c.value)
                    .map_or(0, |m| range_index_for(m as i32, self.ranges_offered));
                let wanted = range_index_for(cv.as_i32()?, self.ranges_offered);
                self.send_all(&range_commands(current, wanted)).await
            }
            ControlId::Gain => self.send(&gain_command(cv.as_f64()?)).await,
            ControlId::Sea => {
                if let Some(auto) = cv.auto {
                    self.send(&sea_auto_command(auto)).await?;
                    // The auto toggle comes without a level, and in automatic
                    // the level is the radar's own
                    if auto || cv.value.is_none() {
                        return Ok(());
                    }
                }
                self.send(&sea_command(cv.as_f64()?)).await
            }
            ControlId::Tune => {
                if let Some(auto) = cv.auto {
                    self.send(&tune_auto_command(auto)).await?;
                    if auto || cv.value.is_none() {
                        return Ok(());
                    }
                }
                self.send(&manual_tune_command(cv.as_f64()?)).await
            }
            ControlId::Rain => self.send(&rain_command(cv.as_f64()?)).await,
            ControlId::InterferenceRejection => {
                self.send(&command("IRLVL", &cv.as_i32()?.to_string()))
                    .await
            }
            ControlId::TargetExpansion => {
                self.send(&command("ESLVL", &cv.as_i32()?.to_string()))
                    .await
            }
            ControlId::NoiseRejection => {
                self.send(&command("NSELM", &cv.as_i32()?.to_string()))
                    .await
            }
            ControlId::DisplayTiming => {
                self.send(&command("SWPTM", &cv.as_i32()?.to_string()))
                    .await
            }
            ControlId::MainBangSuppression => {
                self.send(&command("MBSLV", &cv.as_i32()?.to_string()))
                    .await
            }
            ControlId::WeakEchoes => {
                self.send(&command("SDRNG", &cv.as_i32()?.to_string()))
                    .await
            }
            ControlId::NoTransmitSector1 => {
                if let (Ok(start), Ok(end)) = (cv.as_f64(), cv.end_as_f64()) {
                    // The radar counts from its own front, which the
                    // alignment puts that much clockwise of the bow
                    let alignment = controls.mayara_bearing_alignment().unwrap_or(0.);
                    let sector = dead_sector_command(start - alignment, end - alignment);
                    self.send(&sector).await?;
                }
                match cv.enabled {
                    Some(enabled) => {
                        self.send(&command("DEASW", if enabled { "1" } else { "0" }))
                            .await
                    }
                    None => Ok(()),
                }
            }
            _ => Err(RadarError::CannotSetControlId(cv.id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use serde_json::json;

    use super::*;
    use crate::Cli;
    use crate::brand::onwa::settings;

    /// What the radar is sent for a control, one datagram to a string.
    async fn sent(cv: ControlValue) -> Vec<String> {
        sent_when_aligned(cv, 0.).await
    }

    /// [`sent`], by a radar that stands this far clockwise of the bow.
    async fn sent_when_aligned(cv: ControlValue, degrees: f64) -> Vec<String> {
        let args = Cli::parse_from(["mayara-server", "--replay"]);
        let info = crate::radar::ui_strings::radar_info(crate::Brand::Onwa, &args, |id, tx| {
            settings::new(id, tx, &args)
        });
        info.controls.set_mayara_bearing_alignment(degrees);
        let radar = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        socket.connect(radar.local_addr().unwrap()).await.unwrap();
        let mut command = Command::new(&info);
        command.socket = Some(socket);

        command.set_control(&cv, &info.controls).await.unwrap();
        // Marks the end, as datagrams over loopback keep their order
        command.send(b"end").await.unwrap();

        let mut lines = Vec::new();
        let mut buf = [0; 256];
        loop {
            let len = radar.recv(&mut buf).await.unwrap();
            if &buf[..len] == b"end" {
                return lines;
            }
            lines.push(String::from_utf8_lossy(&buf[..len]).trim_end().to_string());
        }
    }

    fn sea(value: Option<f64>, auto: Option<bool>) -> ControlValue {
        let mut cv = ControlValue::new(ControlId::Sea, json!(0));
        cv.value = value.map(|v| json!(v));
        cv.auto = auto;
        cv
    }

    /// The GUI's auto toggle comes without a level.
    #[tokio::test]
    async fn sea_clutter_goes_to_automatic_and_back() {
        assert_eq!(sent(sea(None, Some(true))).await, ["$ACAUT,ON*"]);
        assert_eq!(sent(sea(Some(1.), Some(true))).await, ["$ACAUT,ON*"]);
        assert_eq!(sent(sea(None, Some(false))).await, ["$ACAUT,OFF*"]);
        assert_eq!(
            sent(sea(Some(1.), Some(false))).await,
            ["$ACAUT,OFF*", "$ACSEA,1013**"]
        );
        assert_eq!(sent(sea(Some(1.), None)).await, ["$ACSEA,1013**"]);
    }

    #[tokio::test]
    async fn weak_echoes_is_the_radars_sampling_range() {
        let cv = ControlValue::new(ControlId::WeakEchoes, json!(2));
        assert_eq!(sent(cv).await, ["$SDRNG,2*"]);
    }

    #[tokio::test]
    async fn tuning_goes_to_automatic_and_back() {
        let tune = |value: Option<f64>, auto: Option<bool>| {
            let mut cv = ControlValue::new(ControlId::Tune, json!(0));
            cv.value = value.map(|v| json!(v));
            cv.auto = auto;
            cv
        };
        assert_eq!(sent(tune(None, Some(true))).await, ["$TUNMD,0*"]);
        assert_eq!(sent(tune(None, Some(false))).await, ["$TUNMD,1*"]);
        assert_eq!(
            sent(tune(Some(12.15), Some(false))).await,
            ["$TUNMD,1*", "$MANTU,1215*"]
        );
    }

    /// The sector asked for is from the bow, the radar's from its own front.
    #[tokio::test]
    async fn the_dead_sector_is_sent_as_the_radar_is_mounted() {
        let mut cv = ControlValue::new(ControlId::NoTransmitSector1, json!(-5));
        cv.end_value = Some(170.8);
        assert_eq!(sent(cv.clone()).await, ["$DEAZN,3550,1758*"]);
        assert_eq!(sent_when_aligned(cv, -10.).await, ["$DEAZN,50,1758*"]);
    }

    #[tokio::test]
    async fn main_bang_suppression_goes_to_the_radar() {
        let cv = ControlValue::new(ControlId::MainBangSuppression, json!(12));
        assert_eq!(sent(cv).await, ["$MBSLV,12*"]);
    }
}
