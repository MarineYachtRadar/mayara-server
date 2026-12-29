//! Reads the NMEA 0183 sentences mayara has a use for: the position, heading,
//! course and speed of our own vessel, and the AIS reports that place and
//! name other vessels.
//!
//! Values are handed over in the units the sentence states them in, so the
//! names say degrees, knots or km/h; nothing here judges whether a value is
//! possible. A sentence mayara has no use for is [`Error::Unsupported`].

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// One sentence, read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Sentence {
    Rmc(Rmc),
    Gll(Gll),
    Gga(Gga),
    Hdt(Hdt),
    Vtg(Vtg),
    Ais(AisReport),
    /// One part of an AIS message whose other parts have yet to come.
    AisPart,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Error {
    /// A sentence mayara has no use for.
    Unsupported,
    /// The checksum does not match what was received.
    Corrupt(String),
    /// The sentence does not read as the kind it says it is.
    Invalid(String),
}

/// Recommended minimum navigation data.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Rmc {
    /// Whether the receiver has a fix (`A`) or warns it has none (`V`);
    /// `None` when it does not say.
    pub active: Option<bool>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub sog_knots: Option<f64>,
    /// Course over ground, degrees true.
    pub cog_true: Option<f64>,
}

/// Geographic position.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Gll {
    /// Whether the position is valid (`A`) or not (`V`); `None` when the
    /// sentence does not say.
    pub valid: Option<bool>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
}

/// GPS fix data.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Gga {
    /// Whether the receiver reports a fix of any kind.
    pub has_fix: bool,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
}

/// Heading, degrees true. Also what a `$PASHR` attitude report gives.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Hdt {
    pub heading_true: Option<f64>,
}

/// Course and speed over ground.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Vtg {
    /// Course over ground, degrees true.
    pub cog_true: Option<f64>,
    pub sog_knots: Option<f64>,
    pub sog_kph: Option<f64>,
}

/// What one AIS message says of a vessel: where it is, what it is, or both.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AisReport {
    pub mmsi: u32,
    /// A report of our own transponder (`VDO`), not of a vessel it heard.
    pub own_vessel: bool,
    /// `None` when the message carries no position, or says it has none.
    pub position: Option<AisPosition>,
    pub particulars: Option<AisParticulars>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AisPosition {
    pub latitude: f64,
    pub longitude: f64,
    /// Course over ground, degrees true.
    pub cog_true: Option<f64>,
    pub sog_knots: Option<f64>,
    /// Heading, degrees true.
    pub heading_true: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct AisParticulars {
    pub name: Option<String>,
    /// Length overall, metres.
    pub length: Option<f64>,
    /// Beam, metres.
    pub beam: Option<f64>,
}

/// Reads sentences one at a time, keeping the parts of AIS messages that
/// span several until the last one comes. Sentences of different devices
/// need a parser each, or one device's part completes another's message.
#[derive(Debug, Default)]
pub(crate) struct Parser {
    ais_parts: VecDeque<AisParts>,
}

/// The parts received so far of an AIS message sent in several sentences.
#[derive(Debug)]
struct AisParts {
    key: AisPartsKey,
    /// When the first of these parts came in.
    started: Instant,
    /// The payload of each part, by its place in the message.
    parts: Vec<Option<String>>,
    /// The fill bits of the last part.
    fill: usize,
}

/// What tells the multi-sentence messages of one device apart.
#[derive(Debug, PartialEq)]
struct AisPartsKey {
    own_vessel: bool,
    sequence: String,
    channel: String,
}

/// How many AIS messages may be waiting for the rest of their parts at once. A
/// receiver interleaves at most one per channel; the rest is headroom for
/// messages that lost a part.
const MAX_AIS_MESSAGES_IN_PARTS: usize = 8;
/// The most sentences one AIS message is sent in; the sentence format has
/// one digit for it.
const MAX_AIS_PARTS: u8 = 9;
/// How long the parts of an AIS message wait for the rest. A receiver sends
/// them straight after each other; parts further apart belong to different
/// messages that happen to share a sequence number.
const AIS_PARTS_LIFETIME: Duration = Duration::from_secs(5);

/// The longest sentence that is read. The standard allows 82 characters and
/// some equipment goes a little over; a line far longer is not a sentence,
/// and its parts must not be kept waiting as if it were.
const MAX_SENTENCE_LENGTH: usize = 255;

impl Parser {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Read one sentence. Anything before its `$` or `!` is skipped, which
    /// lets a tag block come first. A checksum is checked when present.
    pub(crate) fn parse(&mut self, line: &str) -> Result<Sentence, Error> {
        self.parse_at(line, Instant::now())
    }

    fn parse_at(&mut self, line: &str, now: Instant) -> Result<Sentence, Error> {
        let start = line
            .find(['$', '!'])
            .ok_or_else(|| Error::Invalid("no sentence found".to_string()))?;
        let sentence = &line[start..];
        if sentence.len() > MAX_SENTENCE_LENGTH {
            self.forget_ais_message_of(sentence);
            return Err(Error::Invalid(format!(
                "sentence of {} characters is too long",
                sentence.len()
            )));
        }
        let (body, checksummed) = checked_body(sentence)?;
        let fields: Vec<&str> = body.split(',').collect();
        if fields.len() < 2 {
            return Err(Error::Invalid("sentence has no fields".to_string()));
        }
        let address = fields[0];
        if !address[1..].chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(Error::Invalid(format!("invalid sentence type {address}")));
        }
        let encapsulated = address.starts_with('!');
        match (encapsulated, formatter(&address[1..])) {
            (false, "RMC") => rmc(&fields).map(Sentence::Rmc),
            (false, "GLL") => gll(&fields).map(Sentence::Gll),
            (false, "GGA") => gga(&fields).map(Sentence::Gga),
            (false, "HDT") => hdt(&fields).map(Sentence::Hdt),
            (false, "VTG") => Ok(Sentence::Vtg(vtg(&fields))),
            // A proprietary sentence has no talker to vouch for it, so it is
            // only believed with a checksum.
            (false, ATTITUDE_REPORT) if checksummed => pashr(&fields).map(Sentence::Hdt),
            (true, "VDM") => self.ais(&fields, false, now),
            (true, "VDO") => self.ais(&fields, true, now),
            _ => Err(Error::Unsupported),
        }
    }

    /// Drop the parts that wait for the AIS message `sentence` says it is a
    /// part of. A sentence that is not read still marks a next message
    /// under its key, so what waited there must not be completed.
    fn forget_ais_message_of(&mut self, sentence: &str) {
        const COUNT: usize = 1;
        const SEQUENCE: usize = 3;
        const CHANNEL: usize = 4;
        // The key is read from what lies before the checksum, as it is in a
        // sentence that is read; the checksum itself is not looked at.
        let body = sentence
            .rfind('*')
            .map_or(sentence, |star| &sentence[..star]);
        let head: Vec<&str> = body.split(',').take(CHANNEL + 1).collect();
        // The count is read as `ais` reads it: "01" is a single part too,
        // which is no part of any message that waits.
        let single_part = head
            .get(COUNT)
            .is_some_and(|count| count.parse() == Ok(1u8));
        if head.len() <= CHANNEL || !head[0].starts_with('!') || single_part {
            return;
        }
        let own_vessel = match formatter(&head[0][1..]) {
            "VDM" => false,
            "VDO" => true,
            _ => return,
        };
        let key = AisPartsKey {
            own_vessel,
            sequence: head[SEQUENCE].to_string(),
            channel: head[CHANNEL].to_string(),
        };
        self.ais_parts.retain(|message| message.key != key);
    }

    fn ais(&mut self, fields: &[&str], own_vessel: bool, now: Instant) -> Result<Sentence, Error> {
        const COUNT: usize = 1;
        const NUMBER: usize = 2;
        const SEQUENCE: usize = 3;
        const CHANNEL: usize = 4;
        const PAYLOAD: usize = 5;
        const FILL_BITS: usize = 6;

        let key = AisPartsKey {
            own_vessel,
            sequence: field(fields, SEQUENCE).to_string(),
            channel: field(fields, CHANNEL).to_string(),
        };
        let count = required_number::<u8>(fields, COUNT);
        let checked = count.clone().and_then(|count| {
            let number: u8 = required_number(fields, NUMBER)?;
            if count == 0 || count > MAX_AIS_PARTS || number == 0 || number > count {
                return Err(Error::Invalid(format!(
                    "AIS part {number} of {count} is not possible"
                )));
            }
            let fill = fill_bits(fields, FILL_BITS)?;
            // Only the last part may end in bits that fill up its last
            // character.
            if number < count && fill != 0 {
                return Err(Error::Invalid(format!(
                    "AIS part {number} of {count} ends in {fill} fill bits"
                )));
            }
            Ok((count, number, fill))
        });
        let payload = field(fields, PAYLOAD);
        let (count, number, fill) = match checked {
            Ok((1, _, fill)) => return ais_message(payload, fill, own_vessel),
            Ok(checked) => checked,
            Err(error) => {
                // A damaged part still marks a next message under its key,
                // so what waited there must not be completed by its parts.
                if count != Ok(1) {
                    self.ais_parts.retain(|message| message.key != key);
                }
                return Err(error);
            }
        };
        self.ais_parts
            .retain(|message| now.duration_since(message.started) < AIS_PARTS_LIFETIME);

        let place = usize::from(number - 1);
        // The parts of a message may come in any order. A part that does
        // not fit what waits under its key, or that is already there,
        // belongs to a next message: what waited lost a part.
        let waiting = self
            .ais_parts
            .iter()
            .position(|message| message.key == key)
            .filter(|&waiting| {
                let parts = &self.ais_parts[waiting].parts;
                let fits = parts.len() == usize::from(count) && parts[place].is_none();
                if !fits {
                    self.ais_parts.remove(waiting);
                }
                fits
            });
        let waiting = waiting.unwrap_or_else(|| {
            if self.ais_parts.len() >= MAX_AIS_MESSAGES_IN_PARTS {
                self.ais_parts.pop_front();
            }
            self.ais_parts.push_back(AisParts {
                key,
                started: now,
                parts: vec![None; usize::from(count)],
                fill: 0,
            });
            self.ais_parts.len() - 1
        });
        let message = &mut self.ais_parts[waiting];
        message.parts[place] = Some(payload.to_string());
        if number == count {
            message.fill = fill;
        }
        if message.parts.iter().any(Option::is_none) {
            return Ok(Sentence::AisPart);
        }
        let complete = self.ais_parts.remove(waiting).expect("found above");
        let payload: String = complete.parts.into_iter().flatten().collect();
        ais_message(&payload, complete.fill, own_vessel)
    }
}

