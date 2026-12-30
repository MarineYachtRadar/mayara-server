//! Resampling a low-resolution radar picture onto a finer polar grid.
//!
//! A Raymarine Quantum sends 250 spokes of 252 samples a turn. Drawn cell for
//! cell, an echo is a stack of 1.44° wedges. Its own plotter resamples the
//! picture onto 2048 spokes × 1024 samples before drawing it. mayara does so
//! too, for every client at once, onto a grid that is a whole multiple of the
//! radar's so that every real spoke keeps its own angle.
//!
//! Only the picture sent to clients is resampled: target tracking, trails and
//! exclusion zones work on the spokes as the radar sent them. Clients get one
//! geometry, the finest grid, whatever is chosen. A coarser grid, the native
//! picture included, sends fewer spokes on it: the radar reports sparse
//! spokes, and a client fills each up to the next.
//!
//! As on the plotter, echo strength blends linearly in range and in angle,
//! between a spoke and the one after it. A legend index above the strength
//! levels, such as Doppler or a trail, is never blended into another colour:
//! a cell takes the nearest real cell's index when that is one, and counts it
//! as the strongest echo when blending its neighbours. The static background is
//! not blended either, but counts for its own strength.

use crate::protos::RadarMessage::radar_message::Spoke;

use super::Legend;
use super::spoke::GenericSpoke;

/// A polar grid: spokes a turn and samples a spoke.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Grid {
    pub(crate) spokes: u16,
    pub(crate) samples: usize,
}

/// How mayara resamples a radar's picture: the grid clients are told, and
/// the grid each choice of the image resolution control resamples onto;
/// `None` sends the spokes as they are.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Picture {
    pub(crate) grid: Grid,
    pub(crate) resolutions: &'static [(&'static str, Option<Grid>)],
}

pub(crate) struct SpokeResampler {
    native_spokes: u32,
    out_spokes: u32,
    /// The last real spoke, waiting for the one after it to blend with.
    held: Option<Spoke>,
}

impl SpokeResampler {
    /// Resample from `native_spokes` a turn onto angles counted in
    /// `out_spokes`, the spokes a turn clients are told.
    pub(crate) fn new(native_spokes: u16, out_spokes: u16) -> Self {
        SpokeResampler {
            native_spokes: native_spokes as u32,
            out_spokes: out_spokes as u32,
            held: None,
        }
    }

    /// Take a finished spoke, its angles counted in native spokes, and return
    /// the spokes it completes on the output angles. Without a grid it goes
    /// out as it is, at its own angle. On a grid it is blended with the spoke
    /// before it, so its own angles go out with the next one. The legend comes
    /// with each spoke: it can change after the radar is found.
    pub(crate) fn push(&mut self, spoke: Spoke, grid: Option<Grid>, legend: &Legend) -> Vec<Spoke> {
        let mut out = Vec::new();
        let Some(grid) = grid else {
            // A spoke still waiting from a grid just left goes out as it came
            if let Some(previous) = self.held.take() {
                out.push(self.at_own_angle(&previous, previous.data.clone()));
            }
            out.push(self.at_own_angle(&spoke, spoke.data.clone()));
            return out;
        };
        if let Some(previous) = self.held.take() {
            if self.follows(&previous, &spoke) {
                self.blend(&previous, &spoke.data, grid, legend, &mut out);
            } else {
                // Nothing to blend with across a missing spoke or a new range
                let alone = blend_cells(&previous.data, &previous.data, 0., grid.samples, legend);
                out.push(self.at_own_angle(&previous, alone));
            }
        }
        self.held = Some(spoke);
        out
    }

    fn follows(&self, previous: &Spoke, next: &Spoke) -> bool {
        next.angle == (previous.angle + 1) % self.native_spokes
            && next.range == previous.range
            && next.data.len() == previous.data.len()
    }

    fn at_own_angle(&self, spoke: &Spoke, data: GenericSpoke) -> Spoke {
        let angle = spoke.angle * self.out_spokes / self.native_spokes;
        self.output(spoke, angle, data)
    }

    /// A spoke on the output angle `angle`, with `data`, that carries the
    /// time, position and heading of the real spoke `from`.
    fn output(&self, from: &Spoke, angle: u32, data: GenericSpoke) -> Spoke {
        let mut spoke = from.clone();
        spoke.angle = angle;
        // The heading the real spoke was taken at, on the output angles
        spoke.bearing = from.bearing.map(|bearing| {
            let heading = (bearing + self.native_spokes - from.angle) % self.native_spokes;
            (heading * self.out_spokes / self.native_spokes + angle) % self.out_spokes
        });
        spoke.data = data;
        spoke
    }

