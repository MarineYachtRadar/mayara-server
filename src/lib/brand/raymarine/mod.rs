use anyhow::{Error, bail};
use deku::DekuRead;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fmt, io};
use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle};

use crate::brand::RadarLocator;
use crate::locator::LocatorAddress;
use crate::network::LittleEndianSocketAddrV4;
use crate::radar::settings::ControlId;
use crate::radar::{RadarInfo, SharedRadars};
use crate::util::{PrintableSlice, c_string, decode_exact, decode_head};
use crate::{Brand, Cli};

use super::LocatorId;

mod command;
mod navdata;
pub(crate) mod protocol;
mod report;
mod settings;

#[cfg(test)]
pub(crate) use settings::controls_for_every_model;

const NON_HD_PIXEL_VALUES: u8 = 16; // Old radars have one nibble
const HD_PIXEL_VALUES_RAW: u16 = 256; // New radars have one byte pixels
const HD_PIXEL_VALUES: u8 = (HD_PIXEL_VALUES_RAW / 2) as u8; // ... but we drop the last bit so we have space for other data

/// Distinct unknown identity subtypes to warn about before falling silent.
/// Real networks show a handful; the cap keeps a malformed or hostile peer
/// from growing the set without bound.
const MAX_REPORTED_UNKNOWN_SUBTYPES: usize = 16;

const RAYMARINE_BEACON_ADDRESS: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)), 5800);
const RAYMARINE_QUANTUM_WIFI_ADDRESS: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(232, 1, 1, 1)), 5800);

#[derive(Clone, Debug)]
struct RaymarineModel {
    model: BaseModel,
    hd: bool,             // true if HD = 256 bits per pixel
    max_spoke_len: usize, // 1024 for analog, 256 for Quantum?
    doppler: bool,        // true if Doppler is supported
    name: &'static str,
}

impl RaymarineModel {
    /// A radar reached through a SeaTalkHS device that never names itself.
    ///
    /// The beacons carry no model and no serial: the identity beacon's model
    /// field holds a bitmap that changes between runs, and the 0x010006 info
    /// report can be zero-filled entirely. All we can say is that the picture
    /// arrives over SeaTalkHS. Non-HD 512-sample geometry, since HD radomes
    /// identify themselves through the 0x018701 report instead and never
    /// reach this fallback.
    fn new_seatalk_hs() -> Self {
        RaymarineModel {
            model: BaseModel::RD,
            hd: false,
            max_spoke_len: 512,
            doppler: false,
            name: "SeaTalkHS",
        }
    }

    /// The row of a Cyclone of this name.
    fn cyclone(name: &'static str) -> (BaseModel, bool, usize, bool, &'static str) {
        (
            BaseModel::Quantum,
            true,
            protocol::CYCLONE_MAX_SPOKE_LEN,
            true,
            name,
        )
    }

    fn try_into(model: &str) -> Option<Self> {
        let (model, hd, max_spoke_len, doppler, name) = match model {
            // All "E" strings derived from the raymarine.app.box.com EU declaration of conformity documents
            // Quantum models, believed working
            "E70210" => (
                BaseModel::Quantum,
                true,
                protocol::QUANTUM_MAX_SPOKE_LEN,
                false,
                "Quantum Q24C",
            ),
            "E70344" => (
                BaseModel::Quantum,
                true,
                protocol::QUANTUM_MAX_SPOKE_LEN,
                false,
                "Quantum Q24W",
            ),
            "E70498" => (
                BaseModel::Quantum,
                true,
                protocol::QUANTUM_MAX_SPOKE_LEN,
                true,
                "Quantum Q24D",
            ),
            // The Cyclone pedestals, which the radar is with any of its
            // antennas. None has been seen: the part numbers and what each is
            // are the unit types 0x7d to 0x86 in the product table of Axiom
            // v4.09.167 libSystemFunctions. Doppler is taken to be on all.
            "E70620" => Self::cyclone("Cyclone"),
            "E70621" => Self::cyclone("Cyclone Pro"),
            "E70622" => Self::cyclone("Cyclone Ultra"),
            "E70623" => Self::cyclone("Cyclone with camera"),
            "E70624" => Self::cyclone("Cyclone Pro with camera"),
            "E70625" => Self::cyclone("Cyclone Ultra with camera"),
            "E70626" => Self::cyclone("Cyclone Ultra KH"),
            "E70627" => Self::cyclone("Cyclone Ultra KH with camera"),
            "E70632" => Self::cyclone("Cyclone Pro KH"),
            "E70633" => Self::cyclone("Cyclone Pro KH with camera"),
            // Magnum, untested, assume works as RD
            "E70484" => (
                BaseModel::RD,
                true,
                protocol::RD_HD_MAX_SPOKE_LEN,
                false,
                "Magnum 4kW",
            ),
            "E70487" => (
                BaseModel::RD,
                true,
                protocol::RD_HD_MAX_SPOKE_LEN,
                false,
                "Magnum 12kW",
            ),
            // Open Array HD and SHD, introduced circa 2007
            "E52069" => (
                BaseModel::RD,
                true,
                protocol::RD_HD_MAX_SPOKE_LEN,
                false,
                "Open Array HD 4kW",
            ),
            "E92160" => (
                BaseModel::RD,
                true,
                protocol::RD_HD_MAX_SPOKE_LEN,
                false,
                "Open Array HD 12kW",
            ),
            "E52081" => (
                BaseModel::RD,
                true,
                protocol::RD_HD_MAX_SPOKE_LEN,
                false,
                "Open Array SHD 4kW",
            ),
            "E52082" => (
                BaseModel::RD,
                true,
                protocol::RD_HD_MAX_SPOKE_LEN,
                false,
                "Open Array SHD 12kW",
            ),
            // And the actual RD models, introduced circa 2004
            "E92142" => (
                BaseModel::RD,
                true,
                protocol::RD_HD_MAX_SPOKE_LEN,
                false,
                "RD418HD",
            ),
            "E92143" => (
                BaseModel::RD,
                true,
                protocol::RD_HD_MAX_SPOKE_LEN,
                false,
                "RD424HD",
            ),
            // Each digital radome was sold under two part numbers; the radar
            // reports whichever it carries (#867).
            "E92129" | "E92130" => (BaseModel::RD, true, 512, false, "RD418D"),
            "E92131" | "E92132" => (BaseModel::RD, true, 512, false, "RD424D"),

            _ => return None,
        };
        Some(RaymarineModel {
            model,
            hd,
            max_spoke_len,
            doppler,
            name,
        })
    }
}

fn hd_to_pixel_values(hd: bool) -> u8 {
    if hd {
        HD_PIXEL_VALUES
    } else {
        NON_HD_PIXEL_VALUES
    }
}

/*
Let's take a look at what Raymarine radars send in their beacons.
First of all, it looks as if all ethernet devices send a beacon of length 56 bytes,
and that they also send a beacon of length 36 bytes.

The observation so far is that the 56 byte beacon contains a 4 byte "link_id" field,
which the next 36 byte beacon also contains.

We put them in a map for now, but probably we only need to store the last one.
 */

#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(endian = "little")]
struct RaymarineBeacon36 {
    beacon_type: u32,                  // 0: always 0
    link_id: u32,                      // 4
    subtype: u32,                      // 8
    _field5: u32,                      // 12
    _field6: u32,                      // 16
    report: LittleEndianSocketAddrV4,  // 20
    _align1: [u8; 2],                  // 26
    command: LittleEndianSocketAddrV4, // 28
    _align2: [u8; 2],                  // 34
}

/// The identity beacon up to its model name. What follows is not read: it
/// is 4 bytes in the 56-byte beacon and 2 in the 54-byte one.
#[derive(DekuRead, Debug, Copy, Clone)]
#[deku(endian = "little")]
struct RaymarineBeacon56 {
    beacon_type: u32,     // 0: always 1
    subtype: u32,         // 4
    link_id: u32,         // 8
    _field4: u32,         // 12
    address: u32,         // 16: the sender's own IPv4 address
    model_name: [u8; 32], // 20: String like "QuantumRadar" (subtype 0x66), "Ethernet Dome" (subtype 0x0b) or "Digital Radar" (subtype 0x0a)
}

#[derive(Copy, Clone, Debug, PartialEq, strum::EnumIter)]
pub(crate) enum BaseModel {
    RD,
    Quantum,
}

impl fmt::Display for BaseModel {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = match self {
            BaseModel::RD => "RD",
            BaseModel::Quantum => "Quantum",
        };
        write!(f, "{}", s)
    }
}

type LinkId = u32;

#[derive(Clone)]
struct RadarState {
    model_name: Option<String>,
    model: BaseModel,
    /// A Cyclone by its identity beacon, which has a finer picture than the
    /// other radars of the Quantum family.
    cyclone: bool,
}

/// Witness for "another controller is on the beacon group right now".
/// Cloned (Arc-shared) into the locator and every Quantum report receiver
/// so the WiFi wake nudge can stay silent when an MFD (or another mayara)
/// is already managing the radar. See radar-wakeup-analysis.md path A.
#[derive(Debug, Default)]
pub(crate) struct ExternalControllerWitness {
    last_seen: Mutex<Option<Instant>>,
}

impl ExternalControllerWitness {
    pub(crate) fn mark(&self) {
        *self.last_seen.lock().unwrap() = Some(Instant::now());
    }

    pub(crate) fn quiet_for(&self, window: Duration) -> bool {
        match *self.last_seen.lock().unwrap() {
            None => true,
            Some(t) => t.elapsed() >= window,
        }
    }
}

#[derive(Clone)]
struct RaymarineLocator {
    args: Cli,
    ids: HashMap<LinkId, RadarState>,
    external_seen: Arc<ExternalControllerWitness>,
    /// Unknown identity subtypes already warned about. Beacons repeat about
    /// once a second, so each is reported only the first time it is seen.
    reported_unknown_subtypes: HashSet<u32>,
    /// Quantums that have sent their own address beacon.
    quantum_direct: HashSet<LinkId>,
    /// When a Quantum's address beacon relayed by another device was first
    /// seen.
    quantum_relayed_since: HashMap<LinkId, Instant>,
    dual_range: Arc<DualRangeRadars>,
}

/// The HD radars and Cyclones that said they have a second range, by
/// hardware id.
///
/// A radar is found by its beacon, and a beacon does not tell. The radar's
/// receiver learns it from the features report while it holds the radar back,
/// notes it here and forgets the radar. The next beacon, about a second
/// later, then registers the radar as range A, to which the receiver adds
/// range B.
///
/// A Cyclone whose beacon gave the unit type of a Quantum is noted the same
/// way, as its picture is sized where the radar is found: its next beacon
/// then registers it with the picture of a Cyclone.
#[derive(Default)]
pub(crate) struct DualRangeRadars {
    two_ranges: Mutex<HashSet<String>>,
    cyclones: Mutex<HashSet<String>>,
}

impl DualRangeRadars {
    pub(crate) fn note(&self, hardware_id: &str) {
        self.two_ranges
            .lock()
            .unwrap()
            .insert(hardware_id.to_string());
    }

    pub(crate) fn contains(&self, hardware_id: &str) -> bool {
        self.two_ranges.lock().unwrap().contains(hardware_id)
    }

    pub(crate) fn note_cyclone(&self, hardware_id: &str) {
        self.cyclones
            .lock()
            .unwrap()
            .insert(hardware_id.to_string());
    }

    pub(crate) fn is_cyclone(&self, hardware_id: &str) -> bool {
        self.cyclones.lock().unwrap().contains(hardware_id)
    }
}

/// How long a Quantum's address beacon relayed by another device waits for
/// the radar's own before it is used. Beacons repeat about once a second,
/// so a radar that can speak for itself has done so by then.
const RELAYED_BEACON_HOLD: Duration = Duration::from_secs(5);

impl RaymarineLocator {
    fn new(args: Cli) -> Self {
        RaymarineLocator {
            args,
            ids: HashMap::new(),
            external_seen: Arc::new(ExternalControllerWitness::default()),
            reported_unknown_subtypes: HashSet::new(),
            quantum_direct: HashSet::new(),
            quantum_relayed_since: HashMap::new(),
            dual_range: Arc::new(DualRangeRadars::default()),
        }
    }

    /// Whether a Quantum's address beacon, sent by `sender`, may locate the
    /// radar.
    ///
    /// A radar paired by Wi-Fi to an MFD sends its own beacon, with the
    /// address it streams from, and the MFD also relays its RayNet view of
    /// the radar: a multicast group and an address only the MFD can reach,
    /// whose traffic it does not pass on to its Wi-Fi clients (#936). The
    /// radar's own beacon is the one to follow; a relayed one is only used
    /// when the radar has not spoken for itself within
    /// [`RELAYED_BEACON_HOLD`].
    fn quantum_beacon_usable(
        &mut self,
        link_id: LinkId,
        sender: &Ipv4Addr,
        command: &Ipv4Addr,
        now: Instant,
    ) -> bool {
        if sender == command {
            self.quantum_direct.insert(link_id);
            return true;
        }
        if self.quantum_direct.contains(&link_id) {
            log::debug!(
                "{}: ignoring the address beacon of {:08X} relayed for {}: the radar sends its own",
                sender,
                link_id,
                command
            );
            return false;
        }
        let first_seen = *self.quantum_relayed_since.entry(link_id).or_insert(now);
        now.duration_since(first_seen) >= RELAYED_BEACON_HOLD
    }

