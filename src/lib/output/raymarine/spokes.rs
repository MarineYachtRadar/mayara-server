//! Spokes of the emulated Quantum (`232.1.<n>.1:2574`).
//!
//! A Quantum sends 250 spokes a turn, each in a packet of its own, with runs
//! of equal samples shortened. Its spoke says how many of its samples fall
//! within the range the radar is set to, and that is the scale the plotter
//! draws it at: a spoke that reaches further than the range is drawn further.
//! Every spoke sent here has the shape a Quantum gives its longer ranges —
//! 252 samples, 168 of them within the range — whatever the source radar
//! sent.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::brand::raymarine::protocol::{
    DOPPLER_APPROACHING, DOPPLER_RECEDING, MSG_QUANTUM_SPOKE, QUANTUM_MAX_SPOKE_LEN,
    QUANTUM_SPOKES_PER_REVOLUTION, RLE_MARKER,
};
use crate::output::samples::{intensity_table, rescale};
use crate::output::stream::SpokeEncoder;
use crate::protos::RadarMessage::radar_message::Spoke;
use crate::radar::{Legend, RadarInfo};

use super::{Model, Shared, range_index_to_meters};

/// Samples of a spoke that fall within the range the radar is set to.
const RETURNS_PER_RANGE: usize = 168;

/// Header fields a Quantum sends the same in every spoke.
const COMPRESSED: u8 = 1;
const HEADER_UNKNOWN_7: u8 = 1;
const BITS_PER_SAMPLE: u8 = 8;
/// The range a spoke belongs to; a Q24C has the one, and the second of a
/// Q24D is not shown.
const CHANNEL: u8 = 0;

/// The strongest echo. The two values above it mark moving targets on a
/// Quantum that tells those apart.
const STRONGEST: u8 = 0xfd;

/// Runs from this length on are shortened: a run takes three bytes.
const SHORTEST_RUN: usize = 4;

/// Maps mayara legend indices to Quantum sample values while the radar
/// marks moving targets: echoes as [`samples`], and a moving target as the
/// value a Q24D has for its direction. The larger value is the target that
/// comes closer, so that one wins where several samples become one.
fn doppler_table(legend: &Legend) -> [u8; 256] {
    let mut table = samples(legend);
    let bands = [
        (legend.doppler_approaching, DOPPLER_APPROACHING),
        (legend.doppler_receding, DOPPLER_RECEDING),
    ];
    for (band, value) in bands {
        if let Some((first, count)) = band {
            for index in first..first.saturating_add(count) {
                table[index as usize] = value;
            }
        }
    }
    table
}

/// Maps mayara legend indices to Quantum sample values without moving
/// targets marked: those are strong echoes.
fn samples(legend: &Legend) -> [u8; 256] {
    let mut table = intensity_table(legend).map(|strength| strength.min(STRONGEST));
    for (first, count) in [legend.doppler_approaching, legend.doppler_receding]
        .into_iter()
        .flatten()
    {
        for index in first..first.saturating_add(count) {
            table[index as usize] = STRONGEST;
        }
    }
    table
}

/// Turns mayara spokes into Quantum spoke packets.
pub(super) struct Encoder {
    spokes_per_revolution: u32,
    /// Sample values with Doppler off, and with it on.
    intensity: [[u8; 256]; 2],
    /// Whether the spoke being gathered has moving targets marked.
    doppler: bool,
    shared: Arc<Shared>,
    sequence: u16,
    /// The range the spoke being gathered is scaled to, in meters.
    range_m: Option<u32>,
    /// The spoke being gathered: a radar with more than 250 spokes a turn
    /// has several that point the same way for a Quantum.
    gathered: Option<(u16, Vec<u8>)>,
}

impl Encoder {
    pub(super) fn new(spokes_per_revolution: u16, legend: &Legend, shared: Arc<Shared>) -> Self {
        let mut encoder = Self {
            spokes_per_revolution: 1,
            intensity: [[0; 256]; 2],
            doppler: false,
            shared,
            sequence: 0,
            range_m: None,
            gathered: None,
        };
        encoder.set_geometry(spokes_per_revolution, legend);
        encoder
    }

    fn set_geometry(&mut self, spokes_per_revolution: u16, legend: &Legend) {
        self.spokes_per_revolution = spokes_per_revolution.max(1) as u32;
        self.intensity = [samples(legend), doppler_table(legend)];
    }