/// How many bits at the end of a payload only fill up its last character.
/// An empty field means none.
fn fill_bits(fields: &[&str], index: usize) -> Result<usize, Error> {
    let fill = number::<usize>(fields, index)?.unwrap_or(0);
    if fill >= AisBits::BITS_PER_CHARACTER {
        return Err(Error::Invalid(format!(
            "an AIS payload cannot end in {fill} fill bits"
        )));
    }
    Ok(fill)
}

/// Whether the sentence in `line` has a checksum, and one that matches. One
/// in a tag block before the sentence says nothing about the sentence.
pub(crate) fn has_checksum(line: &str) -> bool {
    line.find(['$', '!'])
        .is_some_and(|start| matches!(checked_body(&line[start..]), Ok((_, true))))
}

/// The sentence without its checksum, and whether it had one that matched.
/// A sentence without a checksum, or with one cut short, is taken as it is.
fn checked_body(sentence: &str) -> Result<(&str, bool), Error> {
    const CHECKSUM_DIGITS: usize = 2;
    let Some(star) = sentence.rfind('*') else {
        return Ok((sentence, false));
    };
    let body = &sentence[..star];
    let Some(given) = sentence.get(star + 1..star + 1 + CHECKSUM_DIGITS) else {
        return Ok((body, false));
    };
    // The checksum covers what lies between the `$` or `!` and the `*`.
    let calculated = body.bytes().skip(1).fold(0, |sum, byte| sum ^ byte);
    if u8::from_str_radix(given, 16) != Ok(calculated) {
        return Err(Error::Corrupt(format!(
            "checksum is {calculated:02X}, not {given}"
        )));
    }
    Ok((body, true))
}

/// The `$PASHR` attitude report: the one proprietary sentence read here.
const ATTITUDE_REPORT: &str = "PASHR";

/// The three letters that say what a sentence holds, without the two of the
/// talker that sent it. Any two letters do for a talker, a `P` first
/// included, which some devices send; only the attitude report is told
/// apart as the proprietary sentence it is.
fn formatter(address: &str) -> &str {
    const TALKER: usize = 2;
    const FORMATTER: usize = 3;
    if address.len() == TALKER + FORMATTER && address != ATTITUDE_REPORT {
        &address[TALKER..]
    } else {
        address
    }
}

