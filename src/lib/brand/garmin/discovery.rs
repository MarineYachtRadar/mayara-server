//! Garmin CDM "V2 heartbeat" discovery (`0x038e`).
//!
//! Every Garmin marine device — including the radar — broadcasts a
//! 34-byte CDM heartbeat to multicast `239.254.2.2:50050` every 5
//! seconds. The body identifies the device by `product_id` and lists
//! the services it offers. We use it for two things:
//!
//! 1. **Identification.** The radar's `product_id` maps to a known
//!    model name (e.g. `0x06d0` → "GMR xHD"), which becomes the
//!    radar's display name in the API.
//! 2. **Stable serial.** The 16-bit product_id is the only stable
//!    identifier the protocol exposes; we hand it to `RadarInfo` so
//!    multi-radar setups have distinct keys.
//!
//! See `research/garmin/discovery-handshake.md` for the wire format
//! Garmin calls this the "V2 heartbeat" internally.
//!
//! Older devices — the original GMR HD and the GPSMAP 4000 series it
//! connects to — send a V1 heartbeat instead: the same layout up to the
//! end of the service array, with `version_marker` 1 and nothing after
//! the services, so no `unique_id`. The radar firmware keys a V1 source
//! by its address for that reason.
//!
//! ## Wire format
//!
//! ```text
//! Offset  Size  Field                Sample
//! +00     1     version_marker       0x02 (V2)
//! +01     1     padding              0x00
//! +02     2     product_id (LE)      0x06d0 (1744 = GMR xHD)
//! +04     1     simulator_mode       0x00
//! +05     1     product_subtype      0x05
//! +06     1     syc_group_id         0x02
//! +07     1     constant             0x01
//! +08     1     service_count        0x01
//! +09     3     padding              0x00 0x00 0x00
//! +0c     4*N   service_id_array     one u32 per published service
//!         4     unique_id            per-device, stable across power cycles
//!         var   serialized tail      uptime/sequence counter
//! ```

#![allow(dead_code)]

use deku::{DekuRead, DekuWrite};

use super::protocol::GmnHeader;
use crate::util::decode_head;

/// The fixed 12-byte prefix of a heartbeat body, i.e. what is left once the
/// 8-byte GMN header has been stripped. This says what kind of device is
/// talking; which one it is comes from the identifier past the service array,
/// in [`CdmHeartbeatWithId`].
#[derive(DekuRead, Debug)]
#[deku(
    ctx = "endian: deku::ctx::Endian",
    endian = "endian",
    ctx_default = "deku::ctx::Endian::Little"
)]
struct CdmHeartbeatPrefix {
    version: u8,         // +00
    _padding: u8,        // +01
    product_id: u16,     // +02
    simulator_mode: u8,  // +04
    product_subtype: u8, // +05
    syc_group_id: u8,    // +06
    _constant: u8,       // +07
    service_count: u8,   // +08
    _padding_2: [u8; 3], // +09..0c
}

/// The prefix and the services the device publishes: the least of a
/// heartbeat that is acted on. A body cut off inside the service array is
/// garbled, not merely short.
#[derive(DekuRead, Debug)]
#[deku(
    ctx = "endian: deku::ctx::Endian",
    endian = "endian",
    ctx_default = "deku::ctx::Endian::Little"
)]
struct CdmHeartbeatServices {
    prefix: CdmHeartbeatPrefix,
    #[deku(count = "prefix.service_count")]
    _service_ids: Vec<u32>,
}

/// The services and the identifier that follows them. A device publishing
/// fewer services carries its identifier closer to the front, so the offset
/// is not fixed.
#[derive(DekuRead, Debug)]
#[deku(endian = "little")]
struct CdmHeartbeatWithId {
    _services: CdmHeartbeatServices,
    unique_id: u32,
}

/// `version_marker` of a heartbeat that carries no `unique_id`.
pub(crate) const CDM_VERSION_V1: u8 = 1;

/// `version_marker` of a heartbeat with a `unique_id` past its services.
pub(crate) const CDM_VERSION_V2: u8 = 2;

