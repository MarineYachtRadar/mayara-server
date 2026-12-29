//! Conversion of mayara spokes into Navico spoke frames (`236.6.7.8:6678`).
//!
//! A frame is always 32 spokes of 1024 four-bit samples, so unlike other
//! brands the spoke length cannot follow the source radar's: every spoke is
//! resampled to 1024. The angle can: it is carried per spoke in 1/4096 of a
//! turn, so a spoke goes out at the angle the radar sent it.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::brand::navico::protocol::{
    SPOKE_DATA_LENGTH, SPOKE_PIXEL_LEN, SPOKES_PER_FRAME, SPOKES_RAW,
};
use crate::output::samples::{intensity_table, resample};
use crate::output::stream::SpokeEncoder;
use crate::protos::RadarMessage::radar_message::Spoke;
use crate::radar::{Legend, RadarInfo};

use super::{Doppler, Shared};

/// The 8 bytes every frame starts with.
const FRAME_HEADER: [u8; 8] = [0x01, 0x00, 0x00, 0x00, 0x00, 0x20, 0x00, 0x02];

/// Spoke header fields, as a HALO sends them.
const HEADER_LENGTH: u8 = 24;
const STATUS_VALID: u8 = 0x02;
const MARK: [u8; 2] = [0x00, 0x44];
/// `large_range` of a spoke whose range is in `small_range` alone.
const LARGE_RANGE_UNUSED: u16 = 0x80;
/// Heading field of a radar that is given no heading.
const NO_HEADING: u16 = 0x8000;
/// The six bytes that end the header; their meaning is not known.
const HEADER_TAIL_ROTATION: [u8; 2] = [0xb6, 0x83];
const HEADER_TAIL: [u8; 8] = [0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0xa0];

/// A spoke reaches `large_range * small_range / 500` meters. Measured on a
/// B&G Vulcan 12: with 512 here it drew a fixed echo at 1156 m that a Garmin
/// radar and plotter put at 1125 m.
const RANGE_DIVISOR: u64 = 500;

/// The spoke counter in the header wraps here.
const SCAN_NUMBER_WRAP: u16 = 4096;

const FRAME_LENGTH: usize =
    FRAME_HEADER.len() + SPOKES_PER_FRAME * (HEADER_LENGTH as usize + SPOKE_DATA_LENGTH);

/// Echo strength, 0..=255, to the four bits a sample is sent as.
const STRENGTH_TO_NIBBLE_SHIFT: u8 = 4;

/// Sample values while a HALO marks moving targets: the top two of the
/// sixteen then mean a target going away and one coming closer, and echo
/// strength runs over the fourteen below them.
const WIRE_STRONGEST_WITH_DOPPLER: u8 = 0x0d;
const WIRE_RECEDING: u8 = 0x0e;
const WIRE_APPROACHING: u8 = 0x0f;

/// Maps mayara legend indices to what goes out for them while moving targets
/// are marked, as echo strength 0..=255 like [`intensity_table`] gives it.
///
/// Only the top four bits are sent, so a sample value is held in those. The
/// order of the values is the one in which a sample that stands for several
/// should win: a moving target over any echo, and one coming closer over one
/// going away.
fn doppler_table(legend: &Legend, doppler: Doppler) -> [u8; 256] {
    let plain = intensity_table(legend);
    let strength = |index: usize| {
        let wire = plain[index] as u16 * WIRE_STRONGEST_WITH_DOPPLER as u16 / u8::MAX as u16;
        // An echo, however weak, stays one.
        if plain[index] > 0 {
            wire.max(1) as u8
        } else {
            0
        }
    };
    let mut table: [u8; 256] =
        std::array::from_fn(|index| strength(index) << STRENGTH_TO_NIBBLE_SHIFT);

    let receding = match doppler {
        Doppler::Approaching => WIRE_STRONGEST_WITH_DOPPLER,
        _ => WIRE_RECEDING,
    };
    let bands = [
        (legend.doppler_approaching, WIRE_APPROACHING),
        (legend.doppler_receding, receding),
    ];
    for (band, wire) in bands {
        if let Some((first, count)) = band {
            for index in first..first.saturating_add(count) {
                table[index as usize] = wire << STRENGTH_TO_NIBBLE_SHIFT;
            }
        }
    }
    table
}

/// The two range fields of a spoke header for a spoke reaching `meters`.
fn range_fields(meters: u32) -> (u16, u16) {
    let scaled = meters as u64 * RANGE_DIVISOR;
    if let Ok(small) = u16::try_from((scaled as f64 / LARGE_RANGE_UNUSED as f64).round() as u64)
        && small != u16::MAX
    {
        return (LARGE_RANGE_UNUSED, small);
    }
    // Beyond what `small_range` holds: the smallest `large_range` that
    // brings it back in reach.
    let large = scaled.div_ceil(u16::MAX as u64 - 1).min(u16::MAX as u64);
    let small = (scaled / large).min(u16::MAX as u64 - 1);
    (large as u16, small as u16)
}

