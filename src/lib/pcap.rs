//! Pcap file parser for replay testing.
//!
//! Parses standard pcap files (`.pcap` and `.pcap.gz`, not `.pcapng`)
//! and extracts UDP packets with their source/destination addresses
//! and payloads.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader, Read};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;

/// A single UDP packet extracted from a pcap file.
#[derive(Debug, Clone)]
pub struct PcapPacket {
    /// Time offset from the first packet in the capture.
    pub timestamp: Duration,
    /// Source IP and port.
    pub src_addr: SocketAddrV4,
    /// Destination IP and port.
    pub dst_addr: SocketAddrV4,
    /// UDP payload (after the link, IP and UDP headers are stripped).
    pub payload: Vec<u8>,
}

/// Pcap global header magic numbers.
const PCAP_MAGIC_LE: u32 = 0xa1b2c3d4;
const PCAP_MAGIC_BE: u32 = 0xd4c3b2a1;
const PCAP_MAGIC_NS_LE: u32 = 0xa1b23c4d; // nanosecond resolution
const PCAP_MAGIC_NS_BE: u32 = 0x4d3cb2a1;

/// The low 13 bits of the IPv4 flags/fragment-offset field hold the offset.
const IP_FRAG_OFFSET_MASK: u16 = 0x1FFF;
/// The "more fragments" flag in that same field.
const IP_FLAG_MORE_FRAGMENTS: u16 = 0x2000;
/// A fragment offset counts 8-byte units, not bytes.
const IP_FRAG_OFFSET_UNIT: usize = 8;
/// How long an incomplete datagram is kept, in capture time, before its pieces
/// are abandoned.
///
/// The IPv4 identification field is only 16 bits, so a capture busy enough --
/// or lossy enough -- reuses one: without an expiry, a datagram that lost a
/// fragment sits in the table until a later datagram with the same
/// identification fills the hole, and the two are spliced into one packet that
/// never existed.
///
/// RFC 1122 asks a *host* to hold fragments for 60 to 120 seconds, because a
/// host must not discard a datagram whose sender may still be retransmitting.
/// Reading a capture is the other way round: the fragments of one datagram were
/// sent back to back and sit microseconds apart in the file, so no real datagram
/// is lost by giving up sooner, while every second held widens the window in
/// which an identification can come round again and splice two datagrams
/// together. Half the host timeout keeps that window as narrow as it can be
/// without inventing a threshold no standard mentions.
const FRAGMENT_TIMEOUT_SECS: u64 = 30;

/// Pcap link type for Ethernet.
const LINKTYPE_ETHERNET: u32 = 1;
/// Pcap link type for raw IP, with no link-layer header: what a capture on a
/// tunnel such as WireGuard has.
const LINKTYPE_RAW: u32 = 101;
/// Ethernet header length (no VLAN tags).
const ETH_HEADER_LEN: usize = 14;
/// Minimum IPv4 header length (no options).
const IP_HEADER_MIN_LEN: usize = 20;
/// UDP header length.
const UDP_HEADER_LEN: usize = 8;
/// IPv4 EtherType.
const ETHERTYPE_IPV4: u16 = 0x0800;
/// The version nibble of an IPv4 header.
const IPV4_VERSION: u8 = 4;
/// UDP IP protocol number.
const IP_PROTO_UDP: u8 = 17;

/// Pcap global header: magic(4) + version(4) + thiszone(4) + sigfigs(4) +
/// snaplen(4) + linktype(4).
const PCAP_HEADER_LEN: usize = 24;
/// Pcap record header: ts_sec(4) + ts_frac(4) + incl_len(4) + orig_len(4).
const RECORD_HEADER_LEN: usize = 16;
/// The most of a record the parser reads: an Ethernet header and the largest
/// IPv4 datagram.
const MAX_FRAME_LEN: usize = ETH_HEADER_LEN + u16::MAX as usize;

/// Open a file, decompressing it as it is read when it is gzipped.
fn open_maybe_gzip(path: &Path) -> io::Result<Box<dyn Read>> {
    let file = fs::File::open(path)?;
    Ok(if path.extension().is_some_and(|e| e == "gz") {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    })
}

/// Read a file, decompressing it when it is gzipped.
#[cfg(any(test, feature = "pcap-replay"))]
fn read_maybe_gzip(path: &Path) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    open_maybe_gzip(path)?.read_to_end(&mut data)?;
    Ok(data)
}

/// Parse a pcap or NND file (optionally gzipped) and return all UDP packets.
///
/// Auto-detects the file format: NND files start with `Time:`, pcap files
/// start with a 4-byte magic number. Both `.gz` and uncompressed files are
/// supported.
pub fn parse_file(path: &Path) -> io::Result<Vec<PcapPacket>> {
    parse_file_anchored(path).map(|(packets, _)| packets)
}

