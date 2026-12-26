//! Spokes of the emulated DRS4DL+ (`239.255.0.2:10024`).
//!
//! A Furuno radar sends frames of several spokes. A frame says which range
//! the radar is on and how many of a spoke's samples fall within it, and
//! that is the scale a display draws by: a spoke that reaches further than
//! the range is drawn further. Every spoke sent here has the shape a DRS
//! radome gives its own — 884 samples, 496 of them within the range —
//! whatever the source radar sent.

use std::collections::VecDeque;
use std::net::SocketAddrV4;
use std::sync::Arc;

use crate::brand::furuno::protocol::{
    ENCODING_3_REPEAT_DEFAULT, FRAME_MAGIC, SPOKE_DATA_MULTICAST_ADDRESS, SPOKES,
};
use crate::output::samples::{intensity_table, rescale};
use crate::output::stream::SpokeEncoder;
use crate::protos::RadarMessage::radar_message::Spoke;
use crate::radar::{Legend, RadarInfo};

use super::{Shared, WireRange};

pub(super) const ADDRESS: SocketAddrV4 = SPOKE_DATA_MULTICAST_ADDRESS;

/// Samples in a spoke, and how many of them fall within the range.
const SWEEP_LENGTH: usize = 884;
const SCALE: usize = 496;

/// Bytes 2 to 7 of every frame.
const HEADER_CONSTANT: [u8; 6] = [0x00, 0x01, 0x00, 0x00, 0x00, 0x00];
const HEADER_LENGTH: usize = 16;
/// The frame says how long it is in words of four bytes, not counting its
/// first twelve bytes.
const UNCOUNTED_LENGTH: usize = 12;
/// Runs of equal samples shortened, without reference to the spoke before.
const ENCODING: u8 = 3;
/// What a DRS radome sends in the three bits after the encoding.
const MODEL_BITS: u8 = 1;
/// Set while the radar's signal processor runs.
const PROCESSOR_ALIVE: u8 = 1 << 3;

/// Set when the spokes of a frame carry the heading.
const HEADING_VALID: u8 = 1 << 4;

/// A spoke's own header: its angle and the heading.
const SPOKE_HEADER_LENGTH: usize = 4;
/// A sample as it is has its two low bits clear; set, they mark a run.
const SAMPLE_MASK: u8 = 0xfc;
const RUN_OF_LAST_SAMPLE: u8 = 0x01;
const WORD: usize = 4;

/// As many spokes to a frame as a DRS radome sends.
const SPOKES_PER_FRAME: usize = 8;
/// What fits a packet on an ordinary network.
const MAX_FRAME_LENGTH: usize = 1472;

/// Turns mayara spokes into Furuno frames.
pub(super) struct Encoder {
    spokes_per_revolution: u32,
    intensity: [u8; 256],
    shared: Arc<Shared>,
    sequence: u8,
    /// The frame being filled: its range, its spokes so far, how many.
    range: Option<WireRange>,
    spokes: Vec<u8>,
    count: usize,
    /// Whether every spoke of the frame so far came with a heading.
    heading: bool,
}

impl Encoder {
    pub(super) fn new(spokes_per_revolution: u16, legend: &Legend, shared: Arc<Shared>) -> Self {
        let mut encoder = Self {
            spokes_per_revolution: 1,
            intensity: [0; 256],
            shared,
            sequence: 0,
            range: None,
            spokes: Vec::with_capacity(MAX_FRAME_LENGTH),
            count: 0,
            heading: true,
        };
        encoder.set_geometry(spokes_per_revolution, legend);
        encoder
    }

    fn set_geometry(&mut self, spokes_per_revolution: u16, legend: &Legend) {
        self.spokes_per_revolution = spokes_per_revolution.max(1) as u32;
        self.intensity = intensity_table(legend);
    }