    /// Whether an unknown 56-byte identity subtype is worth a warning.
    ///
    /// True only the first time a subtype that names itself is seen: an
    /// unnamed one is the network's other SeaTalkHS chatter, and a repeat
    /// would warn once a second for as long as the device is powered. The
    /// set of already-reported subtypes is keyed off the network, so it is
    /// capped rather than left to grow with whatever arrives.
    fn should_report_unknown_subtype(&mut self, subtype: u32, model_name: Option<&str>) -> bool {
        match model_name {
            Some(name) if !name.is_empty() => {
                self.reported_unknown_subtypes.len() < MAX_REPORTED_UNKNOWN_SUBTYPES
                    && self.reported_unknown_subtypes.insert(subtype)
            }
            _ => false,
        }
    }

    fn process_beacon_36_report(
        &mut self,
        report: &[u8],
        sender: &Ipv4Addr,
        from: &Ipv4Addr,
        radars: &SharedRadars,
    ) -> Result<Option<(RadarInfo, BaseModel)>, Error> {
        match decode_exact::<RaymarineBeacon36>(report) {
            Ok(data) => {
                let beacon_type = data.beacon_type;
                let link_id_preview = data.link_id;
                let subtype_preview = data.subtype;
                log::debug!(
                    "{}: Beacon 36: type=0x{:x} link_id=0x{:08x} subtype=0x{:x} report={} cmd={}",
                    from,
                    beacon_type,
                    link_id_preview,
                    subtype_preview,
                    Into::<SocketAddrV4>::into(data.report),
                    Into::<SocketAddrV4>::into(data.command),
                );
                if beacon_type != protocol::beacon36::TYPE_ADDRESS {
                    log::warn!(
                        "{}: Raymarine 36 report: unexpected beacon type {}",
                        from,
                        beacon_type
                    );
                    return Ok(None);
                }

                let link_id = data.link_id;

                let quantum = self
                    .ids
                    .get(&link_id)
                    .is_some_and(|info| info.model == BaseModel::Quantum);
                if quantum && data.subtype == protocol::beacon36::QUANTUM {
                    let command: SocketAddrV4 = data.command.into();
                    if !self.quantum_beacon_usable(link_id, sender, command.ip(), Instant::now()) {
                        return Ok(None);
                    }
                }

                if let Some(info) = self.ids.get(&link_id) {
                    log::debug!(
                        "{}: link {:08X} report: {:02X?} model {}",
                        from,
                        link_id,
                        report,
                        info.model_name.as_deref().unwrap_or("<unknown>")
                    );
                    log::trace!("{}: data {:?}", from, data);

                    let model = info.model;
                    // The beacons' link_id is the radar's own hardware
                    // identity: stable across reboots, unique per unit, and
                    // independent of the address it is reachable on. Its low
                    // half identifies the unit and its high half the role
                    // (0xd680 radar, 0xcbc0 the W3 bridge in the same
                    // housing), so the tail of the formatted value is what
                    // distinguishes one radar from another.
                    let hardware_id = format!("{:08x}", link_id);
                    // A Cyclone by the unit type in its beacon, or one that
                    // said so itself after it was found as a Quantum.
                    let cyclone = info.cyclone
                        || (model == BaseModel::Quantum
                            && self.dual_range.is_cyclone(&hardware_id));
                    let subtype = data.subtype;

                    match model {
                        BaseModel::Quantum => {
                            if subtype != protocol::beacon36::QUANTUM {
                                log::trace!(
                                    "{}: Raymarine 36 report: ignoring subtype 0x{:02x} for Quantum (not 0x28)",
                                    from,
                                    subtype
                                );
                                return Ok(None);
                            }
                        }
                        BaseModel::RD => {
                            match subtype {
                                protocol::beacon36::RD => {} // Continue
                                s if protocol::beacon36::RD_IGNORED.contains(&s) => {
                                    return Ok(None);
                                }
                                _ => {
                                    log::warn!(
                                        "{}: Raymarine 36 report: unexpected subtype {} for RD",
                                        from,
                                        subtype
                                    );
                                    return Ok(None);
                                }
                            }
                        }
                    }
                    let doppler = false; // Improved later when model is known better

                    let (spokes_per_revolution, max_spoke_len) = match model {
                        BaseModel::Quantum if cyclone => (
                            protocol::CYCLONE_SPOKES_PER_REVOLUTION as usize,
                            protocol::CYCLONE_MAX_SPOKE_LEN,
                        ),
                        BaseModel::Quantum => (
                            protocol::QUANTUM_SPOKES_PER_REVOLUTION as usize,
                            protocol::QUANTUM_MAX_SPOKE_LEN,
                        ),
                        BaseModel::RD => (
                            protocol::RD_SPOKES_PER_REVOLUTION as usize,
                            protocol::RD_HD_MAX_SPOKE_LEN,
                        ),
                    };

                    let radar_send: SocketAddrV4 = data.command.into();
                    let nic_addr = crate::network::preferred_nic_addr(from, &radar_send);

                    // Quantum WiFi radars connect to a well-known SSID and password,
                    // and the Quantum advertises an
                    // unspecified report address (0.0.0.0:0) and instead streams
                    // reports and spokes unicast back to whoever sends it commands.
                    // The command socket sends from the NIC on the command port,
                    // so the radar replies to that port: listen unicast there.
                    //
                    // In that topology the radar streams reports and spokes back
                    // on the same connected socket we send commands on — there
                    // is no separate listen address or multicast group. All four
                    // addresses on RadarInfo collapse onto the radar's command
                    // address; the report.rs code only reads report_addr.port()
                    // (with nic_addr) to bind our local end of the connected
                    // socket.
                    //
                    // Otherwise the report address is a multicast group, which
                    // is where the data goes, not where the radar is. The
                    // command address is where the radar is reached: the radar
                    // itself, or the W3 bridge that forwards to it.
                    let beacon_report: SocketAddrV4 = data.report.into();
                    let report_addr: SocketAddrV4 = if beacon_report.ip().is_unspecified() {
                        radar_send
                    } else {
                        beacon_report
                    };

                    // Range A of a radar that has said it has two ranges.
                    // That it has is remembered for this run, and from one
                    // run to the next by the settings saved for its range A.
                    let dual = Some("A").filter(|a| {
                        self.dual_range.contains(&hardware_id)
                            || radars.has_saved_settings(&crate::radar::radar_key_of(
                                Brand::Raymarine,
                                Some(hardware_id.as_str()),
                                Some(a),
                                &radar_send,
                            ))
                    });

                    let mut location_info: RadarInfo = RadarInfo::new(
                        radars,
                        &self.args,
                        Brand::Raymarine,
                        None,
                        Some(hardware_id.as_str()),
                        dual,
                        0,
                        spokes_per_revolution,
                        max_spoke_len,
                        radar_send,
                        nic_addr,
                        report_addr,
                        report_addr,
                        radar_send,
                        |id, tx| {
                            if cyclone {
                                settings::new_cyclone(id, tx, &self.args)
                            } else {
                                settings::new(id, tx, &self.args, info.model)
                            }
                        },
                        doppler,
                        // A Cyclone's turn may have fewer spokes than the
                        // angles its picture is given
                        cyclone,
                    );
                    // A Cyclone's own picture is as fine as the grid a
                    // Quantum's is resampled onto.
                    if model == BaseModel::Quantum && !cyclone {
                        location_info.set_picture(protocol::QUANTUM_PICTURE);
                    }
                    // Before the link_id identified it, a Raymarine was keyed
                    // by its report address.
                    location_info.legacy_addr = report_addr;

                    return Ok(Some((location_info, model)));
                } else {
                    log::trace!(
                        "{}: Raymarine 36 report: link_id {:08X} not found in ids: {:02X?}",
                        from,
                        link_id,
                        report
                    );
                }
            }
            Err(e) => {
                bail!(e);
            }
        }
        Ok(None)
    }

    fn process_beacon_56_report(&mut self, report: &[u8], from: &Ipv4Addr) -> Result<(), Error> {
        match decode_head::<RaymarineBeacon56>(report) {
            Ok(data) => {
                let beacon_type = data.beacon_type;
                let subtype = data.subtype;
                let link_id = data.link_id;
                log::debug!(
                    "{}: Beacon 56: type=0x{:x} subtype=0x{:x} link_id=0x{:08x} model={:?}",
                    from,
                    beacon_type,
                    subtype,
                    link_id,
                    c_string(&data.model_name),
                );
                if beacon_type != protocol::beacon56::TYPE_IDENTITY {
                    // MFDs emit a type-2 announcement alongside their type-1
                    // MFD beacon; it is not a radar identity, so don't warn
                    // about it on every beacon cycle.
                    if beacon_type == protocol::beacon56::TYPE_MFD_SIDECAR {
                        log::debug!("{}: ignoring type-2 MFD announcement", from);
                    } else {
                        log::warn!(
                            "{}: Raymarine 56 report: unexpected beacon type {}",
                            from,
                            beacon_type
                        );
                    }
                    return Ok(());
                }

                let link_id = data.link_id;
                let subtype = data.subtype;

                match subtype {
                    s if protocol::beacon56::is_quantum_family(s) => {
                        let model = BaseModel::Quantum;
                        let model_name: Option<String> =
                            c_string(&data.model_name).map(String::from);

                        if self
                            .ids
                            .insert(
                                link_id,
                                RadarState {
                                    model_name: model_name.clone(),
                                    model,
                                    cyclone: protocol::beacon56::is_cyclone(s),
                                },
                            )
                            .is_none()
                        {
                            log::debug!(
                                "{}: Quantum located via report: {:02X?} len {}",
                                from,
                                report,
                                report.len()
                            );
                            log::debug!(
                                "{}: Quantum located via report: {} len {}",
                                from,
                                PrintableSlice::new(report),
                                report.len()
                            );
                            log::debug!(
                                "{}: link_id {:08X} model_name: {:?} model {}",
                                from,
                                link_id,
                                model_name,
                                model
                            );
                            log::debug!("{}: data {:?}", from, data);
                        }
                    }
                    protocol::beacon56::RD
                    | protocol::beacon56::RD_ANALOG_ALT
                    | protocol::beacon56::RD_DOME
                    | protocol::beacon56::RD_HD => {
                        let model = BaseModel::RD;
                        // Only Ethernet radomes carry a model string
                        // ("Ethernet Dome", "Digital Radar"); the analog RD
                        // beacon's model field holds other data that may
                        // happen to decode as a string.
                        let model_name = Some(match subtype {
                            protocol::beacon56::RD | protocol::beacon56::RD_ANALOG_ALT => {
                                model.to_string()
                            }
                            _ => c_string(&data.model_name)
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .unwrap_or_else(|| model.to_string()),
                        });

                        if self
                            .ids
                            .insert(
                                link_id,
                                RadarState {
                                    model_name: model_name.clone(),
                                    model,
                                    cyclone: false,
                                },
                            )
                            .is_none()
                        {
                            log::debug!(
                                "{}: RD located via report: {:02X?} len {}",
                                from,
                                report,
                                report.len()
                            );
                            log::debug!(
                                "{}: link_id: {:08X} model_name: {:?} model {}",
                                from,
                                link_id,
                                model_name,
                                model
                            );
                        }
                    }
                    protocol::beacon56::W3 => {
                        // W3 wireless bridge — a Quantum identity beacon with
                        // the correct addresses arrives separately.
                        log::debug!("{}: W3 bridge beacon (ignored, using direct Quantum)", from);
                    }
                    protocol::beacon56::MFD => {
                        log::debug!("{}: MFD announcement (ignored)", from);
                    }
                    _ => {
                        let model_name = c_string(&data.model_name);
                        if self.should_report_unknown_subtype(subtype, model_name) {
                            log::warn!(
                                "{}: ignoring unknown 56-byte beacon subtype 0x{:02x} from \
                                 {:?}; please report this at \
                                 https://github.com/MarineYachtRadar/mayara-server/issues",
                                from,
                                subtype,
                                model_name.unwrap_or_default(),
                            );
                        } else {
                            log::debug!(
                                "{}: unknown 56-byte beacon subtype 0x{:02x} from {:?}",
                                from,
                                subtype,
                                model_name.unwrap_or_default(),
                            );
                        }
                    }
                }
            }
            Err(e) => {
                bail!(e);
            }
        }
        Ok(())
    }

    /// Whether this is a radar that its receiver forgot in this run, for its
    /// next beacon to find it with two ranges or as a Cyclone. Not one that is known to have
    /// two ranges from the settings saved for it alone: that can be another
    /// radar than the one the locator had found.
    fn forgot_to_find_anew(&self, info: &RadarInfo) -> bool {
        info.hardware_id.as_deref().is_some_and(|hardware_id| {
            self.dual_range.contains(hardware_id) || self.dual_range.is_cyclone(hardware_id)
        })
    }

