//! Navico HALO capability parsing from 0xC409 StateDataBlock.
//!
//! HALO radars broadcast a TLV-encoded capability advertisement that
//! tells us exactly what the hardware supports: available modes, level
//! counts for each control, instrumented range limits, and antenna type.
//!
//! Only HALO models send 0xC409 — BR24, 3G, and 4G do not.
//! Verified across all available recordings:
//! - BR24: no 0xC409 in any capture (br24-filtered, br24-full, br24_davy)
//! - 4G: no 0xC409 in any capture (4g-boot, 4g-heading, 4g-ranges-km)
//! - HALO20+, HALO24, HALO3006: 0xC409 present in all captures
//!   that include state reports

use strum::VariantNames;

use super::HaloMode;
use super::protocol::tlv;

/// In the use-modes TLV, the per-mode entry count follows the 4 byte mask
/// and 4 more bytes that are zero in every capture.
const USE_MODE_ENTRY_COUNT_OFFSET: usize = 8;
/// A per-mode entry is `[mode:u8][variants:u8][_:u16]`.
const USE_MODE_ENTRY_LEN: usize = 4;
/// The `tUseMode` variant byte that turns Bird into Bird+.
const BIRD_PLUS_VARIANT: u8 = 1;

/// Capabilities parsed from the 0xC409 TLV data block.
#[derive(Debug, Clone)]
pub(crate) struct NavicoCapabilities {
    /// Bitmask of supported use modes (from TLV type 2): bit n is `HaloMode` n.
    pub supported_modes_mask: u32,
    /// Variants of Bird mode, bit n for `tUseMode` variant n, from the
    /// per-mode entry for Bird in TLV type 2. Zero when there is none.
    pub bird_variants: u8,
    /// Bitmask of supported interference rejection levels (TLV type 3).
    pub interference_reject_mask: u8,
    /// Bitmask of supported noise rejection levels (TLV type 4).
    pub noise_reject_mask: u8,
    /// Bitmask of supported target boost levels (TLV type 5).
    pub target_boost_mask: u8,
    /// Bitmask of supported beam sharpening (target separation) levels (TLV type 7).
    pub beam_sharpening_mask: u8,
    /// Bitmask of supported fast scan (scan speed) levels (TLV type 8).
    pub scan_speed_mask: u8,
    /// Sidelobe gain minimum (TLV type 9).
    pub sidelobe_gain_min: u8,
    /// Sidelobe gain maximum (TLV type 9).
    pub sidelobe_gain_max: u8,
    /// Minimum instrumented range in decimeters (TLV type 11).
    pub instrumented_range_min_dm: u32,
    /// Maximum instrumented range in decimeters (TLV type 11).
    pub instrumented_range_max_dm: u32,
    /// Bitmask of supported local interference rejection levels (TLV type 12).
    pub local_interference_mask: u8,
    /// False when TLV type 5 flags target boost as unavailable.
    pub has_target_boost: bool,
    /// False when TLV type 12 flags local interference rejection as unavailable.
    pub has_local_interference_rejection: bool,
    /// True if the radar is a dome (vs open array) (TLV type 10).
    pub is_dome: bool,
}

/// Offset of the flags byte in a level feature, `[mask:u8][_:3B][flags:u8]`.
const LEVEL_FLAGS_OFFSET: usize = 4;
/// Level feature flag of a control the radar does not have. Every HALO
/// recorded sets it on target boost and local interference rejection, the
/// two controls that a HALO20+ ignores; a HALO20 also sets it on beam
/// sharpening and fast scan. The controls that the radar has carry 0x80
/// instead while they are adjustable and nothing while a use mode locks them.
const LEVEL_UNAVAILABLE: u8 = 0x20;

fn level_available(payload: &[u8]) -> bool {
    payload
        .get(LEVEL_FLAGS_OFFSET)
        .is_none_or(|flags| flags & LEVEL_UNAVAILABLE == 0)
}