/// Decoded fields from a `0x038e` CDM heartbeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CdmHeartbeat {
    /// `version_marker` byte: [`CDM_VERSION_V1`] or [`CDM_VERSION_V2`].
    pub version: u8,
    /// 16-bit product identifier. Maps to a model via [`product_name`].
    pub product_id: u16,
    /// `simulator_mode` byte (0 = real radar, non-zero = various
    /// simulator/replay modes).
    pub simulator_mode: u8,
    /// `product_subtype` byte (e.g. 5 for the captured GMR xHD).
    pub product_subtype: u8,
    /// SYC group ID: the class of device, `2` for a radar (hard-coded in
    /// its firmware) and `6` for an MFD (gmcfg `"syc.group_id"`, default 6).
    pub syc_group_id: u8,
    /// Per-device identifier, the word following the service id array.
    /// Stable across power cycles and independent of the address, so it
    /// is what distinguishes one Garmin radar from another. `None` for a
    /// V1 heartbeat, which has none, or if the body is truncated before it.
    pub unique_id: Option<u32>,
}

/// Parse the body of a `0x038e` heartbeat. `payload` must be the slice
/// **after** the 8-byte GMN header. Returns `None` if the body ends before
/// the end of its service array or has the wrong version marker.
pub(crate) fn parse(payload: &[u8]) -> Option<CdmHeartbeat> {
    let CdmHeartbeatServices { prefix, .. } = decode_head(payload).ok()?;

    // Only the two known versions are accepted, so a stray packet with the
    // same multicast address but a different format doesn't poison our
    // state.
    let unique_id = match prefix.version {
        CDM_VERSION_V1 => None,
        // A body that stops right after its services still says who the
        // device is, so the identifier is read separately and may be missing.
        CDM_VERSION_V2 => decode_head::<CdmHeartbeatWithId>(payload)
            .ok()
            .map(|body| body.unique_id),
        _ => return None,
    };

    Some(CdmHeartbeat {
        version: prefix.version,
        product_id: prefix.product_id,
        unique_id,
        simulator_mode: prefix.simulator_mode,
        product_subtype: prefix.product_subtype,
        syc_group_id: prefix.syc_group_id,
    })
}

/// Minimum body length for a `0x0392` to contain the device name.
const MIN_PRODUCT_DATA_LEN: usize = 0x18;

/// `0x0392` — CDM product data. Every device multicasts it unasked on
/// `239.254.2.2:50050` while booting, and answers a request for it on the
/// unicast CDM port 50051.
pub(crate) const MSG_CDM_PRODUCT_DATA: u32 = 0x0392;

/// `0x0391` — CDM product data request. Sent unicast from and to the CDM
/// control port 50051; the device answers there with a `0x0392`. A request
/// to the heartbeat port 50050 goes unanswered.
pub(crate) const MSG_CDM_PRODUCT_DATA_REQUEST: u32 = 0x0391;

/// Decoded fields from a `0x0392` product data message.
#[derive(Debug, Clone)]
pub(crate) struct CdmProductData {
    /// Factory model name (e.g. "Fantom Dome 18x").
    pub device_name: String,
}

/// Parse the body of a `0x0392` product data message. `payload` is the
/// slice after the 8-byte GMN header.
pub(crate) fn parse_product_data(payload: &[u8]) -> Option<CdmProductData> {
    let body: CdmProductDataBody = decode_head(payload).ok()?;

    Some(CdmProductData {
        device_name: crate::util::c_string(&body.device_name)?.to_string(),
    })
}

/// The start of a `0x0392` body, as a Fantom 18x and a GPSMAP 723xsv send
/// it. What follows the name is not known.
#[derive(DekuRead, Debug)]
#[deku(endian = "little")]
struct CdmProductDataBody {
    _u00: [u8; 6],         // 0x00..0x06: version 2, then unknown
    _product_id: u16,      // 0x06, as in the heartbeat
    device_name: [u8; 16], // 0x08..0x18, NUL-padded
}

/// Build a minimal `0x0391` request packet (just the 8-byte GMN header,
/// no payload).
pub(crate) fn build_product_data_request() -> [u8; 8] {
    let request = GmnHeader {
        packet_type: MSG_CDM_PRODUCT_DATA_REQUEST,
        payload_len: 0,
    };

    let mut buf = [0u8; 8];
    buf.copy_from_slice(&crate::util::encode(&request));
    buf
}