    fn found(
        &self,
        info: RadarInfo,
        base_model: BaseModel,
        sender: &Ipv4Addr,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) {
        info.controls
            .set_string(&ControlId::UserName, info.key())
            .unwrap();

        // While the locator listens only for a silent radar that may have
        // moved, another radar it hears is not one to add. A radar that was
        // forgotten a moment ago, only to be found again as one with two
        // ranges, is no other radar.
        if !forget_if_moved(radars, &info, sender)
            && !radars.keep_looking(&self.args)
            && radars.get_by_key(&info.key()).is_none()
            && !self.forgot_to_find_anew(&info)
        {
            return;
        }

        if let Some(mut info) = radars.add(info) {
            // It's new, start the RadarProcessor thread
            info.start_outputs(radars, subsys);

            let report_name = info.key();
            radars.update(&mut info);

            // Start the NavData sender to feed position/heading to the
            // radar every 100ms. Required for Doppler and MARPA.
            let send_addr = info.send_command_addr;
            let nic_addr = info.nic_addr;
            let radar_key = report_name.clone();
            let navdata_name = format!("{}-navdata", report_name);
            let navdata = subsys.start(SubsystemBuilder::new(
                navdata_name,
                async move |s: &mut SubsystemHandle| {
                    match crate::network::create_connected_send_from_any_port(&send_addr, &nic_addr)
                    {
                        Ok(sock) => {
                            let plotters = match base_model {
                                BaseModel::Quantum => navdata::listen_for_plotters(&nic_addr),
                                BaseModel::RD => None,
                            };
                            navdata::run(s, sock, plotters, radar_key)
                                .await
                                .map_err(|e| e.into())
                        }
                        Err(e) => {
                            log::warn!("Failed to create NavData socket: {}", e);
                            Ok::<(), anyhow::Error>(())
                        }
                    }
                },
            ));
            radars.track_task(&report_name, navdata);

            let report_receiver = report::RaymarineReportReceiver::new(
                &self.args,
                info,
                radars.clone(),
                base_model,
                self.external_seen.clone(),
                self.dual_range.clone(),
            );

            radars.track_task(
                &report_name,
                subsys.start(SubsystemBuilder::new(
                    &report_name,
                    async move |s: &mut SubsystemHandle| report_receiver.run(s).await,
                )),
            );
        }
    }
}

/// Forget the radar `seen` names when it is known at another address, so
/// that it is registered anew at the address it has now. Returns whether it
/// was forgotten.
///
/// A radar gets a new address when another DHCP server answers it after a
/// restart. Its receiver, command sender and boat data sender are all bound
/// to the address it was found at, and a Raymarine radar is never forgotten
/// for being silent, so they would talk to the old address until mayara
/// restarts.
///
/// Only a beacon that `sender` sent from the new address itself moves the
/// radar. An MFD relays its own view of a radar, with an address that may
/// be reachable only by that MFD, and such a beacon must not take a radar
/// away from the address it answers on.
fn forget_if_moved(radars: &SharedRadars, seen: &RadarInfo, sender: &Ipv4Addr) -> bool {
    let key = seen.key();
    let Some(known) = radars.get_by_key(&key) else {
        return false;
    };
    if seen.send_command_addr.ip() != sender {
        return false;
    }
    // Only the command address tells where the radar is. One radar sends
    // beacons for several report groups, so those differ without a move.
    if known.send_command_addr == seen.send_command_addr {
        return false;
    }
    log::info!(
        "{}: radar moved from {} to {}, locating it anew",
        key,
        known.send_command_addr,
        seen.send_command_addr
    );
    radars.remove(&key);
    true
}

impl RadarLocator for RaymarineLocator {
    fn process(
        &mut self,
        report: &[u8],
        from: &SocketAddrV4,
        nic_addr: &Ipv4Addr,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) -> Result<(), io::Error> {
        if report.len() < 2 {
            return Ok(());
        }

        log::trace!(
            "{}: Raymarine report: {:02X?} len {}",
            from,
            report,
            report.len()
        );
        log::trace!("{}: printable:     {}", from, PrintableSlice::new(report));

        if is_external_controller(report, from.ip(), nic_addr) {
            log::debug!(
                "{}: external Raymarine controller observed (len {})",
                from,
                report.len()
            );
            self.external_seen.mark();
        }

        match report.len() {
            protocol::beacon36::LEN => {
                match Self::process_beacon_36_report(self, report, from.ip(), nic_addr, radars) {
                    Ok(Some((info, base_model))) => {
                        self.found(info, base_model, from.ip(), radars, subsys);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::error!("{}: Error processing beacon: {}", from, e);
                    }
                }
            }
            protocol::beacon56::LEN | protocol::beacon56::SHORT_LEN => {
                match Self::process_beacon_56_report(self, report, nic_addr) {
                    Ok(()) => {}

                    Err(e) => {
                        log::error!("{}: Error processing beacon: {}", from, e);
                    }
                }
            }
            _ => {
                log::trace!(
                    "{}: Unknown Raymarine report length: {}",
                    from,
                    report.len()
                );
            }
        }

        Ok(())
    }

    fn clone(&self) -> Box<dyn RadarLocator> {
        Box::new(Clone::clone(self))
    }
}

/// Whether `report` shows another controller on the network: a controller's
/// signal, sent by someone other than this host.
fn is_external_controller(report: &[u8], from: &Ipv4Addr, nic_addr: &Ipv4Addr) -> bool {
    is_external_controller_signal(report)
        && from != nic_addr
        && !crate::network::is_host_address(from)
}

/// True if `report` looks like a packet another Raymarine controller (MFD or
/// another mayara) would emit on the beacon group: the 16-byte `ABCDEFGHIJKLMNOP`
/// wake literal, the 102-byte WOL signature, or a 56-byte beacon with the
/// MFD subtype. [`is_external_controller`] adds the "not us" filter.
fn is_external_controller_signal(report: &[u8]) -> bool {
    match report.len() {
        16 => report == RAYMARINE_WAKE_RADAR,
        102 => report == RAYMARINE_WOL_RADAR,
        protocol::beacon56::LEN => {
            // beacon_type at 0, subtype at 4 (both u32 LE)
            let beacon_type = u32::from_le_bytes(report[0..4].try_into().unwrap());
            let subtype = u32::from_le_bytes(report[4..8].try_into().unwrap());
            beacon_type == protocol::beacon56::TYPE_IDENTITY && subtype == protocol::beacon56::MFD
        }
        _ => false,
    }
}

/// Whether `report` is the beacon of a Raymarine plotter, and not a mayara's.
///
/// The address a beacon names need not be the one it came from: on its own
/// Wi-Fi a plotter sends from its access point address and still names its
/// wired one. So a mayara is told apart by content: every mayara sends
/// [`RAYMARINE_MFD_BEACON`] as it is, and a plotter relays that to its Wi-Fi
/// from its own address. The plotter that beacon was copied from sends the
/// same bytes, and is known by coming from the address they name.
fn is_plotter(report: &[u8], from: &Ipv4Addr) -> bool {
    is_plotter_beacon(report, from) && !crate::network::is_host_address(from)
}

fn is_plotter_beacon(report: &[u8], from: &Ipv4Addr) -> bool {
    report.len() == protocol::beacon56::LEN
        && decode_head::<RaymarineBeacon56>(report).is_ok_and(|beacon| {
            beacon.beacon_type == protocol::beacon56::TYPE_IDENTITY
                && beacon.subtype == protocol::beacon56::MFD
                && (report != RAYMARINE_MFD_BEACON || Ipv4Addr::from(beacon.address) == *from)
        })
}

const RAYMARINE_MFD_BEACON: [u8; 56] = [
    0x01, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x38, 0x8c, 0x81, 0xd4, 0x6a, 0x01, 0x0e, 0x83,
    0x6c, 0x03, 0x12, 0xc6, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0x00,
];
const RAYMARINE_WAKE_RADAR: [u8; 16] = [
    0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x4b, 0x4c, 0x4d, 0x4e, 0x4f, 0x50,
];
const RAYMARINE_WOL_RADAR: [u8; 102] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd,
    0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11,
    0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0,
    0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef,
    0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd,
    0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11, 0xc7, 0xd, 0xef, 0xa0, 0x0, 0x11,
    0xc7, 0xd, 0xef, 0xa0,
];

/// How many WOL magic packets to send per beacon cycle. An Axiom wakes a
/// radar with a burst of 7–10 WOLs, never a single one — a lone multicast
/// datagram to a dozing WiFi radar is routinely lost. Wire-confirmed in
/// MarineYachtRadar/mayara-server#160.
const WOL_WAKE_BURST: usize = 8;

/// How many wake literals an E-series Classic MFD sends in one go, as captured
/// from an E120.
const RD_WAKE_LITERAL_BURST: usize = 10;

/// Raymarine MFDs emit their radar traffic with IP TTL 10, and an Axiom acting
/// as a radar's WiFi access point only relays packets whose TTL is > 1 (router
/// semantics: TTL 1 means link-local only). Send our wake bursts *and* our
/// command traffic with the same TTL so they are eligible for that relay — on
/// the local link a larger TTL changes nothing. Wire-confirmed against a live
/// Axiom in MarineYachtRadar/mayara-server#160. Raymarine-specific: other
/// brands keep the OS default.
pub(super) const RAYMARINE_RELAY_TTL: u32 = 10;

/// Gap between the packets of an on-demand wake burst, matching the ~20 ms
/// spacing observed from an Axiom and an E120.
const WAKE_BURST_SPACING: Duration = Duration::from_millis(20);

/// What an Axiom sends a Quantum when the user presses "On": a burst of
/// [`WOL_WAKE_BURST`] magic packets.
fn quantum_wake_packets() -> Vec<&'static [u8]> {
    std::iter::repeat_n(&RAYMARINE_WOL_RADAR[..], WOL_WAKE_BURST).collect()
}

/// What is sent to wake an RD radome. An E-series Classic MFD, of the RD's own
/// generation, sends only the wake literal, as a burst of
/// [`RD_WAKE_LITERAL_BURST`]; an Axiom, which wakes every model alike, follows
/// the literal with magic packets, so those are sent as well. No capture shows
/// a sleeping RD answering either yet (#867).
fn rd_wake_packets() -> Vec<&'static [u8]> {
    std::iter::repeat_n(&RAYMARINE_WAKE_RADAR[..], RD_WAKE_LITERAL_BURST)
        .chain(std::iter::repeat_n(
            &RAYMARINE_WOL_RADAR[..],
            WOL_WAKE_BURST,
        ))
        .collect()
}

/// Send `packets` [`WAKE_BURST_SPACING`] apart to the wired beacon group, with
/// [`RAYMARINE_RELAY_TTL`] so an Axiom relaying to a WiFi radar forwards them.
/// Failures are logged, not returned — the caller's mode command should still
/// go out.
async fn send_wake_burst(nic_addr: &Ipv4Addr, packets: &[&[u8]]) {
    let SocketAddr::V4(addr) = RAYMARINE_BEACON_ADDRESS else {
        return;
    };
    match crate::network::create_connected_send(&addr, nic_addr) {
        Ok(sock) => {
            if let Err(e) = sock.set_multicast_ttl_v4(RAYMARINE_RELAY_TTL) {
                log::warn!("via {}: wake burst TTL: {}", nic_addr, e);
            }
            for packet in packets {
                if let Err(e) = sock.send(packet).await {
                    log::warn!("via {}: wake burst send failed: {}", nic_addr, e);
                    return;
                }
                tokio::time::sleep(WAKE_BURST_SPACING).await;
            }
            log::info!("via {}: sent wake burst", nic_addr);
        }
        Err(e) => log::warn!("via {}: wake burst socket: {}", nic_addr, e),
    }
}

/// The discovery/wake packets sent to a beacon group each locator cycle:
/// the MFD announce, the wake literal, then the WOL magic packet as a burst.
fn beacon_request_packets() -> Vec<&'static [u8]> {
    let mut packets: Vec<&'static [u8]> = vec![&RAYMARINE_MFD_BEACON, &RAYMARINE_WAKE_RADAR];
    for _ in 0..WOL_WAKE_BURST {
        packets.push(&RAYMARINE_WOL_RADAR);
    }
    packets
}

/// Register the Raymarine locator's beacon/wake multicast groups.
///
/// Both groups are always registered: the wired/RayNet group
/// (`224.0.0.1:5800`) and the Quantum group (`232.1.1.1:5800`). No-op if a
/// Raymarine locator is already registered.
pub(super) fn new(args: &Cli, addresses: &mut Vec<LocatorAddress>) {
    if !addresses.iter().any(|i| i.id == LocatorId::Raymarine) {
        // Both groups, unconditionally. RayNet radomes and MFDs announce on
        // 224.0.0.1:5800; a Quantum reports on 232.1.1.1:5800 even when its
        // own link to the MFD is WiFi and mayara sits on the wired side, so
        // that group has to be joined on a purely wired host too.
        //
        // This deliberately does not depend on `--allow-wifi`: that flag is
        // about which of *mayara's own* interfaces are used, and says nothing
        // about which multicast groups a radar announces on.
        let beacon_addresses = [&RAYMARINE_BEACON_ADDRESS, &RAYMARINE_QUANTUM_WIFI_ADDRESS];

        for beacon_address in beacon_addresses {
            addresses.push(
                LocatorAddress::new(
                    LocatorId::Raymarine,
                    beacon_address,
                    Brand::Raymarine,
                    beacon_request_packets(),
                    Box::new(RaymarineLocator::new(args.clone())),
                )
                .with_beacon_multicast_ttl(RAYMARINE_RELAY_TTL),
            );
        }
    }
}

#[cfg(test)]
mod tests {

    use std::net::{Ipv4Addr, SocketAddrV4};

    use clap::Parser;

    use super::{
        BaseModel, MAX_REPORTED_UNKNOWN_SUBTYPES, RAYMARINE_BEACON_ADDRESS,
        RAYMARINE_QUANTUM_WIFI_ADDRESS, RaymarineModel, forget_if_moved, protocol,
    };
    use crate::brand::LocatorId;
    use crate::locator::LocatorAddress;
    use crate::{Cli, brand::raymarine::RaymarineLocator, radar::SharedRadars};

    fn raymarine_beacon_groups(extra_args: &[&str]) -> Vec<std::net::SocketAddr> {
        let mut argv = vec!["mayara-server"];
        argv.extend_from_slice(extra_args);
        let args = Cli::parse_from(argv);
        let mut addresses: Vec<LocatorAddress> = Vec::new();
        super::new(&args, &mut addresses);
        addresses
            .iter()
            .filter(|a| a.id == LocatorId::Raymarine)
            .map(|a| a.address)
            .collect()
    }

