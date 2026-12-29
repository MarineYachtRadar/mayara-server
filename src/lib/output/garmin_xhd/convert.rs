//! Conversion of mayara spokes into Garmin xHD `0x0998` sweep packets.
//!
//! A spoke goes out as the radar sent it: at its own angle, with its own
//! number of samples. An xHD turns 1440 spokes of 695 samples, but the wire
//! format carries the angle in 1/8 degree and the sample count in each spoke,
//! and a GPSMAP draws whatever it is given — from a Quantum's 250 spokes a
//! turn to a Furuno's 8192 — filling in between spokes itself. Two things
//! are converted:
//!
//! * **Sample values.** mayara spokes carry legend indices, whose meaning
//!   depends on the radar's legend, while an xHD carries 8-bit echo strength.
//! * **Spoke length**, when it is more than the plotter draws.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::brand::garmin::protocol::{
    ANGLE_UNITS_PER_SPOKE, DOPPLER_APPROACHING_START, DOPPLER_RECEDING_START, MSG_SPOKE,
    SPOKE_HEADER_SIZE, SPOKES_PER_REVOLUTION,
};
use crate::output::samples::{echo_strengths, intensity_table};
use crate::output::stream::SpokeEncoder;
use crate::protos::RadarMessage::radar_message::Spoke;
use crate::radar::{Legend, RadarInfo};

use super::{RANGE_B, RangeIds, Shared};

/// The ranges an xHD offers, in meters: 1/8 NM to 48 NM. The plotter picks
/// what it shows from this list, so the emulated radar has to speak it too.
pub(super) const XHD_RANGES_M: &[u32] = &[
    232, 463, 926, 1389, 1852, 2778, 3704, 5556, 7408, 11112, 14816, 22224, 29632, 44448, 66672,
    88896,
];

/// Most samples a spoke may carry. A GPSMAP 723xsv draws spokes of 1024
/// samples and nothing at all of spokes of 1436 or more.
const MAX_SAMPLES: usize = 1024;

/// Angle units in a full turn: 1/8 degree.
const ANGLE_UNITS_PER_REVOLUTION: u64 = SPOKES_PER_REVOLUTION as u64 * ANGLE_UNITS_PER_SPOKE as u64;

/// `scan_length` header field, constant in every real xHD capture.
const SCAN_LENGTH: u16 = 0x02d3;

/// `fill_1` header field. Documented as padding, but a plotter fed zeroes here
/// locks up, so send what a real radar sends.
const FILL_1: u16 = 1;

/// `fills_4` header field, same story as [`FILL_1`].
const FILLS_4: u16 = 0x0108;

/// Return the xHD range-table entry closest to `meters`.
pub(super) fn nearest_xhd_range(meters: u32) -> u32 {
    XHD_RANGES_M
        .iter()
        .copied()
        .min_by_key(|&r| r.abs_diff(meters))
        .expect("xHD range table is not empty")
}

/// Sample values a Garmin radar keeps for each direction of movement while
/// MotionScope is on: eight strengths of it.
const DOPPLER_STRENGTHS: u8 = 8;

/// [`intensity_table`] with echo strength kept below the values a plotter
/// draws as moving targets, for a radar shown with MotionScope.
///
/// A GPSMAP draws the values from [`DOPPLER_RECEDING_START`] up in its
/// MotionScope colours whenever the radar claims MotionScope, switched on or
/// not: a Furuno's strongest echoes came out magenta with it off.
fn below_motionscope_table(legend: &Legend) -> [u8; 256] {
    let strongest_echo = (DOPPLER_RECEDING_START - 1) as u16;
    intensity_table(legend).map(|strength| {
        // Rounded up, so the weakest echo of a radar with many levels is
        // still one.
        (strength as u16 * strongest_echo).div_ceil(u8::MAX as u16) as u8
    })
}

