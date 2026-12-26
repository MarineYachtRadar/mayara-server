//! Discovery heartbeat of the emulated xHD radar (`239.254.2.2:50050`).
//!
//! Every Garmin marine device announces itself with a CDM "V2 heartbeat", and
//! a plotter only offers a radar it has heard one from. The emulated radar
//! announces itself as a GMR xHD, quickly at first so it shows up on a plotter
//! that was already switched on, then at the leisurely rate a real one uses.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::garmin::discovery::{
    CDM_CONTROL_PORT, MSG_CDM_PRODUCT_DATA, MSG_CDM_PRODUCT_DATA_REQUEST,
};
use crate::brand::garmin::protocol::{CDM_HEARTBEAT_ADDRESS, MSG_CDM_HEARTBEAT};
use crate::output::PlotterWatch;
use crate::radar::RadarError;

use super::{multicast_send, parse};

/// Product id of the GMR xHD, which is what makes a plotter treat the
/// announcement as coming from a radar it knows how to drive.
const PRODUCT_ID_XHD: u16 = 0x06d0;

/// Remaining identity fields, as a real GMR xHD sends them.
const PRODUCT_SUBTYPE: u8 = 5;
const SYC_GROUP_ID: u8 = 6;
const SERVICE_CLASS: u8 = 1;
const SERVICE_INSTANCE: u8 = 0;
const SERVICE_VERSION: u16 = 2;
const SERVICE_ID: u32 = 0x08d4_0aa0;

/// `version_marker`: this is a V2 heartbeat, the only version mayara's own
/// discovery accepts and the only one seen in captures.
const VERSION_MARKER: u8 = 2;

/// `simulator_mode`: zero for a real radar rather than a simulated one. The
/// emulated radar claims to be real, because to the plotter it is.
const SIMULATOR_MODE: u8 = 0;

/// Byte at +07, constant in every capture and of unknown meaning.
const CONSTANT_07: u8 = 1;

/// The announcement lists the services the device offers; a radar offers one.
const SERVICE_COUNT: u8 = 1;

/// Tag and length of the sequence counter in the serialized tail.
const TAIL_TAG_SEQUENCE: u8 = 1;
const TAIL_LEN_SEQUENCE: u8 = 4;

/// Padding runs: one byte after the version marker, three before the service
/// entries.
const PAD_AFTER_VERSION: [u8; 1] = [0];
const PAD_BEFORE_SERVICES: [u8; 3] = [0; 3];

/// Heartbeats sent at the fast rate before settling into the slow one.
const FAST_HEARTBEATS: u32 = 30;
const FAST_INTERVAL: Duration = Duration::from_secs(1);
const SLOW_INTERVAL: Duration = Duration::from_secs(5);

/// Build the `0x038e` announcement. The layout is documented in
/// `research/garmin/discovery-handshake.md` and in
/// `brand::garmin::discovery`, which parses it.
fn heartbeat(sequence: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(26);
    body.push(VERSION_MARKER);
    body.extend_from_slice(&PAD_AFTER_VERSION);
    body.extend_from_slice(&PRODUCT_ID_XHD.to_le_bytes());
    body.push(SIMULATOR_MODE);
    body.push(PRODUCT_SUBTYPE);
    body.push(SYC_GROUP_ID);
    body.push(CONSTANT_07);
    body.push(SERVICE_COUNT);
    body.extend_from_slice(&PAD_BEFORE_SERVICES);

    body.push(SERVICE_CLASS);
    body.push(SERVICE_INSTANCE);
    body.extend_from_slice(&SERVICE_VERSION.to_le_bytes());
    body.extend_from_slice(&SERVICE_ID.to_le_bytes());

    // Serialized tail: one tagged field holding the sequence counter.
    body.push(TAIL_TAG_SEQUENCE);
    body.push(TAIL_LEN_SEQUENCE);
    body.extend_from_slice(&sequence.to_le_bytes());

    super::packet(MSG_CDM_HEARTBEAT, &body)
}

