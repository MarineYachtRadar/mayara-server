//! Discovery of the emulated Quantum (`224.0.0.1:5800`).
//!
//! A Raymarine radar is not asked for: every second it announces what it is
//! and where its services are, in three packets for the radar and three for
//! its network adapter. A plotter lists a radar for as long as it hears
//! them.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::raymarine::protocol::{DISCOVERY_ADDRESS_WIRED, beacon36, beacon56};
use crate::output::multicast_send;
use crate::radar::{RadarError, SharedRadars};

use super::{COMMAND_PORT, Model, REPORT_PORT, Serial, Shared, report_address};

const BEACON_INTERVAL: Duration = Duration::from_secs(1);

const NAME_LENGTH: usize = 32;

/// Fields the address beacons send the same in every capture; what the
/// timeout counts in is not known.
const ADDRESS_TRANSPORT: u16 = 3;
const ADDRESS_TIMEOUT: u16 = 0x64;
const ADDRESS_INSTANCE: u16 = 0x0806;
/// Length of the two addresses that end an address beacon.
const ADDRESS_EXTENSION: u16 = 16;

/// Length of what follows the name in the identity and sidecar beacons.
const IDENTITY_EXTENSION: u16 = 2;
const SIDECAR_EXTENSION: u16 = 16;
const SIDECAR_SERVICE: [u16; 2] = [8, 2];

/// One of the two units a Quantum announces itself as.
struct Unit {
    /// The model, [`beacon56`].
    unit_type: u32,
    /// The kind of service, [`beacon36`].
    service: u32,
    name: &'static [u8],
    /// What the identity beacon's name field holds after the name, see
    /// [`Unit::identity`].
    name_fill: u8,
    /// Raymarine's number for the product, which goes into the link id.
    product: u32,
    /// Fields sent the same in every capture; what they say is not known.
    identity_unknown: u32,
    sidecar_unknown: u32,
}

/// The radar itself, as a Q24C.
const RADAR_Q24C: Unit = Unit {
    unit_type: beacon56::QUANTUM_ALT,
    service: beacon36::QUANTUM,
    name: b"QuantumRadar",
    name_fill: 0xaa,
    product: 302,
    identity_unknown: 0xa2,
    sidecar_unknown: 0x1d4,
};

/// The radar itself, as a Q24D.
const RADAR_Q24D: Unit = Unit {
    unit_type: beacon56::QUANTUM,
    service: beacon36::QUANTUM,
    name: b"QuantumRadar",
    name_fill: 0,
    product: 346,
    identity_unknown: 0x103,
    sidecar_unknown: 0xeeee,
};

impl Model {
    fn radar(self) -> &'static Unit {
        match self {
            Self::Q24c => &RADAR_Q24C,
            Self::Q24d => &RADAR_Q24D,
        }
    }
}

/// The radar's network adapter, which a Quantum has for its Wi-Fi and which
/// it announces on a cable too.
const ADAPTER: Unit = Unit {
    unit_type: beacon56::W3,
    service: beacon36::W3,
    name: b"Quantum_W3",
    name_fill: 0,
    product: 303,
    identity_unknown: 0xce,
    sidecar_unknown: 0x3c,
};

/// Where the adapter says its service is: a group and port that nothing is
/// sent to on a cabled network.
const ADAPTER_GROUP: Ipv4Addr = Ipv4Addr::new(232, 0, 1, 0);
const ADAPTER_PORT: u16 = 5190;
const ADAPTER_GROUP_PORT_HIGH: u16 = 0xa834;

/// An address as these beacons carry it: last number first.
fn wire_address(addr: Ipv4Addr) -> [u8; 4] {
    u32::from(addr).to_le_bytes()
}

impl Unit {
    /// Identifies the unit among those on the network: its serial number.
    fn link_id(&self, local_addr: Ipv4Addr) -> [u8; 4] {
        Serial::new(local_addr).link_id(self.product)
    }