/// Maps mayara legend indices to what a Garmin radar sends while MotionScope
/// is on: echo strength below [`DOPPLER_RECEDING_START`], and above it the
/// targets going away and, higher still, those coming closer.
///
/// The order matters beyond the plotter's colours: a spoke is shortened by
/// keeping the highest value of each group of samples, so a moving target
/// wins from the echo next to it, and an approaching one from a receding one.
fn motionscope_table(legend: &Legend) -> [u8; 256] {
    let mut table = below_motionscope_table(legend);

    let bands = [
        (legend.doppler_receding, DOPPLER_RECEDING_START),
        (legend.doppler_approaching, DOPPLER_APPROACHING_START),
    ];
    for (band, start) in bands {
        let Some((first, count)) = band else {
            continue;
        };
        let strongest = DOPPLER_STRENGTHS - 1;
        for level in 0..count {
            // The radar's levels spread over the eight; one level of movement
            // is the strongest.
            let strength = match count {
                1 => strongest,
                _ => (level as u16 * strongest as u16 / (count as u16 - 1)) as u8,
            };
            table[(first + level) as usize] = start + strength;
        }
    }
    table
}

/// Turns mayara spokes into xHD spoke packets.
pub(super) struct XhdEncoder {
    shared: Arc<Shared>,
    /// Which of the radar's ranges this is the picture of.
    ids: &'static RangeIds,
    spokes_per_revolution: u64,
    intensity: [u8; 256],
    /// What [`Self::intensity`] is for a radar shown with MotionScope, while
    /// it is off and while it is on.
    below_motionscope: [u8; 256],
    motionscope: [u8; 256],
}

impl XhdEncoder {
    pub(super) fn new(
        shared: Arc<Shared>,
        ids: &'static RangeIds,
        spokes_per_revolution: u16,
        legend: &Legend,
    ) -> Self {
        let mut encoder = Self {
            shared,
            ids,
            spokes_per_revolution: 1,
            intensity: [0; 256],
            below_motionscope: [0; 256],
            motionscope: [0; 256],
        };
        encoder.set_geometry(spokes_per_revolution, legend);
        encoder
    }

    fn set_geometry(&mut self, spokes_per_revolution: u16, legend: &Legend) {
        self.spokes_per_revolution = spokes_per_revolution.max(1) as u64;
        self.intensity = intensity_table(legend);
        self.below_motionscope = below_motionscope_table(legend);
        self.motionscope = motionscope_table(legend);
        self.shared.settle_doppler(legend);
    }
}

impl SpokeEncoder for XhdEncoder {
    fn configure(&mut self, info: &RadarInfo) {
        self.set_geometry(info.picture_spokes(), &info.get_legend());
    }

    fn encode(&mut self, spoke: &Spoke, out: &mut VecDeque<Vec<u8>>) {
        let both_ranges = self.shared.both_ranges();
        let second = std::ptr::eq(self.ids, &RANGE_B);
        let range = if second {
            // The plotter draws the second range only while it asked for it.
            if !both_ranges {
                return;
            }
            self.shared.second()
        } else {
            Some(self.shared.first())
        };
        let Some(range) = range else {
            return;
        };

        // The modulo also wraps an angle beyond a revolution — a radar that
        // reports more than it claims, or one whose spoke count changed
        // under us — before it is narrowed.
        let angle = (spoke.angle as u64 * ANGLE_UNITS_PER_REVOLUTION / self.spokes_per_revolution
            % ANGLE_UNITS_PER_REVOLUTION) as u16;
        let table = match (range.has_doppler(), range.doppler_on()) {
            (true, true) => &self.motionscope,
            (true, false) => &self.below_motionscope,
            (false, _) => &self.intensity,
        };
        let samples = echo_strengths(&spoke.data, table, MAX_SAMPLES);
        out.push_back(spoke_packet(
            angle,
            &samples,
            range.range_m(),
            spoke.range,
            SpokeRange {
                second,
                both_ranges,
            },
        ));
    }
}

/// Which range a spoke is of, as its header says it.
#[derive(Clone, Copy, Default)]
struct SpokeRange {
    second: bool,
    /// Whether the radar is sending both ranges. A Fantom sets this on the
    /// spokes of either range.
    both_ranges: bool,
}