/// Turns mayara spokes into Navico frames of 32 spokes.
pub(super) struct Encoder {
    shared: Arc<Shared>,
    spokes_per_revolution: u32,
    legend: Legend,
    /// What the samples of the frame being filled are mapped by, and the
    /// Doppler setting that holds for.
    doppler: Doppler,
    samples: [u8; 256],
    frame: Vec<u8>,
    scan_number: u16,
}

impl Encoder {
    pub(super) fn new(spokes_per_revolution: u16, legend: &Legend, shared: Arc<Shared>) -> Self {
        let mut encoder = Self {
            shared,
            spokes_per_revolution: 1,
            legend: legend.clone(),
            doppler: Doppler::Off,
            samples: [0; 256],
            frame: Vec::with_capacity(FRAME_LENGTH),
            scan_number: 0,
        };
        encoder.set_geometry(spokes_per_revolution, legend);
        encoder
    }

    fn set_geometry(&mut self, spokes_per_revolution: u16, legend: &Legend) {
        self.spokes_per_revolution = spokes_per_revolution.max(1) as u32;
        self.legend = legend.clone();
        // Not the setting as it is now: this runs while a frame is being
        // filled, and the setting changes between frames only.
        self.set_doppler(self.doppler);
    }

    fn set_doppler(&mut self, doppler: Doppler) {
        self.doppler = doppler;
        self.samples = match doppler {
            Doppler::Off => intensity_table(&self.legend),
            _ => doppler_table(&self.legend, doppler),
        };
    }
}

impl SpokeEncoder for Encoder {
    fn configure(&mut self, info: &RadarInfo) {
        self.set_geometry(info.picture_spokes(), &info.get_legend());
    }