fn field<'a>(fields: &[&'a str], index: usize) -> &'a str {
    fields.get(index).copied().unwrap_or_default()
}

/// A numeric field: `None` when it is empty or absent, an error when it
/// holds something else than a number.
fn number<T: std::str::FromStr>(fields: &[&str], index: usize) -> Result<Option<T>, Error> {
    match field(fields, index) {
        "" => Ok(None),
        text => text
            .parse()
            .map(Some)
            .map_err(|_| Error::Invalid(format!("field {index} is not a number: {text}"))),
    }
}

fn required_number<T: std::str::FromStr>(fields: &[&str], index: usize) -> Result<T, Error> {
    number(fields, index)?.ok_or_else(|| Error::Invalid(format!("field {index} is empty")))
}

/// A latitude or longitude written as degrees and minutes run together
/// (`ddmm.mmm`), in degrees; negative in the second of the two hemispheres.
fn coordinate(
    fields: &[&str],
    index: usize,
    [positive, negative]: [&str; 2],
) -> Result<Option<f64>, Error> {
    const MINUTES_PER_DEGREE: f64 = 60.0;
    // The whole degrees are what stands before the two digits of minutes.
    const DEGREES_DIVISOR: f64 = 100.0;
    let Some(value) = number::<f64>(fields, index)? else {
        return Ok(None);
    };
    if value < 0.0 {
        return Err(Error::Invalid(format!(
            "{value} is negative; the hemisphere says which side"
        )));
    }
    let degrees = (value / DEGREES_DIVISOR).floor();
    let minutes = value - degrees * DEGREES_DIVISOR;
    if !(0.0..MINUTES_PER_DEGREE).contains(&minutes) {
        return Err(Error::Invalid(format!("{value} holds {minutes} minutes")));
    }
    let value = degrees + minutes / MINUTES_PER_DEGREE;
    match field(fields, index + 1) {
        hemisphere if hemisphere == positive => Ok(Some(value)),
        hemisphere if hemisphere == negative => Ok(Some(-value)),
        other => Err(Error::Invalid(format!("{other} is no hemisphere"))),
    }
}

fn latitude(fields: &[&str], index: usize) -> Result<Option<f64>, Error> {
    coordinate(fields, index, ["N", "S"])
}

fn longitude(fields: &[&str], index: usize) -> Result<Option<f64>, Error> {
    coordinate(fields, index, ["E", "W"])
}

fn rmc(fields: &[&str]) -> Result<Rmc, Error> {
    const STATUS: usize = 2;
    const LATITUDE: usize = 3;
    const LONGITUDE: usize = 5;
    const SPEED: usize = 7;
    const COURSE: usize = 8;
    Ok(Rmc {
        active: match field(fields, STATUS) {
            "A" => Some(true),
            "V" => Some(false),
            "" => None,
            other => return Err(Error::Invalid(format!("RMC status {other} is unknown"))),
        },
        latitude: latitude(fields, LATITUDE)?,
        longitude: longitude(fields, LONGITUDE)?,
        sog_knots: number(fields, SPEED)?,
        cog_true: number(fields, COURSE)?,
    })
}

fn gll(fields: &[&str]) -> Result<Gll, Error> {
    const LATITUDE: usize = 1;
    const LONGITUDE: usize = 3;
    const STATUS: usize = 6;
    Ok(Gll {
        latitude: latitude(fields, LATITUDE)?,
        longitude: longitude(fields, LONGITUDE)?,
        valid: match field(fields, STATUS) {
            "A" => Some(true),
            "V" => Some(false),
            _ => None,
        },
    })
}

fn gga(fields: &[&str]) -> Result<Gga, Error> {
    const LATITUDE: usize = 2;
    const LONGITUDE: usize = 4;
    const QUALITY: usize = 6;
    /// The fix qualities the standard defines, from a plain GPS fix up to
    /// simulation. Zero and anything beyond mean no fix.
    const FIX_QUALITIES: std::ops::RangeInclusive<u8> = 1..=8;
    Ok(Gga {
        latitude: latitude(fields, LATITUDE)?,
        longitude: longitude(fields, LONGITUDE)?,
        has_fix: number::<u8>(fields, QUALITY)?
            .is_some_and(|quality| FIX_QUALITIES.contains(&quality)),
    })
}

fn hdt(fields: &[&str]) -> Result<Hdt, Error> {
    const HEADING: usize = 1;
    const REFERENCE: usize = 2;
    const TRUE: &str = "T";
    // A sender that leaves the reference out is believed; one that names
    // another reference is not giving a true heading.
    let reference = field(fields, REFERENCE);
    if !reference.is_empty() && reference != TRUE {
        return Err(Error::Invalid(format!(
            "heading is relative to {reference}, not true north"
        )));
    }
    Ok(Hdt {
        heading_true: number(fields, HEADING)?,
    })
}

/// VTG is read leniently: a field that is no number is as good as empty, as
/// older talkers write other things in them.
fn vtg(fields: &[&str]) -> Vtg {
    const COURSE_TRUE: usize = 1;
    const SPEED_KNOTS: usize = 5;
    const SPEED_KPH: usize = 7;
    let lenient = |index| number(fields, index).ok().flatten();
    Vtg {
        cog_true: lenient(COURSE_TRUE),
        sog_knots: lenient(SPEED_KNOTS),
        sog_kph: lenient(SPEED_KPH),
    }
}

/// The heading of a `$PASHR` attitude report. Other sentences of that name
/// exist; only the one that marks its heading as true is read.
fn pashr(fields: &[&str]) -> Result<Hdt, Error> {
    const HEADING: usize = 2;
    const HEADING_KIND: usize = 3;
    if field(fields, HEADING_KIND) != "T" {
        return Err(Error::Unsupported);
    }
    Ok(Hdt {
        heading_true: number(fields, HEADING)?,
    })
}

/// The bits of an AIS message, most significant first.
struct AisBits(Vec<bool>);

impl AisBits {
    const BITS_PER_CHARACTER: usize = 6;

