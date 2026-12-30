//! Spokes of the emulated DRS radome (`239.255.0.2:10024`).
//!
//! A Furuno radar sends frames of several spokes. A frame says which range
//! the radar is on and how many of a spoke's samples fall within it, and
//! that is the scale a display draws by: a spoke that reaches further than
//! the range is drawn further. Every spoke sent here has the shape a DRS
//! radome gives its own — 884 samples, 496 of them within the range —
//! whatever the source radar sent.
//!
//! A dual range radar sends the frames of both ranges to the one address,
//! each saying which range it is of. With Target Analyzer on, a frame says
//! so and its samples say what moves, see [`target_analyzer_table`].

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

use super::{Model, Range, SECOND_RANGE, Shared, WireRange};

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
/// What a radome sends in the three bits after the encoding.
const fn model_bits(model: Model) -> u8 {
    match model {
        Model::Drs4dl => 0b001,
        Model::Drs4dNxt => 0b110,
    }
}
/// Set in a frame whose samples say what moves.
const TARGET_ANALYZER: u8 = 1 << 3;
/// Set while the radar's signal processor runs.
const PROCESSOR_ALIVE: u8 = 1 << 3;

/// Set when the spokes of a frame carry the heading.
const HEADING_VALID: u8 = 1 << 4;
/// Set in the frames of a dual range radar's second range.
const OF_SECOND_RANGE: u8 = 1 << 6;

/// With Target Analyzer on, the top two bits of a sample say what the echo
/// is, and the four below how strong it is, from 1: none is no echo.
const CLASS_RAIN: u8 = 0x00;
const CLASS_STATIONARY: u8 = 0x40;
const CLASS_APPROACHING: u8 = 0x80;
const STRONGEST_IN_CLASS: u8 = 15;
const STRENGTH_SHIFT: u8 = 2;

const fn classed(class: u8, strength: u8) -> u8 {
    class | strength << STRENGTH_SHIFT
}

/// Maps mayara legend indices to the samples of a frame with Target Analyzer
/// on.
///
/// A Furuno knows targets that come closer and rain; one that goes away is
/// drawn as any echo, so it is sent as a strong one. The order of the classes
/// matters beyond the colours: a spoke is shortened by keeping the highest
/// value of each group of samples, so an approaching target wins from the
/// echo next to it, and rain loses.
fn target_analyzer_table(legend: &Legend) -> [u8; 256] {
    let levels = STRONGEST_IN_CLASS as u16;
    let mut table = intensity_table(legend).map(|strength| {
        // Rounded up, so the weakest echo is still one.
        match (strength as u16 * levels).div_ceil(u8::MAX as u16) as u8 {
            0 => 0,
            strength => classed(CLASS_STATIONARY, strength),
        }
    });

    let spread = |class: u8, band: Option<(u8, u8)>, table: &mut [u8; 256]| {
        let Some((first, count)) = band else {
            return;
        };
        for level in 0..count {
            // The radar's levels spread over the class; one level is the
            // strongest.
            let strength = match count {
                1 => STRONGEST_IN_CLASS,
                _ => 1 + (level as u16 * (levels - 1) / (count as u16 - 1)) as u8,
            };
            table[(first + level) as usize] = classed(class, strength);
        }
    };
    spread(CLASS_RAIN, legend.doppler_rain, &mut table);
    spread(CLASS_APPROACHING, legend.doppler_approaching, &mut table);
    if let Some((first, count)) = legend.doppler_receding {
        for index in first..first.saturating_add(count) {
            table[index as usize] = classed(CLASS_STATIONARY, STRONGEST_IN_CLASS);
        }
    }
    table
}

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
    /// Which of the radar's ranges this is the picture of.
    id: u8,
    spokes_per_revolution: u32,
    intensity: [u8; 256],
    /// What [`Self::intensity`] is while Target Analyzer is on.
    target_analyzer: [u8; 256],
    shared: Arc<Shared>,
    sequence: u8,
    /// The frame being filled: its range, its spokes so far, how many.
    range: Option<WireRange>,
    /// Whether the frame being filled has Target Analyzer on. A frame says
    /// it once, for all its spokes.
    analyzed: bool,
    spokes: Vec<u8>,
    count: usize,
    /// Whether every spoke of the frame so far came with a heading.
    heading: bool,
}