    #[test]
    fn both_beacon_groups_are_registered_by_default() {
        // A Quantum reports on 232.1.1.1:5800 even when mayara is wired, so
        // that group must be joined without asking for it.
        let groups = raymarine_beacon_groups(&[]);
        assert_eq!(
            groups,
            vec![RAYMARINE_BEACON_ADDRESS, RAYMARINE_QUANTUM_WIFI_ADDRESS],
            "both the RayNet and Quantum groups must be registered by default"
        );
    }

    #[test]
    fn allow_wifi_does_not_change_the_beacon_groups() {
        // --allow-wifi selects which of mayara's own interfaces are used; it
        // has nothing to say about which groups a radar announces on.
        assert_eq!(
            raymarine_beacon_groups(&["--allow-wifi"]),
            raymarine_beacon_groups(&[]),
            "--allow-wifi must not change the set of Raymarine beacon groups"
        );
    }

    #[test]
    fn an_rd_is_woken_with_the_literal_burst_then_magic_packets() {
        let packets = super::rd_wake_packets();
        let (literals, wols) = packets.split_at(super::RD_WAKE_LITERAL_BURST);

        assert!(literals.iter().all(|p| *p == super::RAYMARINE_WAKE_RADAR));
        assert_eq!(wols.len(), super::WOL_WAKE_BURST);
        assert!(wols.iter().all(|p| *p == super::RAYMARINE_WOL_RADAR));
    }

    #[test]
    fn a_quantum_is_woken_with_magic_packets_alone() {
        let packets = super::quantum_wake_packets();

        assert_eq!(packets.len(), super::WOL_WAKE_BURST);
        assert!(packets.iter().all(|p| *p == super::RAYMARINE_WOL_RADAR));
    }

    #[test]
    fn wol_wake_is_sent_as_burst() {
        // An Axiom wakes a radar with a burst of WOLs, never a single one —
        // a lone multicast datagram to a dozing WiFi radar is routinely lost.
        // Every Raymarine beacon group (RayNet and Quantum) must get the MFD
        // announce and wake literal once each,
        // the WOL magic packet repeated as a burst, and the relay TTL.
        for extra_args in [&[][..], &["--allow-wifi"][..]] {
            let args = Cli::parse_from(std::iter::once("mayara-server").chain(extra_args.to_vec()));
            let mut addresses: Vec<LocatorAddress> = Vec::new();
            super::new(&args, &mut addresses);
            let raymarine: Vec<_> = addresses
                .iter()
                .filter(|a| a.id == LocatorId::Raymarine)
                .collect();
            assert!(!raymarine.is_empty());
            for a in raymarine {
                let wols = a
                    .beacon_request_packets
                    .iter()
                    .filter(|p| **p == super::RAYMARINE_WOL_RADAR)
                    .count();
                assert_eq!(wols, super::WOL_WAKE_BURST, "group {}", a.address);
                assert_eq!(
                    a.beacon_request_packets.len(),
                    super::WOL_WAKE_BURST + 2,
                    "group {}: expected MFD announce + wake literal + WOL burst",
                    a.address
                );
                assert_eq!(
                    a.beacon_multicast_ttl,
                    Some(super::RAYMARINE_RELAY_TTL),
                    "group {}: Raymarine beacons must carry the relay-eligible TTL",
                    a.address
                );
            }
        }
    }

