//! Fixed echoes of a stationary radar: land, piers, buoys, moored vessels.
//!
//! They come back in the same place sweep after sweep, so a map of how often
//! each spot returns an echo tells them from vessels under way. Target
//! tracking is not shown them: a passing vessel then neither loses its track
//! to a buoy nor becomes part of the quay's echo. Clients get them in colors of
//! their own.

use std::f64::consts::{PI, TAU};
use std::sync::{Arc, Mutex};

use crate::protos::RadarMessage::radar_message::Spoke;
use crate::radar::Legend;

/// The time over which a spot's echoes are averaged, and for which it is
/// watched before it can be fixed.
const LEARN_MS: u64 = 300_000;

/// The most one spoke can count for, so that the first one after a pause in
/// transmission does not outweigh what was learned before it.
const MAX_STEP_MS: u64 = 15_000;

/// Share of the time a spot returns an echo from which it is fixed. At
/// Lauwersoog spots with an echo in 8 of 10 sweeps make up over 80% of the
/// echo, and few lie between that and hardly ever.
const FIXED_SHARE: f32 = 0.7;

/// The most bearings a map tells apart: finer than any beam is wide.
const MAX_BEARINGS: usize = 2048;

/// Ranges whose map is kept, for a user who switches between a few.
const MAX_MAPS: usize = 4;

const FULL: f32 = u16::MAX as f32;
const FIXED: u16 = (FIXED_SHARE * FULL) as u16;

/// The water around one tracked target, as seen from the radar, and what the
/// target asks of the map there.
#[derive(Clone, Debug, PartialEq)]
pub struct HeldSpot {
    /// True bearing in radians
    pub bearing: f64,
    /// Distance from the antenna in meters
    pub distance: f64,
    /// Radius in meters
    pub radius: f64,
    /// Its vessel came from elsewhere: do not learn it as fixed where it
    /// stops, or its track would be lost there.
    pub unlearned: bool,
    /// The user acquired it: show it to tracking, fixed or not.
    pub visible: bool,
}

impl HeldSpot {
    /// Whether this spot covers the water at `distance` on the true bearing
    /// `bearing`.
    fn covers(&self, bearing: f64, distance: f64) -> bool {
        let aside = (bearing - self.bearing + PI).rem_euclid(TAU) - PI;
        (distance - self.distance).abs() <= self.radius && (aside * distance).abs() <= self.radius
    }
}

/// The held spots of one radar, which the tracker writes each revolution and
/// the radar reads.
#[derive(Clone, Debug, Default)]
pub struct HeldSpots(Arc<Mutex<Vec<HeldSpot>>>);

impl HeldSpots {
    pub(crate) fn set(&self, spots: Vec<HeldSpot>) {
        *self.0.lock().unwrap() = spots;
    }

    pub(crate) fn get(&self) -> Vec<HeldSpot> {
        self.0.lock().unwrap().clone()
    }
}

/// How often each spot returned an echo, at one range and spoke length.
struct EchoMap {
    range: u32,
    spoke_len: usize,
    /// Share of the time with an echo, 0..=[`FULL`], by bearing and sample.
    share: Vec<u16>,
    /// When each bearing was last seen, and for how long it has been watched.
    seen: Vec<Option<(u64, u64)>>,
}

impl EchoMap {
    fn new(range: u32, spoke_len: usize, bearings: usize) -> Self {
        EchoMap {
            range,
            spoke_len,
            share: vec![0; bearings * spoke_len],
            seen: vec![None; bearings],
        }
    }

    fn is_learned(&self, bearing: usize) -> bool {
        self.seen[bearing].is_some_and(|(_, watched)| watched >= LEARN_MS)
    }

    /// Whether the spot or one next to it is fixed: the edge of a fixed echo
    /// comes and goes.
    fn is_fixed(&self, bearing: usize, sample: usize) -> bool {
        let bearings = self.seen.len();
        let samples = sample.saturating_sub(1)..=(sample + 1).min(self.spoke_len - 1);
        [bearing + bearings - 1, bearing, bearing + 1]
            .iter()
            .any(|b| {
                let row = &self.share[(b % bearings) * self.spoke_len..][..self.spoke_len];
                row[samples.clone()].iter().any(|&share| share >= FIXED)
            })
    }

