//! Turning mayara's spoke samples into the echo strengths a plotter draws.

use crate::radar::Legend;

/// Maps mayara legend indices to echo strength, 0..=255.
///
/// Legend indices below `pixel_colors` are echo strengths on a scale the radar
/// chose, and scale linearly onto 0..=255. Above that sit the Doppler classes
/// and the target history, which is no echo and maps to nothing. The static
/// background is echo that mayara gave its own color: it keeps its strength.
pub(super) fn intensity_table(legend: &Legend) -> [u8; 256] {
    let mut table = [0u8; 256];

    let top = legend.pixel_colors.saturating_sub(1);
    if top > 0 {
        for (index, entry) in table
            .iter_mut()
            .enumerate()
            .take(legend.pixel_colors as usize)
        {
            *entry = (index * u8::MAX as usize / top as usize) as u8;
        }
    }

    for index in legend.static_background_range() {
        if let Some(strength) = legend.static_background_strength(index) {
            table[index as usize] = table[strength as usize];
        }
    }

    // Where the radar posed as has no Doppler, a moving target has to be
    // shown as an echo. Approaching and receding targets are solid returns; the
    // rain class that Furuno's NXT reports is a soft one, and painting it at
    // full strength would turn a rain shower into a coastline.
    let bands = [
        (legend.doppler_approaching, u8::MAX),
        (legend.doppler_receding, u8::MAX),
        (
            legend.doppler_rain,
            table[legend.medium_return.min(top) as usize],
        ),
    ];
    for (band, intensity) in bands {
        if let Some((first, count)) = band {
            for index in first..first.saturating_add(count) {
                table[index as usize] = intensity;
            }
        }
    }

    table
}

/// Map `samples` through `intensity`, shortened to at most `max_len` samples.
pub(super) fn echo_strengths(samples: &[u8], intensity: &[u8; 256], max_len: usize) -> Vec<u8> {
    resample(samples, intensity, samples.len().min(max_len))
}

/// Map `samples` through `intensity` onto exactly `len` samples.
///
/// Shortening takes the strongest sample of each group rather than one
/// arbitrary member of it: a buoy is one or two samples wide, and picking a
/// neighbour instead drops it from the picture. Lengthening repeats samples.
pub(super) fn resample(samples: &[u8], intensity: &[u8; 256], len: usize) -> Vec<u8> {
    if samples.is_empty() {
        return vec![0; len];
    }
    (0..len)
        .map(|i| {
            let start = i * samples.len() / len;
            let end = ((i + 1) * samples.len() / len).max(start + 1);
            samples[start..end]
                .iter()
                .map(|&v| intensity[v as usize])
                .max()
                .unwrap_or(0)
        })
        .collect()
}

/// Map `samples`, which cover `spoke_range_m`, onto `len` samples of which
/// the first `within` cover `range_m`.
///
/// A plotter that draws a spoke by how many of its samples fall within the
/// range it shows gets echoes at their true distance this way, whatever
/// distance the radar's own spokes cover. Where the radar's spoke ends
/// before the plotter's does, the rest is empty.
pub(super) fn rescale(
    samples: &[u8],
    intensity: &[u8; 256],
    spoke_range_m: u32,
    range_m: u32,
    len: usize,
    within: usize,
) -> Vec<u8> {
    let mut scaled = vec![0; len];
    // How many of the radar's samples the plotter's spoke reaches over.
    let wanted = (samples.len() as u64 * range_m as u64 * len as u64)
        .checked_div(spoke_range_m as u64 * within as u64)
        .unwrap_or_default() as usize;
    if wanted == 0 {
        return scaled;
    }
    if wanted <= samples.len() {
        scaled.copy_from_slice(&resample(&samples[..wanted], intensity, len));
    } else {
        let covered = len * samples.len() / wanted;
        scaled[..covered].copy_from_slice(&resample(samples, intensity, covered));
    }
    scaled
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TargetMode;
    use crate::radar::{StaticBackgroundLayout, build_legend, default_legend};

    fn legend(pixel_values: u8, doppler_levels: u8) -> Legend {
        default_legend(&TargetMode::None, doppler_levels, false, pixel_values)
    }

    #[test]
    fn legend_indices_scale_onto_the_full_intensity_range() {
        let table = intensity_table(&legend(16, 0));
        assert_eq!(table[0], 0, "no return stays black");
        assert_eq!(
            table[15],
            u8::MAX,
            "the strongest index is the strongest echo"
        );
        assert!(table[7] > table[3]);
    }

    #[test]
    fn doppler_targets_become_strong_echoes() {
        let legend = legend(16, 4);
        let (first, count) = legend.doppler_approaching.expect("doppler legend");
        let table = intensity_table(&legend);
        assert_eq!(table[(first + count - 1) as usize], u8::MAX);
    }

    #[test]
    fn the_static_background_keeps_its_strength() {
        let legend = build_legend(
            &TargetMode::Arpa,
            0,
            false,
            16,
            StaticBackgroundLayout::Shades,
        );
        let table = intensity_table(&legend);
        let shades: Vec<u8> = legend
            .static_background_range()
            .map(|i| table[i as usize])
            .collect();
        assert!(shades[0] > 0, "{shades:?}");
        assert!(shades.is_sorted_by(|a, b| a < b), "{shades:?}");
        assert_eq!(shades.last(), Some(&u8::MAX));
    }

    #[test]
    fn target_trails_are_not_echoes() {
        let legend = default_legend(&TargetMode::Trails, 0, false, 16);
        let table = intensity_table(&legend);
        assert!(
            table[legend.pixel_colors as usize..]
                .iter()
                .all(|&v| v == 0)
        );
    }

    #[test]
    fn a_spoke_that_fits_keeps_its_length() {
        let table = intensity_table(&legend(16, 0));
        assert_eq!(echo_strengths(&[0, 15, 0], &table, 1024), vec![0, 255, 0]);
        assert!(echo_strengths(&[], &table, 1024).is_empty());
    }

    #[test]
    fn shortening_keeps_the_strongest_sample() {
        let table = intensity_table(&legend(16, 0));
        // One strong sample among 2048, twice what fits: it has to survive.
        let mut samples = vec![0u8; 2048];
        samples[1001] = 15;

        let out = echo_strengths(&samples, &table, 1024);
        assert_eq!(out.len(), 1024);
        assert_eq!(out[500], u8::MAX);
        assert_eq!(out.iter().filter(|&&v| v > 0).count(), 1);
    }

    #[test]
    fn a_short_spoke_is_stretched_to_the_length_asked_for() {
        let table = intensity_table(&legend(16, 0));
        assert_eq!(resample(&[0, 15], &table, 4), vec![0, 0, u8::MAX, u8::MAX]);
        assert_eq!(resample(&[], &table, 3), vec![0, 0, 0]);
    }
}
