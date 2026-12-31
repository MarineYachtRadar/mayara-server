//! Generate filtered pcap fixtures for replay integration tests.
//!
//! Reads full radar captures from the radar-recordings repository and
//! extracts the relevant packets for each brand into small fixture files
//! under `testdata/pcap/`.
//!
//! Usage:
//!     cargo run --features pcap-replay --example generate-fixtures
//!
//! Set RADAR_RECORDINGS to override the recordings path (default: sibling
//! `radar-recordings/` directory).

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;

use mayara::pcap::{PcapPacket, parse_file, write_file_if_changed};

fn main() {
    let recordings = std::env::var("RADAR_RECORDINGS").unwrap_or_else(|_| {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("radar-recordings")
            .to_string_lossy()
            .into_owned()
    });
    let base = Path::new(&recordings);

    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pcap");
    std::fs::create_dir_all(&fixture_dir).expect("create testdata/pcap");

    // Raymarine: beacons (224.0.0.1:5800) + report data (232.1.160.1:2574)
    generate_fixture(
        &base.join("raymarine/Quantum2/pelagia/raymarine1.pcap.gz"),
        &fixture_dir.join("raymarine-quantum.pcap.gz"),
        &|p| p.dst_addr.port() == 5800 || p.dst_addr.port() == 2574,
        500,
    );

    // Raymarine Quantum 2 (Q24D, E70498): the same radar, transmitting while
    // Doppler is switched off and on again, with echoes it marks as moving.
    // raymarine-quantum.pcap.gz ends before its first spoke.
    generate_fixture(
        &base.join("raymarine/Quantum2/pelagia/pelagia-all-controls.pcap.gz"),
        &fixture_dir.join("raymarine-quantum-doppler.pcap.gz"),
        &|p| {
            QUANTUM_DOPPLER_WINDOW.contains(&p.timestamp)
                && matches!(p.dst_addr.port(), 5800 | 2574)
        },
        usize::MAX,
    );

    // Raymarine Quantum 1 (Q24C, E70210) behind a W3 wireless bridge: beacons
    // (224.0.0.1:5800) + report data (232.1.155.1:2574). Capture from
    // MarineYachtRadar/mayara-server#701, the radar that announces its identity
    // with subtype 0x4c instead of 0x66. Doppler-less, 20 ranges, 1/32-64 nm.
    generate_fixture(
        &base.join("raymarine/Quantum1/bill/bill-q24c-session.pcap.gz"),
        &fixture_dir.join("raymarine-quantum1.pcap.gz"),
        &|p| p.dst_addr.port() == 5800 || p.dst_addr.port() == 2574,
        500,
    );

    // Raymarine RD418D digital radome: beacons (224.0.0.1:5800) + report/spoke
    // stream (226.77.83.98:2572). Captures from MarineYachtRadar/mayara-server#419,
    // merged onto a common timeline.
    generate_fixture(
        &base.join("raymarine/RD418D/schnitzel14/rd418d-full.pcap.gz"),
        &fixture_dir.join("raymarine-rd418d.pcap.gz"),
        &|p| p.dst_addr.port() == 5800 || p.dst_addr.port() == 2572,
        500,
    );

    // Raymarine RD418HD (E92142) HD Color Radome: beacons (224.0.0.1:5800) +
    // report/spoke stream (224.106.90.66:2572). Capture from the Discord
    // report by night199uk; radar switches standby -> transmit mid-capture.
    generate_fixture(
        &base.join("raymarine/RD418HD/night199uk/rd418hd-full.pcap.gz"),
        &fixture_dir.join("raymarine-rd418hd.pcap.gz"),
        &|p| p.dst_addr.port() == 5800 || p.dst_addr.port() == 2572,
        500,
    );

    // Raymarine RD418HD behind an E90W: the same radome family, but its
    // identity beacon is 54 bytes instead of 56. Beacons (224.0.0.1:5800) +
    // report/spoke stream (224.98.178.226:2572). Capture from
    // MarineYachtRadar/mayara-server#928.
    generate_fixture(
        &base.join("raymarine/RD418HD/nobby444/rd418hd-e90w.pcap.gz"),
        &fixture_dir.join("raymarine-rd418hd-e90w.pcap.gz"),
        &|p| p.dst_addr.port() == 5800 || p.dst_addr.port() == 2572,
        500,
    );

    // Raymarine E120 Classic publishing a cabled analogue scanner over
    // SeaTalkHS: beacons (224.0.0.1:5800) + the radar service
    // (224.28.237.35:2562), which carries reports and spokes on one group.
    // Capture from MarineYachtRadar/mayara-server#579; this MFD sends a
    // zero-filled 0x010006 info report, naming neither model nor serial.
    generate_fixture(
        &base.join("raymarine/Raymarine_E-120_Analogue/fakehec/e120-radar-transmitting.pcap.gz"),
        &fixture_dir.join("raymarine-e120-classic.pcap.gz"),
        &|p| p.dst_addr.port() == 5800 || p.dst_addr.port() == 2562,
        500,
    );

    // Raymarine E120 Classic publishing a cabled analogue RD424 radome over
    // SeaTalkHS: beacons (224.0.0.1:5800) + the radar service
    // (224.29.148.101:2564). Capture from MarineYachtRadar/mayara-server#926;
    // this MFD's identity beacon has subtype 0x00. The radar sits in standby
    // for the first 20 s, so the window opens once it transmits.
    generate_fixture(
        &base.join("raymarine/Raymarine_E-120_Analogue/spidgrou/e120-rd424.pcap.gz"),
        &fixture_dir.join("raymarine-e120-rd424.pcap.gz"),
        &|p| E120_RD424_WINDOW.contains(&p.timestamp) && matches!(p.dst_addr.port(), 5800 | 2564),
        usize::MAX,
    );

    // Navico: discovery beacons (236.6.7.5:6878 or 236.6.7.4:6768) +
    // report/spoke data (varies per beacon, but common are 236.6.7.x ports)
    generate_fixture(
        &base.join("navico/4g/4g-boot-with-opencpn.pcap.gz"),
        &fixture_dir.join("navico-4g.pcap.gz"),
        &navico_filter,
        500,
    );

    // Garmin: CDM heartbeat (239.254.2.2:50050) + reports (239.254.2.0:50100) +
    // spoke data (239.254.2.0:50102)
    generate_fixture(
        &base.join("garmin/garmin_xhd.pcap.gz"),
        &fixture_dir.join("garmin-xhd.pcap.gz"),
        &|p| {
            let port = p.dst_addr.port();
            port == 50050 || port == 50100 || port == 50102
        },
        500,
    );

    // Garmin Fantom Pro: the same three ports, from a radar running in
    // dual-range mode. The xHD capture above has Range A only, so this is the
    // one fixture where spokes arrive on both ranges.
    generate_fixture(
        &base.join("garmin/fantom_pro/A1_warm_mayara-off.pcap.gz"),
        &fixture_dir.join("garmin-fantom-pro.pcap.gz"),
        &|p| {
            let port = p.dst_addr.port();
            port == 50050 || port == 50100 || port == 50102
        },
        1500,
    );

    // Garmin GMR 18 HD behind a GPSMAP 4008: CDM heartbeat (239.254.2.2:50050)
    // + reports and spokes, which an HD sends on one group (239.254.2.0:50100).
    // Capture from MarineYachtRadar/mayara-server#929, the radar that sends a
    // V1 heartbeat without a unique id. The whole capture: it goes to transmit
    // twice and changes range and gain in between.
    generate_fixture(
        &base.join("garmin/gmr18hd/gmr18hd.pcap.gz"),
        &fixture_dir.join("garmin-gmr18hd.pcap.gz"),
        &|p| {
            let port = p.dst_addr.port();
            port == 50050 || port == 50100
        },
        usize::MAX,
    );

    // Furuno: beacons (172.31.255.255:10010) + multicast data (239.255.0.2:10024) +
    // status reports (172.31.255.255:10034)
    generate_fixture(
        &base.join("furuno/moin/furuno1.pcap.gz"),
        &fixture_dir.join("furuno-drs4dnxt.pcap.gz"),
        &|p| {
            let port = p.dst_addr.port();
            port == 10010 || port == 10024 || port == 10034
        },
        500,
    );

    // Navico BR24
    generate_fixture(
        &base.join("navico/br24/northstar/br24_davy.pcap.gz"),
        &fixture_dir.join("navico-br24.pcap.gz"),
        &navico_filter,
        500,
    );

    // Navico RDR1021MD, a 2 kW pulse radar (scanner type 0). It has no
    // discovery service, so the capture has no beacon. From
    // MarineYachtRadar/mayara-server#1141.
    generate_fixture(
        &base.join("navico/pulse/rdr1021md.pcap.gz"),
        &fixture_dir.join("navico-rdr1021md.pcap.gz"),
        &navico_filter,
        500,
    );

    // Navico Broadband 3G (scanner type 12). Only the radar_pi capture carries
    // the Gen3+ discovery beacon; 3g-with-mayara.pcap.gz in the same directory
    // starts after discovery has already happened.
    generate_fixture(
        &base.join("navico/3g/3g-with-radar_pi.pcap.gz"),
        &fixture_dir.join("navico-3g.pcap.gz"),
        &navico_filter,
        500,
    );

    // Navico HALO20+ (halo20+.pcap.gz has C403+C409, halo20plus_willem does not)
    // Needs >1072 packets — the first Gen3+ beacon response arrives late
    generate_fixture(
        &base.join("navico/halo/halo20+.pcap.gz"),
        &fixture_dir.join("navico-halo20plus.pcap.gz"),
        &navico_filter,
        2000,
    );

    // Navico HALO24
    generate_fixture(
        &base.join("navico/halo/halo24-with-mayara.pcap.gz"),
        &fixture_dir.join("navico-halo24.pcap.gz"),
        &navico_filter,
        2000,
    );

    // Navico HALO3006
    generate_fixture(
        &base.join("navico/halo/halo-3006.pcap.gz"),
        &fixture_dir.join("navico-halo3006.pcap.gz"),
        &navico_filter,
        2000,
    );

    // ONWA KRA-1009: the radar's broadcasts only. Its 1000-byte spokes count
    // as small packets, so the cap is sized for two seconds — long enough to
    // carry a state report and a firmware reply, both sent once a second.
    generate_fixture(
        &base.join("onwa/kra1009/k-astral8-transmit.pcap.gz"),
        &fixture_dir.join("onwa-kra1009.pcap.gz"),
        &|p| matches!(p.dst_addr.port(), 3823 | 7203 | 7204),
        8000,
    );

    // Koden MDS-51R: what the radar sent, from power-on through warm-up and
    // a revolution of 512 x 4096 images, 4 spokes to a frame. It answers its
    // client by unicast, which a replay delivers only to a listener on that
    // exact address, so its packets are readdressed to the broadcast the
    // Koden locator and receiver listen on.
    generate_fixture_mapped(
        &base.join("koden/mds51r/mds51r-session.pcap.gz"),
        &fixture_dir.join("koden-mds51r.pcap.gz"),
        &|p| {
            (p.src_addr == KODEN_RADAR).then(|| PcapPacket {
                dst_addr: SocketAddrV4::new(Ipv4Addr::BROADCAST, KODEN_RADAR.port()),
                ..p.clone()
            })
        },
        KODEN_PACKETS,
    );

    println!("Fixtures generated in {}", fixture_dir.display());
}