impl NavicoCapabilities {
    /// Parse a 0xC409 StateDataBlock payload (after the 2-byte opcode header).
    pub(crate) fn parse(data: &[u8]) -> Self {
        let mut caps = NavicoCapabilities {
            supported_modes_mask: 0,
            bird_variants: 0,
            interference_reject_mask: 0,
            noise_reject_mask: 0,
            target_boost_mask: 0,
            beam_sharpening_mask: 0,
            scan_speed_mask: 0,
            sidelobe_gain_min: 0,
            sidelobe_gain_max: 255,
            instrumented_range_min_dm: 0,
            instrumented_range_max_dm: 0,
            local_interference_mask: 0,
            has_target_boost: true,
            has_local_interference_rejection: true,
            is_dome: true,
        };

        let mut offset = 0;
        while offset + 3 <= data.len() {
            let tlv_type = data[offset];
            // data[offset + 1] is reserved (always 0)
            let tlv_len = data[offset + 2] as usize;
            offset += 3;

            if offset + tlv_len > data.len() {
                log::warn!("TLV type {} truncated at offset {}", tlv_type, offset);
                break;
            }

            let payload = &data[offset..offset + tlv_len];
            offset += tlv_len;

            match tlv_type {
                tlv::SUPPORTED_USE_MODES if payload.len() >= 4 => {
                    caps.supported_modes_mask =
                        u32::from_le_bytes(payload[..4].try_into().unwrap());
                    caps.bird_variants = bird_variants(payload);
                }
                tlv::INTERFERENCE_REJECT if !payload.is_empty() => {
                    caps.interference_reject_mask = payload[0];
                }
                tlv::NOISE_REJECT if !payload.is_empty() => {
                    caps.noise_reject_mask = payload[0];
                }
                tlv::TARGET_BOOST if !payload.is_empty() => {
                    caps.target_boost_mask = payload[0];
                    caps.has_target_boost = level_available(payload);
                }
                tlv::BEAM_SHARPENING if !payload.is_empty() => {
                    caps.beam_sharpening_mask = payload[0];
                }
                tlv::FAST_SCAN if !payload.is_empty() => {
                    caps.scan_speed_mask = payload[0];
                }
                tlv::SIDELOBE_GAIN_RANGE if payload.len() >= 4 => {
                    caps.sidelobe_gain_min = payload[0];
                    caps.sidelobe_gain_max = payload[2];
                }
                tlv::SUPPORTED_ANTENNAS => {
                    // Dome sends a single 0x00 byte; open array sends count + sizes
                    caps.is_dome = payload.len() == 1 && payload[0] == 0x00;
                }
                tlv::INSTRUMENTED_RANGE if payload.len() >= 8 => {
                    caps.instrumented_range_min_dm =
                        u32::from_le_bytes(payload[..4].try_into().unwrap());
                    caps.instrumented_range_max_dm =
                        u32::from_le_bytes(payload[4..8].try_into().unwrap());
                }
                tlv::LOCAL_INTERFERENCE_REJECT if !payload.is_empty() => {
                    caps.local_interference_mask = payload[0];
                    caps.has_local_interference_rejection = level_available(payload);
                }
                tlv::STC_CURVE => {
                    // Parsed but not currently used for control gating
                }
                _ => {
                    log::trace!(
                        "TLV type {} len {} skipped: {:02X?}",
                        tlv_type,
                        tlv_len,
                        payload
                    );
                }
            }
        }

        log::debug!(
            "Capabilities: modes=[{}] interference_reject=0x{:02x} noise_reject=0x{:02x} \
             target_boost=0x{:02x} beam_sharpening=0x{:02x} scan_speed=0x{:02x} range={}-{}m \
             antenna={}",
            caps.offered_mode_names().join(", "),
            caps.interference_reject_mask,
            caps.noise_reject_mask,
            caps.target_boost_mask,
            caps.beam_sharpening_mask,
            caps.scan_speed_mask,
            caps.range_min_m(),
            caps.range_max_m(),
            if caps.is_dome { "dome" } else { "open array" },
        );

        caps
    }