/// `0x0393` — Set device alias. The MFD sends this to rename a device
/// on the Garmin Marine Network. Payload: 30-byte alias string, NUL-padded.
/// Sent to the device's IP on the CDM control port (50051).
pub(crate) const MSG_CDM_SET_ALIAS: u32 = 0x0393;

/// CDM control port used for alias-set and other CDM write operations.
pub(crate) const CDM_CONTROL_PORT: u16 = 50051;

/// Build a `0x0393` set-alias packet. `alias` is truncated to 30 bytes
/// and NUL-padded.
pub(crate) fn build_set_alias(alias: &str) -> Vec<u8> {
    let alias_bytes = alias.as_bytes();
    let copy_len = alias_bytes.len().min(30);

    let mut padded = [0u8; SET_ALIAS_PAYLOAD_LEN];
    padded[..copy_len].copy_from_slice(&alias_bytes[..copy_len]);

    crate::util::encode(&SetAliasPacket {
        packet_type: MSG_CDM_SET_ALIAS,
        payload_len: SET_ALIAS_PAYLOAD_LEN as u32,
        alias: padded,
    })
}

/// 30 characters of alias, then two bytes the MFD sends as well.
const SET_ALIAS_PAYLOAD_LEN: usize = 32;

/// A `0x0393`, whose alias is NUL-padded to its full width.
#[derive(DekuWrite, Debug, PartialEq)]
#[deku(endian = "little")]
struct SetAliasPacket {
    packet_type: u32,
    payload_len: u32,
    alias: [u8; SET_ALIAS_PAYLOAD_LEN],
}