    /// Count a spoke at `time`. `has_echo` tells whether a sample has one,
    /// or `None` when it is to be left as it was.
    fn learn(&mut self, bearing: usize, time: u64, has_echo: impl Fn(usize) -> Option<bool>) {
        let (weight, watched) = match self.seen[bearing] {
            None => (1.0, 0),
            Some((last, watched)) => {
                let step = time.saturating_sub(last).min(MAX_STEP_MS);
                if step == 0 {
                    return;
                }
                let watched = (watched + step).min(LEARN_MS);
                (step as f32 / watched as f32, watched)
            }
        };
        self.seen[bearing] = Some((time, watched));
        let row = &mut self.share[bearing * self.spoke_len..][..self.spoke_len];
        for (sample, share) in row.iter_mut().enumerate() {
            let Some(has_echo) = has_echo(sample) else {
                continue;
            };
            let goal = if has_echo { FULL } else { 0.0 };
            let old = f32::from(*share);
            *share = (old + (goal - old) * weight).round() as u16;
        }
    }
}

/// Learns where the fixed echoes of one radar are, to hide them from target
/// tracking and give them their own color.
///
/// Each spoke is first given to [`learn`](Self::learn), which decides what
/// in it is fixed for the calls that follow.
pub(crate) struct FixedEchoes {
    spokes_per_revolution: usize,
    /// The most recently used first.
    maps: Vec<EchoMap>,
    /// Which samples of the last spoke learned lie on a fixed spot.
    fixed: Vec<bool>,
    /// Which of those the user acquired.
    acquired: Vec<bool>,
}

impl FixedEchoes {
    pub(crate) fn new(spokes_per_revolution: u16) -> Self {
        FixedEchoes {
            spokes_per_revolution: usize::from(spokes_per_revolution),
            maps: Vec::new(),
            fixed: Vec::new(),
            acquired: Vec::new(),
        }
    }

    /// Find the fixed spots under `spoke`, and learn from it. An echo is a
    /// sample of at least `strong_return`, the least that tracking looks at.
    ///
    /// A Doppler color does not keep a spot from being fixed: a stationary
    /// HALO marks the clutter around itself as moving in every sweep.
    pub(crate) fn learn(&mut self, spoke: &Spoke, held: Vec<HeldSpot>, strong_return: u8) {
        let spoke_len = spoke.data.len();
        self.fixed.clear();
        self.fixed.resize(spoke_len, false);
        self.acquired.clear();
        self.acquired.resize(spoke_len, false);
        if spoke_len == 0 || spoke.range == 0 {
            return;
        }
        let spokes = self.spokes_per_revolution;
        let bearings = spokes.min(MAX_BEARINGS);
        let bearing = spoke.angle as usize % spokes * bearings / spokes;

        let true_bearing = spoke.bearing.map(|b| f64::from(b) / spokes as f64 * TAU);
        let sample_m = f64::from(spoke.range) / spoke_len as f64;
        let is_held = |sample: usize, asks: fn(&HeldSpot) -> bool| {
            true_bearing.is_some_and(|b| {
                held.iter()
                    .any(|spot| asks(spot) && spot.covers(b, sample as f64 * sample_m))
            })
        };

        self.select_map(spoke.range, spoke_len, bearings);
        let map = &mut self.maps[0];
        if map.is_learned(bearing) {
            for (sample, &value) in spoke.data.iter().enumerate() {
                if value > 0 && map.is_fixed(bearing, sample) {
                    self.fixed[sample] = true;
                    self.acquired[sample] = is_held(sample, |spot| spot.visible);
                }
            }
        }
        map.learn(bearing, spoke.time.unwrap_or_default(), |sample| {
            (!is_held(sample, |spot| spot.unlearned)).then(|| spoke.data[sample] >= strong_return)
        });
    }

    /// The last spoke learned, as target tracking is to see it: without its
    /// fixed echoes, but for one the user acquired.
    pub(crate) fn hide(&self, spoke: &Spoke) -> Spoke {
        let mut seen = spoke.clone();
        for (sample, value) in seen.data.iter_mut().enumerate() {
            if self.fixed[sample] && !self.acquired[sample] {
                *value = 0;
            }
        }
        seen
    }