    fn encode(&mut self, spoke: &Spoke, out: &mut VecDeque<Vec<u8>>) {
        if self.frame.is_empty() {
            self.frame.extend_from_slice(&FRAME_HEADER);
            // A plotter reads a whole frame by the Doppler setting it was
            // last told, so that changes between frames only.
            let doppler = self.shared.doppler();
            if doppler != self.doppler {
                self.set_doppler(doppler);
            }
        }

        // The modulo also wraps an angle beyond a revolution before it is
        // narrowed.
        let angle = (spoke.angle as u64 * SPOKES_RAW as u64 / self.spokes_per_revolution as u64
            % SPOKES_RAW as u64) as u16;
        let (large_range, small_range) = range_fields(spoke.range);

        self.frame.push(HEADER_LENGTH);
        self.frame.push(STATUS_VALID);
        self.frame
            .extend_from_slice(&self.scan_number.to_le_bytes());
        self.frame.extend_from_slice(&MARK);
        self.frame.extend_from_slice(&large_range.to_le_bytes());
        self.frame.extend_from_slice(&angle.to_le_bytes());
        self.frame.extend_from_slice(&NO_HEADING.to_le_bytes());
        self.frame.extend_from_slice(&small_range.to_le_bytes());
        self.frame.extend_from_slice(&HEADER_TAIL_ROTATION);
        self.frame.extend_from_slice(&HEADER_TAIL);
        self.scan_number = (self.scan_number + 1) % SCAN_NUMBER_WRAP;

        // Two samples a byte, the nearer one in the low half.
        let samples = resample(&spoke.data, &self.samples, SPOKE_PIXEL_LEN);
        self.frame
            .extend(samples.as_chunks::<2>().0.iter().map(|pair| {
                (pair[0] >> STRENGTH_TO_NIBBLE_SHIFT)
                    | (pair[1] >> STRENGTH_TO_NIBBLE_SHIFT << STRENGTH_TO_NIBBLE_SHIFT)
            }));

        if self.frame.len() == FRAME_LENGTH {
            out.push_back(std::mem::replace(
                &mut self.frame,
                Vec::with_capacity(FRAME_LENGTH),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TargetMode;
    use crate::output::navico::Model;
    use crate::output::navico::tests::controls;
    use crate::radar::default_legend;
    use crate::radar::settings::ControlId;
    use std::sync::atomic::Ordering;

    const SPOKE_LENGTH: usize = HEADER_LENGTH as usize + SPOKE_DATA_LENGTH;

    fn encoder(spokes_per_revolution: u16) -> Encoder {
        let legend = default_legend(&TargetMode::None, 0, false, 16);
        let shared = Arc::new(Shared::new(controls(), Model::Halo20Plus));
        Encoder::new(spokes_per_revolution, &legend, shared)
    }

    /// An encoder for a radar that marks moving targets, and its legend.
    fn doppler_encoder() -> (Encoder, Legend) {
        let legend = default_legend(&TargetMode::None, 2, false, 16);
        let shared = Arc::new(Shared::new(controls(), Model::Halo20Plus));
        (Encoder::new(2048, &legend, shared), legend)
    }

    fn spoke(angle: u32, range: u32, data: &[u8]) -> Spoke {
        let mut spoke = Spoke::new();
        spoke.angle = angle;
        spoke.range = range;
        spoke.data = data.to_vec();
        spoke
    }

    /// Encode `spokes` and return the one frame they have to fill.
    fn frame(encoder: &mut Encoder, spokes: impl IntoIterator<Item = Spoke>) -> Vec<u8> {
        let mut out = VecDeque::new();
        for spoke in spokes {
            encoder.encode(&spoke, &mut out);
        }
        assert_eq!(out.len(), 1, "one frame");
        out.pop_front().unwrap()
    }

    /// Header and samples of spoke `index` of a frame.
    fn spoke_of(frame: &[u8], index: usize) -> (&[u8], &[u8]) {
        let start = FRAME_HEADER.len() + index * SPOKE_LENGTH;
        frame[start..start + SPOKE_LENGTH].split_at(HEADER_LENGTH as usize)
    }

    fn field(header: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes([header[offset], header[offset + 1]])
    }

    /// The range mayara's own Navico receiver reads from these fields.
    fn decoded_range(large: u16, small: u16) -> u32 {
        (large as u64 * small as u64 / RANGE_DIVISOR) as u32
    }

    #[test]
    fn a_frame_goes_out_once_it_holds_32_spokes() {
        let mut encoder = encoder(2048);
        let mut out = VecDeque::new();
        for angle in 0..31 {
            encoder.encode(&spoke(angle, 1852, &[1; 1024]), &mut out);
        }
        assert!(out.is_empty());

        encoder.encode(&spoke(31, 1852, &[1; 1024]), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].len(), FRAME_LENGTH);
        assert_eq!(out[0][..8], FRAME_HEADER);
    }

    #[test]
    fn a_spoke_header_is_a_real_radars() {
        let mut encoder = encoder(2048);
        let frame = frame(&mut encoder, (0..32).map(|a| spoke(a, 230, &[0; 1024])));

        // The header of a real 3G spoke at this range, which a HALO's is like, its counter, angle and
        // the two bytes after the range aside. Its range is 230.4 m, which
        // whole meters only come close to.
        let real = [
            0x18, 0x02, 0x98, 0x06, 0x00, 0x44, 0x80, 0x00, 0x2c, 0x0d, 0x00, 0x80, 0x84, 0x03,
            0xb6, 0x83, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0xa0,
        ];
        let (header, _) = spoke_of(&frame, 5);
        assert_eq!(header[..2], real[..2]);
        assert_eq!(header[4..8], real[4..8]);
        assert_eq!(header[10..12], real[10..12]);
        assert!(field(header, 12).abs_diff(field(&real, 12)) <= 2);
        assert_eq!(header[14..], real[14..]);
        assert_eq!(field(header, 2), 5, "spoke counter");
        assert_eq!(field(header, 8), 10, "angle in 1/4096 of a turn");
    }

    #[test]
    fn a_spoke_keeps_its_own_angle_whatever_the_radar_turns() {
        for spokes in [250u16, 720, 2048, 8192] {
            let mut encoder = encoder(spokes);
            let astern = spokes as u32 / 2;
            let frame = frame(&mut encoder, (0..32).map(|_| spoke(astern, 1852, &[1; 64])));
            let (header, _) = spoke_of(&frame, 0);
            assert_eq!(field(header, 8), 2048, "{spokes} spokes a turn");
        }
    }

    #[test]
    fn every_range_reads_back_as_it_was_sent() {
        for meters in [50u32, 225, 1852, 16000, 16383, 16384, 44448, 88896, 133344] {
            let (large, small) = range_fields(meters);
            let read = decoded_range(large, small);
            assert!(
                read.abs_diff(meters) <= (meters / 1000).max(1),
                "{meters} m read back as {read} m"
            );
            assert_ne!(small, u16::MAX, "0xffff means no range");
        }
        assert_eq!(range_fields(1389), (LARGE_RANGE_UNUSED, 5426));
    }

    #[test]
    fn samples_are_packed_two_a_byte_nearest_first() {
        let mut encoder = encoder(2048);
        let mut data = vec![0u8; 1024];
        data[0] = 15;
        data[3] = 8;
        let frame = frame(&mut encoder, (0..32).map(|a| spoke(a, 1852, &data)));

        let (_, samples) = spoke_of(&frame, 0);
        assert_eq!(samples.len(), SPOKE_DATA_LENGTH);
        assert_eq!(samples[0], 0x0f, "sample 0 in the low half");
        assert_eq!(samples[1], 0x80, "sample 3 in the high half");
    }

    #[test]
    fn a_spoke_of_any_length_fills_the_1024_samples() {
        let mut short = encoder(250);
        let frame_short = frame(&mut short, (0..32).map(|a| spoke(a, 1852, &[15; 252])));
        let (_, samples) = spoke_of(&frame_short, 31);
        assert!(samples.iter().all(|&b| b == 0xff));

        let mut long = encoder(2048);
        let mut data = vec![0u8; 4096];
        data[4000] = 15;
        let frame_long = frame(&mut long, (0..32).map(|a| spoke(a, 1852, &data)));
        let (_, samples) = spoke_of(&frame_long, 0);
        assert_eq!(samples[500], 0x0f, "the echo survives the shortening");
    }

    /// The low half of the first sample byte of the next frame of `data`.
    fn first_sample(encoder: &mut Encoder, data: &[u8]) -> u8 {
        let frame = frame(encoder, (0..32).map(|a| spoke(a, 1852, data)));
        spoke_of(&frame, 0).1[0] & 0x0f
    }

    #[test]
    fn moving_targets_take_the_top_two_sample_values_while_they_are_marked() {
        let (mut encoder, legend) = doppler_encoder();
        let approaching = legend.doppler_approaching.unwrap().0;
        let receding = legend.doppler_receding.unwrap().0;
        let strongest = legend.pixel_colors - 1;

        // Not marked: all sixteen values are echo strength.
        assert_eq!(first_sample(&mut encoder, &[strongest; 1024]), 0x0f);

        let controls = encoder.shared.controls.clone();
        controls.set(&ControlId::Doppler, 1., None).unwrap();
        assert_eq!(first_sample(&mut encoder, &[strongest; 1024]), 0x0d);
        assert_eq!(first_sample(&mut encoder, &[1; 1024]), 0x01);
        assert_eq!(first_sample(&mut encoder, &[0; 1024]), 0x00);
        assert_eq!(first_sample(&mut encoder, &[approaching; 1024]), 0x0f);
        assert_eq!(first_sample(&mut encoder, &[receding + 1; 1024]), 0x0e);
    }

    /// The radar's geometry is looked at every few seconds, frame or no
    /// frame, and that must not bring a new Doppler setting in halfway.
    #[test]
    fn a_frame_keeps_one_doppler_setting_whatever_happens_while_it_fills() {
        let (mut encoder, legend) = doppler_encoder();
        let strongest = [legend.pixel_colors - 1; 1024];
        let mut out = VecDeque::new();
        for angle in 0..16 {
            encoder.encode(&spoke(angle, 1852, &strongest), &mut out);
        }

        let controls = encoder.shared.controls.clone();
        controls.set(&ControlId::Doppler, 1., None).unwrap();
        encoder.set_geometry(2048, &legend);
        for angle in 16..32 {
            encoder.encode(&spoke(angle, 1852, &strongest), &mut out);
        }
        let frame = out.pop_front().expect("a full frame");
        assert_eq!(spoke_of(&frame, 0).1[0] & 0x0f, 0x0f);
        assert_eq!(spoke_of(&frame, 31).1[0] & 0x0f, 0x0f);

        // The next frame has the new setting.
        assert_eq!(first_sample(&mut encoder, &strongest), 0x0d);
    }

    #[test]
    fn a_target_going_away_is_a_plain_echo_when_only_approaching_ones_are_asked_for() {
        let (mut encoder, legend) = doppler_encoder();
        let approaching = legend.doppler_approaching.unwrap().0;
        let receding = legend.doppler_receding.unwrap().0;
        let controls = encoder.shared.controls.clone();
        controls.set(&ControlId::Doppler, 1., None).unwrap();
        encoder
            .shared
            .approaching_only
            .store(true, Ordering::Relaxed);

        assert_eq!(first_sample(&mut encoder, &[approaching; 1024]), 0x0f);
        assert_eq!(first_sample(&mut encoder, &[receding; 1024]), 0x0d);
    }

    #[test]
    fn a_moving_target_survives_the_shortening_of_a_spoke() {
        let (mut encoder, legend) = doppler_encoder();
        let controls = encoder.shared.controls.clone();
        controls.set(&ControlId::Doppler, 1., None).unwrap();
        let mut data = vec![legend.pixel_colors - 1; 4096];
        data[1] = legend.doppler_receding.unwrap().0;
        data[2] = legend.doppler_approaching.unwrap().0;

        assert_eq!(first_sample(&mut encoder, &data), 0x0f);
    }
}