/// Map a Garmin marine `product_id` to a human-readable model name.
/// Sourced from `research/garmin/radar-detection.md`. Returns `None`
/// for unknown IDs (the caller should
/// fall back to a generic "Garmin xHD" / "Garmin HD" label).
pub(crate) fn product_name(product_id: u16) -> Option<&'static str> {
    Some(match product_id {
        0x010f => "GMR 18",
        0x0195 => "GMR 24 HD",
        0x01fd => "GMR 18 HD",
        0x021d => "GMR (legacy)",
        0x0263 => "GMR 18 HD",
        0x06d0 => "GMR xHD",
        _ => return None,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    // The parser no longer needs the offset constants — the layout is the
    // struct — but a test that corrupts one field still names where it is.
    use crate::brand::garmin::protocol::{CDM_OFFSET_VERSION_MARKER, GMN_HEADER_LEN};

    /// `0x0392` body a Fantom 18x multicast while booting.
    pub(in crate::brand::garmin) const FANTOM_18X_PRODUCT_DATA: [u8; 116] = [
        0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x2c, 0x0f, 0x46, 0x61, 0x6e, 0x74, 0x6f, 0x6d, 0x20,
        0x44, 0x6f, 0x6d, 0x65, 0x20, 0x31, 0x38, 0x78, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46, 0x61, 0x6e, 0x74, 0x6f, 0x6d,
        0x20, 0x44, 0x6f, 0x6d, 0x65, 0x20, 0x31, 0x38, 0x78, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x80, 0xee, 0x36, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x3b,
        0x02, 0x00, 0x00, 0x53, 0x79, 0x73, 0x74, 0x65, 0x6d, 0x20, 0x43, 0x6f, 0x64, 0x65, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc9, 0xd4, 0x0f,
    ];

    /// `0x0392` body a GPSMAP 723xsv chartplotter multicast while booting.
    /// Its name is followed by padding and then other data.
    const GPSMAP_723XSV_PRODUCT_DATA: [u8; 116] = [
        0x02, 0x00, 0x00, 0x00, 0x01, 0x25, 0xfd, 0x0d, 0x47, 0x50, 0x53, 0x4d, 0x41, 0x50, 0x20,
        0x37, 0x32, 0x33, 0x78, 0x73, 0x76, 0x00, 0x00, 0x00, 0x00, 0xc2, 0xdc, 0x0d, 0x4e, 0x30,
        0x31, 0x38, 0x33, 0x5f, 0x53, 0x4e, 0x54, 0x43, 0x5f, 0x47, 0x50, 0x53, 0x4d, 0x41, 0x50,
        0x20, 0x37, 0x32, 0x33, 0x78, 0x73, 0x76, 0x00, 0xa7, 0x86, 0xbe, 0x1c, 0xa9, 0x86, 0xbe,
        0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xe8, 0x00, 0x86, 0xbe, 0x0e, 0xa7, 0x6d,
        0x10, 0x00, 0x00, 0x53, 0x79, 0x73, 0x74, 0x65, 0x6d, 0x20, 0x43, 0x6f, 0x64, 0x65, 0x00,
        0x00, 0x00, 0x69, 0x73, 0x6f, 0x2d, 0x6e, 0x61, 0x6d, 0x65, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xd6, 0x11, 0x0c,
    ];

    #[test]
    fn product_data_reads_the_radar_name() {
        let data = parse_product_data(&FANTOM_18X_PRODUCT_DATA).unwrap();
        assert_eq!(data.device_name, "Fantom Dome 18x");
    }

    #[test]
    fn product_data_reads_the_chartplotter_name() {
        let data = parse_product_data(&GPSMAP_723XSV_PRODUCT_DATA).unwrap();
        assert_eq!(data.device_name, "GPSMAP 723xsv");
    }

    #[test]
    fn product_data_shorter_than_its_name_is_rejected() {
        assert!(parse_product_data(&FANTOM_18X_PRODUCT_DATA[..MIN_PRODUCT_DATA_LEN - 1]).is_none());
        assert!(parse_product_data(&[]).is_none());
    }

    #[test]
    fn product_data_request_is_a_bare_header() {
        assert_eq!(
            build_product_data_request(),
            [
                0x91, 0x03, 0x00, 0x00, // packet_type = 0x0391
                0x00, 0x00, 0x00, 0x00, // payload_len = 0
            ]
        );
    }

    #[test]
    fn set_alias_pads_the_name_to_its_full_width() {
        let buf = build_set_alias("Bow Radar");

        assert_eq!(buf.len(), GMN_HEADER_LEN + SET_ALIAS_PAYLOAD_LEN);
        assert_eq!(buf[0..4], MSG_CDM_SET_ALIAS.to_le_bytes());
        assert_eq!(buf[4..8], (SET_ALIAS_PAYLOAD_LEN as u32).to_le_bytes());
        assert_eq!(&buf[8..17], b"Bow Radar");
        assert!(buf[17..].iter().all(|&b| b == 0), "alias is NUL-padded");
    }

    /// The field holds 30 characters; a longer name loses the rest rather
    /// than running into the two bytes that follow it.
    #[test]
    fn set_alias_truncates_a_name_that_does_not_fit() {
        let buf = build_set_alias("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789");

        assert_eq!(buf.len(), GMN_HEADER_LEN + SET_ALIAS_PAYLOAD_LEN);
        assert_eq!(&buf[8..38], b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123");
        assert_eq!(&buf[38..], &[0, 0]);
    }

    /// CDM heartbeat body from the Fantom Pro radar in
    /// `radar-recordings/garmin/fantom_pro/`. Two published services, so
    /// the unique id sits four bytes further along than on the xHD — the
    /// reason the offset has to be computed rather than fixed.
    const FANTOM_BODY: [u8; 30] = [
        0x02, 0x8c, 0x2c, 0x0f, 0x00, 0x00, 0x02, 0x01, 0x02, 0x00, 0x00, 0x00, 0x17, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x02, 0x00, 0x30, 0xce, 0xc2, 0x04, 0x01, 0x04, 0xb3, 0x00, 0x00, 0x00,
    ];

    /// The identity is what tells two Garmin radars apart: Garmin assigns
    /// addresses by role, so both of these radars answer on 172.16.2.0.
    #[test]
    fn unique_id_is_read_past_the_service_array() {
        let xhd = parse(&SAMPLE_BODY).expect("xHD heartbeat");
        assert_eq!(xhd.unique_id, Some(0x08d4_0aa0));

        let fantom = parse(&FANTOM_BODY).expect("Fantom heartbeat");
        assert_eq!(fantom.product_id, 0x0f2c);
        assert_eq!(fantom.unique_id, Some(0x04c2_ce30));
        assert_ne!(xhd.unique_id, fantom.unique_id);
    }

    /// A body truncated before the identifier must not be misread as one:
    /// better no identity than a wrong one shared between radars.
    #[test]
    fn unique_id_is_absent_when_the_body_is_truncated() {
        let short = &SAMPLE_BODY[..18];
        assert_eq!(parse(short).and_then(|hb| hb.unique_id), None);
    }

    /// A body cut off inside its service array is garbled rather than short,
    /// so none of it is trusted: not even the group or the product it claims.
    #[test]
    fn a_body_truncated_inside_the_service_array_is_rejected() {
        // The Fantom publishes two services; stop inside the second.
        assert!(parse(&FANTOM_BODY[..18]).is_none());
        // Stop after the prefix, before any service at all.
        assert!(parse(&SAMPLE_BODY[..12]).is_none());
    }

    /// The services complete but nothing after them: identity unknown, yet
    /// the heartbeat itself is accepted.
    #[test]
    fn a_body_ending_after_its_services_is_accepted_without_an_identity() {
        let hb = parse(&FANTOM_BODY[..20]).expect("services are complete");
        assert_eq!(hb.product_id, 0x0f2c);
        assert_eq!(hb.unique_id, None);
    }

    /// CDM heartbeat body captured from a GMR xHD radar in
    /// `radar-recordings/garmin/garmin_xhd.pcap`. Sourced from
    /// `research/garmin/discovery-handshake.md:74`.
    const SAMPLE_BODY: [u8; 26] = [
        0x02, 0x00, // version=2, padding
        0xd0, 0x06, // product_id = 0x06d0
        0x00, // simulator_mode = 0
        0x05, // product_subtype = 5
        0x02, // syc_group_id = 2
        0x01, // constant
        0x01, 0x00, 0x00, 0x00, // service_count + padding
        0x01, 0x00, 0x02, 0x00, // service class/inst/version/reserved
        0xa0, 0x0a, 0xd4, 0x08, // service_id = 0x08d40aa0
        0x01, 0x04, 0x9b, 0x05, 0x00, 0x00, // tail (sequence)
    ];

    #[test]
    fn parse_captured_xhd_heartbeat() {
        let hb = parse(&SAMPLE_BODY).expect("should parse");
        assert_eq!(hb.version, 2);
        assert_eq!(hb.product_id, 0x06d0);
        assert_eq!(hb.simulator_mode, 0);
        assert_eq!(hb.product_subtype, 5);
        assert_eq!(hb.syc_group_id, 2);
        assert_eq!(product_name(hb.product_id), Some("GMR xHD"));
    }

    /// CDM heartbeat body from a GMR 18 HD (firmware 3.60) behind a
    /// GPSMAP 4008, MarineYachtRadar/mayara-server#929. A V1 heartbeat:
    /// it ends with its single service.
    const HD_BODY: [u8; 16] = [
        0x01, 0x02, // version=1, unknown
        0x63, 0x02, // product_id = 0x0263
        0x00, // simulator_mode = 0
        0x00, // product_subtype = 0
        0x02, // syc_group_id = 2
        0x01, // constant
        0x01, 0xe6, 0x83, 0x00, // service_count, then three unknown bytes
        0x01, 0x00, 0x02, 0x00, // service id
    ];

    #[test]
    fn parse_captured_hd_v1_heartbeat() {
        let hb = parse(&HD_BODY).expect("V1 heartbeat");
        assert_eq!(hb.version, CDM_VERSION_V1);
        assert_eq!(hb.product_id, 0x0263);
        assert_eq!(hb.syc_group_id, 2);
        assert_eq!(hb.unique_id, None, "a V1 heartbeat has no unique id");
        assert_eq!(product_name(hb.product_id), Some("GMR 18 HD"));
    }

    #[test]
    fn parse_returns_none_on_short_body() {
        assert!(parse(&[]).is_none());
        assert!(parse(&[0u8; 11]).is_none());
    }

    #[test]
    fn parse_rejects_wrong_version() {
        let mut body = SAMPLE_BODY;
        body[CDM_OFFSET_VERSION_MARKER] = 0;
        assert!(parse(&body).is_none());
        body[CDM_OFFSET_VERSION_MARKER] = 3;
        assert!(parse(&body).is_none());
    }

    #[test]
    fn product_name_known_models() {
        assert_eq!(product_name(0x06d0), Some("GMR xHD"));
        assert_eq!(product_name(0x01fd), Some("GMR 18 HD"));
        assert_eq!(product_name(0x0195), Some("GMR 24 HD"));
        assert_eq!(product_name(0x9999), None);
    }
}