/// Build one `0x0998` spoke packet.
///
/// `range_m` is the range the plotter shows, an entry of [`XHD_RANGES_M`].
/// `display_m` is the distance the samples cover, which is what the plotter
/// scales the image by. They differ on some radars: a Furuno keeps sweeping
/// past the selected range and delivers the overshoot.
///
/// ```text
///   [0]  u32 packet_type         0x0998
///   [4]  u32 payload_len
///   [8]  u16 fill_1              1
///   [10] u16 scan_length         0x02d3
///   [12] u16 angle               1/8 degree units, 0..11519
///   [14] u16 fill_2              0
///   [16] u32 range_meters        range the plotter displays
///   [20] u32 display_meters      distance the samples cover
///   [24] u8  range_indicator     0 = range A, 1 = range B
///   [25] u8  dual_range          1 while both ranges are sent
///   [26] u16 scan_length_bytes_s sample count
///   [28] u16 fills_4             0x0108
///   [30] u32 scan_length_bytes_i sample count again
///   [34] u16 fills_5             0
///   [36] u8  line_data[]
/// ```
fn spoke_packet(
    angle: u16,
    samples: &[u8],
    range_m: u32,
    display_m: u32,
    range: SpokeRange,
) -> Vec<u8> {
    let payload_len = (SPOKE_HEADER_SIZE - 8 + samples.len()) as u32;
    let mut packet = Vec::with_capacity(SPOKE_HEADER_SIZE + samples.len());

    packet.extend_from_slice(&MSG_SPOKE.to_le_bytes());
    packet.extend_from_slice(&payload_len.to_le_bytes());
    packet.extend_from_slice(&FILL_1.to_le_bytes());
    packet.extend_from_slice(&SCAN_LENGTH.to_le_bytes());
    packet.extend_from_slice(&angle.to_le_bytes());
    packet.extend_from_slice(&0u16.to_le_bytes()); // fill_2
    packet.extend_from_slice(&range_m.to_le_bytes());
    packet.extend_from_slice(&display_m.to_le_bytes());
    packet.push(u8::from(range.second));
    packet.push(u8::from(range.both_ranges));
    packet.extend_from_slice(&(samples.len() as u16).to_le_bytes());
    packet.extend_from_slice(&FILLS_4.to_le_bytes());
    packet.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    packet.extend_from_slice(&0u16.to_le_bytes()); // fills_5
    packet.extend_from_slice(samples);
    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TargetMode;
    use crate::output::garmin_xhd::tests::controls;
    use crate::radar::default_legend;
    use crate::radar::settings::ControlId;

    fn encoder(spokes_per_revolution: u16) -> XhdEncoder {
        let (shared, _echo_rx) = Shared::new(controls());
        let legend = default_legend(&TargetMode::None, 0, false, 16);
        XhdEncoder::new(
            Arc::new(shared),
            &crate::output::garmin_xhd::RANGE_A,
            spokes_per_revolution,
            &legend,
        )
    }

    /// An encoder for a radar with 16 echo strengths and `levels` levels of
    /// movement in each direction, and the legend it has.
    fn doppler_encoder(levels: u8, doppler_mode: f64) -> (XhdEncoder, Legend) {
        use crate::output::garmin_xhd::tests::controls_with_doppler;

        let (shared, _echo_rx) = Shared::new(controls_with_doppler());
        shared
            .controls
            .set(&ControlId::Doppler, doppler_mode, None)
            .unwrap();
        let legend = default_legend(&TargetMode::None, levels, false, 16);
        (
            XhdEncoder::new(
                Arc::new(shared),
                &crate::output::garmin_xhd::RANGE_A,
                1440,
                &legend,
            ),
            legend,
        )
    }

    fn samples(encoder: &mut XhdEncoder, data: &[u8]) -> Vec<u8> {
        encode(encoder, &spoke(0, 1852, data))[SPOKE_HEADER_SIZE..].to_vec()
    }

    #[test]
    fn moving_targets_go_out_in_the_bands_a_fantom_sends_them_in() {
        let (mut encoder, legend) = doppler_encoder(16, 1.0);
        let (approaching, levels) = legend.doppler_approaching.unwrap();
        let (receding, _) = legend.doppler_receding.unwrap();

        let sent = samples(
            &mut encoder,
            &[
                0,
                1,
                15,
                receding,
                receding + levels - 1,
                approaching,
                approaching + levels - 1,
            ],
        );
        assert_eq!(sent[0], 0);
        assert!(sent[1] > 0, "the weakest echo is still one");
        assert_eq!(sent[2], DOPPLER_RECEDING_START - 1, "the strongest echo");
        assert_eq!(sent[3], DOPPLER_RECEDING_START);
        assert_eq!(sent[4], DOPPLER_APPROACHING_START - 1);
        assert_eq!(sent[5], DOPPLER_APPROACHING_START);
        assert_eq!(sent[6], u8::MAX);
    }

    #[test]
    fn a_radar_with_one_level_of_movement_sends_the_strongest() {
        let (mut encoder, legend) = doppler_encoder(1, 1.0);
        let (approaching, _) = legend.doppler_approaching.unwrap();
        let (receding, _) = legend.doppler_receding.unwrap();

        let sent = samples(&mut encoder, &[receding, approaching]);
        assert_eq!(sent, [DOPPLER_APPROACHING_START - 1, u8::MAX]);
    }

    /// The plotter draws the top values in its MotionScope colours with
    /// MotionScope off too, so no echo may reach them. A moving target is
    /// then the strongest echo there is.
    #[test]
    fn echoes_stay_below_the_moving_target_values_with_motionscope_off() {
        let (mut encoder, legend) = doppler_encoder(16, 0.0);
        let (approaching, _) = legend.doppler_approaching.unwrap();
        let strongest = DOPPLER_RECEDING_START - 1;
        assert_eq!(
            samples(&mut encoder, &[0, 15, approaching]),
            [0, strongest, strongest]
        );
    }

    #[test]
    fn a_radar_without_doppler_uses_every_value_for_echo_strength() {
        let mut encoder = encoder(1440);
        assert_eq!(samples(&mut encoder, &[0, 15]), [0, u8::MAX]);
    }

    #[test]
    fn a_moving_target_survives_the_shortening_of_a_spoke() {
        let (mut encoder, legend) = doppler_encoder(16, 1.0);
        let (approaching, _) = legend.doppler_approaching.unwrap();

        let mut data = vec![15u8; MAX_SAMPLES * 2];
        data[MAX_SAMPLES] = approaching;
        let sent = samples(&mut encoder, &data);
        assert_eq!(sent.len(), MAX_SAMPLES);
        assert_eq!(sent[MAX_SAMPLES / 2], DOPPLER_APPROACHING_START);
    }

    /// The spokes of a radar's two ranges go out on one address, told apart
    /// by their header, and the second range only while the plotter shows it.
    #[test]
    fn the_second_range_is_sent_while_the_plotter_asks_for_both() {
        use crate::output::garmin_xhd::tests::shared_with_two_ranges;
        use crate::output::garmin_xhd::{RANGE_A, RANGE_B};
        use std::sync::atomic::Ordering;

        const RANGE_INDICATOR: usize = 24;
        const DUAL_RANGE: usize = 25;

        let (shared, second_controls, _echo_rx) = shared_with_two_ranges();
        second_controls.set(&ControlId::Range, 926., None).unwrap();
        let shared = Arc::new(shared);
        let legend = default_legend(&TargetMode::None, 0, false, 16);
        let mut first = XhdEncoder::new(shared.clone(), &RANGE_A, 1440, &legend);
        let mut second = XhdEncoder::new(shared.clone(), &RANGE_B, 1440, &legend);
        let spoke = spoke(0, 926, &[15; 8]);

        let mut out = VecDeque::new();
        second.encode(&spoke, &mut out);
        assert!(out.is_empty(), "one range asked for");
        let packet = encode(&mut first, &spoke);
        assert_eq!((packet[RANGE_INDICATOR], packet[DUAL_RANGE]), (0, 0));

        shared.both_ranges.store(true, Ordering::Relaxed);
        let packet = encode(&mut first, &spoke);
        assert_eq!((packet[RANGE_INDICATOR], packet[DUAL_RANGE]), (0, 1));
        let packet = encode(&mut second, &spoke);
        assert_eq!((packet[RANGE_INDICATOR], packet[DUAL_RANGE]), (1, 1));
        let range_m = u32::from_le_bytes(packet[16..20].try_into().unwrap());
        assert_eq!(range_m, 926, "the second range's own range");
    }

    fn spoke(angle: u32, range: u32, data: &[u8]) -> Spoke {
        let mut spoke = Spoke::new();
        spoke.angle = angle;
        spoke.range = range;
        spoke.data = data.to_vec();
        spoke
    }

    fn encode(encoder: &mut XhdEncoder, spoke: &Spoke) -> Vec<u8> {
        let mut out = VecDeque::new();
        encoder.encode(spoke, &mut out);
        assert_eq!(out.len(), 1, "one packet a spoke");
        out.pop_front().unwrap()
    }

    fn angle_of(packet: &[u8]) -> u16 {
        u16::from_le_bytes([packet[12], packet[13]])
    }

    fn sample_count_of(packet: &[u8]) -> usize {
        u16::from_le_bytes([packet[26], packet[27]]) as usize
    }

    #[test]
    fn nearest_range_snaps_to_the_table() {
        assert_eq!(nearest_xhd_range(3704), 3704);
        assert_eq!(nearest_xhd_range(6000), 5556);
        assert_eq!(nearest_xhd_range(7000), 7408);
        assert_eq!(nearest_xhd_range(0), 232);
        assert_eq!(nearest_xhd_range(u32::MAX), 88896);
    }

    #[test]
    fn a_spoke_keeps_its_own_angle_whatever_the_radar_turns() {
        for spokes in [250u16, 720, 1440, 2048, 4096, 8192] {
            let mut encoder = encoder(spokes);
            let astern = encode(&mut encoder, &spoke(spokes as u32 / 2, 3704, &[1; 64]));
            assert_eq!(
                angle_of(&astern),
                5760,
                "{spokes} spokes a turn: 180 degrees"
            );

            let last = encode(&mut encoder, &spoke(spokes as u32 - 1, 3704, &[1; 64]));
            assert!(angle_of(&last) < 11520, "{spokes} spokes a turn");
        }
    }

    #[test]
    fn an_angle_beyond_a_revolution_wraps_instead_of_truncating() {
        let mut encoder = encoder(2048);
        // 100000 x 11520 / 2048 = 562500, which wraps to 9540. Narrowing
        // before the wrap would give 38212, not an angle at all.
        let packet = encode(&mut encoder, &spoke(100_000, 3704, &[1; 64]));
        assert_eq!(angle_of(&packet), 9540);
    }

    #[test]
    fn a_spoke_keeps_its_own_length() {
        let mut encoder = encoder(250);
        let packet = encode(&mut encoder, &spoke(0, 3704, &[1; 252]));

        assert_eq!(packet.len(), SPOKE_HEADER_SIZE + 252);
        assert_eq!(sample_count_of(&packet), 252);
        assert_eq!(
            u32::from_le_bytes(packet[4..8].try_into().unwrap()) as usize,
            SPOKE_HEADER_SIZE - 8 + 252
        );
        assert_eq!(u32::from_le_bytes(packet[30..34].try_into().unwrap()), 252);
    }

    #[test]
    fn a_spoke_longer_than_the_plotter_draws_is_shortened() {
        let mut encoder = encoder(2048);
        let mut data = vec![0u8; 4096];
        data[3000] = 15;
        let packet = encode(&mut encoder, &spoke(0, 3704, &data));

        assert_eq!(sample_count_of(&packet), MAX_SAMPLES);
        assert_eq!(
            packet[SPOKE_HEADER_SIZE + 750],
            u8::MAX,
            "the echo survives"
        );
    }

    #[test]
    fn packet_carries_the_constants_a_plotter_insists_on() {
        let packet = encode(&mut encoder(1440), &spoke(0, 3704, &[0; 695]));

        assert_eq!(
            u32::from_le_bytes(packet[0..4].try_into().unwrap()),
            MSG_SPOKE
        );
        assert_eq!(
            u16::from_le_bytes(packet[8..10].try_into().unwrap()),
            FILL_1
        );
        assert_eq!(
            u16::from_le_bytes(packet[28..30].try_into().unwrap()),
            FILLS_4
        );
    }

    #[test]
    fn range_fields_keep_display_range_apart_from_selected_range() {
        let mut encoder = encoder(1440);
        encoder
            .shared
            .controls
            .set(&ControlId::Range, 5556., None)
            .unwrap();
        // A Furuno at 3 NM sweeps well past the range it displays.
        let packet = encode(&mut encoder, &spoke(0, 9902, &[1; 512]));

        assert_eq!(u32::from_le_bytes(packet[16..20].try_into().unwrap()), 5556);
        assert_eq!(u32::from_le_bytes(packet[20..24].try_into().unwrap()), 9902);
    }

    #[test]
    fn samples_become_echo_strengths() {
        let samples: Vec<u8> = (0..16).collect();
        let packet = encode(&mut encoder(1440), &spoke(0, 3704, &samples));

        let data = &packet[SPOKE_HEADER_SIZE..];
        assert_eq!(data[0], 0, "no return stays black");
        assert_eq!(
            data[15],
            u8::MAX,
            "the strongest index is the strongest echo"
        );
    }
}