/// A datagram too big for one Ethernet frame reached us as IP fragments. On
/// Navico that is the spoke stream (~17 kB per datagram); reports and beacons
/// all fit in a single frame. This is what makes a fixture large.
const FRAGMENTED_MIN: usize = 1473;

/// How many bulk datagrams to keep. A Navico datagram carries 32 spokes and a
/// revolution is 2048 of them, so 128 datagrams is two full revolutions —
/// enough for a test to see every angle twice, without committing megabytes of
/// echo to the repository. Discovery is unaffected: it is carried by the small
/// packets, which are kept as before.
const BULK_DATAGRAMS: usize = 128;

fn navico_filter(p: &PcapPacket) -> bool {
    let ip = p.dst_addr.ip().octets();
    // Navico multicast 236.6.x.x (discovery + reports + spokes)
    // plus 239.238.55.x (HALO heading info)
    (ip[0] == 236 && ip[1] == 6) || (ip[0] == 239 && ip[1] == 238 && ip[2] == 55)
}

/// The part of the Q24D capture kept: Doppler is on for 2.1 s, goes off for
/// 8 s and comes back on, and the radar then marks echoes both approaching and
/// receding.
const QUANTUM_DOPPLER_WINDOW: std::ops::Range<Duration> =
    Duration::from_millis(185_500)..Duration::from_secs(217);