    /// The frame gathered so far, ready to send.
    fn frame(&mut self, range: WireRange) -> Vec<u8> {
        let words = (HEADER_LENGTH - UNCOUNTED_LENGTH + self.spokes.len()) / WORD;
        let mut frame = Vec::with_capacity(HEADER_LENGTH + self.spokes.len());
        frame.push(FRAME_MAGIC);
        frame.push(self.sequence);
        frame.extend_from_slice(&HEADER_CONSTANT);
        frame.push(words as u8);
        frame.push((words >> 8) as u8 | (self.count as u8) << 1);
        frame.push(SWEEP_LENGTH as u8);
        frame.push((SWEEP_LENGTH >> 8) as u8 | ENCODING << 3 | MODEL_BITS << 5);
        frame.push(range.index as u8 | (range.unit as u8) << 6);
        frame.push(0);
        frame.push(SCALE as u8);
        let heading = if self.heading { HEADING_VALID } else { 0 };
        frame.push((SCALE >> 8) as u8 | PROCESSOR_ALIVE | heading);
        frame.append(&mut self.spokes);

        self.sequence = self.sequence.wrapping_add(1);
        self.count = 0;
        self.heading = true;
        frame
    }
}

impl Encoder {
    /// The samples of a spoke as a frame for `range` carries them.
    fn compressed(&self, spoke: &Spoke, range: WireRange) -> Option<Vec<u8>> {
        let samples = rescale(
            &spoke.data,
            &self.intensity,
            spoke.range,
            range.meters()?,
            SWEEP_LENGTH,
            SCALE,
        );
        Some(compress(&samples))
    }
}

impl SpokeEncoder for Encoder {
    fn configure(&mut self, info: &RadarInfo) {
        self.set_geometry(info.picture_spokes(), &info.get_legend());
    }

    fn encode(&mut self, spoke: &Spoke, out: &mut VecDeque<Vec<u8>>) {
        if self.count == 0 {
            // The scale is the range the display is told, so the two are
            // read together, once a frame.
            self.range = self.shared.range();
        }
        let Some(mut range) = self.range else {
            return;
        };
        let Some(mut data) = self.compressed(spoke, range) else {
            return;
        };
        if HEADER_LENGTH + self.spokes.len() + SPOKE_HEADER_LENGTH + data.len() > MAX_FRAME_LENGTH {
            out.push_back(self.frame(range));
            // This spoke opens a frame after all, so it goes by the range of
            // now as well.
            self.range = self.shared.range();
            let now = self
                .range
                .and_then(|range| Some((range, self.compressed(spoke, range)?)));
            let Some(now) = now else {
                return;
            };
            (range, data) = now;
        }

        // The modulo also wraps an angle beyond a revolution before it is
        // narrowed.
        let revolution = self.spokes_per_revolution as u64;
        let furuno = |spokes: u64| (spokes * SPOKES as u64 / revolution % SPOKES as u64) as u16;
        // A spoke's bearing is its angle turned by the heading.
        let heading = spoke
            .bearing
            .map(|bearing| furuno(bearing as u64 + revolution - spoke.angle as u64 % revolution));
        self.heading &= heading.is_some();
        self.spokes
            .extend_from_slice(&furuno(spoke.angle as u64).to_le_bytes());
        self.spokes
            .extend_from_slice(&heading.unwrap_or_default().to_le_bytes());
        self.spokes.extend_from_slice(&data);
        self.count += 1;

        if self.count == SPOKES_PER_FRAME {
            out.push_back(self.frame(range));
        }
    }
}