/// [`parse_file`], with the capture time of the first datagram, since the
/// Unix epoch, that every packet's timestamp counts from. An NND file has
/// no such anchor and gives zero.
pub fn parse_file_anchored(path: &Path) -> io::Result<(Vec<PcapPacket>, Duration)> {
    // A pcap is parsed as it is read. The capture of a busy radar runs to
    // hundreds of megabytes, and holding it whole next to the packets taken
    // from it would need twice that.
    let mut file = BufReader::new(open_maybe_gzip(path)?);
    let mut head = Vec::with_capacity(PCAP_HEADER_LEN);
    (&mut file)
        .take(PCAP_HEADER_LEN as u64)
        .read_to_end(&mut head)?;

    #[cfg(feature = "furuno")]
    if crate::nnd::is_nnd(&head) {
        file.read_to_end(&mut head)?;
        return Ok((crate::nnd::parse_bytes(&head, path)?, Duration::ZERO));
    }

    parse_anchored(head.as_slice().chain(file))
}

/// Parse pcap data from a byte slice.
#[cfg(test)]
pub(crate) fn parse_bytes(data: &[u8]) -> io::Result<Vec<PcapPacket>> {
    parse_anchored(data).map(|(packets, _)| packets)
}

/// Read the whole of `buf` from `input`, or say that the input ended first:
/// a capture cut short mid-record ends with what it held whole. Only a read
/// of nothing is the end; an error, such as a gzip stream that breaks off,
/// is passed on rather than taken for one.
fn read_whole(input: &mut impl Read, mut buf: &mut [u8]) -> io::Result<bool> {
    while !buf.is_empty() {
        match input.read(buf) {
            Ok(0) => return Ok(false),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn parse_anchored(mut input: impl Read) -> io::Result<(Vec<PcapPacket>, Duration)> {
    let mut header = [0u8; PCAP_HEADER_LEN];
    if !read_whole(&mut input, &mut header)? {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "pcap too short"));
    }

    let magic = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let (swap, nanoseconds) = match magic {
        PCAP_MAGIC_LE => (false, false),
        PCAP_MAGIC_BE => (true, false),
        PCAP_MAGIC_NS_LE => (false, true),
        PCAP_MAGIC_NS_BE => (true, true),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad pcap magic: 0x{:08x}", magic),
            ));
        }
    };

    let read_u32 = |bytes: &[u8], off: usize| -> u32 {
        let v = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        if swap { v.swap_bytes() } else { v }
    };

    let link_header_len = match read_u32(&header, 20) {
        LINKTYPE_ETHERNET => Some(ETH_HEADER_LEN),
        LINKTYPE_RAW => None,
        link_type => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported pcap link type {} (only Ethernet/1 and raw IP/101 are supported)",
                    link_type
                ),
            ));
        }
    };

    let divisor: u64 = if nanoseconds {
        1_000_000_000
    } else {
        1_000_000
    };
    let fragment_timeout = FRAGMENT_TIMEOUT_SECS * divisor;

    let mut packets = Vec::new();
    let mut fragments: HashMap<FragmentKey, FragmentSet> = HashMap::new();
    let mut first_ts: Option<(u32, u32)> = None;
    let mut record = [0u8; RECORD_HEADER_LEN];
    let mut pkt_data = Vec::new();

    while read_whole(&mut input, &mut record)? {
        let ts_sec = read_u32(&record, 0);
        let ts_frac = read_u32(&record, 4);
        let incl_len = read_u32(&record, 8) as usize;

        // Keep no more of a record than a frame can hold, so a corrupt length
        // cannot make the parser buffer the rest of the capture.
        let kept = incl_len.min(MAX_FRAME_LEN);
        pkt_data.clear();
        (&mut input).take(kept as u64).read_to_end(&mut pkt_data)?;
        let skipped = io::copy(
            &mut (&mut input).take((incl_len - kept) as u64),
            &mut io::sink(),
        )?;
        if pkt_data.len() < kept || skipped < (incl_len - kept) as u64 {
            break; // truncated
        }

        let ip = match link_header_len {
            Some(len) => ethernet_ipv4(&pkt_data, len),
            None => Some(&pkt_data[..]),
        };
        let Some(part) = ip.and_then(parse_ip_part) else {
            continue;
        };

        // A datagram that arrived whole is the common case. Fragments are held
        // until the last one lands: Navico spoke datagrams are ~17 kB and so
        // always fragmented, and dropping them makes the entire spoke stream
        // invisible to replay.
        let reassembled;
        let datagram: &[u8] = if part.offset == 0 && !part.more {
            part.payload
        } else {
            let key = (part.src, part.dst, part.id);
            let now = ts_sec as u64 * divisor + ts_frac as u64;
            let set = fragments
                .entry(key)
                .or_insert_with(|| FragmentSet::new(now));
            // The identification field wraps, so a set this old belongs to a
            // datagram that never completed rather than to this one. Start over
            // instead of filling its gap with these bytes.
            if now.saturating_sub(set.started) > fragment_timeout {
                *set = FragmentSet::new(now);
            }
            set.add(part.offset, part.payload, !part.more);
            match set.take_complete() {
                Some(datagram) => {
                    fragments.remove(&key);
                    reassembled = datagram;
                    &reassembled
                }
                // Still missing pieces; it is emitted when the gap is filled.
                None => continue,
            }
        };

        // Parse UDP (timestamp filled in below)
        if let Some(mut pkt) = parse_udp_datagram(part.src, part.dst, datagram, Duration::ZERO) {
            // Anchor timing to the first datagram, not the first pcap record
            let first = first_ts.get_or_insert((ts_sec, ts_frac));
            let abs_first = first.0 as u64 * divisor + first.1 as u64;
            let abs_now = ts_sec as u64 * divisor + ts_frac as u64;
            pkt.timestamp =
                Duration::from_nanos(abs_now.saturating_sub(abs_first) * (1_000_000_000 / divisor));
            packets.push(pkt);
        }
    }

    let start = first_ts
        .map(|(sec, frac)| {
            Duration::from_secs(sec.into())
                + Duration::from_nanos(frac as u64 * (1_000_000_000 / divisor))
        })
        .unwrap_or_default();
    Ok((packets, start))
}