impl Encoder {
    pub(super) fn new(
        id: u8,
        spokes_per_revolution: u16,
        legend: &Legend,
        shared: Arc<Shared>,
    ) -> Self {
        let mut encoder = Self {
            id,
            spokes_per_revolution: 1,
            intensity: [0; 256],
            target_analyzer: [0; 256],
            shared,
            sequence: 0,
            range: None,
            analyzed: false,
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
        self.target_analyzer = target_analyzer_table(legend);
    }

    /// The range this is the picture of, while it is to be sent: the second
    /// range only once a display asked for it.
    fn source(&self) -> Option<&Range> {
        match self.id {
            SECOND_RANGE => self.shared.second_shown(),
            id => self.shared.range(id),
        }
    }

    /// Read what a frame says once for all its spokes: the range, which is
    /// the scale the display draws by, and whether Target Analyzer is on.
    fn open_frame(&mut self) {
        let source = self.source();
        let range = source.and_then(Range::range);
        let analyzed =
            self.shared.model() == Model::Drs4dNxt && source.is_some_and(Range::doppler_on);
        self.range = range;
        self.analyzed = analyzed;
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
        frame
            .push((SWEEP_LENGTH >> 8) as u8 | ENCODING << 3 | model_bits(self.shared.model()) << 5);
        frame.push(range.index as u8 | (range.unit as u8) << 6);
        frame.push(if self.analyzed { TARGET_ANALYZER } else { 0 });
        frame.push(SCALE as u8);
        let heading = if self.heading { HEADING_VALID } else { 0 };
        let of_range = match self.id {
            SECOND_RANGE => OF_SECOND_RANGE,
            _ => 0,
        };
        frame.push((SCALE >> 8) as u8 | PROCESSOR_ALIVE | heading | of_range);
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
        let table = match self.analyzed {
            true => &self.target_analyzer,
            false => &self.intensity,
        };
        let samples = rescale(
            &spoke.data,
            table,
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
            self.open_frame();
        }
        let Some(mut range) = self.range else {
            return;
        };
        let Some(mut data) = self.compressed(spoke, range) else {
            return;
        };
        if HEADER_LENGTH + self.spokes.len() + SPOKE_HEADER_LENGTH + data.len() > MAX_FRAME_LENGTH {
            out.push_back(self.frame(range));
            // This spoke opens a frame after all, so it goes by what holds
            // now as well.
            self.open_frame();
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
    use crate::output::furuno::FIRST_RANGE;
    use crate::output::furuno::tests::{controls, hex, nxt_with_two_ranges};
    use crate::radar::default_legend;
    use crate::radar::settings::ControlId;
    use std::sync::atomic::Ordering;

    const THREE_QUARTER_NM: u32 = 1389;

    /// An encoder for a radar the display is told is set to `range_m`.
    fn encoder(spokes_per_revolution: u16, range_m: u32) -> Encoder {
        let shared = Arc::new(Shared::new(controls(), Model::Drs4dl));
        shared
            .first
            .controls
            .set(&ControlId::Range, range_m as f64, None)
            .unwrap();
        let legend = default_legend(&TargetMode::None, 0, false, 16);
        Encoder::new(FIRST_RANGE, spokes_per_revolution, &legend, shared)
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
            .first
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
        let shared = Arc::new(Shared::new(controls(), Model::Drs4dl));
        let mut encoder = Encoder::new(FIRST_RANGE, 8192, &legend, shared);
        let frames = encode(
            &mut encoder,
            (0..16).map(|angle| spoke(angle, THREE_QUARTER_NM, &[15; 512])),
        );
        assert!(frames.is_empty());
    }

    /// Both ranges of an NXT at 3/4 NM, with a legend that has Doppler.
    fn nxt_encoders() -> (Encoder, Encoder, Legend, Arc<Shared>) {
        let (shared, second) = nxt_with_two_ranges();
        for controls in [&shared.first.controls, &second] {
            controls
                .set(&ControlId::Range, THREE_QUARTER_NM as f64, None)
                .unwrap();
        }
        let legend = default_legend(&TargetMode::None, 2, false, 16);
        let encoder = |id| Encoder::new(id, 8192, &legend, shared.clone());
        (encoder(FIRST_RANGE), encoder(SECOND_RANGE), legend, shared)
    }

    fn eight_spokes(data: &[u8]) -> impl Iterator<Item = Spoke> {
        (0..8).map(|angle| spoke(angle, THREE_QUARTER_NM, data))
    }

    #[test]
    fn an_nxt_says_it_is_one_in_every_frame() {
        let (mut encoder, _, _, _) = nxt_encoders();
        let frames = encode(&mut encoder, eight_spokes(&[0; 1024]));
        // From a DRS4D-NXT: `64 db` for 868 samples, here 884.
        assert_eq!(frames[0][11] >> 5, 0b110);
        assert_eq!(frames[0][13] & TARGET_ANALYZER, 0, "it is off");
    }

    #[test]
    fn with_target_analyzer_on_a_sample_says_what_moves() {
        let (mut encoder, _, legend, shared) = nxt_encoders();
        shared
            .first
            .controls
            .set(&ControlId::Doppler, 1., None)
            .unwrap();
        // The strongest of its levels of a target coming closer.
        let approaching = legend
            .doppler_approaching
            .map(|(first, count)| first + count - 1)
            .unwrap();
        let (receding, _) = legend.doppler_receding.unwrap();
        let mut data = [0u8; 1024];
        data[100..110].fill(15);
        data[300..310].fill(1);
        data[500..510].fill(approaching);
        data[700..710].fill(receding);

        let frames = encode(&mut encoder, eight_spokes(&data));
        assert_eq!(frames[0][13] & TARGET_ANALYZER, TARGET_ANALYZER);
        let (_, samples) = &spokes_of(&frames[0])[0];
        let mut seen: Vec<u8> = samples.iter().copied().filter(|&s| s > 0).collect();
        seen.dedup();
        assert_eq!(
            seen,
            [
                classed(CLASS_STATIONARY, STRONGEST_IN_CLASS),
                classed(CLASS_STATIONARY, 1),
                classed(CLASS_APPROACHING, STRONGEST_IN_CLASS),
                classed(CLASS_STATIONARY, STRONGEST_IN_CLASS),
            ],
            "a strong echo, a weak one, a target coming closer, one going away"
        );
    }

    #[test]
    fn target_analyzer_stays_as_it_was_until_the_frame_is_full() {
        let (mut encoder, _, _, shared) = nxt_encoders();
        let mut frames = encode(&mut encoder, eight_spokes(&[15; 1024]).take(4));
        shared
            .first
            .controls
            .set(&ControlId::Doppler, 1., None)
            .unwrap();
        frames.extend(encode(&mut encoder, eight_spokes(&[15; 1024]).take(4)));

        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0][13] & TARGET_ANALYZER, 0);
        for (_, samples) in spokes_of(&frames[0]) {
            assert!(samples[..SCALE].iter().all(|&s| s == 0xfc));
        }
    }

    #[test]
    fn the_second_range_is_sent_once_a_display_asks_for_it() {
        let (mut first, mut second, _, shared) = nxt_encoders();
        assert!(encode(&mut second, eight_spokes(&[0; 1024])).is_empty());

        shared.second_shown.store(true, Ordering::Relaxed);
        let of_second = encode(&mut second, eight_spokes(&[0; 1024]));
        assert_eq!(of_second[0][15] & OF_SECOND_RANGE, OF_SECOND_RANGE);
        let of_first = encode(&mut first, eight_spokes(&[0; 1024]));
        assert_eq!(of_first[0][15] & OF_SECOND_RANGE, 0);
    }
}