/// The samples of a spoke as a frame carries them: a sample, then how often
/// it repeats, filled up to whole words.
fn compress(samples: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(samples.len() / 8);
    for run in samples.chunk_by(|a, b| a & SAMPLE_MASK == b & SAMPLE_MASK) {
        data.push(run[0] & SAMPLE_MASK);
        let mut repeats = run.len() - 1;
        while repeats > 0 {
            let part = repeats.min(ENCODING_3_REPEAT_DEFAULT);
            // The longest run is written as none.
            data.push(((part % ENCODING_3_REPEAT_DEFAULT) as u8) << 2 | RUN_OF_LAST_SAMPLE);
            repeats -= part;
        }
    }
    data.resize(data.len().next_multiple_of(WORD), 0);
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TargetMode;
    use crate::output::furuno::tests::{controls, hex};
    use crate::radar::default_legend;
    use crate::radar::settings::ControlId;

    const THREE_QUARTER_NM: u32 = 1389;

    /// An encoder for a radar the display is told is set to `range_m`.
    fn encoder(spokes_per_revolution: u16, range_m: u32) -> Encoder {
        let shared = Arc::new(Shared::new(controls()));
        shared
            .controls
            .set(&ControlId::Range, range_m as f64, None)
            .unwrap();
        let legend = default_legend(&TargetMode::None, 0, false, 16);
        Encoder::new(spokes_per_revolution, &legend, shared)
    }

    fn spoke(angle: u32, range: u32, data: &[u8]) -> Spoke {
        let mut spoke = Spoke::new();
        spoke.angle = angle;
        spoke.range = range;
        spoke.data = data.to_vec();
        spoke
    }

    fn encode(encoder: &mut Encoder, spokes: impl IntoIterator<Item = Spoke>) -> Vec<Vec<u8>> {
        let mut out = VecDeque::new();
        for spoke in spokes {
            encoder.encode(&spoke, &mut out);
        }
        out.into()
    }

    /// The samples of one spoke, as a display unpacks them, and how many
    /// bytes they took.
    fn unpack(data: &[u8]) -> (Vec<u8>, usize) {
        let mut samples = Vec::new();
        let mut used = 0;
        while samples.len() < SWEEP_LENGTH {
            let byte = data[used];
            if byte & 0x03 == 0 {
                samples.push(byte);
            } else {
                assert_eq!(byte & 0x03, RUN_OF_LAST_SAMPLE);
                let run = match (byte >> 2) as usize {
                    0 => ENCODING_3_REPEAT_DEFAULT,
                    run => run,
                };
                let last = *samples.last().unwrap();
                samples.extend(std::iter::repeat_n(last, run));
            }
            used += 1;
        }
        assert_eq!(samples.len(), SWEEP_LENGTH);
        (samples, used.next_multiple_of(WORD))
    }

    /// The angle and samples of every spoke of a frame.
    fn spokes_of(frame: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let count = (frame[9] >> 1) as usize;
        let mut at = HEADER_LENGTH;
        let spokes = (0..count)
            .map(|_| {
                let angle = u16::from_le_bytes([frame[at], frame[at + 1]]);
                let (samples, used) = unpack(&frame[at + SPOKE_HEADER_LENGTH..]);
                at += SPOKE_HEADER_LENGTH + used;
                (angle, samples)
            })
            .collect();
        assert_eq!(at, frame.len(), "the frame ends with its last spoke");
        spokes
    }

    #[test]
    fn the_frame_header_is_a_real_radomes() {
        // From a DRS radome on 32 NM: eight spokes in 1344 bytes.
        let real = hex("02fe0001000000005111743b0e00f009");
        let mut encoder = encoder(8192, THREE_QUARTER_NM);
        encoder.sequence = 0xfe;
        encoder.count = 8;
        encoder.heading = false;
        encoder.spokes = vec![0; 1344];

        let frame = encoder.frame(WireRange { index: 14, unit: 0 });
        assert_eq!(frame[..HEADER_LENGTH], real);
        assert_eq!(frame.len(), 1360);
    }

    #[test]
    fn runs_are_shortened_and_a_spoke_fills_whole_words() {
        let mut samples = vec![0u8; 70];
        samples.extend_from_slice(&[252, 252, 252, 8]);

        assert_eq!(
            compress(&samples),
            [
                0x00,
                0x01,          // 64 more of it
                5 << 2 | 0x01, // and 5 more
                0xfc,
                2 << 2 | 0x01,
                0x08,
                0x00,
                0x00,
            ]
        );
    }

    #[test]
    fn a_frame_takes_eight_spokes_at_their_angles() {
        let mut encoder = encoder(2048, THREE_QUARTER_NM);
        let frames = encode(
            &mut encoder,
            (0..17).map(|angle| spoke(angle, THREE_QUARTER_NM, &[0; 1024])),
        );
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0][1], 0);
        assert_eq!(frames[1][1], 1);

        let angles: Vec<u16> = spokes_of(&frames[1]).iter().map(|s| s.0).collect();
        assert_eq!(angles, [32, 36, 40, 44, 48, 52, 56, 60]);
    }

    #[test]
    fn the_heading_is_sent_when_every_spoke_of_a_frame_has_one() {
        let mut encoder = encoder(2048, THREE_QUARTER_NM);
        let with_heading = (0..8).map(|angle| {
            let mut spoke = spoke(angle, THREE_QUARTER_NM, &[0; 1024]);
            // Heading 90 degrees.
            spoke.bearing = Some((angle + 512) % 2048);
            spoke
        });
        let without = (8..16).map(|angle| spoke(angle, THREE_QUARTER_NM, &[0; 1024]));

        let frames = encode(&mut encoder, with_heading.chain(without));
        assert_eq!(frames[0][15] & HEADING_VALID, HEADING_VALID);
        let heading = u16::from_le_bytes([frames[0][18], frames[0][19]]);
        assert_eq!(heading, 2048, "a quarter of 8192");
        assert_eq!(frames[1][15] & HEADING_VALID, 0);
    }

    #[test]
    fn an_echo_is_sent_at_its_distance() {
        let mut encoder = encoder(8192, THREE_QUARTER_NM);
        // A spoke that reaches twice the range, with an echo halfway the
        // range.
        let mut data = [0u8; 1024];
        data[256] = 15;

        let frames = encode(
            &mut encoder,
            (0..8).map(|angle| spoke(angle, 2 * THREE_QUARTER_NM, &data)),
        );
        let frame = &frames[0];
        assert_eq!(frame[12], 3, "3/4 NM, in nautical miles");
        let (_, samples) = &spokes_of(frame)[0];
        let echo = samples.iter().position(|&s| s > 0).unwrap();
        // To the sample: 2.8 m at this range.
        assert!(echo.abs_diff(SCALE / 2) <= 1, "echo at sample {echo}");
        assert_eq!(samples[echo], 0xfc);
    }

    #[test]
    fn spokes_full_of_echoes_go_in_smaller_frames() {
        let mut encoder = encoder(8192, THREE_QUARTER_NM);
        let noise: Vec<u8> = (0..1024).map(|i| (i % 16) as u8).collect();

        let frames = encode(
            &mut encoder,
            (0..8).map(|angle| spoke(angle, THREE_QUARTER_NM, &noise)),
        );
        assert!(frames.len() > 1);
        for frame in &frames {
            assert!(frame.len() <= MAX_FRAME_LENGTH);
            spokes_of(frame);
        }
    }

    #[test]
    fn a_new_range_is_taken_up_between_frames_full_of_echoes() {
        let mut encoder = encoder(8192, THREE_QUARTER_NM);
        let noise: Vec<u8> = (0..1024).map(|i| (i % 16) as u8).collect();
        let spokes = |angles| {
            std::iter::Iterator::map(angles, |angle| spoke(angle, THREE_QUARTER_NM, &noise))
        };

        let before = encode(&mut encoder, spokes(0..8));
        assert!(before.iter().all(|frame| frame[12] == 3), "3/4 NM");

        // Frames this full never reach the count that ends a frame.
        encoder
            .shared
            .controls
            .set(&ControlId::Range, 1852., None)
            .unwrap();
        let after = encode(&mut encoder, spokes(8..24));
        assert_eq!(after.last().unwrap()[12], 4, "1 NM");
        for frame in &after {
            spokes_of(frame);
        }
    }

    #[test]
    fn nothing_is_sent_until_the_radar_has_a_range() {
        let legend = default_legend(&TargetMode::None, 0, false, 16);
        let mut encoder = Encoder::new(8192, &legend, Arc::new(Shared::new(controls())));
        let frames = encode(
            &mut encoder,
            (0..16).map(|angle| spoke(angle, THREE_QUARTER_NM, &[15; 512])),
        );
        assert!(frames.is_empty());
    }
}
