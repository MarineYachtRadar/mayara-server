use async_trait::async_trait;
use std::sync::Arc;
use tokio::net::UdpSocket;

use super::BaseModel;
use crate::brand::CommandSender;
use crate::network::create_connected_send;
use crate::radar::range::Ranges;
use crate::radar::settings::{ControlId, ControlValue, SharedControls};
use crate::radar::{RadarError, RadarInfo};

mod quantum;
mod rd;

pub(crate) struct Command {
    key: String,
    info: RadarInfo,
    model: BaseModel,
    sock: Option<Arc<UdpSocket>>,
    /// Whether this sender is in the unicast-stream topology, where it must
    /// share the report socket. True means the sender must not open its own
    /// command socket — doing so would bind the same host:port as the report
    /// socket and steal the radar's replies. False is the normal multicast
    /// topology, where this sender owns its command socket.
    unicast_mode: bool,
    /// Whether this is an HD radar, which keeps the gain a user sets in
    /// another message than the other RD radars.
    pub(super) hd: bool,
    /// Whether this is a Cyclone, which takes some commands of its own in
    /// place of a Quantum's.
    cyclone: bool,
    /// Which of a dual range radar's two ranges this sender commands.
    channel: u8,
    /// The dual range command that went out since this was last taken, on or
    /// off. A request that fails after it still changed the radar.
    pub(super) sent_dual_range: Option<bool>,
    /// How many more datagrams go out before sending fails.
    #[cfg(test)]
    pub(super) fails_after: Option<usize>,
}

impl Command {
    pub(crate) fn new(info: RadarInfo, model: BaseModel, unicast: bool) -> Self {
        Command {
            key: info.key(),
            info,
            model,
            sock: None,
            unicast_mode: unicast,
            hd: false,
            cyclone: false,
            channel: match model {
                BaseModel::RD => rd::CHANNEL_A,
                BaseModel::Quantum => quantum::CHANNEL_A,
            },
            sent_dual_range: None,
            #[cfg(test)]
            fails_after: None,
        }
    }

    /// The sender for the second range of a dual range radar: an HD radar,
    /// or a Cyclone.
    pub(crate) fn new_range_b(info: RadarInfo, model: BaseModel, unicast: bool) -> Self {
        let sender = Command::new(info, model, unicast);
        match model {
            BaseModel::RD => Command {
                hd: true,
                channel: rd::CHANNEL_B,
                ..sender
            },
            BaseModel::Quantum => Command {
                cyclone: true,
                channel: quantum::CHANNEL_B,
                ..sender
            },
        }
    }

    /// Switch the radar between one range and two.
    pub(crate) async fn set_dual_range(&mut self, on: bool) -> Result<(), RadarError> {
        let frame = match self.model {
            BaseModel::RD => rd::dual_range_frame(on),
            BaseModel::Quantum => quantum::dual_range_frame(on),
        };
        log::info!("{}: Send command {:02X?}", self.key, frame);
        self.send(&frame).await
    }

    /// Use a caller-provided, already-connected socket for sending instead
    /// of opening our own. Used by the unicast-stream topology so commands
    /// and the radar's replies share one socket (and one source port).
    pub(crate) fn set_shared_socket(&mut self, sock: Arc<UdpSocket>) {
        assert!(self.unicast_mode);
        self.sock = Some(sock);
    }

    pub(crate) fn set_ranges(&mut self, ranges: Ranges) {
        self.info.ranges = ranges;
    }

    pub(crate) fn set_hd(&mut self) {
        self.hd = true;
    }

    pub(crate) fn set_cyclone(&mut self) {
        self.cyclone = true;
    }

    async fn start_socket(&mut self) -> Result<(), RadarError> {
        assert!(!self.unicast_mode);
        match create_connected_send(&self.info.send_command_addr, &self.info.nic_addr) {
            Ok(sock) => {
                // The command address is often an Axiom that relays to a WiFi
                // radar; like the wake burst, commands must carry TTL > 1 or
                // the relay drops them (issue #160). Set both the multicast
                // and unicast TTL since send_command_addr may be either.
                if let Err(e) = sock.set_multicast_ttl_v4(super::RAYMARINE_RELAY_TTL) {
                    log::warn!("{}: command socket multicast TTL: {}", self.key, e);
                }
                if let Err(e) = sock.set_ttl(super::RAYMARINE_RELAY_TTL) {
                    log::warn!("{}: command socket TTL: {}", self.key, e);
                }
                log::debug!(
                    "{} {} via {}: sending commands",
                    self.key,
                    self.info.send_command_addr,
                    self.info.nic_addr
                );
                self.sock = Some(Arc::new(sock));

                Ok(())
            }
            Err(e) => {
                log::debug!(
                    "{} {} via {}: send socket failed: {}",
                    self.key,
                    self.info.send_command_addr,
                    self.info.nic_addr,
                    e
                );
                Err(RadarError::Io(e))
            }
        }
    }

