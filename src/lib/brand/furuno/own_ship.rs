//! The vessel's position, course and speed, as a NavNet display relays them.
//!
//! A DRS-NXT corrects its Doppler measurements for the vessel's own motion,
//! and switches Target Analyzer off within seconds when it stops hearing
//! these.

use chrono::{DateTime, Utc};
use std::time::Duration;

use super::protocol::{NMEA_ADDRESS, SENSOR_HEADER_LENGTH};
use super::relay::{Relay, degrees, nmea_sentence};
use crate::navdata::{external_course_and_speed, external_own_ship};
use crate::radar::GeoPosition;

pub(super) const RELAY: Relay = Relay {
    name: "position and speed",
    address: NMEA_ADDRESS,
    interval: Duration::from_secs(1),
    // The radar does without for 5 s, so mayara takes over in time, yet
    // lets a display miss a beat.
    display_hold: Duration::from_millis(2500),
    is_from_display: has_course_and_speed,
    frame: |sequence, _| {
        // Only a position that still comes in: a frozen one would have the
        // radar correct for motion that has ended.
        let (position, _) = external_own_ship()?;
        let (cog, sog) = external_course_and_speed();
        Some(own_ship_frame(sequence, &position, cog, sog, Utc::now()))
    },
};

const KNOTS_PER_MS: f64 = 3600. / 1852.;
const KMH_PER_MS: f64 = 3.6;

/// Resolution of a latitude or longitude, per minute of arc.
const FRACTIONS_PER_MINUTE: f64 = 10_000.;