/// One IPv4 datagram, or one fragment of one, as it came off the wire.
struct IpPart<'a> {
    src: Ipv4Addr,
    dst: Ipv4Addr,
    /// Identification field, which is what ties fragments of one datagram
    /// together.
    id: u16,
    /// Where this fragment's bytes sit in the datagram.
    offset: usize,
    /// The "more fragments" flag: false on the last fragment, and on a
    /// datagram that was never fragmented.
    more: bool,
    /// The IP payload — the UDP datagram, or a slice of it.
    payload: &'a [u8],
}

/// Fragments of one datagram, identified by source, destination and IP id.
type FragmentKey = (Ipv4Addr, Ipv4Addr, u16);

/// The pieces of one datagram, held until every byte of it has arrived.
struct FragmentSet {
    /// Fragments kept sorted by offset, so completeness is one walk.
    pieces: Vec<(usize, Vec<u8>)>,
    /// The datagram's length, known once the last fragment arrives.
    total: Option<usize>,
    /// Capture time of the first fragment, in the file's own timestamp units,
    /// against which the set is expired.
    started: u64,
}

impl FragmentSet {
    fn new(started: u64) -> Self {
        FragmentSet {
            pieces: Vec::new(),
            total: None,
            started,
        }
    }

    fn add(&mut self, offset: usize, payload: &[u8], last: bool) {
        if last {
            self.total = Some(offset + payload.len());
        }
        let at = self.pieces.partition_point(|(o, _)| *o < offset);
        self.pieces.insert(at, (offset, payload.to_vec()));
    }

    /// The reassembled datagram, once the fragments cover it end to end.
    ///
    /// A capture can hold the same fragment twice, or fragments that overlap,
    /// so each one contributes only the part that extends what is already
    /// covered rather than being appended blindly.
    fn take_complete(&self) -> Option<Vec<u8>> {
        let total = self.total?;
        let mut datagram = Vec::with_capacity(total);
        for (offset, bytes) in &self.pieces {
            if *offset > datagram.len() {
                return None; // a hole: fragments are still missing
            }
            let already_have = datagram.len() - offset;
            if let Some(rest) = bytes.get(already_have..) {
                datagram.extend_from_slice(rest);
            }
        }
        (datagram.len() == total).then_some(datagram)
    }
}

/// The IPv4 packet in an Ethernet frame, or `None` when it carries another
/// protocol.
fn ethernet_ipv4(frame: &[u8], header_len: usize) -> Option<&[u8]> {
    let ethertype = u16::from_be_bytes(frame.get(12..14)?.try_into().ok()?);
    (ethertype == ETHERTYPE_IPV4).then(|| frame.get(header_len..))?
}

/// Pull the UDP payload out of an IPv4 packet, keeping the fragmentation
/// fields so the caller can reassemble what arrived in pieces.
fn parse_ip_part(ip: &[u8]) -> Option<IpPart<'_>> {
    // A raw-IP capture may also hold IPv6
    if ip.len() < IP_HEADER_MIN_LEN || ip[0] >> 4 != IPV4_VERSION {
        return None;
    }

    // IPv4 header
    let ihl = ((ip[0] & 0x0f) as usize) * 4;
    if ihl < IP_HEADER_MIN_LEN || ip.len() < ihl {
        return None;
    }
    let protocol = ip[9];
    if protocol != IP_PROTO_UDP {
        return None;
    }
    // The frame may be padded to Ethernet's 60-byte minimum, so the datagram
    // ends where the IP header says it does, not where the frame does.
    let total_len = u16::from_be_bytes(ip[2..4].try_into().ok()?) as usize;
    if total_len < ihl || total_len > ip.len() {
        return None;
    }

    let id = u16::from_be_bytes(ip[4..6].try_into().ok()?);
    let frag = u16::from_be_bytes(ip[6..8].try_into().ok()?);

    Some(IpPart {
        src: Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]),
        dst: Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]),
        id,
        offset: (frag & IP_FRAG_OFFSET_MASK) as usize * IP_FRAG_OFFSET_UNIT,
        more: frag & IP_FLAG_MORE_FRAGMENTS != 0,
        payload: &ip[ihl..total_len],
    })
}

