//! Discovery of the emulated 3G (`236.6.7.5:6878`).
//!
//! A plotter looking for radars sends a two-byte query to the discovery
//! group, and every radar answers there with a beacon that lists where its
//! services are. The emulated radar answers with the beacon of a 3G.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use tokio::net::UdpSocket;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::navico::protocol::{
    BEACON_RESPONSE_HEADER, COMMAND_SUBTYPE, DISCOVERY_QUERY_PACKET, GEN3PLUS_DISCOVERY_ADDRESS,
    RADAR_SERVICE_TYPE, REPORT_SUBTYPE, SPOKE_DATA_SUBTYPE,
};
use crate::network::{self, SocketType};
use crate::output::multicast_send;
use crate::radar::RadarError;
use crate::replay::RadarSocket;

use super::{COMMAND_ADDRESS, REPORT_ADDRESS, SPOKE_ADDRESS};

/// Serial number the emulated radar gives. Ten digits, as a real one has.
const SERIAL_NO: &[u8] = b"0000000001";
const SERIAL_NO_LENGTH: usize = 16;

/// Port in the beacon's own address field, as every 3G and 4G sends it.
const RADAR_PORT: u16 = 0x0101;

/// The byte between a group's service type and its scanner, constant in
/// every capture.
const GROUP_MARKER: u8 = 0x20;

/// The scanner a 3G's services belong to: it has only an A.
const SCANNER_A: u8 = 1;

/// Service types of the groups a 3G lists besides its radar service. What
/// they serve is not all known: the plotter's heading and speed go to the
/// last one, and nothing mayara needs comes from any of them. They are
/// listed because a real radar lists them.
const SERVICE_TYPE_UNKNOWN_FFFD: u16 = 0xfffd;
const SERVICE_TYPE_UNKNOWN_1F: u16 = 0x001f;
const SERVICE_TYPE_NAVIGATION: u16 = 0x0012;

/// Port of the one service a 3G lists at its own address.
const OWN_SERVICE_PORT: u16 = 5984;

const fn group(a: u8, port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(236, 6, 7, a), port)
}

/// One device group: its service type and its `(subtype, address)` entries.
type Group<'a> = (u16, &'a [(u16, SocketAddrV4)]);

/// Build the `0xB201` beacon of a 3G at `local_addr`.
///
/// ```text
///   [opcode: 2] [serial: 16] [radar ip: 4] [radar port: 2] [groups: 2]
///   For each device group:
///     [service_type: 2] [marker: 1] [scanner: 1] [services: 2]
///     For each service:
///       [subtype: 2] [zero: 2] [ip: 4] [port: 2]
/// ```
///
/// Addresses are in network order, everything else is little-endian.
pub(super) fn beacon(local_addr: Ipv4Addr) -> Vec<u8> {
    let own = SocketAddrV4::new(local_addr, OWN_SERVICE_PORT);
    let groups: [Group; 4] = [
        (
            SERVICE_TYPE_UNKNOWN_FFFD,
            &[
                (SPOKE_DATA_SUBTYPE, own),
                (COMMAND_SUBTYPE, group(22, 6694)),
            ],
        ),
        (
            SERVICE_TYPE_UNKNOWN_1F,
            &[
                (SPOKE_DATA_SUBTYPE, group(23, 6684)),
                (COMMAND_SUBTYPE, group(24, 6685)),
            ],
        ),
        (
            RADAR_SERVICE_TYPE,
            &[
                (SPOKE_DATA_SUBTYPE, SPOKE_ADDRESS),
                (COMMAND_SUBTYPE, COMMAND_ADDRESS),
                (REPORT_SUBTYPE, REPORT_ADDRESS),
            ],
        ),
        (
            SERVICE_TYPE_NAVIGATION,
            &[
                (SPOKE_DATA_SUBTYPE, group(18, 6688)),
                (COMMAND_SUBTYPE, group(20, 6690)),
                (REPORT_SUBTYPE, group(19, 6689)),
            ],
        ),
    ];

    let mut packet = BEACON_RESPONSE_HEADER.to_vec();
    let mut serial = [0u8; SERIAL_NO_LENGTH];
    serial[..SERIAL_NO.len()].copy_from_slice(SERIAL_NO);
    packet.extend_from_slice(&serial);
    packet.extend_from_slice(&local_addr.octets());
    packet.extend_from_slice(&RADAR_PORT.to_be_bytes());
    packet.extend_from_slice(&(groups.len() as u16).to_le_bytes());

    for (service_type, services) in groups {
        packet.extend_from_slice(&service_type.to_le_bytes());
        packet.push(GROUP_MARKER);
        packet.push(SCANNER_A);
        packet.extend_from_slice(&(services.len() as u16).to_le_bytes());
        for (subtype, addr) in services {
            packet.extend_from_slice(&subtype.to_le_bytes());
            packet.extend_from_slice(&[0, 0]);
            packet.extend_from_slice(&addr.ip().octets());
            packet.extend_from_slice(&addr.port().to_be_bytes());
        }
    }
    packet
}

/// The sockets discovery queries arrive on and the beacon leaves from.
pub(super) fn open(local_addr: Ipv4Addr) -> std::io::Result<(RadarSocket, UdpSocket)> {
    let SocketAddr::V4(discovery) = GEN3PLUS_DISCOVERY_ADDRESS else {
        unreachable!("the Navico discovery address is IPv4");
    };
    Ok((
        network::create_udp_listen(&discovery, &local_addr, SocketType::Multicast)?,
        multicast_send(&GEN3PLUS_DISCOVERY_ADDRESS, local_addr)?,
    ))
}

/// Answer discovery queries with the beacon.
///
/// mayara's own Navico locator sends the same query, so a query says nothing
/// about a plotter being there; what counts as that is the commands a plotter
/// sends a radar it has found.
pub(super) async fn run(
    local_addr: Ipv4Addr,
    (mut listen, send): (RadarSocket, UdpSocket),
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let beacon = beacon(local_addr);
    let mut buffer = Vec::with_capacity(1500);
    loop {
        buffer.clear();
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            received = listen.recv_buf_from(&mut buffer) => {
                if received.is_err() || buffer != DISCOVERY_QUERY_PACKET {
                    continue;
                }
                if let Err(e) = send.send(&beacon).await {
                    log::warn!("Navico 3G beacon: send failed: {e}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The beacon of a real Broadband 3G at 169.254.57.197.
    const REAL_3G_BEACON: &str = "01b231383034343031383132000000000000a9fe39c501010400\
        fdff2001020010000000a9fe39c5176011000000ec0607161a26\
        1f002001020010000000ec0607171a1c11000000ec0607181a1d\
        10002001030010000000ec0607081a1611000000ec06070a1a1812000000ec0607091a17\
        12002001030010000000ec0607121a2011000000ec0607141a2212000000ec0607131a21";

    fn hex(s: &str) -> Vec<u8> {
        let digits: Vec<u8> = s.bytes().filter(u8::is_ascii_hexdigit).collect();
        digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn the_beacon_is_a_real_3gs_but_for_the_serial_number() {
        let mut real = hex(REAL_3G_BEACON);
        let ours = beacon(Ipv4Addr::new(169, 254, 57, 197));

        // Bytes 2..18 hold the serial number.
        real[2..18].copy_from_slice(&ours[2..18]);
        assert_eq!(ours, real);
        assert!(ours[2..18].starts_with(SERIAL_NO));
    }
}