    /// The direction of a spoke as a Quantum counts it: 250 to a turn, from
    /// astern.
    fn azimuth(&self, angle: u32) -> u16 {
        let spokes = QUANTUM_SPOKES_PER_REVOLUTION as u64;
        let ahead = angle as u64 * spokes / self.spokes_per_revolution as u64;
        ((ahead + spokes / 2) % spokes) as u16
    }

    fn next_sequence(&mut self) -> u16 {
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        sequence
    }
}

impl SpokeEncoder for Encoder {
    fn configure(&mut self, info: &RadarInfo) {
        self.set_geometry(info.picture_spokes(), &info.get_legend());
    }

    fn encode(&mut self, spoke: &Spoke, out: &mut VecDeque<Vec<u8>>) {
        let azimuth = self.azimuth(spoke.angle);
        if self
            .gathered
            .as_ref()
            .is_none_or(|(gathering, _)| *gathering != azimuth)
        {
            if let Some((azimuth, samples)) = self.gathered.take() {
                let sequence = self.next_sequence();
                out.push_back(packet(sequence, azimuth, &samples));
            }
            // The scale is the range the status reports, so the two are
            // read together, once a spoke sent.
            self.range_m = self.shared.range_index().and_then(range_index_to_meters);
            self.doppler = self.shared.model() == Model::Q24d && self.shared.doppler_on();
        }
        let Some(range_m) = self.range_m else {
            return;
        };

        let samples = rescale(
            &spoke.data,
            &self.intensity[usize::from(self.doppler)],
            spoke.range,
            range_m,
            QUANTUM_MAX_SPOKE_LEN,
            RETURNS_PER_RANGE,
        );
        match &mut self.gathered {
            // The strongest of the spokes that share a direction, so a buoy
            // that only one of them hit stays in the picture.
            Some((_, gathered)) => {
                for (kept, new) in gathered.iter_mut().zip(samples) {
                    *kept = (*kept).max(new);
                }
            }
            None => self.gathered = Some((azimuth, samples)),
        }
    }
}

/// One spoke as a Quantum sends it.
///
/// ```text
///   [0x280003: 4] [sequence: 2] [compressed: 1] [1: 1] [samples: 2]
///   [spokes a turn: 2] [bits a sample: 1] [channel: 1]
///   [samples within the range: 2] [azimuth: 2] [data length: 2] [data]
/// ```
fn packet(sequence: u16, azimuth: u16, samples: &[u8]) -> Vec<u8> {
    let data = compress(samples);
    let mut packet = MSG_QUANTUM_SPOKE.to_le_bytes().to_vec();
    packet.extend_from_slice(&sequence.to_le_bytes());
    packet.extend_from_slice(&[COMPRESSED, HEADER_UNKNOWN_7]);
    packet.extend_from_slice(&(samples.len() as u16).to_le_bytes());
    packet.extend_from_slice(&QUANTUM_SPOKES_PER_REVOLUTION.to_le_bytes());
    packet.extend_from_slice(&[BITS_PER_SAMPLE, CHANNEL]);
    let returns_per_range = RETURNS_PER_RANGE.min(samples.len()) as u16;
    packet.extend_from_slice(&returns_per_range.to_le_bytes());
    packet.extend_from_slice(&azimuth.to_le_bytes());
    packet.extend_from_slice(&(data.len() as u16).to_le_bytes());
    packet.extend_from_slice(&data);
    packet
}