    /// Undo the armouring that packs six bits into each printable character
    /// of the payload, and leave off the `fill` bits that only complete its
    /// last character.
    fn from_payload(payload: &str, fill: usize) -> Result<Self, Error> {
        let mut bits = Vec::with_capacity(payload.len() * Self::BITS_PER_CHARACTER);
        for character in payload.bytes() {
            let value = match character {
                b'0'..=b'W' => character - b'0',
                b'`'..=b'w' => character - b'`' + 40,
                _ => {
                    return Err(Error::Invalid(format!(
                        "AIS payload holds an invalid character: {payload}"
                    )));
                }
            };
            bits.extend(
                (0..Self::BITS_PER_CHARACTER)
                    .rev()
                    .map(|bit| value >> bit & 1 == 1),
            );
        }
        bits.truncate(bits.len().saturating_sub(fill));
        Ok(Self(bits))
    }

    fn require(&self, bits: usize) -> Result<(), Error> {
        if self.0.len() < bits {
            return Err(Error::Invalid(format!(
                "AIS message of {} bits is too short",
                self.0.len()
            )));
        }
        Ok(())
    }

    /// An unsigned number. Bits beyond the end read as zero, as a
    /// transponder may leave off the padding of a message's last field.
    fn unsigned(&self, start: usize, length: usize) -> u32 {
        (start..start + length).fold(0, |value, index| {
            value << 1 | u32::from(self.0.get(index).copied().unwrap_or(false))
        })
    }

    /// A two's complement number.
    fn signed(&self, start: usize, length: usize) -> i32 {
        let unused = u32::BITS - length as u32;
        (self.unsigned(start, length) << unused) as i32 >> unused
    }

    /// Text of `characters` six-bit characters, without the `@` and spaces
    /// that pad it.
    fn text(&self, start: usize, characters: usize) -> Option<String> {
        const FIRST_LETTER_CODES: u32 = 32;
        const LETTER_OFFSET: u32 = 64;
        let text: String = (0..characters)
            .map(|index| {
                self.unsigned(
                    start + index * Self::BITS_PER_CHARACTER,
                    Self::BITS_PER_CHARACTER,
                )
            })
            .take_while(|&code| code != 0)
            .filter_map(|code| {
                char::from_u32(if code < FIRST_LETTER_CODES {
                    code + LETTER_OFFSET
                } else {
                    code
                })
            })
            .collect();
        let text = text.trim_end();
        (!text.is_empty()).then(|| text.to_string())
    }
}

/// Where the fields of a position report start. Class A and class B reports
/// hold the same fields, a few bits apart.
struct PositionLayout {
    speed: usize,
    longitude: usize,
    latitude: usize,
    course: usize,
    heading: usize,
    /// The bits a report must have to hold all of the above.
    length: usize,
}

const CLASS_A_POSITION: PositionLayout = PositionLayout {
    speed: 50,
    longitude: 61,
    latitude: 89,
    course: 116,
    heading: 128,
    length: 137,
};
const CLASS_B_POSITION: PositionLayout = PositionLayout {
    speed: 46,
    longitude: 57,
    latitude: 85,
    course: 112,
    heading: 124,
    length: 133,
};

/// Where the four distances from the antenna to the hull's ends and sides
/// start; they follow each other.
struct DimensionsLayout(usize);

const MESSAGE_TYPE_BITS: usize = 6;
const MMSI_START: usize = 8;
const MMSI_BITS: usize = 30;
const NAME_CHARACTERS: usize = 20;

fn ais_message(payload: &str, fill: usize, own_vessel: bool) -> Result<Sentence, Error> {
    let bits = AisBits::from_payload(payload, fill)?;
    bits.require(MMSI_START + MMSI_BITS)?;
    let mmsi = bits.unsigned(MMSI_START, MMSI_BITS);
    let (position, particulars) = match bits.unsigned(0, MESSAGE_TYPE_BITS) {
        // Class A position reports.
        1..=3 => (ais_position(&bits, &CLASS_A_POSITION)?, None),
        // Class A static and voyage data.
        5 => {
            const NAME: usize = 112;
            const DIMENSIONS: DimensionsLayout = DimensionsLayout(240);
            bits.require(DIMENSIONS.end())?;
            (
                None,
                Some(ais_particulars(&bits, Some(NAME), Some(&DIMENSIONS))),
            )
        }
        // Class B position report.
        18 => (ais_position(&bits, &CLASS_B_POSITION)?, None),
        // Extended class B position report: a position as in the plain one,
        // with name and size, sent when a base station asks for it.
        19 => {
            const NAME: usize = 143;
            const DIMENSIONS: DimensionsLayout = DimensionsLayout(271);
            bits.require(DIMENSIONS.end())?;
            (
                ais_position(&bits, &CLASS_B_POSITION)?,
                Some(ais_particulars(&bits, Some(NAME), Some(&DIMENSIONS))),
            )
        }
        // Class B static data, sent as two messages: the name, and the rest.
        24 => (None, Some(ais_class_b_static(&bits, mmsi)?)),
        _ => return Err(Error::Unsupported),
    };
    Ok(Sentence::Ais(AisReport {
        mmsi,
        own_vessel,
        position,
        particulars,
    }))
}

fn ais_position(bits: &AisBits, layout: &PositionLayout) -> Result<Option<AisPosition>, Error> {
    const SPEED_BITS: usize = 10;
    const LONGITUDE_BITS: usize = 28;
    const LATITUDE_BITS: usize = 27;
    const COURSE_BITS: usize = 12;
    const HEADING_BITS: usize = 9;
    /// Positions are sent in 1/10000 of a minute.
    const POSITION_UNITS_PER_DEGREE: f64 = 600_000.0;
    /// Speed and course are sent in tenths, of a knot and of a degree.
    const TENTHS: f64 = 0.1;
    /// Values from here up mean "not available". The speed just below it
    /// means "102.2 knots or more".
    const NO_SPEED: u32 = 1023;
    const NO_COURSE: u32 = 3600;
    const NO_HEADING: u32 = 360;
    const MAX_LATITUDE: f64 = 90.0;
    const MAX_LONGITUDE: f64 = 180.0;

    bits.require(layout.length)?;
    let degrees = |start, length| f64::from(bits.signed(start, length)) / POSITION_UNITS_PER_DEGREE;
    let latitude = degrees(layout.latitude, LATITUDE_BITS);
    let longitude = degrees(layout.longitude, LONGITUDE_BITS);
    // "Not available" is sent as 91° and 181°, just outside what exists.
    if latitude.abs() > MAX_LATITUDE || longitude.abs() > MAX_LONGITUDE {
        return Ok(None);
    }
    let below = |start, length, limit: u32| {
        Some(bits.unsigned(start, length)).filter(|&value| value < limit)
    };
    Ok(Some(AisPosition {
        latitude,
        longitude,
        sog_knots: below(layout.speed, SPEED_BITS, NO_SPEED).map(|speed| f64::from(speed) * TENTHS),
        cog_true: below(layout.course, COURSE_BITS, NO_COURSE)
            .map(|course| f64::from(course) * TENTHS),
        heading_true: below(layout.heading, HEADING_BITS, NO_HEADING).map(f64::from),
    }))
}