    /// What the identity and sidecar beacons share: which model this is.
    fn head(&self, beacon_type: u32, local_addr: Ipv4Addr) -> Vec<u8> {
        let mut packet = beacon_type.to_le_bytes().to_vec();
        packet.extend_from_slice(&self.unit_type.to_le_bytes());
        packet.extend_from_slice(&self.link_id(local_addr));
        packet.extend_from_slice(&self.identity_unknown.to_le_bytes());
        packet.extend_from_slice(&wire_address(local_addr));
        packet
    }

    /// The name, followed by `rest` in a field of [`NAME_LENGTH`].
    fn name(&self, rest: &[u8]) -> [u8; NAME_LENGTH] {
        let mut name = [0; NAME_LENGTH];
        name[..self.name.len()].copy_from_slice(self.name);
        name[self.name.len() + 1..].copy_from_slice(rest);
        name
    }

    /// What every address beacon starts with.
    fn service_head(&self, local_addr: Ipv4Addr) -> Vec<u8> {
        let mut packet = self.link_id(local_addr).to_vec();
        packet.extend_from_slice(&self.service.to_le_bytes());
        for field in [
            ADDRESS_TRANSPORT,
            ADDRESS_TIMEOUT,
            ADDRESS_INSTANCE,
            ADDRESS_EXTENSION,
        ] {
            packet.extend_from_slice(&field.to_le_bytes());
        }
        packet
    }

    /// The 56-byte beacon that says which model the unit is. A Quantum does
    /// not always clear the name field before it writes the name: a Q24C's
    /// is filled up with `0xaa`, the adapter's with a letter and the start
    /// of its address beacon. They are sent as a real one sends them.
    fn identity(&self, local_addr: Ipv4Addr) -> Vec<u8> {
        let rest = if self.service == beacon36::QUANTUM {
            vec![self.name_fill; NAME_LENGTH - self.name.len() - 1]
        } else {
            let mut rest = vec![b'r'];
            rest.extend_from_slice(&beacon36::TYPE_ADDRESS.to_le_bytes());
            rest.extend_from_slice(&self.service_head(local_addr));
            rest
        };
        let mut packet = self.head(beacon56::TYPE_IDENTITY, local_addr);
        packet.extend_from_slice(&self.name(&rest));
        packet.extend_from_slice(&IDENTITY_EXTENSION.to_le_bytes());
        // Not a data master: a network takes exactly one, and that is a
        // plotter.
        packet.extend_from_slice(&0u16.to_le_bytes());
        packet
    }

    /// The 70-byte beacon that repeats the identity with the port of the
    /// unit's service.
    fn sidecar(&self, local_addr: Ipv4Addr, port: u16) -> Vec<u8> {
        let mut packet = self.head(beacon56::TYPE_MFD_SIDECAR, local_addr);
        packet.extend_from_slice(&self.name(&[0; NAME_LENGTH][self.name.len() + 1..]));
        packet.extend_from_slice(&SIDECAR_EXTENSION.to_le_bytes());
        packet.extend_from_slice(&0u16.to_le_bytes());
        packet.extend_from_slice(&self.sidecar_unknown.to_le_bytes());
        for field in SIDECAR_SERVICE {
            packet.extend_from_slice(&field.to_le_bytes());
        }
        packet.extend_from_slice(&wire_address(local_addr));
        packet.extend_from_slice(&port.to_le_bytes());
        packet
    }

    /// The 36-byte beacon that says where the unit's service is: the group
    /// it sends to, and where it listens.
    fn address(&self, local_addr: Ipv4Addr, group: (Ipv4Addr, u32), port: u32) -> Vec<u8> {
        let mut packet = beacon36::TYPE_ADDRESS.to_le_bytes().to_vec();
        packet.extend_from_slice(&self.service_head(local_addr));
        packet.extend_from_slice(&wire_address(group.0));
        packet.extend_from_slice(&group.1.to_le_bytes());
        packet.extend_from_slice(&wire_address(local_addr));
        packet.extend_from_slice(&port.to_le_bytes());
        packet
    }
}

