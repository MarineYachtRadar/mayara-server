//! Discovery of the emulated DRS radome (`172.31.255.255:10010`).
//!
//! A Furuno radar broadcasts its name every so often and when asked, and
//! describes itself — model, firmware, serial number — when asked for that.
//! A display then connects to the address the broadcasts came from.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::furuno::protocol::{
    BEACON_ADDRESS, BEACON_PORT, BEACON_REPORT_FILLER, BEACON_REPORT_HEADER, MODEL_REPORT_LENGTH,
    REQUEST_BEACON_PACKET, REQUEST_MODEL_PACKET,
};
use crate::network::{self, SocketType};
use crate::radar::{RadarError, SharedRadars};
use crate::replay::RadarSocket;

use super::{Model, Shared};

/// How often a radome names itself unasked.
const NAME_INTERVAL: Duration = Duration::from_secs(16);

/// The host name the radar is listed under on a display. A DRS radome gives
/// `RADAR`.
const NAME: &[u8; 8] = b"MAYARA\0\0";

/// What follows the name: the services the unit offers, as a count and a
/// number each. A radome of before the NXT has the one, the radar itself;
/// an NXT also has its settings service, and a display that does not see it
/// announced takes the NXT for lost time and again.
const SERVICES_HEADER: [u8; 2] = [0x01, 0x01];
const SERVICE_RADAR: u16 = 0x01;
const SERVICE_SETTINGS: u16 = 0x12;

impl Model {
    fn services(self) -> &'static [u16] {
        match self {
            Self::Drs4dl => &[SERVICE_RADAR],
            Self::Drs4dNxt => &[SERVICE_RADAR, SERVICE_SETTINGS],
        }
    }
}

/// What a model report opens with, after the eight bytes every discovery
/// packet opens with.
const MODEL_REPORT_HEADER: [u8; 18] = [
    0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x01, 0x00, 0xa2, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00,
];
const MODEL_FIELD_LENGTH: usize = 32;

/// What a radome says of itself in its model report: its model, the firmware
/// versions of its parts and of the whole, and its serial number.
struct Identity {
    model: &'static [u8],
    firmware_versions: &'static [u8],
    firmware_version: &'static [u8],
    serial: &'static [u8],
}

impl Model {
    /// As a DRS4DL+ and a DRS4D-NXT report themselves.
    fn identity(self) -> Identity {
        match self {
            // No serial number: the radomes of the NavNet 3D years give none
            // either.
            Self::Drs4dl => Identity {
                model: b"DRS4DL",
                firmware_versions: b"10:03:03:02",
                firmware_version: b"Ver1",
                serial: b"",
            },
            Self::Drs4dNxt => Identity {
                model: b"DRS4D-NXT",
                firmware_versions: b"01.01:01.01:01.05:01.05",
                firmware_version: b"1.00",
                serial: b"0000",
            },
        }
    }
}

/// Where the one byte of the report's tail that is not zero sits; what it
/// says is not known.
const MODEL_TAIL_MARK: (usize, u8) = (155, 0x02);

/// The first three numbers of a Furuno hardware address.
const FURUNO_HARDWARE: [u8; 3] = [0x00, 0xd0, 0x1d];

/// The name beacon of a `model`, offering its services.
pub(super) fn name_report(model: Model) -> Vec<u8> {
    let services = model.services();
    let mut trailer = SERVICES_HEADER.to_vec();
    trailer.extend_from_slice(&(services.len() as u16).to_be_bytes());
    for service in services {
        trailer.extend_from_slice(&service.to_be_bytes());
    }

    let mut packet = BEACON_REPORT_HEADER.to_vec();
    // Counts everything after the eight bytes the packet opens with.
    let length = 4 + BEACON_REPORT_FILLER.len() + NAME.len() + trailer.len();
    packet.push(length as u8);
    packet.extend_from_slice(&BEACON_REPORT_FILLER);
    packet.extend_from_slice(NAME);
    packet.extend_from_slice(&trailer);
    packet
}

/// The model report of a `model` at `local_addr`. A display tells radars
/// apart by the hardware address in it, so that follows the address.
pub(super) fn model_report(local_addr: Ipv4Addr, model: Model) -> Vec<u8> {
    let field = |text: &[u8]| {
        let mut field = [0u8; MODEL_FIELD_LENGTH];
        field[..text.len()].copy_from_slice(text);
        field
    };
    let [_, b, c, d] = local_addr.octets();

    let mut packet = MODEL_REPORT_HEADER.to_vec();
    packet.extend_from_slice(&FURUNO_HARDWARE);
    packet.extend_from_slice(&[b, c, d]);
    let identity = model.identity();
    packet.extend_from_slice(&field(identity.model));
    packet.extend_from_slice(&field(identity.firmware_versions));
    packet.extend_from_slice(&field(identity.firmware_version));
    packet.extend_from_slice(&field(identity.serial));
    packet.resize(MODEL_REPORT_LENGTH, 0);
    packet[MODEL_TAIL_MARK.0] = MODEL_TAIL_MARK.1;
    packet
}