    /// The `HaloMode` values the radar offers, bit n for mode n. Bird+ is
    /// not a use mode of its own but a variant of Bird, so it comes from
    /// Bird's per-mode entry rather than from the mask.
    pub(crate) fn offered_modes(&self) -> u8 {
        let bird_plus = HaloMode::BirdPlus as u32;
        let mut modes = (self.supported_modes_mask & ((1 << bird_plus) - 1)) as u8;
        if self.bird_variants & (1 << BIRD_PLUS_VARIANT) != 0 {
            modes |= 1 << bird_plus;
        }
        modes
    }

    fn offered_mode_names(&self) -> Vec<&'static str> {
        let offered = self.offered_modes();
        HaloMode::VARIANTS
            .iter()
            .enumerate()
            .filter(|(mode, _)| offered & (1 << mode) != 0)
            .map(|(_, name)| *name)
            .collect()
    }

    /// Instrumented range minimum in meters.
    pub(crate) fn range_min_m(&self) -> i32 {
        (self.instrumented_range_min_dm / 10) as i32
    }

    /// Instrumented range maximum in meters.
    pub(crate) fn range_max_m(&self) -> i32 {
        (self.instrumented_range_max_dm / 10) as i32
    }
}

/// The variants of Bird mode declared by the per-mode entries that may follow
/// the use-mode mask. Only a HALO3006 sends one, `05 03 00 00`, read as Bird
/// with variants 0 and 1, that is Bird and Bird+. Reading the value as a
/// variant bitmask is an inference from that one radar: a HALO20+, which
/// sends no entry, is offered no Bird+ by its MFD.
fn bird_variants(payload: &[u8]) -> u8 {
    let Some(&count) = payload.get(USE_MODE_ENTRY_COUNT_OFFSET) else {
        return 0;
    };
    payload[USE_MODE_ENTRY_COUNT_OFFSET + 1..]
        .as_chunks::<USE_MODE_ENTRY_LEN>()
        .0
        .iter()
        .take(count as usize)
        .find(|entry| entry[0] == HaloMode::Bird as u8)
        .map_or(0, |entry| entry[1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_empty() {
        let caps = NavicoCapabilities::parse(&[]);
        assert_eq!(caps.supported_modes_mask, 0);
        assert_eq!(caps.instrumented_range_min_dm, 0);
        assert!(caps.is_dome);
    }

    /// The HALO20+, HALO24 and HALO3006 declare 0x37: the five modes a B&G
    /// Zeus3 offers for a HALO20+, with Weather (mode 4) and without Buoy.
    #[test]
    fn mode_mask_bits_are_halo_mode_values() {
        let data = [0x02, 0x00, 0x04, 0x37, 0x00, 0x00, 0x00];
        let caps = NavicoCapabilities::parse(&data);
        assert_eq!(caps.supported_modes_mask, 0x37);
        assert_eq!(
            caps.offered_mode_names(),
            ["Custom", "Harbor", "Offshore", "Weather", "Bird"]
        );
    }

    /// A HALO20 has no Bird.
    #[test]
    fn halo20_mode_mask_has_no_bird() {
        let data = [0x02, 0x00, 0x04, 0x17, 0x00, 0x00, 0x00];
        let caps = NavicoCapabilities::parse(&data);
        assert_eq!(
            caps.offered_mode_names(),
            ["Custom", "Harbor", "Offshore", "Weather"]
        );
    }

    /// The use-mode TLV of a HALO3006, which adds a Bird entry with Bird+.
    #[test]
    fn bird_entry_with_variant_one_offers_bird_plus() {
        let data = [
            0x02, 0x00, 0x0d, 0x37, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x05, 0x03,
            0x00, 0x00,
        ];
        let caps = NavicoCapabilities::parse(&data);
        assert_eq!(caps.bird_variants, 0x03);
        assert_eq!(
            caps.offered_mode_names(),
            ["Custom", "Harbor", "Offshore", "Weather", "Bird", "Bird+"]
        );
    }

    #[test]
    fn entry_for_another_mode_does_not_offer_bird_plus() {
        let data = [
            0x02, 0x00, 0x0d, 0x37, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x04, 0x03,
            0x00, 0x00,
        ];
        let caps = NavicoCapabilities::parse(&data);
        assert_eq!(caps.bird_variants, 0);
        assert!(!caps.offered_mode_names().contains(&"Bird+"));
    }

    #[test]
    fn parse_instrumented_range() {
        // Type 11, reserved 0, length 8
        // min=500dm (50m), max=888960dm (88896m ≈ 48 NM)
        let mut data = vec![0x0B, 0x00, 0x08];
        data.extend_from_slice(&500u32.to_le_bytes());
        data.extend_from_slice(&888960u32.to_le_bytes());
        let caps = NavicoCapabilities::parse(&data);
        assert_eq!(caps.instrumented_range_min_dm, 500);
        assert_eq!(caps.instrumented_range_max_dm, 888960);
        assert_eq!(caps.range_min_m(), 50);
        assert_eq!(caps.range_max_m(), 88896);
    }

    #[test]
    fn parse_level_features() {
        // Byte0 is a bitmask of supported values.
        // IR: 0x0F=0b1111 → values 0,1,2,3
        // NR: 0x07=0b0111 → values 0,1,2
        // FS: 0x0F=0b1111 → values 0,1,2,3
        let data = [
            0x03, 0x00, 0x05, 0x0F, 0x00, 0x00, 0x83, 0x80, // IR: mask 0x0F
            0x04, 0x00, 0x05, 0x07, 0x00, 0x00, 0x03, 0x00, // NR: mask 0x07
            0x08, 0x00, 0x05, 0x0F, 0x00, 0x00, 0x82, 0x80, // FS: mask 0x0F
        ];
        let caps = NavicoCapabilities::parse(&data);
        assert_eq!(caps.interference_reject_mask, 0x0F);
        assert_eq!(caps.noise_reject_mask, 0x07);
        assert_eq!(caps.scan_speed_mask, 0x0F);
    }

    /// Target boost and local interference rejection as every HALO recorded
    /// declares them, flagged unavailable, next to an interference rejection
    /// that the radar has.
    #[test]
    fn level_flagged_unavailable_is_not_offered() {
        let data = [
            0x03, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x83, 0x80, // IR
            0x05, 0x00, 0x05, 0x07, 0x00, 0x00, 0x02, 0x20, // target boost
            0x0c, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x03, 0x20, // local IR
        ];
        let caps = NavicoCapabilities::parse(&data);
        assert!(!caps.has_target_boost);
        assert!(!caps.has_local_interference_rejection);
        assert_eq!(caps.interference_reject_mask, 0x0f);
    }

    /// A level that a use mode locks, flags 0x00, is still there.
    #[test]
    fn level_locked_by_mode_is_offered() {
        let data = [
            0x05, 0x00, 0x05, 0x07, 0x00, 0x00, 0x02, 0x00, // target boost
            0x0c, 0x00, 0x05, 0x0f, 0x00, 0x00, 0x83, 0x80, // local IR
        ];
        let caps = NavicoCapabilities::parse(&data);
        assert!(caps.has_target_boost);
        assert!(caps.has_local_interference_rejection);
    }

    #[test]
    fn parse_dome_antenna() {
        let data = [0x0A, 0x00, 0x01, 0x00]; // Type 10, len 1, payload 0x00
        let caps = NavicoCapabilities::parse(&data);
        assert!(caps.is_dome);
    }

    #[test]
    fn parse_open_array_antenna() {
        // Type 10, len 5: count=2, sizes=[1800mm, 2400mm]
        let data = [0x0A, 0x00, 0x05, 0x02, 0x08, 0x07, 0x60, 0x09];
        let caps = NavicoCapabilities::parse(&data);
        assert!(!caps.is_dome);
    }

    #[test]
    fn unknown_types_skipped() {
        // Type 99 (unknown), len 3, some payload, followed by type 2
        let data = [
            0x63, 0x00, 0x03, 0xAA, 0xBB, 0xCC, // unknown type 99
            0x02, 0x00, 0x04, 0x37, 0x00, 0x00, 0x00, // modes
        ];
        let caps = NavicoCapabilities::parse(&data);
        assert_eq!(caps.supported_modes_mask, 0x37);
    }
}