/// Whether a frame holds a sentence with a valid course and speed. A radar
/// announces its own targets to this port as `$ARPA`, and must not pass for
/// a display; nor may a display that says it has no speed, as mayara would
/// then stay quiet while the radar hears none.
fn has_course_and_speed(frame: &[u8]) -> bool {
    frame
        .get(SENSOR_HEADER_LENGTH..)
        .unwrap_or_default()
        .split(|b| *b == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .any(carries_speed)
}

/// Whether a sentence is a VTG or RMC that holds a speed and does not mark it
/// invalid.
fn carries_speed(line: &str) -> bool {
    let body = line.trim_end().strip_prefix('$').unwrap_or_default();
    let fields: Vec<&str> = body
        .split('*')
        .next()
        .unwrap_or_default()
        .split(',')
        .collect();
    let field = |i: usize| fields.get(i).copied().unwrap_or_default();
    match fields[0].get(2..) {
        Some("VTG") => !field(5).is_empty() && field(9) != "N",
        Some("RMC") => field(2) == "A" && !field(7).is_empty(),
        _ => false,
    }
}

/// A position, and when there is a speed, the course and speed with it. A
/// VTG without a speed would tell the radar the vessel is at rest.
fn own_ship_frame(
    sequence: u8,
    position: &GeoPosition,
    cog: Option<f64>,
    sog: Option<f64>,
    now: DateTime<Utc>,
) -> Vec<u8> {
    let vtg = sog.map(|sog| vtg_sentence(cog, sog)).unwrap_or_default();
    sensor_frame(sequence, &gga_sentence(position, now), &vtg)
}

/// The header every NavNet packet opens with, then the sentences as text.
fn sensor_frame(sequence: u8, gga: &str, vtg: &str) -> Vec<u8> {
    let header: [u8; SENSOR_HEADER_LENGTH] = [0x01, sequence, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00];
    [&header, gga.as_bytes(), vtg.as_bytes()].concat()
}

/// `$IIGGA` for a position. mayara does not know the quality of the fix, so
/// it reports an ordinary one.
fn gga_sentence(position: &GeoPosition, now: DateTime<Utc>) -> String {
    nmea_sentence(&format!(
        "IIGGA,{}.{},{},{},1,08,1.0,0.0,M,0.0,M,,",
        now.format("%H%M%S"),
        now.timestamp_subsec_millis() / 100,
        coordinate(position.lat(), 2, ["N", "S"]),
        coordinate(position.lon(), 3, ["E", "W"]),
    ))
}

/// Degrees as `dddmm.mmmm,H`, with `width` digits for the whole degrees.
fn coordinate(degrees: f64, width: usize, [positive, negative]: [&str; 2]) -> String {
    let per_degree = 60. * FRACTIONS_PER_MINUTE;
    // Rounded once, as a whole, so that the minutes never show as 60.
    let fractions = (degrees.abs() * per_degree).round();
    let whole = (fractions / per_degree).floor();
    let minutes = (fractions - whole * per_degree) / FRACTIONS_PER_MINUTE;
    let hemisphere = if degrees < 0. { negative } else { positive };
    format!("{whole:0width$}{minutes:07.4},{hemisphere}")
}

/// `$IIVTG` for a true course in radians and a speed in m/s. A vessel at
/// rest often has no course, and then the field stays empty.
fn vtg_sentence(cog: Option<f64>, sog: f64) -> String {
    nmea_sentence(&format!(
        "IIVTG,{},T,,M,{:.2},N,{:.2},K,A",
        cog.map(degrees).unwrap_or_default(),
        sog * KNOTS_PER_MS,
        sog * KMH_PER_MS,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// TimeZero relaying a position, captured on UDP 10021.
    const CAPTURED: &[u8] = b"\x01\x47\x00\x01\x00\x00\x00\x00\
        $IIGGA,170424.5,1740.2408,S,17708.0129,E,2,,0.5,63.1049,M,53.9,M,,*58\r\n\
        $IIVTG,35.0,T,22.6,M,0.14,N,0.25,K,A*36\r\n";

    #[test]
    fn a_frame_matches_what_a_display_sends() {
        let sentences = std::str::from_utf8(&CAPTURED[SENSOR_HEADER_LENGTH..]).unwrap();
        let (gga, vtg) = sentences.split_at(sentences.find("$IIVTG").unwrap());
        assert_eq!(sensor_frame(0x47, gga, vtg), CAPTURED);

        for sentence in [gga, vtg] {
            let body = &sentence[1..sentence.find('*').unwrap()];
            assert_eq!(nmea_sentence(body), sentence);
        }
    }

    #[test]
    fn position_and_time_are_written_as_a_display_writes_them() {
        let at = Utc.with_ymd_and_hms(2026, 12, 16, 17, 4, 24).unwrap()
            + chrono::Duration::milliseconds(500);
        let fiji = GeoPosition::new(-(17. + 40.2408 / 60.), 177. + 8.0129 / 60.);
        let gga = gga_sentence(&fiji, at);
        assert!(
            gga.starts_with("$IIGGA,170424.5,1740.2408,S,17708.0129,E,1,08,"),
            "{gga}"
        );
    }

    #[test]
    fn a_coordinate_never_shows_sixty_minutes() {
        assert_eq!(coordinate(52.999_999_9, 2, ["N", "S"]), "5300.0000,N");
        assert_eq!(coordinate(-4.5, 3, ["E", "W"]), "00430.0000,W");
    }

    #[test]
    fn speed_is_sent_in_knots_and_kmh() {
        let vtg = vtg_sentence(Some(1.0), 10. / KNOTS_PER_MS);
        assert!(
            vtg.starts_with("$IIVTG,57.3,T,,M,10.00,N,18.52,K,A*"),
            "{vtg}"
        );
    }

    #[test]
    fn a_vessel_without_a_course_still_sends_its_speed() {
        let vtg = vtg_sentence(None, 0.);
        assert!(vtg.starts_with("$IIVTG,,T,,M,0.00,N,0.00,K,A*"), "{vtg}");
    }

    #[test]
    fn only_course_and_speed_count_as_a_display() {
        assert!(has_course_and_speed(CAPTURED));
        // What a radar itself sends to this port when it tracks targets.
        assert!(!has_course_and_speed(
            b"\x01\x30\x00\x01\x00\x00\x00\x00$ARPA,0,0,0016,0000,0016,\x01\x02"
        ));
        assert!(!has_course_and_speed(b"\x01\x00"));
    }

    /// A display that says it has no valid speed does not silence mayara.
    #[test]
    fn a_sentence_without_a_valid_speed_does_not_count_as_a_display() {
        let frame = |sentence: &str| {
            [
                &CAPTURED[..SENSOR_HEADER_LENGTH],
                nmea_sentence(sentence).as_bytes(),
            ]
            .concat()
        };
        assert!(has_course_and_speed(&frame(
            "GPRMC,170424,A,1740.24,S,17708.01,E,0.1,35.0,161226,,,A"
        )));
        assert!(!has_course_and_speed(&frame(
            "GPRMC,170424,V,1740.24,S,17708.01,E,0.1,35.0,161226,,,N"
        )));
        assert!(!has_course_and_speed(&frame(
            "GPRMC,170424,A,1740.24,S,17708.01,E,,,161226,,,A"
        )));
        assert!(!has_course_and_speed(&frame(
            "IIVTG,35.0,T,22.6,M,0.14,N,0.25,K,N"
        )));
        assert!(!has_course_and_speed(&frame("IIVTG,,T,,M,,N,,K,A")));
    }

    #[test]
    fn a_position_without_a_speed_is_sent_alone() {
        let at = Utc.with_ymd_and_hms(2026, 12, 17, 9, 0, 0).unwrap();
        let here = GeoPosition::new(53.17, 5.41);
        let text =
            |frame: Vec<u8>| String::from_utf8(frame[SENSOR_HEADER_LENGTH..].to_vec()).unwrap();

        let alone = text(own_ship_frame(1, &here, Some(1.0), None, at));
        assert!(
            alone.starts_with("$IIGGA,") && !alone.contains("VTG"),
            "{alone}"
        );

        let both = text(own_ship_frame(1, &here, None, Some(0.), at));
        assert!(
            both.contains("$IIGGA,") && both.contains("$IIVTG,,T,"),
            "{both}"
        );
    }
}