    /// The grid's spokes from `previous` up to `next`, each at its angle on
    /// the output grid.
    fn blend(
        &self,
        previous: &Spoke,
        next: &[u8],
        grid: Grid,
        legend: &Legend,
        out: &mut Vec<Spoke>,
    ) {
        let native = self.native_spokes;
        let spokes = grid.spokes as u32;
        let a = previous.angle;
        let first = (a * spokes).div_ceil(native);
        let end = ((a + 1) * spokes).div_ceil(native);
        let step = self.out_spokes / spokes;
        for v in first..end {
            let t = (v * native - a * spokes) as f32 / spokes as f32;
            let data = blend_cells(&previous.data, next, t, grid.samples, legend);
            out.push(self.output(previous, (v % spokes) * step, data));
        }
    }
}

/// `samples` cells a fraction `t` of the way from spoke `a` to spoke `b`,
/// which have the same length.
fn blend_cells(a: &[u8], b: &[u8], t: f32, samples: usize, legend: &Legend) -> GenericSpoke {
    let n = a.len();
    if n == 0 {
        return GenericSpoke::new();
    }
    let strongest = legend.pixel_colors.saturating_sub(1);
    let strength = |v: u8| {
        legend
            .static_background_strength(v)
            .unwrap_or(v.min(strongest)) as f32
    };
    (0..samples)
        .map(|i| {
            let source =
                ((i as f32 + 0.5) * n as f32 / samples as f32 - 0.5).clamp(0., (n - 1) as f32);
            let j0 = source as usize;
            let j1 = (j0 + 1).min(n - 1);
            let f = source - j0 as f32;
            let corners = [
                (a[j0], (1. - t) * (1. - f)),
                (a[j1], (1. - t) * f),
                (b[j0], t * (1. - f)),
                (b[j1], t * f),
            ];
            let nearest = corners
                .iter()
                .fold(corners[0], |best, &c| if c.1 > best.1 { c } else { best })
                .0;
            if nearest >= legend.pixel_colors {
                return nearest;
            }
            let value: f32 = corners.iter().map(|&(v, w)| strength(v) * w).sum();
            (value + 0.5) as u8
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TargetMode;
    use crate::radar::build_legend;

    const NATIVE: u16 = 250;
    const OUT: u16 = 2000;
    const LEVELS: u8 = 128;

    fn legend() -> Legend {
        build_legend(
            &TargetMode::Arpa,
            1,
            false,
            LEVELS,
            crate::radar::StaticBackgroundLayout::Shades,
        )
    }

    const DOPPLER: u8 = 200;

    fn resampler() -> SpokeResampler {
        SpokeResampler::new(NATIVE, OUT)
    }

    fn spoke(angle: u32, range: u32, data: Vec<u8>) -> Spoke {
        let mut spoke = Spoke::new();
        spoke.angle = angle;
        spoke.range = range;
        spoke.time = Some(1000 + angle as u64);
        spoke.data = data;
        spoke
    }

    /// Every output angle of a turn, the number of times a spoke went out at
    /// it.
    fn coverage(grid: Option<Grid>) -> Vec<u32> {
        let mut resampler = resampler();
        let mut seen = vec![0; OUT as usize];
        // One spoke past the turn, which completes its last spoke
        for angle in (0..NATIVE as u32).chain([0]) {
            for out in resampler.push(spoke(angle, 1852, vec![10; 252]), grid, &legend()) {
                seen[out.angle as usize] += 1;
            }
        }
        seen
    }

    /// The native picture costs what it always did: each real spoke goes out
    /// once, as it came, at its angle on the output grid.
    #[test]
    fn native_sends_each_real_spoke_once_as_it_came() {
        assert_eq!(coverage(None).iter().sum::<u32>(), NATIVE as u32 + 1);

        let mut resampler = resampler();
        let sent = resampler.push(spoke(1, 1852, vec![1, 2, 3]), None, &legend());
        // 2000 / 250 is 8
        let mut expected = spoke(1, 1852, vec![1, 2, 3]);
        expected.angle = 8;
        assert_eq!(sent, [expected]);
    }

    /// A grid sends its own spokes a turn, once each, evenly over the output
    /// angles.
    #[test]
    fn a_grid_sends_its_own_spokes_once_a_turn() {
        for spokes in [1000, 2000] {
            let grid = Some(Grid {
                spokes,
                samples: 512,
            });
            let step = (OUT / spokes) as usize;
            for (angle, n) in coverage(grid).iter().enumerate() {
                assert_eq!(*n, (angle % step == 0) as u32, "{spokes}: {angle}");
            }
        }
    }

    #[test]
    fn a_spoke_waits_for_the_next_and_blends_into_it() {
        let grid = Some(Grid {
            spokes: 2000,
            samples: 4,
        });
        let mut resampler = resampler();
        assert!(
            resampler
                .push(spoke(0, 1852, vec![0; 4]), grid, &legend())
                .is_empty()
        );

        let sent = resampler.push(spoke(1, 1852, vec![100; 4]), grid, &legend());

        // The spokes from 0 up to 1, rising from the first to the second
        assert_eq!(sent.first().unwrap().data, [0; 4]);
        let rising: Vec<u8> = sent.iter().map(|s| s.data[0]).collect();
        assert!(rising.windows(2).all(|w| w[0] < w[1]), "{rising:?}");
        assert!(*rising.last().unwrap() < 100);
        // Each carries the time the first was taken at
        assert!(sent.iter().all(|s| s.time == Some(1000)));
    }

    /// The heading a spoke was taken at stays the same on the output angles:
    /// with the bow at 90°, every spoke of the turn is 90° off its bearing.
    #[test]
    fn a_resampled_spoke_keeps_the_heading_of_its_turn() {
        let east = NATIVE as u32 / 4;
        let grid = Some(Grid {
            spokes: 2000,
            samples: 2,
        });
        let mut resampler = resampler();
        for angle in [0, 1, 2] {
            let mut real = spoke(angle, 1852, vec![0; 2]);
            real.bearing = Some(east + angle);
            for out in resampler.push(real, grid, &legend()) {
                let heading = (out.bearing.unwrap() + OUT as u32 - out.angle) % OUT as u32;
                assert_eq!(heading, east * OUT as u32 / NATIVE as u32, "{}", out.angle);
            }
        }
    }

    #[test]
    fn range_resampling_ramps_between_samples() {
        assert_eq!(
            blend_cells(&[0, 100], &[0, 100], 0., 4, &legend()),
            [0, 25, 75, 100]
        );
        assert_eq!(blend_cells(&[7; 3], &[7; 3], 0.5, 9, &legend()), [7; 9]);
    }

    /// Doppler is a colour of its own: a cell takes it from the nearest real
    /// cell, or blends strengths with Doppler counted as the strongest echo.
    #[test]
    fn doppler_is_never_blended_into_another_colour() {
        let cells = blend_cells(&[0, DOPPLER, 0], &[0, DOPPLER, 0], 0., 12, &legend());

        assert!(cells.contains(&DOPPLER));
        assert!(
            cells.iter().all(|&c| c == DOPPLER || c < LEVELS),
            "{cells:?}"
        );
        // Next to the Doppler cell, the blend leans on it as a strong echo
        assert!(cells.iter().any(|&c| c > 0 && c < LEVELS));
    }

    #[test]
    fn a_spoke_waiting_when_the_grid_is_left_still_goes_out() {
        let grid = Some(Grid {
            spokes: 2000,
            samples: 4,
        });
        let mut resampler = resampler();
        resampler.push(spoke(0, 1852, vec![50; 2]), grid, &legend());

        let sent = resampler.push(spoke(1, 1852, vec![60; 2]), None, &legend());

        let angles: Vec<_> = sent.iter().map(|s| (s.angle, s.data.clone())).collect();
        assert_eq!(angles, [(0, vec![50, 50]), (8, vec![60, 60])]);
    }

    #[test]
    fn a_missing_spoke_or_a_new_range_is_not_blended_across() {
        let grid = Some(Grid {
            spokes: 2000,
            samples: 2,
        });
        for (angle, range) in [(2, 1852), (1, 3704)] {
            let mut resampler = resampler();
            resampler.push(spoke(0, 1852, vec![50; 2]), grid, &legend());

            let sent = resampler.push(spoke(angle, range, vec![100; 2]), grid, &legend());

            assert_eq!(sent, [spoke(0, 1852, vec![50, 50])]);
        }
    }

    /// A weak fixed echo beside open water does not smear a strong one.
    #[test]
    fn the_static_background_blends_by_its_strength() {
        let weakest = legend().static_background_range().start;
        let cells = blend_cells(&[0, weakest, 0], &[0, weakest, 0], 0., 12, &legend());
        assert!(cells.contains(&weakest));
        assert!(
            cells.iter().all(|&c| c == weakest || c <= LEVELS / 8),
            "{cells:?}"
        );
    }
}