    #[test]
    fn decode_raymarine_locator_beacon() {
        let args = Cli::parse_from(["my_program"]);

        const VIA: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
        // The Quantum sends its beacons from its own address
        const QUANTUM: Ipv4Addr = Ipv4Addr::new(198, 18, 6, 214);
        const WIRED_QUANTUM: Ipv4Addr = Ipv4Addr::new(10, 30, 200, 221);

        // This is a real beacon message from a Raymarine Quantum radar (E704980880217-NewZealand)
        // File "radar transmitting with range changes.pcap.gz"
        // Radar sends from 198.18.6.214 to 224.0.0.1:5800
        // packets of length 36, 56 and 70.
        // Spoke data seems to be on 232.1.243.1:2574
        const DATA1_36: [u8; 36] = [
            0x0, 0x0, 0x0, 0x0, 0x58, 0x6b, 0x80, 0xd6, 0x28, 0x0, 0x0, 0x0, 0x3, 0x0, 0x64, 0x0,
            0x6, 0x8, 0x10, 0x0, 0x1, 0xf3, 0x1, 0xe8, 0xe, 0xa, 0x11, 0x0, 0xd6, 0x6, 0x12, 0xc6,
            0xf, 0xa, 0x36, 0x0,
        ];
        const DATA1_56: [u8; 56] = [
            0x1, 0x0, 0x0, 0x0, 0x66, 0x0, 0x0, 0x0, 0x58, 0x6b, 0x80, 0xd6, 0xf3, 0x0, 0x0, 0x0,
            0xf3, 0x0, 0xa8, 0xc0, 0x51, 0x75, 0x61, 0x6e, 0x74, 0x75, 0x6d, 0x52, 0x61, 0x64,
            0x61, 0x72, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0,
            0x0, 0x0, 0x0, 0x0, 0x0, 0x2, 0x0, 0x0, 0x0,
        ];

        // The same radar transmitting via wired connection
        // Radar IP 10.30.200.221 sends to UDP 5800 a lot but only the messages
        // coming from port 5800 seem to be useful (sofar!)
        //
        const DATA2_36: [u8; 36] = [
            0x0, 0x0, 0x0, 0x0, // message_type
            0x58, 0x6b, 0x80, 0xd6, // link id
            0x28, 0x0, 0x0, 0x0, // submessage type
            0x3, 0x0, 0x64, 0x0, // ?
            0x6, 0x8, 0x10, 0x0, // ?
            0x1, 0xa7, 0x1, 0xe8, 0xe, 0xa, // 232.1.167.1:2574
            0x11, 0x0, // ?
            0xdd, 0xc8, 0x1e, 0xa, 0xf, 0xa, // 10.30.200.221:2575
            0x36, 0x0, // ?
        ];
        const DATA2_56: [u8; 56] = [
            0x1, 0x0, 0x0, 0x0, // message_type
            0x66, 0x0, 0x0, 0x0, // subtype?
            0x58, 0x6b, 0x80, 0xd6, // link id
            0xf3, 0x0, 0x0, 0x0, //
            0xa7, 0x27, 0xa8, 0xc0, //
            0x51, 0x75, 0x61, 0x6e, 0x74, 0x75, 0x6d, // "Quantum"
            0x52, 0x61, 0x64, 0x61, 0x72, // "Radar"
            0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0,
            0x0, 0x0, 0x0, // remaining blank bytes fills 32 bytes
            0x2, 0x0, 0x0, 0x0,
        ];

        // Analog radar connected to Eseries MFD
        // MFD IP addr 10.0.234.47
        const DATA3_36: [u8; 36] = [
            0x0, 0x0, 0x0, 0x0, // message_type
            0xb1, 0x69, 0xc2, 0xb2, // link_id
            0x1, 0x0, 0x0, 0x0, // sub_type 1
            0x1, 0x0, 0x1e, 0x0, //
            0xb, 0x8, 0x10, 0x0, //
            231, 69, 29, 224, 0x6, 0xa, 0x0, 0x0, // 224.29.69.231:2566 The radar sends to ...
            47, 234, 0, 10, 11, 8, 0, 0, // 10.0.234.47:2059 ... and receives on
        ];
        const DATA3_56: [u8; 56] = [
            0x1, 0x0, 0x0, 0x0, // message_type
            0x1, 0x0, 0x0, 0x0, // sub_type
            0xb1, 0x69, 0xc2, 0xb2, // link_id
            0xb, 0x2, 0x0, 0x0, //
            0x2f, 0xea, 0x0, 0xa, 0x0, //
            // From here on lots of ascii number (3 = 0x33) and 0xcc ...
            0x31, 0xcc, 0x33, 0xcc, 0x33, 0xcc, 0x33, 0xcc, 0x33, 0x4e, 0x37, 0xcc, 0x27, 0xcc,
            0x33, 0xcc, 0x33, 0xcc, 0x33, 0xcc, 0x30, 0xcc, 0x13, 0xc8, 0x33, 0xcc, 0x13, 0xcc,
            0x33, 0xc0, 0x13, 0x2, 0x0, 0x1, 0x0,
        ];

        let radars = &SharedRadars::new();
        let mut state = RaymarineLocator::new(args.clone());
        let r = state.process_beacon_36_report(&DATA1_36, &QUANTUM, &VIA, radars);
        assert!(r.is_ok());
        let r = r.unwrap();
        assert!(r.is_none());
        let r = state.process_beacon_56_report(&DATA1_56, &VIA);
        assert!(r.is_ok());
        let r = state.process_beacon_36_report(&DATA1_36, &QUANTUM, &VIA, radars);
        assert!(r.is_ok());
        let r = r.unwrap();
        assert!(r.is_some());
        let (r, model) = r.unwrap();
        log::debug!("Radar: {:?} model: {:?}", r, model);
        assert_eq!(model, BaseModel::Quantum);
        assert_eq!(r.controls.model_name(), Some("Quantum".to_string()));
        assert_eq!(r.serial_no, None);
        assert_eq!(
            r.send_command_addr,
            SocketAddrV4::new(Ipv4Addr::new(198, 18, 6, 214), 2575)
        );
        assert_eq!(
            r.spoke_data_addr,
            SocketAddrV4::new(Ipv4Addr::new(232, 1, 243, 1), 2574)
        );
        assert_eq!(
            r.report_addr,
            SocketAddrV4::new(Ipv4Addr::new(232, 1, 243, 1), 2574)
        );

        let mut state = RaymarineLocator::new(args.clone());
        let r = state.process_beacon_36_report(&DATA2_36, &WIRED_QUANTUM, &VIA, radars);
        assert!(r.is_ok());
        let r = r.unwrap();
        assert!(r.is_none());
        let r = state.process_beacon_56_report(&DATA2_56, &VIA);
        assert!(r.is_ok());
        let r = state.process_beacon_36_report(&DATA2_36, &WIRED_QUANTUM, &VIA, radars);
        assert!(r.is_ok());
        let r = r.unwrap();
        assert!(r.is_some());
        let (r, model) = r.unwrap();
        log::debug!("Radar: {:?} model: {:?}", r, model);
        assert_eq!(model, BaseModel::Quantum);
        assert_eq!(r.controls.model_name(), Some("Quantum".to_string()));
        assert_eq!(r.serial_no, None);
        assert_eq!(
            r.send_command_addr,
            SocketAddrV4::new(Ipv4Addr::new(10, 30, 200, 221), 2575)
        );
        assert_eq!(
            r.spoke_data_addr,
            SocketAddrV4::new(Ipv4Addr::new(232, 1, 167, 1), 2574)
        );
        assert_eq!(
            r.report_addr,
            SocketAddrV4::new(Ipv4Addr::new(232, 1, 167, 1), 2574)
        );

        let mut state = RaymarineLocator::new(args);
        let r = state.process_beacon_36_report(&DATA3_36, &VIA, &VIA, radars);
        assert!(r.is_ok());
        let r = r.unwrap();
        assert!(r.is_none());
        let r = state.process_beacon_56_report(&DATA3_56, &VIA);
        assert!(r.is_ok());
        let r = state.process_beacon_36_report(&DATA3_36, &VIA, &VIA, radars);
        assert!(r.is_ok());
        let r = r.unwrap();
        assert!(r.is_some());
        let (r, model) = r.unwrap();
        log::debug!("Radar: {:?} model: {:?}", r, model);
        assert_eq!(model, BaseModel::RD);
        assert_eq!(r.controls.model_name(), Some("RD".to_string()));
        assert_eq!(r.serial_no, None);
        assert_eq!(
            r.send_command_addr,
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 234, 47), 2059)
        );
        assert_eq!(
            r.spoke_data_addr,
            SocketAddrV4::new(Ipv4Addr::new(224, 29, 69, 231), 2566)
        );
        assert_eq!(
            r.report_addr,
            SocketAddrV4::new(Ipv4Addr::new(224, 29, 69, 231), 2566)
        );
    }

    #[test]
    fn rd418d_dome_discovery() {
        // Real beacons from an RD418D digital radome (issue #419): radar at
        // 10.18.106.155 announcing to 224.0.0.1:5800 on RayNet.
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);
        let radars = &SharedRadars::new();
        const SRC: Ipv4Addr = Ipv4Addr::new(10, 18, 106, 155);

        // 56-byte identity beacon: subtype 0x0b, model "Ethernet Dome".
        const BEACON_56: [u8; 56] = [
            0x01, 0x00, 0x00, 0x00, 0x0b, 0x00, 0x00, 0x00, 0x53, 0xc0, 0xc0, 0xb8, 0x68, 0x00,
            0x00, 0x00, 0x9b, 0x6a, 0x12, 0x0a, 0x45, 0x74, 0x68, 0x65, 0x72, 0x6e, 0x65, 0x74,
            0x20, 0x44, 0x6f, 0x6d, 0x65, 0x00, 0x06, 0x00, 0xa0, 0x02, 0x05, 0x00, 0xfc, 0xc0,
            0x06, 0x00, 0xe8, 0x03, 0x00, 0x00, 0xfd, 0xff, 0xff, 0xff, 0x00, 0x00, 0x05, 0x00,
        ];
        // 36-byte address beacon subtype 0x01 (RD): report=226.77.83.98:2572,
        // command=10.18.106.155:2573.
        const BEACON_36_RD: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0x53, 0xc0, 0xc0, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x1e, 0x00, 0x06, 0x08, 0x10, 0x00, 0x62, 0x53, 0x4d, 0xe2, 0x0c, 0x0a, 0x00, 0x00,
            0x9b, 0x6a, 0x12, 0x0a, 0x0d, 0x0a, 0x00, 0x00,
        ];
        // Service beacons the dome also emits each cycle (subtypes 0x24 and
        // 0x1b); both must be ignored without creating a radar.
        const BEACON_36_X24: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0x53, 0xc0, 0xc0, 0xb8, 0x24, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x1e, 0x00, 0x06, 0x08, 0x10, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x08, 0x00, 0x00,
            0x9b, 0x6a, 0x12, 0x0a, 0x04, 0x08, 0x00, 0x00,
        ];
        const BEACON_36_X1B: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0x53, 0xc0, 0xc0, 0xb8, 0x1b, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x1e, 0x00, 0x06, 0x08, 0x10, 0x00, 0x02, 0x00, 0x00, 0xe0, 0xa9, 0x16, 0x00, 0x00,
            0x9b, 0x6a, 0x12, 0x0a, 0xaa, 0x16, 0x00, 0x00,
        ];

        // Address beacon before the identity beacon: link unknown, ignored.
        assert!(
            locator
                .process_beacon_36_report(&BEACON_36_RD, &SRC, &SRC, radars)
                .unwrap()
                .is_none()
        );

        locator.process_beacon_56_report(&BEACON_56, &SRC).unwrap();
        let state = locator
            .ids
            .get(&0xb8c0c053)
            .expect("dome identity beacon must register its link_id");
        assert_eq!(state.model, BaseModel::RD);
        assert_eq!(state.model_name.as_deref(), Some("Ethernet Dome"));

        for service in [&BEACON_36_X24, &BEACON_36_X1B] {
            assert!(
                locator
                    .process_beacon_36_report(service, &SRC, &SRC, radars)
                    .unwrap()
                    .is_none(),
                "service subtypes must not create a radar"
            );
        }

        let (info, model) = locator
            .process_beacon_36_report(&BEACON_36_RD, &SRC, &SRC, radars)
            .unwrap()
            .expect("radar should be created");
        assert_eq!(model, BaseModel::RD);
        assert_eq!(info.controls.model_name(), Some("RD".to_string()));
        // Identity comes from the beacons' link_id (0xb8c0c053), not from
        // the address: this dome's IP changes with its DHCP lease, and its
        // report address is a multicast group shared with its listeners.
        assert_eq!(
            info.hardware_id.as_deref(),
            Some("b8c0c053"),
            "the radar's identity must be its link_id"
        );
        assert_eq!(info.key(), "rayc053");
        assert_eq!(
            info.send_command_addr,
            SocketAddrV4::new(Ipv4Addr::new(10, 18, 106, 155), 2573)
        );
        assert_eq!(
            info.addr, info.send_command_addr,
            "the radar is at its command address, not its multicast group"
        );
        assert_eq!(
            crate::radar::legacy_address_key(&info),
            "ray5362",
            "settings saved before the hardware identity are keyed by the report address"
        );
        assert_eq!(
            info.report_addr,
            SocketAddrV4::new(Ipv4Addr::new(226, 77, 83, 98), 2572)
        );
        assert_eq!(info.spoke_data_addr, info.report_addr);
    }

    #[test]
    fn rd418hd_digital_radar_discovery() {
        // Real beacons from an E92142 RD418HD (4kW 18" HD Color Radome):
        // radar at 10.3.82.210 announcing to 224.0.0.1:5800 on RayNet.
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);
        let radars = &SharedRadars::new();
        const SRC: Ipv4Addr = Ipv4Addr::new(10, 3, 82, 210);

        // 56-byte identity beacon: subtype 0x0a, model "Digital Radar".
        const BEACON_56: [u8; 56] = [
            0x01, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0xc2, 0xc1, 0x40, 0xb9, 0xab, 0x01,
            0x00, 0x00, 0xd2, 0x52, 0x03, 0x0a, 0x44, 0x69, 0x67, 0x69, 0x74, 0x61, 0x6c, 0x20,
            0x52, 0x61, 0x64, 0x61, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
        ];
        // 36-byte address beacon subtype 0x01 (RD): report=224.106.90.66:2572,
        // command=10.3.82.210:2573.
        const BEACON_36_RD: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0xc2, 0xc1, 0x40, 0xb9, 0x01, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x1e, 0x00, 0x06, 0x08, 0x10, 0x00, 0x42, 0x5a, 0x6a, 0xe0, 0x0c, 0x0a, 0x00, 0x00,
            0xd2, 0x52, 0x03, 0x0a, 0x0d, 0x0a, 0x00, 0x00,
        ];
        // Service beacons the radome also emits each cycle (subtypes 0x24 and
        // 0x1b); both must be ignored without creating a radar.
        const BEACON_36_X24: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0xc2, 0xc1, 0x40, 0xb9, 0x24, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x1e, 0x00, 0x06, 0x08, 0x10, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x08, 0x00, 0x00,
            0xd2, 0x52, 0x03, 0x0a, 0x04, 0x08, 0x00, 0x00,
        ];
        const BEACON_36_X1B: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0xc2, 0xc1, 0x40, 0xb9, 0x1b, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x1e, 0x00, 0x06, 0x08, 0x10, 0x00, 0x02, 0x00, 0x00, 0xe0, 0xa9, 0x16, 0x00, 0x00,
            0xd2, 0x52, 0x03, 0x0a, 0xaa, 0x16, 0x00, 0x00,
        ];

        // Address beacon before the identity beacon: link unknown, ignored.
        assert!(
            locator
                .process_beacon_36_report(&BEACON_36_RD, &SRC, &SRC, radars)
                .unwrap()
                .is_none()
        );

        locator.process_beacon_56_report(&BEACON_56, &SRC).unwrap();
        let state = locator
            .ids
            .get(&0xb940c1c2)
            .expect("HD radome identity beacon must register its link_id");
        assert_eq!(state.model, BaseModel::RD);
        assert_eq!(state.model_name.as_deref(), Some("Digital Radar"));

        for service in [&BEACON_36_X24, &BEACON_36_X1B] {
            assert!(
                locator
                    .process_beacon_36_report(service, &SRC, &SRC, radars)
                    .unwrap()
                    .is_none(),
                "service subtypes must not create a radar"
            );
        }

        let (info, model) = locator
            .process_beacon_36_report(&BEACON_36_RD, &SRC, &SRC, radars)
            .unwrap()
            .expect("radar should be created");
        assert_eq!(model, BaseModel::RD);
        assert_eq!(
            info.send_command_addr,
            SocketAddrV4::new(Ipv4Addr::new(10, 3, 82, 210), 2573)
        );
        assert_eq!(
            info.report_addr,
            SocketAddrV4::new(Ipv4Addr::new(224, 106, 90, 66), 2572)
        );
        assert_eq!(info.spoke_data_addr, info.report_addr);

        // A beacon does not tell of a second range, so the radar is found
        // as a radar with one...
        assert_eq!(info.dual, None);
        assert_eq!(info.key(), "rayc1c2");

        // ...until its receiver has learnt otherwise from the features
        // report. The next beacon then finds range A.
        locator.dual_range.note("b940c1c2");
        let (info, _) = locator
            .process_beacon_36_report(&BEACON_36_RD, &SRC, &SRC, radars)
            .unwrap()
            .expect("radar should be created");
        assert_eq!(info.dual.as_deref(), Some("A"));
        assert_eq!(info.key(), "rayc1c2A");
        assert!(locator.forgot_to_find_anew(&info));

        // Another radar, known to have two ranges from the settings saved
        // for it, was not forgotten: heard while the locator listens only
        // for the radar it had found, it is not one to add.
        let mut other = info.clone();
        other.hardware_id = Some("b940c1c3".to_string());
        assert_eq!(other.dual.as_deref(), Some("A"));
        assert!(!locator.forgot_to_find_anew(&other));
    }

    #[test]
    fn rd418hd_short_identity_beacon_discovery() {
        // Real beacons from an RD418HD behind an E90W (issue #928): radar at
        // 10.3.21.151. Its identity beacon is 54 bytes, two short of the
        // usual 56.
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);
        let radars = &SharedRadars::new();
        const SRC: Ipv4Addr = Ipv4Addr::new(10, 3, 21, 151);

        // 54-byte identity beacon: subtype 0x0a, model "Digital Radar".
        const BEACON_54: [u8; protocol::beacon56::SHORT_LEN] = [
            0x01, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x20, 0x2e, 0x40, 0xb9, 0x3c, 0x01,
            0x00, 0x00, 0x97, 0x15, 0x03, 0x0a, 0x44, 0x69, 0x67, 0x69, 0x74, 0x61, 0x6c, 0x20,
            0x52, 0x61, 0x64, 0x61, 0x72, 0x00, 0x08, 0x00, 0x34, 0xdc, 0x08, 0x00, 0xe8, 0xaa,
            0x08, 0x00, 0xff, 0xff, 0xff, 0xff, 0x6e, 0xaf, 0x08, 0x00, 0x00, 0x00,
        ];
        // 36-byte address beacon subtype 0x01 (RD): report=224.98.178.226:2572,
        // command=10.3.21.151:2573.
        const BEACON_36_RD: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0x20, 0x2e, 0x40, 0xb9, 0x01, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x1e, 0x00, 0x06, 0x08, 0x10, 0x00, 0xe2, 0xb2, 0x62, 0xe0, 0x0c, 0x0a, 0x00, 0x00,
            0x97, 0x15, 0x03, 0x0a, 0x0d, 0x0a, 0x00, 0x00,
        ];
        // Service beacon subtype 0x1b, ignored without creating a radar.
        const BEACON_36_X1B: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0x20, 0x2e, 0x40, 0xb9, 0x1b, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x1e, 0x00, 0x06, 0x08, 0x10, 0x00, 0x02, 0x00, 0x00, 0xe0, 0xa9, 0x16, 0x00, 0x00,
            0x97, 0x15, 0x03, 0x0a, 0xaa, 0x16, 0x00, 0x00,
        ];

        locator.process_beacon_56_report(&BEACON_54, &SRC).unwrap();
        let state = locator
            .ids
            .get(&0xb9402e20)
            .expect("the 54-byte identity beacon must register its link_id");
        assert_eq!(state.model, BaseModel::RD);
        assert_eq!(state.model_name.as_deref(), Some("Digital Radar"));

        assert!(
            locator
                .process_beacon_36_report(&BEACON_36_X1B, &SRC, &SRC, radars)
                .unwrap()
                .is_none(),
            "service subtypes must not create a radar"
        );

        let (info, model) = locator
            .process_beacon_36_report(&BEACON_36_RD, &SRC, &SRC, radars)
            .unwrap()
            .expect("radar should be created");
        assert_eq!(model, BaseModel::RD);
        assert_eq!(
            info.send_command_addr,
            SocketAddrV4::new(Ipv4Addr::new(10, 3, 21, 151), 2573)
        );
        assert_eq!(
            info.report_addr,
            SocketAddrV4::new(Ipv4Addr::new(224, 98, 178, 226), 2572)
        );
    }

    /// The part number is the only thing that says whether a radar has
    /// Doppler, and `update_when_model_known` gates the Doppler control on it.
    /// A Q24C must resolve to `doppler: false` or that gate lets it through.
    /// See #705.
    /// The 56-byte subtype is Raymarine's LNET_UNIT_TYPE_T. Every member of
    /// the Quantum family speaks the Quantum protocol, so all of them must be
    /// recognised as a radar — a Cyclone or a Q24W was previously discarded at
    /// discovery exactly as the Q24C in #701 was.
    #[test]
    fn the_whole_quantum_family_is_recognised() {
        use protocol::beacon56::is_quantum_family;

        for (subtype, what) in [
            (0x4cu32, "Quantum Radome E70210"),
            (0x52, "Quantum WiFi E70344"),
            (0x53, "Quantum Johnson Outdoors"),
            (0x5f, "Quantum FLIR"),
            (0x66, "Quantum 2 Doppler E70498"),
            (0x7d, "first Cyclone"),
            (0x80, "a Cyclone in the middle of the range"),
            (0x86, "last Cyclone"),
        ] {
            assert!(is_quantum_family(subtype), "0x{subtype:02x} is a {what}");
        }

        for (subtype, what) in [
            (
                0x4du32,
                "the W3 bridge, which carries a radar but is not one",
            ),
            (0x11, "an MFD"),
            (0x0a, "a digital HD radome, which speaks the RD protocol"),
            (0x0b, "a digital radome"),
            (0x7c, "just below the Cyclone range"),
            (0x87, "just above the Cyclone range"),
        ] {
            assert!(!is_quantum_family(subtype), "0x{subtype:02x} is {what}");
        }
    }

    #[test]
    fn part_number_decides_doppler_capability() {
        for (part, model_name, doppler) in [
            ("E70210", "Quantum Q24C", false),
            ("E70344", "Quantum Q24W", false),
            ("E70498", "Quantum Q24D", true),
            ("E70620", "Cyclone", true),
            ("E70621", "Cyclone Pro", true),
            ("E70622", "Cyclone Ultra", true),
            ("E70623", "Cyclone with camera", true),
            ("E70624", "Cyclone Pro with camera", true),
            ("E70625", "Cyclone Ultra with camera", true),
            ("E70626", "Cyclone Ultra KH", true),
            ("E70627", "Cyclone Ultra KH with camera", true),
            ("E70632", "Cyclone Pro KH", true),
            ("E70633", "Cyclone Pro KH with camera", true),
            ("E92142", "RD418HD", false),
        ] {
            let model = RaymarineModel::try_into(part)
                .unwrap_or_else(|| panic!("{part} must be a known part number"));
            assert_eq!(model.name, model_name, "{part} name");
            assert_eq!(model.doppler, doppler, "{part} Doppler capability");
        }
    }

    /// Every Cyclone pedestal the plotter's product table has is known, with
    /// the room its spokes need; the part numbers between them, which that
    /// table does not have, are not taken for radars.
    #[test]
    fn every_cyclone_pedestal_is_known() {
        for part in [
            "E70620", "E70621", "E70622", "E70623", "E70624", "E70625", "E70626", "E70627",
            "E70632", "E70633",
        ] {
            let model = RaymarineModel::try_into(part)
                .unwrap_or_else(|| panic!("{part} must be a known part number"));
            assert_eq!(model.model, BaseModel::Quantum, "{part}");
            assert!(model.name.starts_with("Cyclone"), "{part}");
            assert_eq!(
                model.max_spoke_len,
                protocol::CYCLONE_MAX_SPOKE_LEN,
                "{part}"
            );
        }
        for part in ["E70619", "E70628", "E70629", "E70630", "E70631", "E70634"] {
            assert!(RaymarineModel::try_into(part).is_none(), "{part}");
        }
        for (part, max_spoke_len) in [("E70210", 252), ("E70344", 252), ("E70498", 252)] {
            let model = RaymarineModel::try_into(part).unwrap();
            assert_eq!(model.max_spoke_len, max_spoke_len, "{part}");
        }
    }

    /// A Cyclone, known by the unit type in its identity beacon, is given a
    /// picture of its own size, sent as the radar gives it. A Quantum keeps
    /// its 250 spokes of 252 samples, resampled for clients.
    #[test]
    fn a_cyclone_is_located_with_a_finer_picture_than_a_quantum() {
        use crate::radar::settings::ControlId;

        // The beacons of a Quantum from MarineYachtRadar/mayara-server#701;
        // those of the Cyclones differ in the unit type alone, which no
        // capture shows.
        const BEACON_56: [u8; 56] = [
            0x01, 0x00, 0x00, 0x00, 0x4C, 0x00, 0x00, 0x00, 0x37, 0x39, 0x82, 0xCB, 0xA2, 0x00,
            0x00, 0x00, 0x9B, 0x00, 0xA8, 0xC0, 0x51, 0x75, 0x61, 0x6E, 0x74, 0x75, 0x6D, 0x52,
            0x61, 0x64, 0x61, 0x72, 0x00, 0x00, 0x00, 0x00, 0xA5, 0xA5, 0xA5, 0xA5, 0xE4, 0x7F,
            0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0xA5, 0xA5, 0xA5, 0xA5, 0x02, 0x00, 0x00, 0x00,
        ];
        const BEACON_36: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0x37, 0x39, 0x82, 0xCB, 0x28, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x64, 0x00, 0x06, 0x08, 0x10, 0x00, 0x01, 0x9B, 0x01, 0xE8, 0x0E, 0x0A, 0x0A, 0x00,
            0x42, 0x07, 0x12, 0xC6, 0x0F, 0x0A, 0x00, 0x00,
        ];
        const SRC: Ipv4Addr = Ipv4Addr::new(198, 18, 7, 66);

        let locate = |subtype: u32| {
            let args = Cli::parse_from(["mayara-server"]);
            let mut locator = RaymarineLocator::new(args);
            let mut identity = BEACON_56;
            identity[4..8].copy_from_slice(&subtype.to_le_bytes());
            locator.process_beacon_56_report(&identity, &SRC).unwrap();
            let (info, model) = locator
                .process_beacon_36_report(&BEACON_36, &SRC, &SRC, &SharedRadars::new())
                .unwrap()
                .expect("radar should be created");
            assert_eq!(model, BaseModel::Quantum);
            info
        };

        for subtype in protocol::beacon56::CYCLONE_FIRST..=protocol::beacon56::CYCLONE_LAST {
            let info = locate(subtype);
            assert_eq!(info.spokes_per_revolution, 2048, "{subtype:#x}");
            assert_eq!(info.max_spoke_len, 1024, "{subtype:#x}");
            assert_eq!(info.picture_spokes(), 2048, "{subtype:#x}");
            assert_eq!(info.picture_spoke_len(), 1024, "{subtype:#x}");
            assert!(!info.has_picture(), "{subtype:#x}");
            // Its turn may have half the spokes, which a client fills in
            assert!(info.sparse_spokes, "{subtype:#x}");
            assert!(info.controls.get(&ControlId::SpokeProcessing).is_some());
            assert!(info.controls.get(&ControlId::ImageResolution).is_none());
        }

        // A Cyclone that gave the unit type of a Quantum, and said what it
        // is after it was found: its receiver noted it and forgot it, and
        // the next beacon finds it as a Cyclone.
        {
            let args = Cli::parse_from(["mayara-server"]);
            let mut locator = RaymarineLocator::new(args);
            locator.process_beacon_56_report(&BEACON_56, &SRC).unwrap();
            let radars = SharedRadars::new();
            let (info, _) = locator
                .process_beacon_36_report(&BEACON_36, &SRC, &SRC, &radars)
                .unwrap()
                .expect("radar should be created");
            assert_eq!(info.spokes_per_revolution, 250);
            assert!(!locator.forgot_to_find_anew(&info));

            locator
                .dual_range
                .note_cyclone(info.hardware_id.as_deref().unwrap());
            let (info, model) = locator
                .process_beacon_36_report(&BEACON_36, &SRC, &SRC, &radars)
                .unwrap()
                .expect("radar should be created");
            assert_eq!(model, BaseModel::Quantum);
            assert!(locator.forgot_to_find_anew(&info));
            assert_eq!(info.spokes_per_revolution, 2048);
            assert_eq!(info.max_spoke_len, 1024);
            assert!(!info.has_picture());
            assert!(info.sparse_spokes);
            assert_eq!(info.dual, None, "that it has two ranges is another matter");
            assert!(info.controls.get(&ControlId::ImageResolution).is_none());
        }

        for subtype in [
            protocol::beacon56::QUANTUM,
            protocol::beacon56::QUANTUM_ALT,
            protocol::beacon56::QUANTUM_WIFI,
        ] {
            let info = locate(subtype);
            assert_eq!(info.spokes_per_revolution, 250, "{subtype:#x}");
            assert_eq!(info.max_spoke_len, 252, "{subtype:#x}");
            assert!(info.has_picture(), "{subtype:#x}");
            assert_eq!(info.picture_spokes(), 2000, "{subtype:#x}");
            assert!(info.controls.get(&ControlId::ImageResolution).is_some());
        }
    }

    #[test]
    fn analog_rd_model_field_is_not_a_model_name() {
        // The model field of an analog RD identity beacon holds other data;
        // even when its bytes happen to decode as a string they must not
        // become the model name — only RD_DOME carries a real model string.
        // An E120 Classic sends the analog identity with either subtype
        // (#579, #926).
        for subtype in [protocol::beacon56::RD, protocol::beacon56::RD_ANALOG_ALT] {
            let args = Cli::parse_from(["mayara-server"]);
            let mut locator = RaymarineLocator::new(args);

            let mut beacon = [0u8; protocol::beacon56::LEN];
            beacon[0..4].copy_from_slice(&protocol::beacon56::TYPE_IDENTITY.to_le_bytes());
            beacon[4..8].copy_from_slice(&subtype.to_le_bytes());
            beacon[8..12].copy_from_slice(&0x11223344u32.to_le_bytes());
            beacon[20..26].copy_from_slice(b"133742");

            let src = Ipv4Addr::new(10, 0, 234, 47);
            locator.process_beacon_56_report(&beacon, &src).unwrap();
            let state = locator
                .ids
                .get(&0x11223344)
                .unwrap_or_else(|| panic!("subtype {subtype:#x} must register its link_id"));
            assert_eq!(state.model, BaseModel::RD);
            assert_eq!(
                state.model_name.as_deref(),
                Some("RD"),
                "subtype {subtype:#x}"
            );
        }
    }

    #[test]
    fn mfd_type2_beacon_is_ignored() {
        // MFDs (e.g. an e7D) emit a 56-byte type-2 beacon (subtype 0x1e,
        // empty model) alongside their type-1 MFD announcement. It is not a
        // radar identity and must not register a link_id.
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);

        let mut beacon = [0u8; protocol::beacon56::LEN];
        beacon[0..4].copy_from_slice(&2u32.to_le_bytes());
        beacon[4..8].copy_from_slice(&0x1eu32.to_le_bytes());
        beacon[8..12].copy_from_slice(&0xbcc07c73u32.to_le_bytes());

        let src = Ipv4Addr::new(10, 26, 8, 43);
        locator.process_beacon_56_report(&beacon, &src).unwrap();
        assert!(
            locator.ids.is_empty(),
            "type-2 MFD beacon should not register a link_id"
        );
    }

    /// Parse fixture lines: `timestamp src_ip dst_ip:port payload_hex`
    fn parse_fixture(text: &str) -> Vec<(Ipv4Addr, Ipv4Addr, u16, Vec<u8>)> {
        let mut packets = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.splitn(4, ' ').collect();
            if parts.len() < 4 {
                continue;
            }
            let src_ip: Ipv4Addr = parts[1].parse().expect("bad src ip");
            let dst_parts: Vec<&str> = parts[2].splitn(2, ':').collect();
            let dst_ip: Ipv4Addr = dst_parts[0].parse().expect("bad dst ip");
            let dst_port: u16 = dst_parts[1].parse().expect("bad port");
            // Decode hex without external crate
            let hex = parts[3];
            let payload: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("bad hex"))
                .collect();
            packets.push((src_ip, dst_ip, dst_port, payload));
        }
        packets
    }

    const PELAGIA_FIXTURE: &str = include_str!("testdata/quantum-boot.txt");

    #[test]
    fn w3_beacon_is_ignored() {
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);

        // Synthetic W3 56-byte beacon: beacon_type=1, subtype=0x4d, link_id=0xAABBCCDD
        let mut w3_beacon = [0u8; protocol::beacon56::LEN];
        w3_beacon[0..4].copy_from_slice(&1u32.to_le_bytes()); // beacon_type
        w3_beacon[4..8].copy_from_slice(&(protocol::beacon56::W3).to_le_bytes());
        w3_beacon[8..12].copy_from_slice(&0xAABBCCDDu32.to_le_bytes());
        w3_beacon[20..31].copy_from_slice(b"Quantum_W3\0");

        let src = Ipv4Addr::new(198, 18, 0, 1);
        locator.process_beacon_56_report(&w3_beacon, &src).unwrap();
        assert!(
            locator.ids.is_empty(),
            "W3 beacon should not register a link_id"
        );
    }

    #[test]
    fn pelagia_full_discovery() {
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);
        let radars = &SharedRadars::new();
        let packets = parse_fixture(PELAGIA_FIXTURE);

        for (src, _, port, data) in &packets {
            if *port != 5800 {
                continue;
            }
            match data.len() {
                protocol::beacon56::LEN => {
                    let _ = locator.process_beacon_56_report(data, src);
                }
                protocol::beacon36::LEN => {
                    if let Ok(Some((info, model))) =
                        locator.process_beacon_36_report(data, src, src, radars)
                    {
                        assert_eq!(model, BaseModel::Quantum);
                        assert_eq!(
                            info.report_addr,
                            SocketAddrV4::new(Ipv4Addr::new(232, 1, 160, 1), 2574),
                            "report address should be the direct Quantum multicast"
                        );
                        assert_eq!(
                            info.send_command_addr,
                            SocketAddrV4::new(Ipv4Addr::new(198, 18, 0, 158), 2575),
                        );
                        return;
                    }
                }
                _ => {}
            }
        }
        panic!("No radar was created from the pelagia fixture beacons");
    }

    #[test]
    fn wake_signals_recognized() {
        use super::{
            RAYMARINE_MFD_BEACON, RAYMARINE_WAKE_RADAR, RAYMARINE_WOL_RADAR,
            is_external_controller_signal,
        };

        assert!(
            is_external_controller_signal(&RAYMARINE_WAKE_RADAR),
            "ABCDEFGHIJKLMNOP should be flagged as an external-controller signal"
        );
        assert!(
            is_external_controller_signal(&RAYMARINE_WOL_RADAR),
            "WOL signature should be flagged as an external-controller signal"
        );
        assert!(
            is_external_controller_signal(&RAYMARINE_MFD_BEACON),
            "MFD announcement beacon should be flagged"
        );
    }

    #[test]
    fn radar_beacon_is_not_a_controller_signal() {
        use super::is_external_controller_signal;

        // A Quantum radar identity beacon (subtype 0x66) must not be confused
        // with an MFD announcement — only the MFD subtype should mark.
        let mut radar_beacon = [0u8; protocol::beacon56::LEN];
        radar_beacon[0..4].copy_from_slice(&1u32.to_le_bytes());
        radar_beacon[4..8].copy_from_slice(&(protocol::beacon56::QUANTUM).to_le_bytes());
        assert!(!is_external_controller_signal(&radar_beacon));
    }

    /// mayara's own MFD beacon loops back from every address this host has,
    /// not just from the one the receiving socket is bound to.
    #[test]
    fn our_own_controller_signal_from_another_local_address_is_not_external() {
        use super::{RAYMARINE_MFD_BEACON, is_external_controller};

        let nic = Ipv4Addr::new(198, 18, 3, 150);
        assert!(!is_external_controller(
            &RAYMARINE_MFD_BEACON,
            &Ipv4Addr::LOCALHOST,
            &nic
        ));
    }

    #[test]
    fn a_controller_signal_from_another_host_is_external() {
        use super::{RAYMARINE_MFD_BEACON, is_external_controller};

        let nic = Ipv4Addr::new(198, 18, 3, 150);
        let mfd = Ipv4Addr::new(203, 0, 113, 7);
        assert!(is_external_controller(&RAYMARINE_MFD_BEACON, &mfd, &nic));
    }

    #[test]
    fn witness_quiet_until_marked() {
        use super::ExternalControllerWitness;
        use std::time::Duration;

        let witness = ExternalControllerWitness::default();
        assert!(witness.quiet_for(Duration::from_secs(60)));
        witness.mark();
        // Just after marking it should not be quiet for any non-zero window.
        assert!(!witness.quiet_for(Duration::from_secs(60)));
        // A zero-window query treats "just marked" as already-elapsed and quiet.
        assert!(witness.quiet_for(Duration::from_secs(0)));
    }

    #[test]
    fn quantum_behind_mfd_ap_uses_unicast_report_stream() {
        // A Quantum behind an Axiom MFD acting as WiFi AP advertises an
        // unspecified report address (0.0.0.0:0) in its 36-byte beacon and
        // streams reports/spokes unicast back to the controller instead.
        // Real beacons from research capture Q2_with_Axiom_as_wifi_AP
        // (link_id 0xD681C8C3, "QuantumRadar", radar at 192.168.143.84).
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);
        let radars = &SharedRadars::new();
        const SRC: Ipv4Addr = Ipv4Addr::new(192, 168, 143, 84);

        // 56-byte identity beacon: subtype 0x66, model "QuantumRadar".
        const BEACON_56: [u8; 56] = [
            0x01, 0x00, 0x00, 0x00, 0x66, 0x00, 0x00, 0x00, 0xC3, 0xC8, 0x81, 0xD6, 0x03, 0x01,
            0x00, 0x00, 0x54, 0x8F, 0xA8, 0xC0, 0x51, 0x75, 0x61, 0x6E, 0x74, 0x75, 0x6D, 0x52,
            0x61, 0x64, 0x61, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
        ];
        // 36-byte address beacon: report=0.0.0.0:0, command=192.168.143.84:2575.
        const BEACON_36: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0xC3, 0xC8, 0x81, 0xD6, 0x28, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x64, 0x00, 0x06, 0x08, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x11, 0x00,
            0x54, 0x8F, 0xA8, 0xC0, 0x0F, 0x0A, 0x37, 0x00,
        ];

        locator.process_beacon_56_report(&BEACON_56, &SRC).unwrap();
        let (info, model) = locator
            .process_beacon_36_report(&BEACON_36, &SRC, &SRC, radars)
            .unwrap()
            .expect("radar should be created");

        // In the unicast topology all four addresses on RadarInfo collapse
        // onto the radar's command address — there is no separate listen
        // address or multicast group.
        let radar = SocketAddrV4::new(Ipv4Addr::new(192, 168, 143, 84), 2575);
        assert_eq!(model, BaseModel::Quantum);
        assert_eq!(info.addr, radar);
        assert_eq!(info.send_command_addr, radar);
        assert_eq!(
            info.report_addr, radar,
            "unicast topology: report_addr collapses onto the radar's command address"
        );
        assert_eq!(info.spoke_data_addr, radar);
    }

    #[test]
    fn quantum_identity_subtype_4c_is_discovered() {
        // A Quantum radome behind a W3 announces its identity with subtype
        // 0x4c rather than 0x66, paired with the usual 0x28 address beacon.
        // The identity must register the link_id, or the address beacon is
        // discarded for want of one and the radar is never found.
        // Real beacons from MarineYachtRadar/mayara-server#701 (link_id
        // 0xCB823937, "QuantumRadar", radar at 192.168.0.155 behind a W3 at
        // 198.18.7.66).
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);
        let radars = &SharedRadars::new();
        const SRC: Ipv4Addr = Ipv4Addr::new(198, 18, 7, 66);

        // 56-byte identity beacon: subtype 0x4c, model "QuantumRadar". The
        // bytes after the name are uninitialised sender memory, not data.
        const BEACON_56: [u8; 56] = [
            0x01, 0x00, 0x00, 0x00, 0x4C, 0x00, 0x00, 0x00, 0x37, 0x39, 0x82, 0xCB, 0xA2, 0x00,
            0x00, 0x00, 0x9B, 0x00, 0xA8, 0xC0, 0x51, 0x75, 0x61, 0x6E, 0x74, 0x75, 0x6D, 0x52,
            0x61, 0x64, 0x61, 0x72, 0x00, 0x00, 0x00, 0x00, 0xA5, 0xA5, 0xA5, 0xA5, 0xE4, 0x7F,
            0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0xA5, 0xA5, 0xA5, 0xA5, 0x02, 0x00, 0x00, 0x00,
        ];
        // 36-byte address beacon: report=232.1.155.1:2574,
        // command=198.18.7.66:2575 (the W3 forwards to the radar).
        const BEACON_36: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0x37, 0x39, 0x82, 0xCB, 0x28, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x64, 0x00, 0x06, 0x08, 0x10, 0x00, 0x01, 0x9B, 0x01, 0xE8, 0x0E, 0x0A, 0x0A, 0x00,
            0x42, 0x07, 0x12, 0xC6, 0x0F, 0x0A, 0x00, 0x00,
        ];

        locator.process_beacon_56_report(&BEACON_56, &SRC).unwrap();
        let (info, model) = locator
            .process_beacon_36_report(&BEACON_36, &SRC, &SRC, radars)
            .unwrap()
            .expect("radar should be created");

        assert_eq!(model, BaseModel::Quantum);
        assert_eq!(
            info.report_addr,
            SocketAddrV4::new(Ipv4Addr::new(232, 1, 155, 1), 2574)
        );
        assert_eq!(
            info.send_command_addr,
            SocketAddrV4::new(Ipv4Addr::new(198, 18, 7, 66), 2575)
        );
        let state = locator
            .ids
            .get(&0xCB823937)
            .expect("0x4c identity beacon must register its link_id");
        assert_eq!(state.model_name.as_deref(), Some("QuantumRadar"));
        assert_eq!(state.model, BaseModel::Quantum);

        // Found as a radar with one range, until its receiver has learnt
        // from the features report that it is a Cyclone with two. The next
        // beacon then finds range A.
        assert_eq!(info.dual, None);
        let key = info.key();
        locator.dual_range.note("cb823937");
        let (info, _) = locator
            .process_beacon_36_report(&BEACON_36, &SRC, &SRC, radars)
            .unwrap()
            .expect("radar should be created");
        assert_eq!(info.dual.as_deref(), Some("A"));
        assert_eq!(info.key(), format!("{key}A"));
    }

    #[test]
    fn unknown_subtype_warns_once_per_named_device_and_stops_at_the_cap() {
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);

        // A subtype that names itself is worth one warning...
        assert!(locator.should_report_unknown_subtype(0xE001, Some("Mystery")));
        // ...and only one, however long the device stays powered.
        assert!(!locator.should_report_unknown_subtype(0xE001, Some("Mystery")));

        // Unnamed subtypes never warn: they are the other SeaTalkHS chatter.
        assert!(!locator.should_report_unknown_subtype(0xE002, None));
        assert!(!locator.should_report_unknown_subtype(0xE003, Some("")));

        // Fill the remaining budget, then stop — the keys come off the wire.
        for subtype in 0..MAX_REPORTED_UNKNOWN_SUBTYPES as u32 - 1 {
            assert!(
                locator.should_report_unknown_subtype(0xF000 + subtype, Some("Mystery")),
                "subtype {subtype} is within the cap and should warn"
            );
        }
        assert!(
            !locator.should_report_unknown_subtype(0xFFFF, Some("Mystery")),
            "past the cap nothing more is recorded or warned about"
        );
    }

    #[test]
    fn unknown_subtype_does_not_register_a_radar() {
        // Whatever we log, an identity beacon we don't understand must not
        // put a radar in the map.
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);

        let mut beacon = [0u8; protocol::beacon56::LEN];
        beacon[0..4].copy_from_slice(&protocol::beacon56::TYPE_IDENTITY.to_le_bytes());
        beacon[4..8].copy_from_slice(&0xE001u32.to_le_bytes());
        beacon[8..12].copy_from_slice(&0x11223344u32.to_le_bytes());
        beacon[20..28].copy_from_slice(b"Mystery\0");

        let src = Ipv4Addr::new(10, 0, 0, 1);
        locator.process_beacon_56_report(&beacon, &src).unwrap();
        assert!(
            locator.ids.is_empty(),
            "an unknown subtype must not register a radar"
        );
    }

    #[test]
    fn discovered_quantum_without_ranges_is_visible_but_not_active() {
        // A Quantum that has been located via beacon but is still asleep has
        // no ranges yet. It must still surface from get_discovered()/
        // have_discovered() (so the /radars listing shows it and the locator
        // stops hunting), while get_active()/have_active() stay empty until a
        // status report fills the ranges. The locator relying on
        // have_discovered() is what lets the external-controller witness fall
        // quiet so the WiFi wake nudge can eventually fire — see report.rs.
        let args = Cli::parse_from(["mayara-server"]);
        let mut locator = RaymarineLocator::new(args);
        let radars = &SharedRadars::new();
        const SRC: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 31);

        // 56-byte identity beacon: subtype 0x66, model "QuantumRadar".
        const BEACON_56: [u8; 56] = [
            0x01, 0x00, 0x00, 0x00, 0x66, 0x00, 0x00, 0x00, 0x48, 0x81, 0x81, 0xD6, 0x03, 0x01,
            0x00, 0x00, 0x13, 0x2B, 0xA8, 0xC0, 0x51, 0x75, 0x61, 0x6E, 0x74, 0x75, 0x6D, 0x52,
            0x61, 0x64, 0x61, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
        ];
        // 36-byte address beacon with a real MULTICAST report group
        // (report=232.1.19.1:2574, command=198.18.2.59:2575) — the topology
        // from the field capture, distinct from the MFD-as-AP unicast case.
        const BEACON_36: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0x48, 0x81, 0x81, 0xD6, 0x28, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x64, 0x00, 0x06, 0x08, 0x10, 0x00, 0x01, 0x13, 0x01, 0xE8, 0x0E, 0x0A, 0x00, 0x20,
            0x3B, 0x02, 0x12, 0xC6, 0x0F, 0x0A, 0x00, 0x00,
        ];

        // Sent by the radar itself, from its command address
        const RADAR: Ipv4Addr = Ipv4Addr::new(198, 18, 2, 59);

        locator.process_beacon_56_report(&BEACON_56, &SRC).unwrap();
        let (info, model) = locator
            .process_beacon_36_report(&BEACON_36, &RADAR, &SRC, radars)
            .unwrap()
            .expect("radar should be created");
        assert_eq!(model, BaseModel::Quantum);
        assert!(
            info.ranges.is_empty(),
            "a freshly located radar has no ranges yet"
        );

        // Register it the way the locator's found() does.
        radars.add(info);

        assert!(
            radars.have_discovered(),
            "a located radar must count as discovered even without ranges"
        );
        assert_eq!(
            radars.get_discovered().len(),
            1,
            "the rangeless radar must surface from get_discovered()"
        );
        assert!(!radars.have_active(), "a rangeless radar is not yet active");
        assert!(
            radars.get_active().is_empty(),
            "get_active() stays empty until ranges arrive"
        );
    }

    /// A wired Quantum as its beacons locate it, with its command address
    /// ending in `host`: the address a DHCP server gave it.
    fn located_quantum(radars: &SharedRadars, host: u8) -> crate::radar::RadarInfo {
        const SRC: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 31);
        const BEACON_56: [u8; 56] = [
            0x01, 0x00, 0x00, 0x00, 0x66, 0x00, 0x00, 0x00, 0x48, 0x81, 0x81, 0xD6, 0x03, 0x01,
            0x00, 0x00, 0x13, 0x2B, 0xA8, 0xC0, 0x51, 0x75, 0x61, 0x6E, 0x74, 0x75, 0x6D, 0x52,
            0x61, 0x64, 0x61, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
        ];
        // report=232.1.19.1:2574, command=198.18.2.<host>:2575
        let beacon_36: [u8; 36] = [
            0x00, 0x00, 0x00, 0x00, 0x48, 0x81, 0x81, 0xD6, 0x28, 0x00, 0x00, 0x00, 0x03, 0x00,
            0x64, 0x00, 0x06, 0x08, 0x10, 0x00, 0x01, 0x13, 0x01, 0xE8, 0x0E, 0x0A, 0x00, 0x20,
            host, 0x02, 0x12, 0xC6, 0x0F, 0x0A, 0x00, 0x00,
        ];
        let radar = Ipv4Addr::new(198, 18, 2, host);
        let mut locator = RaymarineLocator::new(Cli::parse_from(["mayara-server"]));
        locator.process_beacon_56_report(&BEACON_56, &SRC).unwrap();
        let (info, _) = locator
            .process_beacon_36_report(&beacon_36, &radar, &SRC, radars)
            .unwrap()
            .expect("radar should be located");
        info
    }

    /// Where `located_quantum(radars, 59)` is.
    const RADAR: Ipv4Addr = Ipv4Addr::new(198, 18, 2, 59);

    /// An MFD relays its view of a radar from its own address. Following
    /// that would bind the radar to an address only the MFD may reach.
    #[test]
    fn a_relayed_beacon_does_not_move_the_radar() {
        const MFD: Ipv4Addr = Ipv4Addr::new(10, 22, 5, 33);
        let radars = &SharedRadars::new();
        radars.add(located_quantum(radars, 59));

        let relayed = located_quantum(radars, 60);

        assert!(!forget_if_moved(radars, &relayed, &MFD));
        assert!(radars.add(relayed).is_none());
    }

    /// A radar that DHCP gave a new address used to keep its old one until
    /// mayara restarted, so commands and the wake burst went nowhere (#1039).
    #[test]
    fn a_radar_at_a_new_address_is_located_anew() {
        let radars = &SharedRadars::new();
        let old = located_quantum(radars, 59);
        radars.add(old);

        let moved = located_quantum(radars, 60);
        assert!(forget_if_moved(
            radars,
            &moved,
            &Ipv4Addr::new(198, 18, 2, 60)
        ));
        let registered = radars.add(moved).expect("the radar is registered anew");

        assert_eq!(
            registered.send_command_addr,
            SocketAddrV4::new(Ipv4Addr::new(198, 18, 2, 60), 2575)
        );
        assert_eq!(radars.get_discovered().len(), 1);
    }

    #[test]
    fn a_radar_at_the_same_address_is_kept() {
        let radars = &SharedRadars::new();
        radars.add(located_quantum(radars, 59));

        let again = located_quantum(radars, 59);

        assert!(!forget_if_moved(radars, &again, &RADAR));
        assert!(radars.add(again).is_none());
    }

    /// One radar announces several report groups from one address, as in
    /// the Quantum recordings. That must not restart it at every beacon.
    #[test]
    fn a_beacon_for_another_report_group_keeps_the_radar() {
        let radars = &SharedRadars::new();
        radars.add(located_quantum(radars, 59));

        let mut other_group = located_quantum(radars, 59);
        other_group.report_addr = SocketAddrV4::new(Ipv4Addr::new(232, 1, 19, 5), 2574);

        assert!(!forget_if_moved(radars, &other_group, &RADAR));
    }

    #[test]
    fn a_radar_not_seen_before_has_nothing_to_forget() {
        let radars = &SharedRadars::new();

        assert!(!forget_if_moved(
            radars,
            &located_quantum(radars, 59),
            &RADAR
        ));
    }

    #[test]
    fn features_flags_parsed() {
        let packets = parse_fixture(PELAGIA_FIXTURE);
        let features_pkt = packets
            .iter()
            .find(|(_, _, port, data)| {
                *port == 2574
                    && data.len() >= 8
                    && u32::from_le_bytes(data[0..4].try_into().unwrap()) == 0x280007
            })
            .expect("no features message in fixture");

        let flags = u32::from_le_bytes(features_pkt.3[4..8].try_into().unwrap());
        let features = super::report::FeatureFlags { raw: flags };
        assert!(!features.is_cyclone(), "Q24D is not a Cyclone");
        assert!(features.has_doppler(), "Q24D has Doppler");
        assert!(features.has_marpa(), "Q24D has MARPA");
    }

    /// A Q24C paired by Wi-Fi to an e7 (#936): the radar sends its own
    /// address beacon, and the e7, the Wi-Fi access point, relays its RayNet
    /// view of the radar, which its Wi-Fi clients cannot use.
    mod quantum_paired_by_wifi {
        use super::*;

        const LINK_ID: [u8; 4] = [0x30, 0x47, 0x84, 0xcb];
        pub(super) const RADAR: Ipv4Addr = Ipv4Addr::new(192, 168, 48, 152);
        pub(super) const MFD: Ipv4Addr = Ipv4Addr::new(192, 168, 48, 1);
        pub(super) const NIC: Ipv4Addr = Ipv4Addr::new(192, 168, 48, 146);

        pub(super) fn identity() -> [u8; 56] {
            let mut beacon = [0u8; 56];
            beacon[0] = 0x01;
            beacon[4] = 0x66;
            beacon[8..12].copy_from_slice(&LINK_ID);
            beacon[20..32].copy_from_slice(b"QuantumRadar");
            beacon
        }

        fn address(report: [u8; 6], command: [u8; 6]) -> [u8; 36] {
            let mut beacon = [0u8; 36];
            beacon[4..8].copy_from_slice(&LINK_ID);
            beacon[8] = 0x28;
            beacon[20..26].copy_from_slice(&report);
            beacon[28..34].copy_from_slice(&command);
            beacon
        }

        /// The radar's own: no report address, commands to 192.168.48.152:2575.
        pub(super) fn direct() -> [u8; 36] {
            address([0; 6], [0x98, 0x30, 0xa8, 0xc0, 0x0f, 0x0a])
        }

        /// The e7's: group 232.1.152.1:2574, commands to 10.25.10.148:2575.
        pub(super) fn relayed() -> [u8; 36] {
            address(
                [0x01, 0x98, 0x01, 0xe8, 0x0e, 0x0a],
                [0x94, 0x0a, 0x19, 0x0a, 0x0f, 0x0a],
            )
        }
    }

    #[test]
    fn a_quantum_on_wifi_is_reached_by_its_own_beacon_not_the_mfds() {
        use quantum_paired_by_wifi::*;
        let mut locator = RaymarineLocator::new(Cli::parse_from(["mayara-server"]));
        let radars = &SharedRadars::new();
        locator.process_beacon_56_report(&identity(), &NIC).unwrap();

        // The e7's arrives first, and waits for the radar's
        let first = locator.process_beacon_36_report(&relayed(), &MFD, &NIC, radars);
        assert!(first.unwrap().is_none());

        let (info, _) = locator
            .process_beacon_36_report(&direct(), &RADAR, &NIC, radars)
            .unwrap()
            .expect("the radar's own beacon locates it");
        let radar = SocketAddrV4::new(RADAR, 2575);
        assert_eq!(info.send_command_addr, radar);
        assert_eq!(
            info.report_addr, radar,
            "reports stream unicast from the radar"
        );

        let relayed = locator.process_beacon_36_report(&relayed(), &MFD, &NIC, radars);
        assert!(
            relayed.unwrap().is_none(),
            "the e7's is ignored from then on"
        );
    }

    #[test]
    fn a_relayed_quantum_beacon_is_used_when_the_radar_stays_silent() {
        use super::RELAYED_BEACON_HOLD;
        use quantum_paired_by_wifi::*;
        use std::time::{Duration, Instant};
        let mut locator = RaymarineLocator::new(Cli::parse_from(["mayara-server"]));
        let link_id = u32::from_le_bytes([0x30, 0x47, 0x84, 0xcb]);
        let command = Ipv4Addr::new(10, 25, 10, 148);
        let start = Instant::now();

        assert!(!locator.quantum_beacon_usable(link_id, &MFD, &command, start));
        let almost = start + RELAYED_BEACON_HOLD - Duration::from_millis(1);
        assert!(!locator.quantum_beacon_usable(link_id, &MFD, &command, almost));
        let after = start + RELAYED_BEACON_HOLD;
        assert!(locator.quantum_beacon_usable(link_id, &MFD, &command, after));

        // Until the radar speaks for itself
        assert!(locator.quantum_beacon_usable(link_id, &RADAR, &RADAR, after));
        assert!(!locator.quantum_beacon_usable(link_id, &MFD, &command, after));
    }

    /// An Axiom at 198.18.3.182, from a recording with a Quantum 2.
    pub(super) const PLOTTER_BEACON: [u8; 56] = [
        0x01, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x84, 0x2e, 0x40, 0xdd, 0x68, 0x01, 0x09,
        0x84, 0xb6, 0x03, 0x12, 0xc6, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0x00,
    ];

    #[test]
    fn a_plotters_own_beacon_is_recognised() {
        assert!(super::is_plotter(
            &PLOTTER_BEACON,
            &Ipv4Addr::new(198, 18, 3, 182)
        ));
    }

    /// With two plotters only one is the data master, and either feeds the
    /// radar, so the one that is not counts too.
    #[test]
    fn a_plotter_that_is_not_the_data_master_is_recognised() {
        let mut beacon = [0; 56];
        beacon[..20].copy_from_slice(&[
            0x01, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x30, 0xac, 0x00, 0xdd, 0x5d, 0x01,
            0x0e, 0x83, 0xf9, 0x00, 0x12, 0xc6,
        ]);
        beacon[52] = 0x02;
        assert!(super::is_plotter(&beacon, &Ipv4Addr::new(198, 18, 0, 249)));
    }

    /// On its own Wi-Fi a plotter sends from its access point address and
    /// names its wired one. Recorded from three plotters.
    #[test]
    fn a_plotter_on_its_own_wifi_is_recognised() {
        for (identity, access_point) in [
            // pelagia-axiom-plus-12-1
            (
                [
                    0x84, 0x2e, 0x40, 0xdd, 0xa7, 0x00, 0x09, 0x84, 0xb6, 0x03, 0x12, 0xc6,
                ],
                Ipv4Addr::new(192, 168, 232, 1),
            ),
            // Q2_with_Axiom_as_wifi_AP/axiom-power-onoff-decoded
            (
                [
                    0x54, 0x53, 0x40, 0xdd, 0x6f, 0x00, 0x0b, 0x84, 0x3b, 0x02, 0x12, 0xc6,
                ],
                Ipv4Addr::new(192, 168, 43, 1),
            ),
            // Q2_with_Axiom_as_wifi_AP/quantum-wifi
            (
                [
                    0xa6, 0xb9, 0xaa, 0x34, 0x6f, 0x00, 0x0b, 0x84, 0xa9, 0x01, 0x12, 0xc6,
                ],
                Ipv4Addr::new(192, 168, 143, 130),
            ),
        ] {
            let mut beacon = PLOTTER_BEACON;
            beacon[8..20].copy_from_slice(&identity);
            assert!(super::is_plotter(&beacon, &access_point), "{access_point}");
        }
    }

    #[test]
    fn a_mayara_is_not_a_plotter() {
        for sender in [
            // A mayara next to two plotters
            Ipv4Addr::new(198, 18, 7, 45),
            // Plotters relaying a mayara's beacon to their Wi-Fi
            Ipv4Addr::new(192, 168, 43, 1),
            Ipv4Addr::new(192, 168, 143, 130),
        ] {
            assert!(
                !super::is_plotter(&super::RAYMARINE_MFD_BEACON, &sender),
                "{sender}"
            );
        }
    }

    /// The plotter mayara's beacon was copied from, in its own recording.
    #[test]
    fn the_plotter_that_mayara_copies_is_recognised() {
        assert!(super::is_plotter(
            &super::RAYMARINE_MFD_BEACON,
            &Ipv4Addr::new(198, 18, 3, 108)
        ));
    }

    #[test]
    fn a_beacon_from_this_host_is_not_a_plotter() {
        assert!(super::is_plotter_beacon(
            &PLOTTER_BEACON,
            &Ipv4Addr::LOCALHOST
        ));
        assert!(!super::is_plotter(&PLOTTER_BEACON, &Ipv4Addr::LOCALHOST));
    }

    /// The beacons of a Quantum 2 and of its wireless bridge, and the wake
    /// packets that any controller sends.
    #[test]
    fn other_packets_on_the_beacon_group_are_not_a_plotter() {
        let radar = Ipv4Addr::new(198, 18, 0, 158);
        let mut quantum = [0; 56];
        quantum[..32].copy_from_slice(
            b"\x01\0\0\0\x66\0\0\0\xb4\x68\x81\xd6\xfc\0\0\0\xa0\x00\xa8\xc0QuantumRadar",
        );
        quantum[52] = 0x02;
        let mut bridge = [0; 56];
        bridge[..30].copy_from_slice(
            b"\x01\0\0\0\x4d\0\0\0\xb4\x68\xc1\xcb\x78\0\0\0\x9e\x00\x12\xc6Quantum_W3",
        );
        bridge[52] = 0x02;

        for packet in [
            &quantum[..],
            &bridge,
            &super::RAYMARINE_WAKE_RADAR,
            &super::RAYMARINE_WOL_RADAR,
            &PLOTTER_BEACON[..20],
        ] {
            assert!(!super::is_plotter(packet, &radar));
        }
    }

    /// A wired plotter also sends its beacon from a second address. The
    /// other senders are radars: a Quantum 2, a Quantum 1, an RD418HD and an
    /// RD418D, the last without a plotter.
    #[cfg(feature = "pcap-replay")]
    #[test]
    fn only_plotters_in_a_recording_are_recognised() {
        use std::collections::HashSet;
        use std::path::Path;

        for (capture, plotter) in [
            (
                "raymarine-quantum.pcap.gz",
                &[[198, 18, 3, 182], [10, 22, 7, 3]][..],
            ),
            (
                "raymarine-quantum1.pcap.gz",
                &[[198, 18, 1, 120], [10, 22, 6, 129]],
            ),
            (
                "raymarine-rd418hd.pcap.gz",
                &[[198, 18, 3, 38], [10, 22, 4, 228]],
            ),
            ("raymarine-rd418d.pcap.gz", &[]),
        ] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("testdata/pcap")
                .join(capture);
            let recognised: HashSet<Ipv4Addr> = crate::pcap::parse_file(&path)
                .unwrap()
                .iter()
                .filter(|p| std::net::SocketAddr::V4(p.dst_addr) == RAYMARINE_BEACON_ADDRESS)
                .filter(|p| super::is_plotter(&p.payload, p.src_addr.ip()))
                .map(|p| *p.src_addr.ip())
                .collect();

            assert_eq!(
                recognised,
                plotter.iter().map(|a| Ipv4Addr::from(*a)).collect(),
                "{capture}"
            );
        }
    }
}