    /// Give the fixed echoes in `data`, of the last spoke learned, the shades
    /// of the static background.
    pub(crate) fn color(&self, data: &mut [u8], legend: &Legend) {
        for (value, _) in data
            .iter_mut()
            .zip(&self.fixed)
            .filter(|(_, fixed)| **fixed)
        {
            *value = legend.as_static_background(*value);
        }
    }

    /// Bring the map for this range to the front.
    fn select_map(&mut self, range: u32, spoke_len: usize, bearings: usize) {
        let known = self
            .maps
            .iter()
            .position(|m| m.range == range && m.spoke_len == spoke_len);
        match known {
            Some(0) => {}
            Some(i) => self.maps[..=i].rotate_right(1),
            None => {
                self.maps.truncate(MAX_MAPS - 1);
                self.maps
                    .insert(0, EchoMap::new(range, spoke_len, bearings));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TargetMode;
    use crate::radar::build_legend;

    const SPOKES: u16 = 360;
    const LEN: usize = 100;
    /// One sample is 10 m.
    const RANGE: u32 = 1000;
    const STRONG: u8 = 10;
    /// An echo mark of a Doppler class in [`legend`].
    const DOPPLER: u8 = 24;
    const SWEEP_MS: u64 = 2500;
    const LEARN_SWEEPS: u64 = LEARN_MS / SWEEP_MS + 1;

    /// A radar whose bow points north, looking at one bearing.
    struct Rig {
        fixed: FixedEchoes,
        time: u64,
        held: Vec<HeldSpot>,
        /// What clients see of the last spoke.
        drawn: Vec<u8>,
    }

    fn legend() -> Legend {
        build_legend(
            &TargetMode::Arpa,
            1,
            false,
            16,
            crate::radar::StaticBackgroundLayout::Shades,
        )
    }

    impl Rig {
        fn new() -> Self {
            Rig {
                fixed: FixedEchoes::new(SPOKES),
                time: 1_000_000,
                held: Vec::new(),
                drawn: Vec::new(),
            }
        }

        /// What tracking sees of the next sweep's spoke at `angle`.
        fn sweep_at(&mut self, angle: u32, range: u32, echoes: &[(usize, u8)]) -> Vec<u8> {
            self.time += SWEEP_MS;
            let mut data = vec![0; LEN];
            for &(sample, value) in echoes {
                data[sample] = value;
            }
            let spoke = Spoke {
                angle,
                bearing: Some(angle),
                range,
                time: Some(self.time),
                data,
                ..Default::default()
            };
            self.fixed.learn(&spoke, self.held.clone(), STRONG);
            self.drawn = spoke.data.clone();
            self.fixed.color(&mut self.drawn, &legend());
            self.fixed.hide(&spoke).data
        }

        fn sweep(&mut self, echoes: &[(usize, u8)]) -> Vec<u8> {
            self.sweep_at(90, RANGE, echoes)
        }

        fn sweeps(&mut self, count: u64, echoes: &[(usize, u8)]) {
            for _ in 0..count {
                self.sweep(echoes);
            }
        }
    }

    #[test]
    fn a_steady_echo_is_hidden_once_it_is_learned() {
        let mut rig = Rig::new();
        rig.sweeps(LEARN_SWEEPS - 1, &[(50, 15)]);
        assert_eq!(rig.sweep(&[(50, 15)])[50], 15, "still learning");
        assert_eq!(rig.sweep(&[(50, 15)])[50], 0);
    }

    #[test]
    fn a_steady_echo_is_hidden_though_it_has_a_doppler_colour() {
        let mut rig = Rig::new();
        rig.sweeps(LEARN_SWEEPS + 1, &[(50, DOPPLER)]);
        assert_eq!(rig.sweep(&[(50, DOPPLER)])[50], 0);
    }

    #[test]
    fn a_fixed_echo_is_drawn_as_static_background() {
        let mut rig = Rig::new();
        rig.sweeps(LEARN_SWEEPS, &[(50, 15)]);
        assert_eq!(rig.drawn[50], 15, "still learning");

        rig.sweep(&[(49, 1), (50, 15), (51, DOPPLER), (60, 15)]);
        let shades = legend().static_background_range();
        assert_eq!(rig.drawn[49], shades.start);
        assert_eq!(rig.drawn[50], shades.end - 1);
        assert_eq!(rig.drawn[51], DOPPLER, "a vessel passing");
        assert_eq!(rig.drawn[60], 15, "not fixed");
        assert_eq!(rig.drawn[48], 0, "no echo");
    }

    #[test]
    fn a_vessel_beside_a_fixed_echo_stays_visible() {
        let mut rig = Rig::new();
        rig.sweeps(LEARN_SWEEPS + 1, &[(50, 15)]);
        let seen = rig.sweep(&[(50, 15), (51, 15), (52, 15), (53, 15)]);
        assert_eq!(seen[50..54], [0, 0, 15, 15], "but for the edge");
        assert_eq!(rig.sweep_at(91, RANGE, &[(50, 15)])[50], 15, "unlearned");
    }

    #[test]
    fn an_echo_that_comes_and_goes_is_not_fixed() {
        let mut rig = Rig::new();
        for _ in 0..LEARN_SWEEPS {
            rig.sweep(&[(50, 15)]);
            rig.sweep(&[]);
        }
        assert_eq!(rig.sweep(&[(50, 15)])[50], 15);
    }

    #[test]
    fn a_spot_is_released_within_minutes_of_its_vessel_leaving() {
        let mut rig = Rig::new();
        rig.sweeps(LEARN_SWEEPS + 1, &[(50, 15)]);
        rig.sweeps(180_000 / SWEEP_MS, &[]);
        assert_eq!(rig.sweep(&[(50, 15)])[50], 15);
    }

    #[test]
    fn a_pause_does_not_release_a_spot() {
        let mut rig = Rig::new();
        rig.sweeps(LEARN_SWEEPS + 1, &[(50, 15)]);
        rig.time += 3_600_000;
        rig.sweep(&[]);
        assert_eq!(rig.sweep(&[(50, 15)])[50], 0);
    }

    #[test]
    fn each_range_keeps_its_own_map() {
        let mut rig = Rig::new();
        rig.sweeps(LEARN_SWEEPS + 1, &[(50, 15)]);
        assert_eq!(rig.sweep_at(90, 2 * RANGE, &[(50, 15)])[50], 15);
        assert_eq!(rig.sweep(&[(50, 15)])[50], 0, "kept meanwhile");
    }

    fn spot(distance: f64) -> HeldSpot {
        HeldSpot {
            bearing: PI / 2.0,
            distance,
            radius: 50.0,
            unlearned: false,
            visible: false,
        }
    }

    fn unlearned(distance: f64) -> HeldSpot {
        HeldSpot {
            unlearned: true,
            ..spot(distance)
        }
    }

    fn visible(distance: f64) -> HeldSpot {
        HeldSpot {
            visible: true,
            ..spot(distance)
        }
    }

    #[test]
    fn a_tracked_vessel_that_stops_is_not_learned() {
        let mut rig = Rig::new();
        rig.sweeps(LEARN_SWEEPS + 1, &[(40, 15)]);
        rig.held = vec![unlearned(500.0)];
        rig.sweeps(2 * LEARN_SWEEPS, &[(40, 15), (50, 15)]);
        let seen = rig.sweep(&[(40, 15), (50, 15)]);
        assert_eq!((seen[40], seen[50]), (0, 15), "the quay stays hidden");

        rig.held.clear();
        rig.sweeps(2 * LEARN_SWEEPS, &[(50, 15)]);
        assert_eq!(rig.sweep(&[(50, 15)])[50], 0, "once its track is gone");
    }

    #[test]
    fn a_fixed_echo_the_user_acquired_is_visible() {
        let mut rig = Rig::new();
        rig.sweeps(LEARN_SWEEPS + 1, &[(40, 15), (50, 15)]);
        rig.held = vec![visible(500.0)];
        let seen = rig.sweep(&[(40, 15), (50, 15)]);
        assert_eq!((seen[40], seen[50]), (0, 15));
    }

    #[test]
    fn a_held_spot_reaches_across_north() {
        let north = HeldSpot {
            bearing: 0.01,
            ..spot(1000.0)
        };
        assert!(north.covers(TAU - 0.02, 1000.0));
        assert!(!north.covers(TAU - 0.1, 1000.0));
        assert!(!north.covers(0.01, 1100.0));
    }
}