pub(super) async fn run(
    local_addr: Ipv4Addr,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let socket = match multicast_send(&CDM_HEARTBEAT_ADDRESS, local_addr) {
        Ok(socket) => socket,
        Err(e) => {
            log::error!("Garmin xHD heartbeat: cannot open socket: {e}");
            return Ok(());
        }
    };

    let mut sequence: u32 = 0;
    loop {
        if let Err(e) = socket.send(&heartbeat(sequence)).await {
            log::warn!("Garmin xHD heartbeat: send failed: {e}");
        }
        sequence = sequence.wrapping_add(1);

        let interval = if sequence < FAST_HEARTBEATS {
            FAST_INTERVAL
        } else {
            SLOW_INTERVAL
        };

        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

/// Name the emulated radar gives itself.
const DEVICE_NAME: &[u8] = b"GMR 18 xHD";

/// Length of the `0x0392` body, as every device seen sends it.
const PRODUCT_DATA_LEN: usize = 116;

/// Offsets into the `0x0392` body. Only the version marker, product id and
/// name are understood (`research/garmin/radar-naming.md`).
const PRODUCT_DATA_VERSION: usize = 0;
const PRODUCT_DATA_PRODUCT_ID: usize = 6;
const PRODUCT_DATA_NAME: usize = 8;
const PRODUCT_DATA_ALIAS: usize = 39;

/// The rest of the body, as a Fantom 18x fills it in: `(offset, bytes)`. Their
/// meaning is unknown.
const PRODUCT_DATA_AS_SEEN: &[(usize, &[u8])] = &[
    (4, &[1]),
    (24, &[1]),
    (28, &[1]),
    (60, &[0x80, 0xee, 0x36]),
    (72, &[0x0e, 0x00, 0x3b, 0x02]),
    (78, b"System Code"),
    (113, &[0xc9, 0xd4, 0x0f]),
];

/// Largest request read; those seen are a bare header or a few bytes more.
const REQUEST_BUFFER: usize = 256;

/// Build the `0x0392` product data that answers "who are you".
fn product_data() -> Vec<u8> {
    let mut body = [0u8; PRODUCT_DATA_LEN];
    body[PRODUCT_DATA_VERSION] = VERSION_MARKER;
    body[PRODUCT_DATA_PRODUCT_ID..][..2].copy_from_slice(&PRODUCT_ID_XHD.to_le_bytes());
    body[PRODUCT_DATA_NAME..][..DEVICE_NAME.len()].copy_from_slice(DEVICE_NAME);
    body[PRODUCT_DATA_ALIAS..][..DEVICE_NAME.len()].copy_from_slice(DEVICE_NAME);
    for (offset, bytes) in PRODUCT_DATA_AS_SEEN {
        body[*offset..][..bytes.len()].copy_from_slice(bytes);
    }
    super::packet(MSG_CDM_PRODUCT_DATA, &body)
}

/// The reply a request on the CDM control port gets, if any.
fn reply(request: &[u8]) -> Option<Vec<u8>> {
    let (message_id, _) = parse(request)?;
    (message_id == MSG_CDM_PRODUCT_DATA_REQUEST).then(product_data)
}

/// Answer what a plotter asks the emulated radar on the CDM control port.
///
/// A plotter that has heard the heartbeat asks who sent it, and goes on asking
/// with every heartbeat. That makes the requests the sign a plotter is there.
pub(super) async fn run_control(
    local_addr: Ipv4Addr,
    plotter: Arc<PlotterWatch>,
    subsys: &mut SubsystemHandle,
) -> Result<(), RadarError> {
    let socket = match UdpSocket::bind((local_addr, CDM_CONTROL_PORT)).await {
        Ok(socket) => socket,
        Err(e) => {
            log::error!(
                "Garmin xHD identity: cannot listen on {local_addr}:{CDM_CONTROL_PORT}: {e}"
            );
            return Ok(());
        }
    };

    let mut buffer = [0u8; REQUEST_BUFFER];
    loop {
        tokio::select! {
            biased;
            _ = subsys.on_shutdown_requested() => return Ok(()),
            received = socket.recv_from(&mut buffer) => {
                let Ok((length, from)) = received else {
                    continue;
                };
                log::trace!("Garmin xHD identity: {from} sent {:02x?}", &buffer[..length]);
                // Only what a plotter would send counts as one listening.
                if parse(&buffer[..length]).is_none() {
                    continue;
                }
                plotter.heard();
                if let Some(reply) = reply(&buffer[..length])
                    && let Err(e) = socket.send_to(&reply, from).await
                {
                    log::warn!("Garmin xHD identity: reply to {from} failed: {e}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brand::garmin::discovery;
    use crate::brand::garmin::protocol::GMN_HEADER_LEN;

    #[test]
    fn heartbeat_identifies_the_radar_as_a_gmr_xhd() {
        let packet = heartbeat(7);
        assert_eq!(
            u32::from_le_bytes(packet[0..4].try_into().unwrap()),
            MSG_CDM_HEARTBEAT
        );

        let parsed = discovery::parse(&packet[8..]).expect("valid heartbeat");
        assert_eq!(parsed.product_id, PRODUCT_ID_XHD);
        assert_eq!(parsed.version, 2);
        assert_eq!(parsed.simulator_mode, 0);
        assert_eq!(parsed.product_subtype, PRODUCT_SUBTYPE);
        assert_eq!(discovery::product_name(parsed.product_id), Some("GMR xHD"));
    }

    #[test]
    fn asked_who_it_is_the_radar_names_itself_an_xhd() {
        let request = discovery::build_product_data_request();
        let reply = reply(&request).expect("a reply");

        assert_eq!(
            u32::from_le_bytes(reply[0..4].try_into().unwrap()),
            MSG_CDM_PRODUCT_DATA
        );
        assert_eq!(reply.len(), GMN_HEADER_LEN + PRODUCT_DATA_LEN);
        let data = discovery::parse_product_data(&reply[GMN_HEADER_LEN..]).expect("product data");
        assert_eq!(data.device_name, "GMR 18 xHD");
    }

    #[test]
    fn other_requests_go_unanswered() {
        assert!(reply(&super::super::packet(0x0396, &[])).is_none());
        assert!(reply(&[0x91, 0x03]).is_none());
    }
}