/// Parse a complete UDP datagram — header and payload — into a packet.
fn parse_udp_datagram(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    udp: &[u8],
    timestamp: Duration,
) -> Option<PcapPacket> {
    if udp.len() < UDP_HEADER_LEN {
        return None;
    }
    let src_port = u16::from_be_bytes(udp[0..2].try_into().ok()?);
    let dst_port = u16::from_be_bytes(udp[2..4].try_into().ok()?);
    let udp_len = u16::from_be_bytes(udp[4..6].try_into().ok()?) as usize;

    if udp_len < UDP_HEADER_LEN || udp_len > udp.len() {
        return None;
    }
    let payload = udp[UDP_HEADER_LEN..udp_len].to_vec();

    Some(PcapPacket {
        timestamp,
        src_addr: SocketAddrV4::new(src_ip, src_port),
        dst_addr: SocketAddrV4::new(dst_ip, dst_port),
        payload,
    })
}

/// Write packets back to a pcap file. Creates a valid pcap with
/// Ethernet + IPv4 + UDP headers wrapping each payload.
#[cfg(any(test, feature = "pcap-replay"))]
pub fn write_file(path: &Path, packets: &[PcapPacket]) -> io::Result<()> {
    write_bytes(path, &encode_packets(packets))
}

/// Write `packets` to `path` unless it already holds exactly these packets,
/// reporting whether it wrote.
///
/// The comparison is against what the file decompresses to, not against its
/// bytes. The same packets compress to different bytes under different gzip
/// implementations, and the fixtures in `testdata/` were written by several of
/// them over the years, so writing unconditionally rewrites files whose content
/// has not moved — leaving a diff of unreadable binary churn for a reviewer to
/// wade through.
#[cfg(any(test, feature = "pcap-replay"))]
pub fn write_file_if_changed(path: &Path, packets: &[PcapPacket]) -> io::Result<bool> {
    let data = encode_packets(packets);
    if read_maybe_gzip(path).is_ok_and(|existing| existing == data) {
        return Ok(false);
    }
    write_bytes(path, &data)?;
    Ok(true)
}

/// Write `data` to `path`, gzipping it when the path says so.
#[cfg(any(test, feature = "pcap-replay"))]
fn write_bytes(path: &Path, data: &[u8]) -> io::Result<()> {
    if path.extension().is_some_and(|e| e == "gz") {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;
        let file = fs::File::create(path)?;
        let mut encoder = GzEncoder::new(file, Compression::default());
        encoder.write_all(data)?;
        encoder.finish()?;
        Ok(())
    } else {
        fs::write(path, data)
    }
}

