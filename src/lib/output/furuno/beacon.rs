//! Discovery of the emulated DRS4DL+ (`172.31.255.255:10010`).
//!
//! A Furuno radar broadcasts its name every so often and when asked, and
//! describes itself — model, firmware, serial number — when asked for that.
//! A display then connects to the address the broadcasts came from.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::furuno::protocol::{
    BEACON_ADDRESS, BEACON_PORT, BEACON_REPORT_FILLER, BEACON_REPORT_HEADER, MODEL_REPORT_LENGTH,
    REQUEST_BEACON_PACKET, REQUEST_MODEL_PACKET,
};
use crate::network::{self, SocketType};
use crate::radar::RadarError;
use crate::replay::RadarSocket;

/// How often a radome names itself unasked.
const NAME_INTERVAL: Duration = Duration::from_secs(16);

/// The host name the radar is listed under on a display. A DRS radome gives
/// `RADAR`.
const NAME: &[u8; 8] = b"MAYARA\0\0";

/// What follows the name: the services the unit offers, of which a radar
/// has the one.
const NAME_TRAILER: [u8; 6] = [0x01, 0x01, 0x00, 0x01, 0x00, 0x01];

/// What a model report opens with, after the eight bytes every discovery
/// packet opens with.
const MODEL_REPORT_HEADER: [u8; 18] = [
    0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x01, 0x00, 0xa2, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00,
];
const MODEL_FIELD_LENGTH: usize = 32;
const MODEL: &[u8] = b"DRS4DL";
/// Firmware versions as a DRS radome reports them.
const FIRMWARE_VERSIONS: &[u8] = b"10:03:03:02";
const FIRMWARE_VERSION: &[u8] = b"Ver1";
/// Where the one byte of the report's tail that is not zero sits; what it
/// says is not known.
const MODEL_TAIL_MARK: (usize, u8) = (155, 0x02);

/// The first three numbers of a Furuno hardware address.
const FURUNO_HARDWARE: [u8; 3] = [0x00, 0xd0, 0x1d];

/// The name beacon, offering the radar service.
pub(super) fn name_report() -> Vec<u8> {
    let mut packet = BEACON_REPORT_HEADER.to_vec();
    // Counts everything after the eight bytes the packet opens with.
    let length = 4 + BEACON_REPORT_FILLER.len() + NAME.len() + NAME_TRAILER.len();
    packet.push(length as u8);
    packet.extend_from_slice(&BEACON_REPORT_FILLER);
    packet.extend_from_slice(NAME);
    packet.extend_from_slice(&NAME_TRAILER);
    packet
}

/// The model report of a radar at `local_addr`. A display tells radars
/// apart by the hardware address in it, so that follows the address.
pub(super) fn model_report(local_addr: Ipv4Addr) -> Vec<u8> {
    let field = |text: &[u8]| {
        let mut field = [0u8; MODEL_FIELD_LENGTH];
        field[..text.len()].copy_from_slice(text);
        field
    };
    let [_, b, c, d] = local_addr.octets();

    let mut packet = MODEL_REPORT_HEADER.to_vec();
    packet.extend_from_slice(&FURUNO_HARDWARE);
    packet.extend_from_slice(&[b, c, d]);
    packet.extend_from_slice(&field(MODEL));
    packet.extend_from_slice(&field(FIRMWARE_VERSIONS));
    packet.extend_from_slice(&field(FIRMWARE_VERSION));
    // No serial number: the radomes of the NavNet 3D years give none either.
    packet.extend_from_slice(&field(b""));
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
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let name = name_report();
    let model = model_report(local_addr);
    let send = async |report: &[u8]| {
        if let Err(e) = send.send(report).await {
            log::warn!("DRS4DL beacon: send failed: {e}");
        }
    };

    let mut interval = tokio::time::interval(NAME_INTERVAL);
    let mut buffer = Vec::with_capacity(1500);
    loop {
        buffer.clear();
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            _ = interval.tick() => send(&name).await,
            received = listen.recv_buf_from(&mut buffer) => {
                if received.is_err() {
                    continue;
                }
                if buffer == *REQUEST_BEACON_PACKET {
                    send(&name).await;
                } else if buffer == *REQUEST_MODEL_PACKET {
                    send(&model).await;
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
        let sent = name_report();
        assert_eq!(sent[..16], real[..16]);
        assert_eq!(&sent[16..24], b"MAYARA\0\0");
        assert_eq!(sent[24..], real[24..]);
    }

    #[test]
    fn the_model_report_is_a_real_radomes_but_for_who_it_is() {
        let real = hex(REAL_MODEL);
        assert_eq!(real.len(), MODEL_REPORT_LENGTH);
        let sent = model_report(Ipv4Addr::new(172, 31, 3, 150));
        assert_eq!(sent.len(), MODEL_REPORT_LENGTH);

        assert_eq!(sent[..21], real[..21]);
        assert_eq!(sent[21..24], [31, 3, 150]);
        assert_eq!(&sent[24..30], b"DRS4DL");
        assert_eq!(sent[56..], real[56..]);
    }
}
