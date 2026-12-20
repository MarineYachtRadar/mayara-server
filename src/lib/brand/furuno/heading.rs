//! The vessel's heading, as a NavNet display relays it.
//!
//! Without a heading a DRS-NXT keeps echo averaging off and sends spokes
//! without one. A radar hearing two headings takes them in turn, so mayara
//! keeps quiet while a display is relaying one.

use deku::DekuWrite;
use std::time::Duration;

use super::protocol::HEADING_ADDRESS;
use super::relay::{Relay, degrees, nmea_sentence};
use crate::navdata::get_heading_true;
use crate::util::encode;

pub(super) const RELAY: Relay = Relay {
    name: "heading",
    address: HEADING_ADDRESS,
    // Ten times a second.
    interval: Duration::from_millis(100),
    // The radar holds a heading for 3 s, so mayara takes over before it is
    // lost.
    display_hold: Duration::from_secs(2),
    // Nothing but a heading is sent to this port.
    is_from_display: |_| true,
    frame: |sequence, elapsed| {
        let ticks = (elapsed.as_millis() / TICK.as_millis()) as u32;
        Some(sensor_frame(
            sequence,
            ticks,
            hdt_sentence(get_heading_true()?),
        ))
    },
};

/// The unit of [`SensorFrame::ticks`].
const TICK: Duration = Duration::from_millis(10);

/// One relayed sentence, as a NavNet display broadcasts it. The radar checks
/// only the 0x01 every NavNet packet opens with, and parses the sentence
/// after the header; the fields between are sent as a display sends them.
#[derive(DekuWrite, Debug)]
#[deku(endian = "big", magic = b"\x01")]
struct SensorFrame {
    /// Counts the frames sent, wrapping.
    sequence: u8,
    /// The length of `sentence`.
    #[deku(magic = b"\x00\x01\x00\x00\x00\x00")]
    length: u16,
    /// All 0xff from a display.
    unknown: [u8; 6],
    /// A display's free-running clock, in [`TICK`]s.
    ticks: u32,
    sentence: Vec<u8>,
}

fn sensor_frame(sequence: u8, ticks: u32, sentence: Vec<u8>) -> Vec<u8> {
    encode(&SensorFrame {
        sequence,
        length: sentence.len() as u16,
        unknown: [0xff; 6],
        ticks,
        sentence,
    })
}

/// `$IIHDT` for a true heading in radians. The radar prefers a heading by
/// its talker, and ranks `II` lowest, so a heading sensor's relay wins.
fn hdt_sentence(heading: f64) -> Vec<u8> {
    nmea_sentence(&format!("IIHDT,{},T", degrees(heading))).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_matches_what_a_display_sends() {
        // A TZtouch relaying an SCX-20, captured on UDP 10036.
        let captured = [
            &[0x01, 0xc3, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x13][..],
            &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x0a, 0x2a],
            b"$GPHDT,232.6,T*30\r\n",
        ]
        .concat();
        assert_eq!(
            sensor_frame(0xc3, 0x0a2a, b"$GPHDT,232.6,T*30\r\n".to_vec()),
            captured
        );
    }

    #[test]
    fn a_heading_rounds_to_within_one_turn() {
        assert_eq!(
            hdt_sentence(359.96_f64.to_radians()),
            b"$IIHDT,0.0,T*22\r\n"
        );
        assert_eq!(
            hdt_sentence((-90.0_f64).to_radians()),
            b"$IIHDT,270.0,T*27\r\n"
        );
    }
}