impl DimensionsLayout {
    const LENGTHWISE_BITS: usize = 9;
    const SIDEWAYS_BITS: usize = 6;

    fn end(&self) -> usize {
        self.0 + 2 * Self::LENGTHWISE_BITS + 2 * Self::SIDEWAYS_BITS
    }

    /// Length and beam in metres: what the distances from the antenna to
    /// bow and stern, and to port and starboard, add up to. A sum of zero
    /// means the size is not available.
    fn length_and_beam(&self, bits: &AisBits) -> (Option<f64>, Option<f64>) {
        let size = |start, length| {
            let sum = bits.unsigned(start, length) + bits.unsigned(start + length, length);
            (sum > 0).then(|| f64::from(sum))
        };
        (
            size(self.0, Self::LENGTHWISE_BITS),
            size(self.0 + 2 * Self::LENGTHWISE_BITS, Self::SIDEWAYS_BITS),
        )
    }
}

fn ais_particulars(
    bits: &AisBits,
    name: Option<usize>,
    dimensions: Option<&DimensionsLayout>,
) -> AisParticulars {
    let (length, beam) = dimensions.map_or((None, None), |d| d.length_and_beam(bits));
    AisParticulars {
        name: name.and_then(|start| bits.text(start, NAME_CHARACTERS)),
        length,
        beam,
    }
}