/// Encode packets as pcap bytes, before any compression.
#[cfg(any(test, feature = "pcap-replay"))]
fn encode_packets(packets: &[PcapPacket]) -> Vec<u8> {
    let mut data = Vec::new();

    // Global header (24 bytes): magic, version 2.4, timezone 0, sigfigs 0, snaplen 65535, linktype 1 (Ethernet)
    data.extend_from_slice(&PCAP_MAGIC_LE.to_le_bytes());
    data.extend_from_slice(&2u16.to_le_bytes()); // version major
    data.extend_from_slice(&4u16.to_le_bytes()); // version minor
    data.extend_from_slice(&0i32.to_le_bytes()); // thiszone
    data.extend_from_slice(&0u32.to_le_bytes()); // sigfigs
    data.extend_from_slice(&65535u32.to_le_bytes()); // snaplen
    data.extend_from_slice(&1u32.to_le_bytes()); // linktype (Ethernet)

    for pkt in packets {
        debug_assert!(
            pkt.payload.len() <= u16::MAX as usize - IP_HEADER_MIN_LEN - UDP_HEADER_LEN,
            "payload too large for UDP/IPv4: {} bytes",
            pkt.payload.len()
        );
        let udp_len = (UDP_HEADER_LEN + pkt.payload.len()) as u16;
        let ip_total_len = (IP_HEADER_MIN_LEN + UDP_HEADER_LEN + pkt.payload.len()) as u16;
        let frame_len = ETH_HEADER_LEN + IP_HEADER_MIN_LEN + UDP_HEADER_LEN + pkt.payload.len();

        // Timestamp
        let ts_sec = pkt.timestamp.as_secs() as u32;
        let ts_usec = pkt.timestamp.subsec_micros();

        // Record header (16 bytes)
        data.extend_from_slice(&ts_sec.to_le_bytes());
        data.extend_from_slice(&ts_usec.to_le_bytes());
        data.extend_from_slice(&(frame_len as u32).to_le_bytes()); // incl_len
        data.extend_from_slice(&(frame_len as u32).to_le_bytes()); // orig_len

        // Ethernet header (14 bytes): dst MAC, src MAC, EtherType
        data.extend_from_slice(&[0x00; 6]); // dst MAC
        data.extend_from_slice(&[0x00; 6]); // src MAC
        data.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());

        // IPv4 header (20 bytes)
        data.push(0x45); // version + IHL
        data.push(0x00); // DSCP/ECN
        data.extend_from_slice(&ip_total_len.to_be_bytes());
        data.extend_from_slice(&[0x00; 2]); // identification
        data.extend_from_slice(&[0x00; 2]); // flags + fragment offset
        data.push(64); // TTL
        data.push(IP_PROTO_UDP);
        data.extend_from_slice(&[0x00; 2]); // checksum (0 = skip)
        data.extend_from_slice(&pkt.src_addr.ip().octets());
        data.extend_from_slice(&pkt.dst_addr.ip().octets());

        // UDP header (8 bytes)
        data.extend_from_slice(&pkt.src_addr.port().to_be_bytes());
        data.extend_from_slice(&pkt.dst_addr.port().to_be_bytes());
        data.extend_from_slice(&udp_len.to_be_bytes());
        data.extend_from_slice(&[0x00; 2]); // checksum (0 = skip)

        // Payload
        data.extend_from_slice(&pkt.payload);
    }

    data
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of this test's own. Cleared on entry, so a run that panics
    /// half way cannot leave a file behind that decides the next run's result,
    /// and two runs at once cannot collide.
    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mayara-pcap-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn sample_packets() -> Vec<PcapPacket> {
        vec![
            PcapPacket {
                timestamp: Duration::from_millis(0),
                src_addr: SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 1234),
                dst_addr: SocketAddrV4::new(Ipv4Addr::new(239, 0, 0, 1), 5678),
                payload: vec![0x01, 0x02, 0x03],
            },
            PcapPacket {
                timestamp: Duration::from_millis(100),
                src_addr: SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 4321),
                dst_addr: SocketAddrV4::new(Ipv4Addr::new(239, 0, 0, 2), 8765),
                payload: vec![0xAA, 0xBB],
            },
        ]
    }

    /// Replay places a capture in time by the absolute moment its first
    /// datagram was captured; the packets themselves count from zero.
    #[test]
    fn a_capture_is_anchored_at_its_first_datagram() {
        let start = Duration::from_millis(1_700_000_000_250);
        let mut packets = sample_packets();
        for p in &mut packets {
            p.timestamp += start;
        }

        let (parsed, anchor) = parse_anchored(encode_packets(&packets).as_slice()).expect("parse");

        assert_eq!(anchor, start);
        let offsets: Vec<_> = parsed.iter().map(|p| p.timestamp).collect();
        assert_eq!(offsets, [Duration::ZERO, Duration::from_millis(100)]);
    }

    #[test]
    fn an_empty_capture_has_no_anchor() {
        let (parsed, anchor) = parse_anchored(encode_packets(&[]).as_slice()).expect("parse");

        assert!(parsed.is_empty());
        assert_eq!(anchor, Duration::ZERO);
    }

    /// The bug this guards: a fixture holding exactly these packets, but
    /// compressed by a different gzip than the one we write with, must be left
    /// alone. Comparing file bytes would rewrite it and fill the diff with
    /// binary churn that says nothing.
    #[test]
    fn a_fixture_compressed_differently_is_left_alone() {
        let packets = sample_packets();
        let dir = scratch_dir("recompressed");
        let fixture = dir.join("fixture.pcap.gz");

        // The same content, written by a gzip that stamps its header
        // differently from ours — standing in for whichever gzip wrote the
        // committed fixtures.
        {
            use flate2::Compression;
            use flate2::GzBuilder;
            use std::io::Write;
            let file = fs::File::create(&fixture).expect("create");
            let mut encoder = GzBuilder::new()
                .mtime(0x5EA5_0000)
                .write(file, Compression::best());
            encoder.write_all(&encode_packets(&packets)).expect("write");
            encoder.finish().expect("finish");
        }
        let before = fs::read(&fixture).expect("read");

        // Both files are gzip, so this compares one gzip encoding against the
        // other. Without it the test would pass even if the two agreed byte for
        // byte, which is the one case in which it proves nothing.
        let ours = dir.join("ours.pcap.gz");
        write_file(&ours, &packets).expect("write");
        assert_ne!(
            before,
            fs::read(&ours).expect("read"),
            "the two gzips must differ, or this test proves nothing"
        );

        assert!(
            !write_file_if_changed(&fixture, &packets).expect("compare"),
            "identical packets must not be rewritten"
        );
        assert_eq!(
            fs::read(&fixture).expect("read"),
            before,
            "file was touched"
        );
        fs::remove_dir_all(&dir).expect("clean up");
    }

    /// The other half: content that really did move is written.
    #[test]
    fn a_fixture_whose_packets_changed_is_rewritten() {
        let mut packets = sample_packets();
        let dir = scratch_dir("moved");
        let fixture = dir.join("fixture.pcap.gz");
        assert!(
            write_file_if_changed(&fixture, &packets).expect("write"),
            "a fixture that does not exist yet is written"
        );
        assert!(
            !write_file_if_changed(&fixture, &packets).expect("compare"),
            "writing it again changes nothing"
        );

        packets[1].payload = vec![0xAA, 0xBB, 0xCC];
        assert!(
            write_file_if_changed(&fixture, &packets).expect("write"),
            "a changed payload is written"
        );
        let parsed = parse_file(&fixture).expect("parse");
        assert_eq!(parsed[1].payload, vec![0xAA, 0xBB, 0xCC]);
        fs::remove_dir_all(&dir).expect("clean up");
    }

    /// A UDP datagram: header plus payload, as it sits inside IP.
    fn udp_datagram(src_port: u16, dst_port: u16, payload: &[u8]) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&src_port.to_be_bytes());
        d.extend_from_slice(&dst_port.to_be_bytes());
        d.extend_from_slice(&((UDP_HEADER_LEN + payload.len()) as u16).to_be_bytes());
        d.extend_from_slice(&[0x00; 2]); // checksum
        d.extend_from_slice(payload);
        d
    }

    /// One Ethernet frame carrying an IPv4 fragment. `offset` is in bytes and
    /// `more` is the MF flag, so a whole datagram is `(0, false)`.
    fn frame(id: u16, offset: usize, more: bool, part: &[u8]) -> Vec<u8> {
        let mut f = vec![0x00; 12];
        f.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        f.push(0x45);
        f.push(0x00);
        f.extend_from_slice(&((IP_HEADER_MIN_LEN + part.len()) as u16).to_be_bytes());
        f.extend_from_slice(&id.to_be_bytes());
        let flags =
            (if more { IP_FLAG_MORE_FRAGMENTS } else { 0 }) | (offset / IP_FRAG_OFFSET_UNIT) as u16;
        f.extend_from_slice(&flags.to_be_bytes());
        f.push(64);
        f.push(IP_PROTO_UDP);
        f.extend_from_slice(&[0x00; 2]); // checksum
        f.extend_from_slice(&[10, 0, 0, 1]);
        f.extend_from_slice(&[239, 0, 0, 1]);
        f.extend_from_slice(part);
        f
    }

    /// A pcap file holding the given frames, one record each.
    fn pcap_of(frames: &[Vec<u8>]) -> Vec<u8> {
        pcap_with_link(LINKTYPE_ETHERNET, frames)
    }

    fn pcap_with_link(link_type: u32, frames: &[Vec<u8>]) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&PCAP_MAGIC_LE.to_le_bytes());
        d.extend_from_slice(&2u16.to_le_bytes());
        d.extend_from_slice(&4u16.to_le_bytes());
        d.extend_from_slice(&0i32.to_le_bytes());
        d.extend_from_slice(&0u32.to_le_bytes());
        d.extend_from_slice(&65535u32.to_le_bytes());
        d.extend_from_slice(&link_type.to_le_bytes());
        for (i, f) in frames.iter().enumerate() {
            d.extend_from_slice(&(i as u32).to_le_bytes()); // ts_sec, one per second
            d.extend_from_slice(&0u32.to_le_bytes()); // ts_usec
            d.extend_from_slice(&(f.len() as u32).to_le_bytes());
            d.extend_from_slice(&(f.len() as u32).to_le_bytes());
            d.extend_from_slice(f);
        }
        d
    }

    /// A Navico spoke datagram is ~17 kB and so always arrives in fragments.
    /// Dropping them leaves replay with beacons and reports only, which is why
    /// no test could see a decoded echo.
    #[test]
    fn a_fragmented_datagram_is_reassembled() {
        let payload: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        let datagram = udp_datagram(6680, 6678, &payload);
        let (first, rest) = datagram.split_at(1480);

        let packets = parse_bytes(&pcap_of(&[
            frame(0x1234, 0, true, first),
            frame(0x1234, 1480, false, rest),
        ]))
        .expect("parse");

        assert_eq!(packets.len(), 1, "the fragments are one datagram");
        assert_eq!(packets[0].dst_addr.port(), 6678);
        assert_eq!(packets[0].payload, payload);
    }

    /// Fragments are not guaranteed to be captured in order.
    #[test]
    fn fragments_arriving_out_of_order_are_reassembled() {
        let payload: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        let datagram = udp_datagram(6680, 6678, &payload);
        let (first, rest) = datagram.split_at(1480);

        let packets = parse_bytes(&pcap_of(&[
            frame(0x1234, 1480, false, rest),
            frame(0x1234, 0, true, first),
        ]))
        .expect("parse");

        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].payload, payload);
    }

    /// Two streams talking at once interleave their fragments; the IP id keeps
    /// them apart.
    #[test]
    fn interleaved_datagrams_are_kept_apart() {
        let a: Vec<u8> = vec![0xAA; 2000];
        let b: Vec<u8> = vec![0xBB; 2000];
        let da = udp_datagram(1, 1000, &a);
        let db = udp_datagram(2, 2000, &b);

        let packets = parse_bytes(&pcap_of(&[
            frame(0x0001, 0, true, &da[..1480]),
            frame(0x0002, 0, true, &db[..1480]),
            frame(0x0001, 1480, false, &da[1480..]),
            frame(0x0002, 1480, false, &db[1480..]),
        ]))
        .expect("parse");

        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].dst_addr.port(), 1000);
        assert_eq!(packets[0].payload, a);
        assert_eq!(packets[1].dst_addr.port(), 2000);
        assert_eq!(packets[1].payload, b);
    }

    /// A capture that starts mid-datagram, or drops a fragment, must not
    /// produce a truncated packet that looks like a real one.
    #[test]
    fn an_incomplete_datagram_is_dropped() {
        let payload: Vec<u8> = vec![0x5A; 3000];
        let datagram = udp_datagram(6680, 6678, &payload);

        let only_first =
            parse_bytes(&pcap_of(&[frame(0x1234, 0, true, &datagram[..1480])])).expect("parse");
        assert!(only_first.is_empty(), "no last fragment, so no datagram");

        // First and last present, middle missing: the end is known but there
        // is a hole before it.
        let with_hole = parse_bytes(&pcap_of(&[
            frame(0x1234, 0, true, &datagram[..1480]),
            frame(0x1234, 2960, false, &datagram[2960..]),
        ]))
        .expect("parse");
        assert!(with_hole.is_empty(), "a hole means no datagram");
    }

    /// A capture that stops mid-record, as one does when it is stopped or
    /// the disk fills, still gives every record before the cut. A record
    /// whose length runs past the end of the file is not read as a packet,
    /// and is not allocated at that length either.
    #[test]
    fn a_capture_cut_short_keeps_its_whole_records() {
        let datagram = udp_datagram(10024, 10024, &[0x5A; 100]);

        let mut cut = pcap_of(&[frame(1, 0, false, &datagram), frame(2, 0, false, &datagram)]);
        cut.truncate(cut.len() - 10);
        assert_eq!(parse_bytes(&cut).expect("parse").len(), 1);

        let mut corrupt = pcap_of(&[frame(1, 0, false, &datagram)]);
        corrupt.extend_from_slice(&[0x00; 8]); // ts_sec, ts_usec
        corrupt.extend_from_slice(&u32::MAX.to_le_bytes()); // incl_len
        corrupt.extend_from_slice(&u32::MAX.to_le_bytes()); // orig_len
        corrupt.extend_from_slice(&[0x00; 64]);
        assert_eq!(parse_bytes(&corrupt).expect("parse").len(), 1);
    }

    /// A record longer than any frame, as a corrupt length makes one, is
    /// passed over without being held, and the record after it is read.
    #[test]
    fn a_record_longer_than_a_frame_is_passed_over() {
        let datagram = udp_datagram(10024, 10024, &[0x5A; 100]);
        let mut data = pcap_of(&[]);
        let junk = vec![0xEE; MAX_FRAME_LEN + 1000];
        data.extend_from_slice(&[0x00; 8]); // ts_sec, ts_usec
        data.extend_from_slice(&(junk.len() as u32).to_le_bytes()); // incl_len
        data.extend_from_slice(&(junk.len() as u32).to_le_bytes()); // orig_len
        data.extend_from_slice(&junk);
        data.extend_from_slice(&pcap_of(&[frame(1, 0, false, &datagram)])[PCAP_HEADER_LEN..]);

        let packets = parse_bytes(&data).expect("parse");
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].payload, vec![0x5A; 100]);
    }

    /// A gzipped capture whose stream breaks off is an error, not a capture
    /// that happened to end there: replaying part of it as if it were the
    /// whole would pass for a good run.
    #[test]
    fn a_broken_gzip_capture_is_an_error() {
        let datagram = udp_datagram(10024, 10024, &[0x5A; 100]);
        let frames: Vec<Vec<u8>> = (0..50).map(|i| frame(i, 0, false, &datagram)).collect();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, &pcap_of(&frames)).unwrap();
        let mut gz = gz.finish().unwrap();
        gz.truncate(gz.len() / 2);

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("broken.pcap.gz");
        fs::write(&path, gz).expect("write");
        assert!(parse_file(&path).is_err());
    }

    /// An NND file is told from a pcap by its first bytes and then read
    /// whole. Its `Time:` line runs past those first bytes, and the record
    /// after it keeps both its timestamp and its payload.
    #[cfg(feature = "furuno")]
    #[test]
    fn an_nnd_file_is_read_whole_after_its_first_bytes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("capture.nnd");
        fs::write(
            &path,
            b"Time: 42 2019/8/29 12:36:15\n16    LAN3:\x02\x00\x00\x00\x05\x06\x07",
        )
        .expect("write");

        let (packets, anchor) = parse_file_anchored(&path).expect("parse");
        assert_eq!(anchor, Duration::ZERO);
        let record = packets.last().expect("the record");
        assert_eq!(record.timestamp, Duration::from_millis(42));
        assert_eq!(record.payload, [0x02, 0x00, 0x00, 0x00, 0x05, 0x06, 0x07]);
    }

    /// A capture can hold the same fragment twice; the second copy must not be
    /// appended a second time.
    #[test]
    fn a_duplicated_fragment_is_not_appended_twice() {
        let payload: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        let datagram = udp_datagram(6680, 6678, &payload);
        let (first, rest) = datagram.split_at(1480);

        let packets = parse_bytes(&pcap_of(&[
            frame(0x1234, 0, true, first),
            frame(0x1234, 0, true, first),
            frame(0x1234, 1480, false, rest),
        ]))
        .expect("parse");

        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].payload, payload);
    }

    /// Fragments can overlap: a retransmitted one may start before the last
    /// byte already covered. Only the part that extends the datagram counts.
    #[test]
    fn an_overlapping_fragment_contributes_only_its_new_bytes() {
        let payload: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        let datagram = udp_datagram(6680, 6678, &payload);

        // The second fragment starts 480 bytes before the first one ended.
        let packets = parse_bytes(&pcap_of(&[
            frame(0x1234, 0, true, &datagram[..1480]),
            frame(0x1234, 1000, false, &datagram[1000..]),
        ]))
        .expect("parse");

        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].payload, payload);
    }

    /// The identification field is 16 bits, so a busy capture reuses one. A
    /// datagram whose middle fragment was lost knows its total length and sits
    /// waiting with a hole in it. A later datagram that reuses the same
    /// identification must not have its bytes dropped into that hole: the two
    /// would be spliced into a packet that never crossed the wire.
    #[test]
    fn a_stale_fragment_set_is_not_completed_by_a_later_datagram() {
        let orphan = udp_datagram(6680, 6678, &vec![0xAA; 3000]);
        let later = udp_datagram(6680, 6678, &vec![0xBB; 3000]);
        assert_eq!(orphan.len(), 3008);

        // The orphan loses only its middle fragment, so its total length is
        // known and the set waits with a hole at 1480..2960.
        let mut frames = vec![
            frame(0x1234, 0, true, &orphan[..1480]),
            frame(0x1234, 2960, false, &orphan[2960..]),
        ];
        // pcap_of stamps one second per record, so what follows lands well
        // beyond FRAGMENT_TIMEOUT_SECS.
        for _ in 0..FRAGMENT_TIMEOUT_SECS + 1 {
            frames.push(frame(0x9999, 0, false, &udp_datagram(1, 2, &[0x00])));
        }
        // A later datagram reusing identification 0x1234, its middle fragment
        // exactly filling the orphan's hole.
        frames.push(frame(0x1234, 1480, true, &later[1480..2960]));

        let packets = parse_bytes(&pcap_of(&frames)).expect("parse");
        let on_radar_port: Vec<_> = packets
            .iter()
            .filter(|p| p.dst_addr.port() == 6678)
            .collect();

        assert!(
            on_radar_port.is_empty(),
            "neither datagram is complete, yet {} packet(s) were emitted: {:?}",
            on_radar_port.len(),
            on_radar_port
                .iter()
                .map(|p| (p.payload[0], p.payload[p.payload.len() - 1]))
                .collect::<Vec<_>>()
        );
    }

    /// A frame padded to Ethernet's 60-byte minimum must not have its padding
    /// read as payload.
    #[test]
    fn ethernet_padding_is_not_payload() {
        let datagram = udp_datagram(6680, 6678, &[0x01, 0x02, 0x03]);
        let mut padded = frame(0x1234, 0, false, &datagram);
        padded.resize(60, 0x00);

        let packets = parse_bytes(&pcap_of(&[padded])).expect("parse");
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].payload, vec![0x01, 0x02, 0x03]);
    }

    #[test]
    fn roundtrip_write_parse() {
        let packets = vec![
            PcapPacket {
                timestamp: Duration::from_millis(0),
                src_addr: SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 1234),
                dst_addr: SocketAddrV4::new(Ipv4Addr::new(239, 0, 0, 1), 5678),
                payload: vec![0x01, 0x02, 0x03],
            },
            PcapPacket {
                timestamp: Duration::from_millis(100),
                src_addr: SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 4321),
                dst_addr: SocketAddrV4::new(Ipv4Addr::new(239, 0, 0, 2), 8765),
                payload: vec![0xAA, 0xBB],
            },
        ];

        let tmp = std::env::temp_dir().join("test_roundtrip.pcap");
        write_file(&tmp, &packets).expect("write");
        let parsed = parse_file(&tmp).expect("parse");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].payload, vec![0x01, 0x02, 0x03]);
        assert_eq!(parsed[1].payload, vec![0xAA, 0xBB]);
        assert_eq!(parsed[0].src_addr.port(), 1234);
        assert_eq!(parsed[1].dst_addr.port(), 8765);
        std::fs::remove_file(&tmp).ok();
    }

    /// A capture on a tunnel such as WireGuard has no Ethernet header (#949).
    #[test]
    fn a_raw_ip_capture_replays_like_an_ethernet_one() {
        let datagram = udp_datagram(6680, 6678, b"spoke");
        let ethernet = frame(1, 0, false, &datagram);
        let raw = ethernet[ETH_HEADER_LEN..].to_vec();

        let from_raw = parse_bytes(&pcap_with_link(LINKTYPE_RAW, &[raw])).unwrap();
        let from_ethernet = parse_bytes(&pcap_of(&[ethernet])).unwrap();
        assert_eq!(from_raw.len(), 1);
        assert_eq!(from_raw[0].payload, b"spoke");
        assert_eq!(from_raw[0].dst_addr, from_ethernet[0].dst_addr);
        assert_eq!(from_raw[0].src_addr, from_ethernet[0].src_addr);
    }

    #[test]
    fn an_ipv6_packet_in_a_raw_ip_capture_is_passed_over() {
        let mut ipv6 = vec![0x60];
        ipv6.extend_from_slice(&[0x00; 47]);
        assert!(
            parse_bytes(&pcap_with_link(LINKTYPE_RAW, &[ipv6]))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_unknown_link_type_is_refused() {
        let err = parse_bytes(&pcap_with_link(113, &[])).unwrap_err();
        assert!(err.to_string().contains("link type 113"));
    }
}