/// The beacons of a Quantum at `local_addr`: its adapter's, then its own.
pub(super) fn beacons(local_addr: Ipv4Addr, model: Model) -> [Vec<u8>; 6] {
    let radar = model.radar();
    let adapter_group_port = ADAPTER_PORT as u32 | (ADAPTER_GROUP_PORT_HIGH as u32) << 16;
    let reports = report_address(local_addr);
    [
        ADAPTER.address(
            local_addr,
            (ADAPTER_GROUP, adapter_group_port),
            ADAPTER_PORT as u32,
        ),
        ADAPTER.identity(local_addr),
        ADAPTER.sidecar(local_addr, ADAPTER_PORT),
        radar.identity(local_addr),
        radar.sidecar(local_addr, COMMAND_PORT),
        radar.address(
            local_addr,
            (*reports.ip(), REPORT_PORT as u32),
            COMMAND_PORT as u32,
        ),
    ]
}

/// The socket the beacons leave from.
pub(super) fn open(local_addr: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let discovery: SocketAddr = DISCOVERY_ADDRESS_WIRED
        .parse()
        .expect("the Raymarine discovery address is valid");
    multicast_send(&discovery, local_addr)
}

pub(super) async fn run(
    local_addr: Ipv4Addr,
    socket: UdpSocket,
    shared: Arc<Shared>,
    (radars, key): (SharedRadars, String),
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let mut interval = tokio::time::interval(BEACON_INTERVAL);
    loop {
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            _ = interval.tick() => {
                if let Some(info) = radars.get_by_key(&key) {
                    shared.settle_model(&key, Model::for_radar(&info));
                }
                for beacon in &beacons(local_addr, shared.model()) {
                    if let Err(e) = socket.send(beacon).await {
                        log::warn!("Quantum beacon: send failed: {e}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::raymarine::tests::hex;

    // The beacons of a real Q24C, from `raymarine-quantum1.pcap.gz`. Its own
    // address is 192.168.0.155; it is reached through its adapter at
    // 198.18.7.66, which is the address its services are listed at.
    const REAL_ADAPTER_ADDRESS: &str = "000000003739c2cb290000000300640006081000\
        000100e8461434a8420712c646141ef5";
    const REAL_ADAPTER_IDENTITY: &str = "010000004d0000003739c2cbce000000420712c6\
        5175616e74756d5f57330072000000003739c2cb290000000300640006081000\
        02000000";
    const REAL_ADAPTER_SIDECAR: &str = "020000004d0000003739c2cbce000000420712c6\
        5175616e74756d5f573300000000000000000000000000000000000000000000\
        100000003c00000008000200420712c64614";
    const REAL_IDENTITY: &str = "010000004c000000373982cba20000009b00a8c0\
        5175616e74756d526164617200aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa02000000";
    const REAL_SIDECAR: &str = "020000004c000000373982cba20000009b00a8c0\
        5175616e74756d52616461720000000000000000000000000000000000000000\
        10000000d401000008000200420712c60f0a";
    const REAL_ADDRESS: &str = "00000000373982cb280000000300640006081000\
        019b01e80e0a0000420712c60f0a0000";

    const REAL_SERIAL: Serial = Serial {
        month: 3,
        year: 7,
        sequence: 569,
    };
    const REAL_ADAPTER: Ipv4Addr = Ipv4Addr::new(198, 18, 7, 66);
    const REAL_RADAR: Ipv4Addr = Ipv4Addr::new(192, 168, 0, 155);

    /// What the emulation sends from `local_addr`, with the serial number of
    /// the captured radar in place of the one made from the address.
    fn sent_as_the_real_one(local_addr: Ipv4Addr) -> [Vec<u8>; 6] {
        sent_with_serial(local_addr, Model::Q24c, &REAL_SERIAL)
    }

    fn sent_with_serial(local_addr: Ipv4Addr, model: Model, serial: &Serial) -> [Vec<u8>; 6] {
        let mut beacons = beacons(local_addr, model);
        for beacon in &mut beacons {
            for unit in [&ADAPTER, model.radar()] {
                let own = unit.link_id(local_addr);
                while let Some(at) = beacon.windows(4).position(|w| w == own) {
                    beacon[at..at + 4].copy_from_slice(&serial.link_id(unit.product));
                }
            }
        }
        beacons
    }

    #[test]
    fn the_adapter_beacons_are_a_real_quantums_but_for_the_serial_number() {
        let [address, identity, sidecar, ..] = sent_as_the_real_one(REAL_ADAPTER);

        // The last two bytes of the address beacon change from one radar
        // to the next and, on some, from one beacon to the next.
        let mut real_address = hex(REAL_ADAPTER_ADDRESS);
        real_address[34..].fill(0);
        assert_eq!(address, real_address);
        assert_eq!(identity, hex(REAL_ADAPTER_IDENTITY));
        assert_eq!(sidecar, hex(REAL_ADAPTER_SIDECAR));
    }

    #[test]
    fn the_radar_beacons_are_a_real_quantums_but_for_the_serial_number() {
        // The captured radar lists its services at its adapter's address;
        // the emulated one has a single address.
        let wired = |real: &str, adapter_at: usize| {
            let mut real = hex(real);
            assert_eq!(real[adapter_at..][..4], wire_address(REAL_ADAPTER));
            real[adapter_at..][..4].copy_from_slice(&wire_address(REAL_RADAR));
            real
        };
        let [.., identity, sidecar, address] = sent_as_the_real_one(REAL_RADAR);

        assert_eq!(identity, hex(REAL_IDENTITY));
        assert_eq!(sidecar, wired(REAL_SIDECAR, 64));
        assert_eq!(address, wired(REAL_ADDRESS, 28));
    }

    #[test]
    fn a_q24d_sends_the_beacons_of_a_real_one_but_for_the_serial_number() {
        // From `q24d-doppler-approaching-1.pcap.gz`: a wired Q24D that has
        // 192.168.0.181 for itself and lists its services at 198.18.3.150.
        const IDENTITY: &str = "010000006600000086bf8ad603010000b500a8c0\
            5175616e74756d52616461720000000000000000000000000000000000000000\
            02000000";
        const SIDECAR: &str = "020000006600000086bf8ad603010000b500a8c0\
            5175616e74756d52616461720000000000000000000000000000000000000000\
            10000000eeee000008000200960312c60f0a";
        const ADDRESS: &str = "0000000086bf8ad6280000000300640006081000\
            01b501e80e0a1100960312c60f0a3700";
        let serial = Serial {
            month: 8,
            year: 6,
            sequence: 2751,
        };
        let own = Ipv4Addr::new(192, 168, 0, 181);
        let services = Ipv4Addr::new(198, 18, 3, 150);
        let wired = |real: &str, services_at: usize| {
            let mut real = hex(real);
            assert_eq!(real[services_at..][..4], wire_address(services));
            real[services_at..][..4].copy_from_slice(&wire_address(own));
            real
        };
        let [.., identity, sidecar, address] = sent_with_serial(own, Model::Q24d, &serial);

        assert_eq!(identity, hex(IDENTITY));
        assert_eq!(sidecar, wired(SIDECAR, 64));
        // The two numbers after the ports change from one beacon to the
        // next.
        let mut real_address = wired(ADDRESS, 28);
        real_address[26..28].fill(0);
        real_address[34..].fill(0);
        assert_eq!(address, real_address);
    }

    #[test]
    fn the_link_ids_follow_the_address_and_differ_between_the_units() {
        let here = Ipv4Addr::new(198, 18, 0, 2);
        for radar in [&RADAR_Q24C, &RADAR_Q24D] {
            assert_ne!(
                radar.link_id(here),
                radar.link_id(Ipv4Addr::new(198, 18, 0, 3))
            );
            assert_ne!(radar.link_id(here), ADAPTER.link_id(here));
        }
        assert_ne!(RADAR_Q24C.link_id(here), RADAR_Q24D.link_id(here));
    }
}