/// The sockets requests arrive on and the reports leave from.
pub(super) fn open(local_addr: Ipv4Addr) -> std::io::Result<(RadarSocket, UdpSocket)> {
    let SocketAddr::V4(broadcast) = BEACON_ADDRESS else {
        unreachable!("the Furuno beacon address is IPv4");
    };
    let listen = network::create_udp_listen(&broadcast, &local_addr, SocketType::Broadcast)?;

    // A radar sends from the beacon port, and a display may answer there.
    let send = network::new_socket()?;
    send.set_broadcast(true)?;
    send.bind(&SocketAddr::V4(SocketAddrV4::new(local_addr, BEACON_PORT)).into())?;
    send.connect(&BEACON_ADDRESS.into())?;
    Ok((listen, UdpSocket::from_std(send.into())?))
}

/// Name the radar every [`NAME_INTERVAL`] and answer requests.
///
/// mayara's own Furuno locator sends the same requests, so a request says
/// nothing about a display being there; what counts as that is a display's
/// command connection.
pub(super) async fn run(
    local_addr: Ipv4Addr,
    (mut listen, send): (RadarSocket, UdpSocket),
    shared: Arc<Shared>,
    (radars, key): (SharedRadars, String),
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let send = async |report: &[u8]| {
        if let Err(e) = send.send(report).await {
            log::warn!("DRS beacon: send failed: {e}");
        }
    };

    let mut interval = tokio::time::interval(NAME_INTERVAL);
    let mut buffer = Vec::with_capacity(1500);
    loop {
        buffer.clear();
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            _ = interval.tick() => {
                if let Some(info) = radars.get_by_key(&key) {
                    shared.settle_model(&key, Model::for_radar(&info));
                }
                send(&name_report(shared.model())).await;
            }
            received = listen.recv_buf_from(&mut buffer) => {
                if received.is_err() {
                    continue;
                }
                if buffer == *REQUEST_BEACON_PACKET {
                    send(&name_report(shared.model())).await;
                } else if buffer == *REQUEST_MODEL_PACKET {
                    send(&model_report(local_addr, shared.model())).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::furuno::tests::hex;

    // From a DRS radome at 172.31.254.7 next to TimeZero.
    const REAL_NAME: &str = "010000010000000000010016010000005241444152000000010100010001";
    const REAL_MODEL: &str = "01000001000000000f0100a201000000000000d01d055751\
        4452535f5241444f4d4500000000000000000000000000000000000000000000\
        31303a30333a30333a3032000000000000000000000000000000000000000000\
        5665723100000000000000000000000000000000000000000000000000000000\
        0000000000000000000000000000000000000000000000000000000000000000\
        000000020000000000000000000000000000";

    #[test]
    fn the_name_report_is_a_real_radomes_under_mayaras_name() {
        let real = hex(REAL_NAME);
        let sent = name_report(Model::Drs4dl);
        assert_eq!(sent[..16], real[..16]);
        assert_eq!(&sent[16..24], b"MAYARA\0\0");
        assert_eq!(sent[24..], real[24..]);
    }

    // From a DRS2D-NXT, serial number 3208.
    const REAL_NXT_NAME: &str = "0100000100000000000100180100000052443030333230380101000200010012";

    #[test]
    fn the_name_report_of_an_nxt_offers_its_settings_too() {
        let real = hex(REAL_NXT_NAME);
        let sent = name_report(Model::Drs4dNxt);
        assert_eq!(sent[..16], real[..16]);
        assert_eq!(sent[24..], real[24..]);
    }

    #[test]
    fn the_model_report_is_a_real_radomes_but_for_who_it_is() {
        let real = hex(REAL_MODEL);
        assert_eq!(real.len(), MODEL_REPORT_LENGTH);
        let sent = model_report(Ipv4Addr::new(172, 31, 3, 150), Model::Drs4dl);
        assert_eq!(sent.len(), MODEL_REPORT_LENGTH);

        assert_eq!(sent[..21], real[..21]);
        assert_eq!(sent[21..24], [31, 3, 150]);
        assert_eq!(&sent[24..30], b"DRS4DL");
        assert_eq!(sent[56..], real[56..]);
    }

    // From a DRS4D-NXT, serial number 6424.
    const REAL_NXT_MODEL: &str = "01000001000000000f0100a201000000000000d01d4abebb\
        44525334442d4e58540000000000000000000000000000000000000000000000\
        30312e30313a30312e30313a30312e30353a30312e3035000000000000000000\
        312e303000000000000000000000000000000000000000000000000000000000\
        3634323400000000000000000000000000000000000000000000000000000000\
        000000020000000000000000000000000000";

    #[test]
    fn the_model_report_of_an_nxt_is_a_real_ones_but_for_who_it_is() {
        let real = hex(REAL_NXT_MODEL);
        assert_eq!(real.len(), MODEL_REPORT_LENGTH);
        let sent = model_report(Ipv4Addr::new(172, 31, 3, 150), Model::Drs4dNxt);

        assert_eq!(sent[..21], real[..21]);
        assert_eq!(sent[24..120], real[24..120]);
        assert_eq!(&sent[120..124], b"0000", "its serial number");
        assert_eq!(sent[124..], real[124..]);
    }
}