/// Shorten runs of equal samples to `[marker, length, sample]`. A sample
/// that happens to be the marker goes as a run too, however short.
fn compress(samples: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(samples.len());
    for run in samples.chunk_by(|a, b| a == b) {
        let sample = run[0];
        for part in run.chunks(u8::MAX as usize) {
            if part.len() >= SHORTEST_RUN || sample == RLE_MARKER {
                data.extend_from_slice(&[RLE_MARKER, part.len() as u8, sample]);
            } else {
                data.extend(std::iter::repeat_n(sample, part.len()));
            }
        }
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TargetMode;
    use crate::output::raymarine::tests::{controls, hex};
    use crate::radar::default_legend;
    use crate::radar::settings::ControlId;

    const HEADER_LENGTH: usize = 20;
    const THREE_QUARTER_NM: u32 = 1389;

    /// An encoder for a radar the plotter is told is set to `range_m`.
    fn encoder(spokes_per_revolution: u16, range_m: u32) -> Encoder {
        let shared = Arc::new(Shared::new(controls(), Model::Q24c));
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

    fn field(packet: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes([packet[offset], packet[offset + 1]])
    }

    /// The samples of a spoke packet, as a plotter unpacks them.
    fn samples_of(packet: &[u8]) -> Vec<u8> {
        let data = &packet[HEADER_LENGTH..];
        assert_eq!(field(packet, 18) as usize, data.len());
        let mut samples = Vec::new();
        let mut at = 0;
        while at < data.len() {
            if data[at] == RLE_MARKER {
                samples.extend(std::iter::repeat_n(data[at + 2], data[at + 1] as usize));
                at += 3;
            } else {
                samples.push(data[at]);
                at += 1;
            }
        }
        assert_eq!(field(packet, 8) as usize, samples.len());
        samples
    }

    #[test]
    fn an_empty_spoke_is_a_real_quantums() {
        // From `bill-q24c-session.pcap.gz`: 208 samples, 92 of them within
        // the range, none with an echo.
        let real = hex("0300280000000101d000fa0008005c00f80003005cd000");
        let mut sent = packet(0, 0xf8, &[0; 208]);
        assert_eq!(field(&sent, 14), 168);
        sent[14..16].copy_from_slice(&92u16.to_le_bytes());
        assert_eq!(sent, real);
    }

    #[test]
    fn runs_are_shortened_and_the_marker_never_goes_bare() {
        let mut samples = vec![0; 300];
        samples.extend_from_slice(&[7, 7, 7, 9, RLE_MARKER, 200, 200, 200, 200]);

        let data = compress(&samples);
        assert_eq!(
            data,
            [
                [RLE_MARKER, 255, 0].as_slice(),
                &[RLE_MARKER, 45, 0],
                &[7, 7, 7, 9],
                &[RLE_MARKER, 1, RLE_MARKER],
                &[RLE_MARKER, 4, 200],
            ]
            .concat()
        );
    }

    /// A legend with two Doppler levels each way, and the first index of
    /// those that come closer and of those that go away.
    fn doppler_legend() -> (Legend, usize, usize) {
        let legend = default_legend(&TargetMode::None, 2, false, 16);
        let (approaching, _) = legend.doppler_approaching.unwrap();
        let (receding, _) = legend.doppler_receding.unwrap();
        (legend, approaching as usize, receding as usize)
    }

    #[test]
    fn an_echo_never_takes_a_moving_target_value() {
        let legend = default_legend(&TargetMode::None, 0, false, 16);
        let strongest = legend.pixel_colors as usize - 1;
        assert_eq!(samples(&legend)[strongest], STRONGEST);

        let (legend, ..) = doppler_legend();
        let strongest = legend.pixel_colors as usize - 1;
        assert_eq!(doppler_table(&legend)[strongest], STRONGEST);
    }

    #[test]
    fn moving_targets_take_a_q24ds_values_while_doppler_is_on() {
        let (legend, approaching, receding) = doppler_legend();

        let on = doppler_table(&legend);
        assert_eq!(on[approaching], DOPPLER_APPROACHING);
        assert_eq!(on[approaching + 1], DOPPLER_APPROACHING);
        assert_eq!(on[receding], DOPPLER_RECEDING);

        // Off, or on a Q24C, they are strong echoes.
        let off = samples(&legend);
        assert_eq!(off[approaching], STRONGEST);
        assert_eq!(off[receding], STRONGEST);
    }

    #[test]
    fn a_spoke_marks_moving_targets_only_on_a_q24d_with_doppler_on() {
        use crate::output::raymarine::tests::controls_with_doppler;

        let (legend, approaching, _) = doppler_legend();
        let sent = |model, doppler: f64| {
            let shared = Arc::new(Shared::new(controls_with_doppler(), model));
            let set = |id, value| shared.controls.set(&id, value, None).unwrap();
            set(ControlId::Range, THREE_QUARTER_NM as f64);
            set(ControlId::Doppler, doppler);
            let mut encoder = Encoder::new(250, &legend, shared.clone());
            let data = vec![approaching as u8; RETURNS_PER_RANGE];
            let packets = encode(
                &mut encoder,
                [
                    spoke(0, THREE_QUARTER_NM, &data),
                    spoke(1, THREE_QUARTER_NM, &data),
                ],
            );
            samples_of(&packets[0])[0]
        };

        assert_eq!(sent(Model::Q24d, 1.), DOPPLER_APPROACHING);
        assert_eq!(sent(Model::Q24d, 0.), STRONGEST);
        assert_eq!(sent(Model::Q24c, 1.), STRONGEST);
    }

    #[test]
    fn the_bow_is_half_a_turn_from_where_a_quantum_starts_counting() {
        let encoder = encoder(2048, THREE_QUARTER_NM);
        assert_eq!(encoder.azimuth(0), 125);
        assert_eq!(encoder.azimuth(1024), 0);
        assert_eq!(encoder.azimuth(2047), 124);
    }

    #[test]
    fn spokes_that_point_the_same_way_go_as_one_with_the_strongest_echoes() {
        let mut encoder = encoder(2048, THREE_QUARTER_NM);
        // 2048 spokes a turn make eight or nine for each of a Quantum's.
        let mut near = [0u8; 1024];
        near[100] = 15;
        let mut far = [0u8; 1024];
        far[400] = 15;

        let packets = encode(
            &mut encoder,
            [
                spoke(0, 2 * THREE_QUARTER_NM, &near),
                spoke(1, 2 * THREE_QUARTER_NM, &far),
                spoke(8, 2 * THREE_QUARTER_NM, &[0; 1024]),
                spoke(9, 2 * THREE_QUARTER_NM, &[0; 1024]),
            ],
        );
        assert_eq!(packets.len(), 1);
        let packet = &packets[0];
        assert_eq!(field(packet, 10), 250);
        assert_eq!(field(packet, 16), 125);
        let samples = samples_of(packet);
        assert_eq!(samples.iter().filter(|&&s| s > 0).count(), 2);
    }

    #[test]
    fn an_echo_is_sent_at_its_distance() {
        let mut encoder = encoder(250, THREE_QUARTER_NM);
        // A spoke that reaches twice the range, with an echo halfway the
        // range.
        let mut data = [0u8; 1024];
        data[256] = 15;

        let packets = encode(
            &mut encoder,
            [
                spoke(0, 2 * THREE_QUARTER_NM, &data),
                spoke(1, 2 * THREE_QUARTER_NM, &data),
            ],
        );
        let samples = samples_of(&packets[0]);
        assert_eq!(samples.len(), QUANTUM_MAX_SPOKE_LEN);
        assert_eq!(field(&packets[0], 14) as usize, RETURNS_PER_RANGE);
        let echo = samples.iter().position(|&s| s > 0).unwrap();
        assert_eq!(echo, RETURNS_PER_RANGE / 2);
        assert_eq!(samples[echo], STRONGEST);
    }

    #[test]
    fn a_spoke_that_ends_at_the_range_is_empty_beyond_it() {
        let mut encoder = encoder(250, THREE_QUARTER_NM);
        let data = [15u8; 512];

        let packets = encode(
            &mut encoder,
            [
                spoke(0, THREE_QUARTER_NM, &data),
                spoke(1, THREE_QUARTER_NM, &data),
            ],
        );
        let samples = samples_of(&packets[0]);
        assert!(samples[..RETURNS_PER_RANGE].iter().all(|&s| s > 0));
        assert!(samples[RETURNS_PER_RANGE..].iter().all(|&s| s == 0));
    }

    #[test]
    fn nothing_is_sent_until_the_radar_has_a_range() {
        let legend = default_legend(&TargetMode::None, 0, false, 16);
        let mut encoder =
            Encoder::new(250, &legend, Arc::new(Shared::new(controls(), Model::Q24c)));

        let packets = encode(
            &mut encoder,
            (0..5).map(|angle| spoke(angle, THREE_QUARTER_NM, &[15; 512])),
        );
        assert!(packets.is_empty());
    }

    #[test]
    fn spokes_are_numbered_in_the_order_sent() {
        let mut encoder = encoder(250, THREE_QUARTER_NM);
        let packets = encode(
            &mut encoder,
            (0..4).map(|angle| spoke(angle, THREE_QUARTER_NM, &[0; 512])),
        );
        let sequence: Vec<u16> = packets.iter().map(|packet| field(packet, 4)).collect();
        assert_eq!(sequence, [0, 1, 2]);
    }
}