fn ais_class_b_static(bits: &AisBits, mmsi: u32) -> Result<AisParticulars, Error> {
    const PART: usize = 38;
    const PART_BITS: usize = 2;
    const NAME: usize = 40;
    const DIMENSIONS: DimensionsLayout = DimensionsLayout(132);
    /// The MMSI of a craft that belongs to a mother ship starts with 98; it
    /// sends that ship's MMSI where others send their dimensions.
    const AUXILIARY_CRAFT_PREFIX: u32 = 98;
    const MMSI_WITHOUT_PREFIX: u32 = 10_000_000;

    match bits.unsigned(PART, PART_BITS) {
        0 => {
            bits.require(NAME + NAME_CHARACTERS * AisBits::BITS_PER_CHARACTER)?;
            Ok(ais_particulars(bits, Some(NAME), None))
        }
        1 if mmsi / MMSI_WITHOUT_PREFIX == AUXILIARY_CRAFT_PREFIX => Ok(AisParticulars::default()),
        1 => {
            bits.require(DIMENSIONS.end())?;
            Ok(ais_particulars(bits, None, Some(&DIMENSIONS)))
        }
        part => Err(Error::Invalid(format!(
            "AIS static data part {part} does not exist"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(sentence: &str) -> Result<Sentence, Error> {
        Parser::new().parse(sentence)
    }

    fn ais(sentence: &str) -> AisReport {
        match parse(sentence) {
            Ok(Sentence::Ais(report)) => report,
            other => panic!("{sentence} is no AIS report: {other:?}"),
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-5
    }

    const RMC: &str = "$GPRMC,123519,A,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6A";
    const CLASS_A_POSITION_REPORT: &str = "!AIVDM,1,1,,B,177KQJ5000G?tO`K>RA1wUbN0TKH,0*5C";
    const STATIC_DATA_PARTS: [&str; 2] = [
        "!AIVDM,2,1,1,A,55?MbV02;H;s<HtKR20EHE:0@T4@Dn2222222216L961O5Gf0NSQEp6ClRp8,0*1C",
        "!AIVDM,2,2,1,A,88888888880,2*25",
    ];

    #[test]
    fn an_rmc_gives_position_course_and_speed() {
        let Ok(Sentence::Rmc(rmc)) = parse(RMC) else {
            panic!("not an RMC");
        };

        assert_eq!(rmc.active, Some(true));
        assert!(close(rmc.latitude.unwrap(), 48.0 + 7.038 / 60.0));
        assert!(close(rmc.longitude.unwrap(), 11.0 + 31.0 / 60.0));
        assert_eq!(rmc.sog_knots, Some(22.4));
        assert_eq!(rmc.cog_true, Some(84.4));
    }

    #[test]
    fn south_and_west_are_negative() {
        let Ok(Sentence::Gll(gll)) = parse("$GPGLL,1740.2408,S,07708.0129,W,123519,A") else {
            panic!("not a GLL");
        };

        assert_eq!(gll.valid, Some(true));
        assert!(close(gll.latitude.unwrap(), -(17.0 + 40.2408 / 60.0)));
        assert!(close(gll.longitude.unwrap(), -(77.0 + 8.0129 / 60.0)));
    }

    #[test]
    fn empty_fields_are_values_not_given() {
        let Ok(Sentence::Rmc(rmc)) = parse("$GPRMC,,V,,,,,,,,,,N") else {
            panic!("not an RMC");
        };

        assert_eq!(
            rmc,
            Rmc {
                active: Some(false),
                latitude: None,
                longitude: None,
                sog_knots: None,
                cog_true: None,
            }
        );
    }

    #[test]
    fn a_gga_says_whether_there_is_a_fix() {
        for (quality, has_fix) in [
            ("0", false),
            ("1", true),
            ("8", true),
            ("9", false),
            ("", false),
        ] {
            let sentence = format!("$GPGGA,123519,4807.038,N,01131.000,E,{quality},08,0.9,545.4,M");
            let Ok(Sentence::Gga(gga)) = parse(&sentence) else {
                panic!("not a GGA: {sentence}");
            };
            assert_eq!(gga.has_fix, has_fix, "{sentence}");
        }
    }

    #[test]
    fn a_heading_comes_from_hdt_and_from_an_attitude_report() {
        for sentence in [
            "$GPHDT,224.19,T*09",
            "$PASHR,085335.000,224.19,T,-01.26,+00.83,+00.00,0.101,0.113,0.267,1,0*06",
        ] {
            assert_eq!(
                parse(sentence),
                Ok(Sentence::Hdt(Hdt {
                    heading_true: Some(224.19)
                })),
                "{sentence}"
            );
        }
    }

    /// A proprietary sentence has no talker to vouch for it, and other
    /// `$PASHR` sentences exist that hold no heading.
    #[test]
    fn an_attitude_report_is_only_read_with_a_checksum_and_a_true_heading() {
        for sentence in [
            "$PASHR,085335.000,224.19,T,-01.26,+00.83,+00.00,0.101,0.113,0.267,1,0",
            "$PASHR,ACK*3D",
        ] {
            assert_eq!(parse(sentence), Err(Error::Unsupported), "{sentence}");
        }
    }

    #[test]
    fn a_vtg_field_that_is_no_number_is_as_good_as_empty() {
        let Ok(Sentence::Vtg(vtg)) = parse("$GPVTG,x,T,,M,6.0,N,11.1,K,A") else {
            panic!("not a VTG");
        };

        assert_eq!(
            vtg,
            Vtg {
                cog_true: None,
                sog_knots: Some(6.0),
                sog_kph: Some(11.1),
            }
        );
    }

    #[test]
    fn a_field_that_is_no_number_makes_other_sentences_invalid() {
        for sentence in [
            "$GPHDT,north,T",
            "$GPRMC,123519,A,here,N,01131.000,E,022.4,084.4,230394,003.1,W",
            "$GPRMC,123519,X,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W",
        ] {
            assert!(
                matches!(parse(sentence), Err(Error::Invalid(_))),
                "{sentence}"
            );
        }
    }

    #[test]
    fn a_wrong_checksum_makes_a_sentence_corrupt() {
        let corrupt = RMC.replace("*6A", "*6B");

        assert!(matches!(parse(&corrupt), Err(Error::Corrupt(_))));
    }

    #[test]
    fn a_checksum_may_be_written_in_small_letters_or_left_out() {
        let unchecked = RMC.split('*').next().unwrap();

        for sentence in [RMC.replace("*6A", "*6a").as_str(), unchecked] {
            assert!(
                matches!(parse(sentence), Ok(Sentence::Rmc(_))),
                "{sentence}"
            );
        }
    }

    #[test]
    fn a_tag_block_before_the_sentence_is_skipped() {
        let tagged = format!("\\s:2573535,c:1671533231*0B\\{RMC}");

        assert!(matches!(parse(&tagged), Ok(Sentence::Rmc(_))));
    }

    #[test]
    fn what_mayara_has_no_use_for_is_unsupported() {
        for sentence in [
            "$GPGSV,3,1,11,03,03,111,00,04,15,270,00,06,01,010,00,13,06,292,00*74",
            // An AIS base station report.
            "!AIVDM,1,1,,A,403OviQuMGCqWrRO9>E6fE700@GO,0*4D",
            // A long-range AIS report: its position is too coarse to place a
            // vessel on a radar picture.
            "!AIVDM,1,1,,B,KC5E2b@U19PFdLbMuc5=ROv62<7m,0*16",
        ] {
            assert_eq!(parse(sentence), Err(Error::Unsupported), "{sentence}");
        }
    }

    #[test]
    fn a_sentence_far_longer_than_the_standard_allows_is_invalid() {
        let payload = "5".repeat(MAX_SENTENCE_LENGTH);
        let mut parser = Parser::new();

        assert!(matches!(
            parser.parse(&format!("!AIVDM,2,1,1,A,{payload},0")),
            Err(Error::Invalid(_))
        ));
        assert!(parser.ais_parts.is_empty());
    }

    #[test]
    fn a_part_too_long_to_read_ends_the_message_that_waited_under_its_key() {
        let too_long = format!("!AIVDM,2,1,1,A,{},0", "5".repeat(MAX_SENTENCE_LENGTH));
        let mut parser = Parser::new();

        assert_eq!(parser.parse(STATIC_DATA_PARTS[0]), Ok(Sentence::AisPart));
        assert!(matches!(parser.parse(&too_long), Err(Error::Invalid(_))));
        assert_eq!(parser.parse(STATIC_DATA_PARTS[1]), Ok(Sentence::AisPart));
    }

    #[test]
    fn a_part_too_long_to_read_is_known_by_its_key_without_the_checksum() {
        let too_long = format!("!AIVDM,2,1,1,A*6E{}", ",".repeat(MAX_SENTENCE_LENGTH));
        let mut parser = Parser::new();

        assert_eq!(parser.parse(STATIC_DATA_PARTS[0]), Ok(Sentence::AisPart));
        assert!(matches!(parser.parse(&too_long), Err(Error::Invalid(_))));
        assert_eq!(parser.parse(STATIC_DATA_PARTS[1]), Ok(Sentence::AisPart));
    }

    #[test]
    fn a_single_part_too_long_to_read_leaves_a_waiting_message_alone() {
        let mut parser = Parser::new();

        for count in ["1", "01"] {
            let too_long = format!("!AIVDM,{count},1,1,A,{},0", "5".repeat(MAX_SENTENCE_LENGTH));
            assert_eq!(parser.parse(STATIC_DATA_PARTS[0]), Ok(Sentence::AisPart));
            assert!(matches!(parser.parse(&too_long), Err(Error::Invalid(_))));
            assert!(
                matches!(parser.parse(STATIC_DATA_PARTS[1]), Ok(Sentence::Ais(_))),
                "{count}"
            );
        }
    }

    #[test]
    fn a_tag_block_does_not_count_towards_the_length_of_a_sentence() {
        let tag_block = format!("\\s:{}*00\\", "a".repeat(MAX_SENTENCE_LENGTH));

        assert!(matches!(
            parse(&format!("{tag_block}{RMC}")),
            Ok(Sentence::Rmc(_))
        ));
    }

    #[test]
    fn only_the_sentences_own_matching_checksum_counts_as_one() {
        let unchecked = RMC.split('*').next().unwrap();

        assert!(has_checksum(RMC));
        assert!(has_checksum(&format!("\\s:2573535*0B\\{RMC}")));
        assert!(!has_checksum(unchecked));
        assert!(!has_checksum(&format!("\\s:2573535*0B\\{unchecked}")));
        assert!(!has_checksum(&format!("{unchecked}*00")));
        assert!(!has_checksum("no sentence*00"));
    }

    #[test]
    fn text_that_is_no_sentence_is_invalid() {
        for text in ["", "no sentence here", "$GPRMC", "$GP-MC,1,2"] {
            assert!(matches!(parse(text), Err(Error::Invalid(_))), "{text}");
        }
    }

    #[test]
    fn a_class_a_position_report_places_a_vessel() {
        let report = ais(CLASS_A_POSITION_REPORT);

        assert_eq!(report.mmsi, 477_553_000);
        assert!(!report.own_vessel);
        assert_eq!(report.particulars, None);
        let position = report.position.unwrap();
        assert!(close(position.latitude, 47.582833), "{position:?}");
        assert!(close(position.longitude, -122.345833), "{position:?}");
        assert_eq!(position.sog_knots, Some(0.0));
        assert!(close(position.cog_true.unwrap(), 51.0));
        assert_eq!(position.heading_true, Some(181.0));
    }

    #[test]
    fn a_class_b_position_report_places_a_vessel() {
        let report = ais("!AIVDM,1,1,,A,B52K>;h00Fc>jpUlNV@ikwpUoP06,0*4C");

        assert_eq!(report.mmsi, 338_087_471);
        let position = report.position.unwrap();
        assert!(close(position.latitude, 40.68454), "{position:?}");
        assert!(close(position.longitude, -74.072132), "{position:?}");
        assert!(close(position.sog_knots.unwrap(), 0.1));
        assert!(close(position.cog_true.unwrap(), 79.6));
        assert_eq!(position.heading_true, None);
    }

    #[test]
    fn an_extended_class_b_report_places_names_and_sizes_a_vessel() {
        let report = ais("!AIVDM,1,1,,B,C5N3SRgPEnJGEBT>NhWAwwo862PaLELTBJ:V00000000S0D:R220,0*0B");

        assert_eq!(report.mmsi, 367_059_850);
        let position = report.position.unwrap();
        assert!(close(position.latitude, 29.543695), "{position:?}");
        assert!(close(position.longitude, -88.810392), "{position:?}");
        assert!(close(position.sog_knots.unwrap(), 8.7));
        assert!(close(position.cog_true.unwrap(), 335.9));
        assert_eq!(position.heading_true, None);
        let particulars = report.particulars.unwrap();
        assert_eq!(particulars.name.as_deref(), Some("CAPT.J.RIMES"));
        assert_eq!(particulars.length, Some(26.0));
        assert_eq!(particulars.beam, Some(8.0));
    }

    #[test]
    fn an_extended_class_b_report_cut_short_is_invalid() {
        assert!(matches!(
            parse("!AIVDM,1,1,,B,C5N3SRgPEnJGEBT>NhWAwwo862PaLELTBJ:V00000000S0,0"),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn a_report_that_says_it_has_no_position_has_none() {
        let report = ais("!AIVDM,1,1,,A,1819@f@P0jdtSF0l4Q@3Q?v00000,0*2C");

        assert_eq!(report.position, None);
    }

    #[test]
    fn our_own_transponders_report_is_marked() {
        let own = CLASS_A_POSITION_REPORT
            .replace("!AIVDM", "!AIVDO")
            .replace("*5C", "");

        assert!(ais(&own).own_vessel);
    }

    #[test]
    fn static_data_in_two_sentences_names_and_sizes_a_vessel() {
        let mut parser = Parser::new();

        assert_eq!(parser.parse(STATIC_DATA_PARTS[0]), Ok(Sentence::AisPart));
        let Ok(Sentence::Ais(report)) = parser.parse(STATIC_DATA_PARTS[1]) else {
            panic!("the second part completes the message");
        };

        assert_eq!(report.mmsi, 351_759_000);
        assert_eq!(report.position, None);
        assert_eq!(
            report.particulars,
            Some(AisParticulars {
                name: Some("EVER DIADEM".to_string()),
                length: Some(295.0),
                beam: Some(32.0),
            })
        );
    }

    #[test]
    fn a_later_part_without_its_first_completes_nothing() {
        let mut parser = Parser::new();

        assert_eq!(parser.parse(STATIC_DATA_PARTS[1]), Ok(Sentence::AisPart));
        assert_eq!(parser.parse(STATIC_DATA_PARTS[1]), Ok(Sentence::AisPart));
    }

    /// A network may deliver the sentences of a message out of order.
    #[test]
    fn the_parts_of_a_message_may_come_in_any_order() {
        let mut in_order = Parser::new();
        in_order.parse(STATIC_DATA_PARTS[0]).unwrap();
        let expected = in_order.parse(STATIC_DATA_PARTS[1]);
        let mut parser = Parser::new();

        assert_eq!(parser.parse(STATIC_DATA_PARTS[1]), Ok(Sentence::AisPart));
        assert!(matches!(expected, Ok(Sentence::Ais(_))));
        assert_eq!(parser.parse(STATIC_DATA_PARTS[0]), expected);
    }

    /// A part whose message lost its other part must not complete a later
    /// message that happens to use the same sequence number.
    #[test]
    fn parts_far_apart_in_time_are_not_one_message() {
        let start = Instant::now();
        let mut parser = Parser::new();

        assert_eq!(
            parser.parse_at(STATIC_DATA_PARTS[1], start),
            Ok(Sentence::AisPart)
        );
        assert_eq!(
            parser.parse_at(STATIC_DATA_PARTS[0], start + AIS_PARTS_LIFETIME),
            Ok(Sentence::AisPart)
        );
        assert!(matches!(
            parser.parse_at(STATIC_DATA_PARTS[1], start + AIS_PARTS_LIFETIME),
            Ok(Sentence::Ais(_))
        ));
    }

    #[test]
    fn a_damaged_part_ends_the_message_that_waited_under_its_key() {
        let damaged_first_part = STATIC_DATA_PARTS[0]
            .split('*')
            .next()
            .unwrap()
            .replace(",0", ",2");
        let mut parser = Parser::new();

        assert_eq!(parser.parse(STATIC_DATA_PARTS[0]), Ok(Sentence::AisPart));
        assert!(matches!(
            parser.parse(&damaged_first_part),
            Err(Error::Invalid(_))
        ));
        assert_eq!(parser.parse(STATIC_DATA_PARTS[1]), Ok(Sentence::AisPart));
    }

    #[test]
    fn any_damaged_part_ends_the_message_that_waited_under_its_key() {
        for damaged in ["!AIVDM,2,1,1,A,55?MbV02,6", "!AIVDM,2,3,1,A,55?MbV02,0"] {
            let mut parser = Parser::new();

            assert_eq!(parser.parse(STATIC_DATA_PARTS[0]), Ok(Sentence::AisPart));
            assert!(matches!(parser.parse(damaged), Err(Error::Invalid(_))));
            assert_eq!(
                parser.parse(STATIC_DATA_PARTS[1]),
                Ok(Sentence::AisPart),
                "{damaged}"
            );
        }
    }

    #[test]
    fn a_damaged_single_part_message_leaves_waiting_parts_alone() {
        let mut parser = Parser::new();

        assert_eq!(parser.parse(STATIC_DATA_PARTS[0]), Ok(Sentence::AisPart));
        assert!(matches!(
            parser.parse("!AIVDM,1,1,1,A,55?MbV02,6"),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            parser.parse(STATIC_DATA_PARTS[1]),
            Ok(Sentence::Ais(_))
        ));
    }

    /// Messages on the two AIS channels come interleaved.
    #[test]
    fn parts_of_messages_on_different_channels_are_kept_apart() {
        let on_channel_b: Vec<String> = STATIC_DATA_PARTS
            .iter()
            .map(|part| {
                let part = part.split('*').next().unwrap();
                part.replace(",1,A,", ",1,B,")
            })
            .collect();
        let mut parser = Parser::new();

        assert_eq!(parser.parse(STATIC_DATA_PARTS[0]), Ok(Sentence::AisPart));
        assert_eq!(parser.parse(&on_channel_b[0]), Ok(Sentence::AisPart));
        assert!(matches!(
            parser.parse(STATIC_DATA_PARTS[1]),
            Ok(Sentence::Ais(_))
        ));
        assert!(matches!(
            parser.parse(&on_channel_b[1]),
            Ok(Sentence::Ais(_))
        ));
    }

    #[test]
    fn many_unfinished_messages_do_not_pile_up() {
        let mut parser = Parser::new();
        let first_part = STATIC_DATA_PARTS[0].split('*').next().unwrap();

        for sequence in 0..100 {
            let part = first_part.replace(",1,A,", &format!(",{sequence},A,"));
            assert_eq!(parser.parse(&part), Ok(Sentence::AisPart));
        }

        assert_eq!(parser.ais_parts.len(), MAX_AIS_MESSAGES_IN_PARTS);
    }

    /// Class B static data comes as two messages, each of use on its own.
    #[test]
    fn class_b_static_data_gives_the_name_and_the_size_apart() {
        let name = ais("!AIVDM,1,1,,A,H42O55i18tMET00000000000000,2*6D");
        let size = ais("!AIVDM,1,1,,A,H42O55lti4hhhilD3nink000?050,0*40");

        assert_eq!(name.mmsi, 271_041_815);
        assert_eq!(
            name.particulars,
            Some(AisParticulars {
                name: Some("PROGUY".to_string()),
                ..Default::default()
            })
        );
        assert_eq!(
            size.particulars,
            Some(AisParticulars {
                name: None,
                length: Some(15.0),
                beam: Some(5.0),
            })
        );
    }

    /// A class A position report as `CLASS_A_POSITION_REPORT`, but with the
    /// given raw speed.
    fn report_at_speed(raw: u32) -> AisReport {
        const SPEED_BITS: std::ops::Range<usize> = 50..60;
        const PAYLOAD: usize = 5;
        let mut fields: Vec<&str> = CLASS_A_POSITION_REPORT
            .split('*')
            .next()
            .unwrap()
            .split(',')
            .collect();
        let mut bits = AisBits::from_payload(fields[PAYLOAD], 0).unwrap().0;
        for (place, bit) in SPEED_BITS.rev().enumerate() {
            bits[bit] = raw >> place & 1 == 1;
        }
        let payload: String = bits
            .chunks(AisBits::BITS_PER_CHARACTER)
            .map(|character| {
                let value = character
                    .iter()
                    .fold(0, |value, &bit| value << 1 | u8::from(bit));
                char::from(if value < 40 {
                    value + b'0'
                } else {
                    value - 40 + b'`'
                })
            })
            .collect();
        fields[PAYLOAD] = &payload;
        ais(&fields.join(","))
    }

    /// The highest speed a report can hold stands for that speed or more;
    /// only the value above it says the speed is not known.
    #[test]
    fn the_highest_ais_speed_is_a_speed() {
        let speed = |raw| report_at_speed(raw).position.unwrap().sog_knots;

        assert!(close(speed(1021).unwrap(), 102.1));
        assert!(close(speed(1022).unwrap(), 102.2));
        assert_eq!(speed(1023), None);
    }

    #[test]
    fn a_position_that_cannot_be_is_invalid() {
        for sentence in [
            // 67 minutes in a degree.
            "$GPGLL,4867.038,N,01131.000,E,123519,A",
            "$GPGLL,4807.038,N,01160.000,E,123519,A",
            // The hemisphere says which side, not a sign.
            "$GPGLL,-4850.000,N,01131.000,E,123519,A",
            // No hemisphere, or one that does not exist.
            "$GPGLL,4807.038,X,01131.000,E,123519,A",
            "$GPGLL,4807.038,N,01131.000,,123519,A",
        ] {
            assert!(
                matches!(parse(sentence), Err(Error::Invalid(_))),
                "{sentence}"
            );
        }
    }

    /// HDT is for a true heading; a magnetic one in it is not taken for
    /// true. A sender that leaves the reference out is believed.
    #[test]
    fn a_heading_that_is_not_true_is_invalid() {
        assert!(matches!(parse("$GPHDT,224.19,M"), Err(Error::Invalid(_))));
        assert_eq!(
            parse("$GPHDT,224.19"),
            Ok(Sentence::Hdt(Hdt {
                heading_true: Some(224.19)
            }))
        );
    }

    #[test]
    fn a_broken_ais_message_is_invalid() {
        for sentence in [
            // A character no payload holds.
            "!AIVDM,1,1,,B,177KQJ5000G?tO`K>RA1w bN0TKH,0",
            // Cut short.
            "!AIVDM,1,1,,B,177KQJ5000G?,0",
            "!AIVDM,1,1,,B,,0",
            // Part 3 of 2.
            "!AIVDM,2,3,1,A,88888888880,2",
            // Without the five bits that only fill up its last character,
            // too short to hold a heading.
            "!AIVDM,1,1,,B,177KQJ5000G?tO`K>RA1wUP,5",
            // Fill bits in a part that is not the last.
            "!AIVDM,2,1,1,A,55?MbV02;H;s<HtKR20EHE:0@T4@Dn2222222216L961O5Gf0NSQEp6ClRp8,2",
            // A character holds six bits, so six of them cannot be fill.
            "!AIVDM,1,1,,B,177KQJ5000G?tO`K>RA1wUbN0TKH,6",
            "!AIVDM,x,1,,B,177KQJ5000G?tO`K>RA1wUbN0TKH,0",
        ] {
            assert!(
                matches!(parse(sentence), Err(Error::Invalid(_))),
                "{sentence}"
            );
        }
    }
}