    pub async fn send(&mut self, message: &[u8]) -> Result<(), RadarError> {
        #[cfg(test)]
        if let Some(left) = &mut self.fails_after {
            if *left == 0 {
                return Err(RadarError::Io(std::io::Error::other("made to fail")));
            }
            *left -= 1;
        }
        if self.sock.is_none() {
            if self.unicast_mode {
                // Unicast topology, shared socket not yet available: drop the
                // command rather than open a colliding own socket. The report
                // loop retries socket creation and will supply the shared one.
                log::warn!(
                    "{}: Dropping command in unicast mode when shared socket is not available",
                    self.key
                );
                return Ok(());
            }
            self.start_socket().await?;
        }
        if let Some(sock) = &self.sock {
            sock.send(message).await.map_err(RadarError::Io)?;
            log::trace!("{}: sent {:02X?}", self.key, message);
        }

        Ok(())
    }

    /// Send the 1-second keep-alive heartbeat. Without this the radar
    /// drops the connection after 60 seconds.
    pub async fn send_heartbeat(&mut self) -> Result<(), RadarError> {
        use super::protocol::*;
        match self.model {
            BaseModel::Quantum => self.send(&HEARTBEAT_QUANTUM_1S).await,
            BaseModel::RD => self.send(&HEARTBEAT_RD_1S).await,
        }
    }

    /// Send the 5-second extended keep-alive with MARPA/AIS option data.
    pub async fn send_heartbeat_5s(&mut self) -> Result<(), RadarError> {
        use super::protocol::*;
        match self.model {
            BaseModel::Quantum => self.send(&HEARTBEAT_QUANTUM_5S).await,
            BaseModel::RD => self.send(&HEARTBEAT_RD_5S).await,
        }
    }

    fn scale_100_to_byte(a: f64) -> u8 {
        // Map range 0..100 to 0..255
        let r = (a * 255.0 / 100.0).clamp(0.0, 255.0);
        r.round() as u8
    }
}

/// An auto toggle arrives without a value; the level stays what it was.
fn requested_value(cv: &ControlValue, controls: &SharedControls) -> Result<f64, RadarError> {
    match cv.as_f64() {
        Ok(value) => Ok(value),
        Err(e) => controls.get(&cv.id).and_then(|c| c.value).ok_or(e),
    }
}

#[async_trait]
impl CommandSender for Command {
    async fn set_control(
        &mut self,
        cv: &ControlValue,
        controls: &SharedControls,
    ) -> Result<(), RadarError> {
        // A button carries no value
        if cv.id == ControlId::RestoreDefaults && self.model == BaseModel::Quantum {
            return quantum::restore_defaults(self).await;
        }
        let value = requested_value(cv, controls)?;

        match self.model {
            BaseModel::RD => rd::set_control(self, cv, value, controls).await,
            BaseModel::Quantum => quantum::set_control(self, cv, value, controls).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use clap::Parser;
    use serde_json::json;

    use super::requested_value;
    use crate::Cli;
    use crate::brand::raymarine::{BaseModel, settings};
    use crate::network::create_connected_send;
    use crate::radar::settings::{ControlId, ControlValue};

    /// The GUI's auto toggle sends `{auto: true}` and no value. Rejecting that
    /// meant auto gain and sea never reached the radar (#729).
    #[test]
    fn auto_toggle_without_a_value_keeps_the_current_level() {
        let args = Cli::parse_from(["mayara-server"]);
        let tx = tokio::sync::broadcast::Sender::new(1);
        let controls = settings::new("ray1234".to_string(), tx, &args, BaseModel::RD);
        controls.set_value(&ControlId::Gain, json!(40)).unwrap();

        let mut cv = ControlValue::new(ControlId::Gain, json!(0));
        cv.value = None;
        cv.auto = Some(true);

        assert_eq!(requested_value(&cv, &controls).unwrap(), 40.);
    }

    // The command socket (start_socket) relays through an Axiom to a WiFi
    // radar, so it must carry TTL > 1 or the relay drops it (issue #160).
    // start_socket needs a full RadarInfo to build, so exercise the socket
    // configuration it performs directly: a create_connected_send socket must
    // accept both the multicast and unicast relay TTL and report them back.
    #[tokio::test]
    async fn command_socket_accepts_relay_ttl() {
        let dst = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 1), 5800);
        let sock = create_connected_send(&dst, &Ipv4Addr::UNSPECIFIED)
            .expect("command send socket should be creatable");

        sock.set_multicast_ttl_v4(super::super::RAYMARINE_RELAY_TTL)
            .expect("multicast TTL settable");
        sock.set_ttl(super::super::RAYMARINE_RELAY_TTL)
            .expect("unicast TTL settable");

        assert_eq!(
            sock.multicast_ttl_v4().unwrap(),
            super::super::RAYMARINE_RELAY_TTL
        );
        assert_eq!(sock.ttl().unwrap(), super::super::RAYMARINE_RELAY_TTL);
    }
}
