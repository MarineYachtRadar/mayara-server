//! Discovery of the emulated HALO (`236.6.7.5:6878`).
//!
//! A plotter looking for radars sends a two-byte query to the discovery
//! group, and every radar answers there with a beacon that lists where its
//! services are. The emulated radar answers with the beacon of a HALO.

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

use super::{Groups, RANGE_A, RANGE_B};

/// Serial number the emulated radar gives. Ten digits, as a real one has.
pub(super) const SERIAL_NO: &[u8] = b"0000000001";
const SERIAL_NO_LENGTH: usize = 16;

/// The two bytes after the radar's address. What they say is not known:
/// a HALO 20+ sends these, a HALO 24 `31 31` and a 3G or 4G `01 01`.
const ADDRESS_TAIL: [u8; 2] = [0x01, 0x33];

/// The byte between a group's service type and its scanner, constant in
/// every capture.
const GROUP_MARKER: u8 = 0x20;

/// Service types of the groups a HALO lists besides its radar service. What
/// they serve is not all known: the plotter's heading and speed go to the
/// last one, and nothing mayara needs comes from any of them. They are
/// listed because a real radar lists them.
const SERVICE_TYPE_UNKNOWN_FFFD: u16 = 0xfffd;
const SERVICE_TYPE_UNKNOWN_1F: u16 = 0x001f;
const SERVICE_TYPE_NAVIGATION: u16 = 0x0012;

const fn group(a: u8, port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(236, 6, 7, a), port)
}

/// The navigation groups of each range.
const NAVIGATION_A: Groups = Groups {
    spokes: group(18, 6688),
    commands: group(20, 6690),
    reports: group(19, 6689),
};
const NAVIGATION_B: Groups = Groups {
    spokes: group(13, 6004),
    commands: group(15, 6005),
    reports: group(13, 6006),
};

/// One device group: its service type, the number of the range it belongs
/// to, and its `(subtype, address)` entries.
type Group = (u16, u8, Vec<(u16, SocketAddrV4)>);

fn range_group(service_type: u16, range: u8, groups: Groups) -> Group {
    (
        service_type,
        range,
        vec![
            (SPOKE_DATA_SUBTYPE, groups.spokes),
            (COMMAND_SUBTYPE, groups.commands),
            (REPORT_SUBTYPE, groups.reports),
        ],
    )
}

/// Build the `0xB201` beacon of a HALO at `local_addr`, with the groups of
/// range B for a radar with two ranges.
///
/// ```text
///   [opcode: 2] [serial: 16] [radar ip: 4] [tail: 2] [groups: 2]
///   For each device group:
///     [service_type: 2] [marker: 1] [range: 1] [services: 2]
///     For each service:
///       [subtype: 2] [zero: 2] [ip: 4] [port: 2]
/// ```
///
/// Addresses are in network order, everything else is little-endian.
pub(super) fn beacon(local_addr: Ipv4Addr, dual_range: bool) -> Vec<u8> {
    const A: u8 = 1;
    const B: u8 = 2;
    let mut groups: Vec<Group> = vec![
        (
            SERVICE_TYPE_UNKNOWN_FFFD,
            A,
            vec![
                (SPOKE_DATA_SUBTYPE, group(12, 6000)),
                (COMMAND_SUBTYPE, group(22, 6694)),
            ],
        ),
        (
            SERVICE_TYPE_UNKNOWN_1F,
            A,
            vec![
                (SPOKE_DATA_SUBTYPE, group(23, 6684)),
                (COMMAND_SUBTYPE, group(24, 6685)),
            ],
        ),
        range_group(RADAR_SERVICE_TYPE, A, RANGE_A),
    ];
    if dual_range {
        groups.push(range_group(RADAR_SERVICE_TYPE, B, RANGE_B));
    }
    groups.push(range_group(SERVICE_TYPE_NAVIGATION, A, NAVIGATION_A));
    if dual_range {
        groups.push(range_group(SERVICE_TYPE_NAVIGATION, B, NAVIGATION_B));
    }

    let mut packet = BEACON_RESPONSE_HEADER.to_vec();
    let mut serial = [0u8; SERIAL_NO_LENGTH];
    serial[..SERIAL_NO.len()].copy_from_slice(SERIAL_NO);
    packet.extend_from_slice(&serial);
    packet.extend_from_slice(&local_addr.octets());
    packet.extend_from_slice(&ADDRESS_TAIL);
    packet.extend_from_slice(&(groups.len() as u16).to_le_bytes());

    for (service_type, range, services) in groups {
        packet.extend_from_slice(&service_type.to_le_bytes());
        packet.push(GROUP_MARKER);
        packet.push(range);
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
    dual_range: bool,
    (mut listen, send): (RadarSocket, UdpSocket),
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let beacon = beacon(local_addr, dual_range);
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
                    log::warn!("Navico HALO beacon: send failed: {e}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The beacon of a real HALO 20+ at 192.168.1.10, which lists a second
    /// set of services for range B.
    const REAL_HALO_20_PLUS_BEACON: &str = "01b2313239383438373730000000000000 00c0a8010a01330600\
        fdff2001020010000000ec06070c177011000000ec0607161a26\
        1f002001020010000000ec0607171a1c11000000ec0607181a1d\
        10002001030010000000ec0607081a1611000000ec06070a1a1812000000ec0607091a17\
        10002002030010000000ec06070d177111000000ec06070e177212000000ec06070d1773\
        12002001030010000000ec0607121a2011000000ec0607141a2212000000ec0607131a21\
        12002002030010000000ec06070d177411000000ec06070f177512000000ec06070d1776";

    /// Length of a device group with three services.
    const GROUP_LENGTH: usize = 6 + 3 * 10;
    /// Where the groups of range B start: after the first radar group, and
    /// at the end.
    const RADAR_GROUP_B: usize = 26 + 2 * 26 + GROUP_LENGTH;
    const NAVIGATION_GROUP_B: usize = RADAR_GROUP_B + 2 * GROUP_LENGTH;
    const GROUP_COUNT: usize = 24;

    fn hex(s: &str) -> Vec<u8> {
        let digits: Vec<u8> = s.bytes().filter(u8::is_ascii_hexdigit).collect();
        digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn the_beacon_of_a_radar_with_two_ranges_is_a_real_halos_but_for_the_serial_number() {
        let mut real = hex(REAL_HALO_20_PLUS_BEACON);
        assert_eq!(real.len(), 222);
        let ours = beacon(Ipv4Addr::new(192, 168, 1, 10), true);

        // Bytes 2..18 hold the serial number.
        real[2..18].copy_from_slice(&ours[2..18]);
        assert_eq!(ours, real);
        assert!(ours[2..18].starts_with(SERIAL_NO));
    }

    #[test]
    fn the_beacon_of_a_radar_with_one_range_leaves_range_b_out() {
        let mut real = hex(REAL_HALO_20_PLUS_BEACON);
        real.truncate(NAVIGATION_GROUP_B);
        real.drain(RADAR_GROUP_B..RADAR_GROUP_B + GROUP_LENGTH);
        real[GROUP_COUNT] = 4;
        let ours = beacon(Ipv4Addr::new(192, 168, 1, 10), false);

        real[2..18].copy_from_slice(&ours[2..18]);
        assert_eq!(ours, real);
    }
}