/// The part of the #926 capture kept: from shortly after the E120 starts
/// transmitting, long enough for a beacon cycle, a report cycle and a
/// revolution of spokes.
const E120_RD424_WINDOW: std::ops::Range<Duration> =
    Duration::from_secs(22)..Duration::from_secs(25);

/// The MDS-51R in the lab, at the address every Koden radar has.
const KODEN_RADAR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 1), 10001);

/// The radar's 115 s warm-up and status replies take under 100 packets; the
/// rest is a little over one revolution of 1024 image frames.
const KODEN_PACKETS: usize = 1300;

fn generate_fixture(
    src: &Path,
    dst: &Path,
    filter: &dyn Fn(&PcapPacket) -> bool,
    max_packets: usize,
) {
    generate_fixture_mapped(src, dst, &|p| filter(p).then(|| p.clone()), max_packets);
}

/// [`generate_fixture`], keeping the packets `map` returns, as it returns them.
fn generate_fixture_mapped(
    src: &Path,
    dst: &Path,
    map: &dyn Fn(&PcapPacket) -> Option<PcapPacket>,
    max_packets: usize,
) {
    if !src.exists() {
        println!("SKIP (not found): {}", src.display());
        return;
    }
    let packets = parse_file(src).expect("parse source");
    // `max_packets` counts only the small packets — the beacons and reports
    // discovery is made of. That is what it has always counted, because the
    // parser used to drop the fragmented ones entirely, and some captures only
    // answer a Gen3+ beacon a thousand packets in. Counting spokes against the
    // same cap would end the window early and lose that answer.
    let mut filtered = Vec::new();
    let mut small = 0;
    let mut bulk = 0;
    for packet in packets.iter().filter_map(map) {
        if packet.payload.len() >= FRAGMENTED_MIN {
            if bulk < BULK_DATAGRAMS {
                bulk += 1;
                filtered.push(packet);
            }
            continue;
        }
        if small >= max_packets {
            break;
        }
        small += 1;
        filtered.push(packet);
    }
    let wrote = write_file_if_changed(dst, &filtered).expect("write fixture");
    println!(
        "{}: {} -> {} packets{}",
        dst.file_name().unwrap().to_string_lossy(),
        src.display(),
        filtered.len(),
        if wrote { "" } else { " (unchanged)" }
    );
}
