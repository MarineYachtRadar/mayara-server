use std::collections::HashMap;
use std::fmt::{self, Display};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle};

use crate::brand::{LocatorId, RadarLocator};
use crate::locator::LocatorAddress;
use crate::radar::range::Ranges;
use crate::radar::{RadarInfo, SharedRadars};
use crate::util::decode_head;
use crate::{Brand, Cli};

mod boat_data;
// `capabilities::cap` is shared with the Garmin xHD output bridge, which
// builds the bitmap it reports from the same bit numbers.
pub(crate) mod capabilities;
mod cdm_heartbeat;
mod command;
// Shared with the Garmin xHD output bridge, which speaks the same wire
// protocol from the other side.
pub(crate) mod discovery;
pub(crate) mod protocol;
pub(crate) mod range_table;
mod report;
mod settings;
mod wake;

#[cfg(test)]
pub(crate) use settings::controls_for_every_model;

use capabilities::GarminCapabilities;
use protocol::*;

use crate::radar::{FRAC_NM_2, FRAC_NM_4, NM};

// Garmin HD metric ranges (meters)
const GARMIN_HD_RANGES_METRIC: &[i32] = &[
    250, 500, 750, 1000, 1500, 2000, 3000, 4000, 6000, 8000, 12000, 16000, 24000, 36000, 48000,
    64000,
];

// Garmin HD nautical ranges (meters, based on NM fractions)
const GARMIN_HD_RANGES_NAUTICAL: &[i32] = &[
    232,        // ~1/8 NM
    FRAC_NM_4,  // 463
    FRAC_NM_2,  // 926
    NM * 3 / 4, // 1389
    NM,         // 1852
    NM * 3 / 2, // 2778
    NM * 2,     // 3704
    NM * 3,     // 5556
    NM * 4,     // 7408
    NM * 6,     // 11112
    NM * 8,     // 14816
    NM * 12,    // 22224
    NM * 16,    // 29632
    NM * 24,    // 44448
    NM * 36,    // 66672
    NM * 48,    // 88896
];

/// Supported Garmin radar types
#[allow(clippy::upper_case_acronyms)] // HD / XHD are Garmin's published product-line names
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::EnumIter)]
#[allow(dead_code)]
pub(crate) enum GarminRadarType {
    /// Original HD radar: 720 spokes, 1-bit samples
    HD,
    /// xHD radar: 1440 spokes, 8-bit samples
    XHD,
    /// xHD2 radar: NOT YET SUPPORTED (different protocol)
    XHD2,
    /// xHD3 radar: NOT YET SUPPORTED (different protocol)
    XHD3,
    /// Fantom radar: NOT YET SUPPORTED (different protocol)
    Fantom,
}

impl Display for GarminRadarType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s: &'static str = match self {
            GarminRadarType::HD => "HD",
            GarminRadarType::XHD => "xHD",
            GarminRadarType::XHD2 => "xHD2",
            GarminRadarType::XHD3 => "xHD3",
            GarminRadarType::Fantom => "Fantom",
        };
        write!(f, "{}", s)
    }
}

impl GarminRadarType {
    /// Returns the number of spokes per revolution for this radar type
    pub(crate) fn spokes_per_revolution(&self) -> usize {
        match self {
            GarminRadarType::HD => HD_SPOKES_PER_REVOLUTION,
            // Unsupported types default to enhanced protocol specs
            _ => SPOKES_PER_REVOLUTION,
        }
    }

    /// Returns the maximum spoke length for this radar type
    pub(crate) fn max_spoke_len(&self) -> usize {
        match self {
            GarminRadarType::HD => HD_MAX_SPOKE_LEN,
            _ => MAX_SPOKE_LEN,
        }
    }

    /// Returns the number of pixel values for this radar type
    pub(crate) fn pixel_values(&self) -> u8 {
        match self {
            GarminRadarType::HD => HD_PIXEL_VALUES,
            _ => PIXEL_VALUES,
        }
    }

    /// Returns true if this radar type is currently supported
    pub(crate) fn is_supported(&self) -> bool {
        matches!(self, GarminRadarType::HD | GarminRadarType::XHD)
    }
}

/// State the locator keeps for each Garmin radar IP it has seen.
///
/// A radar must broadcast its capability
/// bitmap (`MSG_CAPABILITY`) and its range table (`MSG_RANGE_TABLE`)
/// before the MFD enables any UI controls. We mirror that: an enhanced-protocol radar
/// lives in `Pending` until both arrive; HD radars synthesize the
/// capability bitmap and use a hardcoded range table, so they skip
/// straight to `Registered`.
#[derive(Clone, Debug)]
enum RadarState {
    /// Enhanced-protocol radar detected, waiting for `MSG_CAPABILITY` and
    /// `MSG_RANGE_TABLE` before registering. The detected_type is
    /// always `XHD` here.
    Pending {
        detected_type: GarminRadarType,
        capabilities: Option<GarminCapabilities>,
        ranges: Option<Box<Ranges>>,
    },
    /// Radar has been registered with mayara and is being driven by its
    /// own `GarminReportReceiver` subsystem.
    Registered,
}

/// Shared state across the two `GarminLocator` clones (one bound to the
/// CDM heartbeat group, one bound to the report group). Both locator
/// instances see different parts of the same radar's traffic — the CDM
/// heartbeat carries the `product_id`, the report stream carries the
/// capability bitmap and range table — so they cooperate via this
/// shared map.
#[derive(Default)]
struct LocatorShared {
    radars: HashMap<SocketAddrV4, RadarState>,
    /// Garmin CDM `product_id` per radar IP, learned from the `0x038e`
    /// heartbeat. Used to look up the model name.
    ///
    /// Keyed by address only. The heartbeat arrives on the CDM port and
    /// the radar's own traffic on another, so anything keyed by the full
    /// socket address is stored under one key and looked up under a
    /// different one — it would never be found.
    product_ids: HashMap<Ipv4Addr, u16>,
    /// Factory name + user alias per radar IP, learned from the `0x0392`
    /// product data response.
    device_names: HashMap<Ipv4Addr, discovery::CdmProductData>,
    /// Per-device identifier from the `0x038e` heartbeat. Stable across
    /// power cycles, so it is what a radar is keyed on.
    unique_ids: HashMap<Ipv4Addr, u32>,
}

#[derive(Clone)]
struct GarminLocator {
    args: Cli,
    state: Arc<Mutex<LocatorShared>>,
}

impl GarminLocator {
    fn new(args: Cli) -> Self {
        GarminLocator {
            args,
            state: Arc::new(Mutex::new(LocatorShared::default())),
        }
    }

    fn found(
        &self,
        info: RadarInfo,
        info_b: Option<RadarInfo>,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) {
        if let Some(mut info) = radars.add(info) {
            info.start_outputs(radars, subsys);

            let report_name = info.key();
            radars.update(&mut info);

            // Boat data is for the Doppler processing, and a recording cannot
            // receive any.
            if info.doppler && !self.args.is_replay() {
                let sender = boat_data::BoatDataSender::new(
                    report_name.clone(),
                    *info.addr.ip(),
                    info.nic_addr,
                );
                let boat_data = subsys.start(SubsystemBuilder::new(
                    format!("{}-boat-data", report_name),
                    async move |s: &mut SubsystemHandle| sender.run(s).await,
                ));
                radars.track_task(&report_name, boat_data);
            }

            let mut report_receiver =
                report::GarminReportReceiver::new(&self.args, info, radars.clone());

            // Attach Range B if dual-range
            if let Some(ib) = info_b
                && let Some(mut ib) = radars.add(ib)
            {
                ib.start_outputs(radars, subsys);
                radars.update(&mut ib);
                report_receiver.set_range_b(&self.args, ib, radars.clone());
            }

            radars.track_task(
                &report_name,
                subsys.start(SubsystemBuilder::new(
                    &report_name,
                    async move |s: &mut SubsystemHandle| report_receiver.run(s).await,
                )),
            );
        }
    }

    /// Detect radar type from packet type
    fn detect_radar_type(packet_type: u32) -> Option<GarminRadarType> {
        match packet_type {
            MSG_HD_SPOKE | MSG_HD_STATE | MSG_HD_SETTINGS => Some(GarminRadarType::HD),
            MSG_RPM_MODE
            | MSG_TRANSMIT_MODE
            | MSG_RANGE_A
            | MSG_RANGE_A_GAIN_MODE
            | MSG_RANGE_A_GAIN
            | MSG_RANGE_A_AUTO_LEVEL
            | MSG_BEARING_ALIGNMENT
            | MSG_NOISE_BLANKER
            | MSG_RANGE_A_RAIN_MODE
            | MSG_RANGE_A_RAIN_GAIN
            | MSG_RANGE_A_SEA_MODE
            | MSG_RANGE_A_SEA_GAIN
            | MSG_RANGE_A_SEA_STATE
            | MSG_NO_TX_ZONE_1_MODE
            | MSG_NO_TX_ZONE_1_START
            | MSG_NO_TX_ZONE_1_STOP
            | MSG_SENTRY_MODE
            | MSG_SENTRY_STANDBY_TIME
            | MSG_SENTRY_TRANSMIT_TIME
            | MSG_SCANNER_STATE
            | MSG_STATE_CHANGE
            | protocol::MSG_ERROR_MESSAGE => Some(GarminRadarType::XHD),
            _ => None,
        }
    }

    fn process_report(
        &mut self,
        report: &[u8],
        from: &SocketAddrV4,
        nic_addr: &Ipv4Addr,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) -> io::Result<()> {
        // A packet too short to carry a header says nothing about who sent it.
        let Ok(header) = decode_head::<GmnHeader>(report) else {
            return Ok(());
        };
        let packet_type = header.packet_type;

        // CDM messages (broadcast on a separate multicast group).
        if packet_type == MSG_CDM_HEARTBEAT {
            // The heartbeat is what identifies a radar, so it is also what
            // lets one that was waiting on its identity be registered.
            if self.handle_cdm_heartbeat(report, from) {
                self.try_register_pending(from, nic_addr, radars, subsys);
            }
            return Ok(());
        }
        if packet_type == discovery::MSG_CDM_PRODUCT_DATA {
            self.handle_cdm_product_data(report, from);
            return Ok(());
        }

        // Already-registered radars are driven by their own report receiver
        // subsystem; the locator just ignores their packets so we don't
        // double-process anything.
        if self.is_registered(from, radars) {
            return Ok(());
        }

        // The two pending-state triggers: capability bitmap and range table.
        // Either can arrive in any order; once both are present we register.
        if packet_type == MSG_CAPABILITY {
            self.handle_capability(report, from, nic_addr, radars, subsys);
            return Ok(());
        }
        if packet_type == MSG_RANGE_TABLE {
            self.handle_range_table(report, from, nic_addr, radars, subsys);
            return Ok(());
        }

        let detected_type = match Self::detect_radar_type(packet_type) {
            Some(t) => t,
            None => return Ok(()),
        };

        if !detected_type.is_supported() {
            log::warn!(
                "{}: Detected unsupported Garmin radar type: {}",
                from,
                detected_type
            );
            return Ok(());
        }

        match detected_type {
            GarminRadarType::HD => {
                // HD radars never broadcast a capability bitmap or range
                // table, so we synthesize both from
                // fixed legacy values and register on the first packet.
                let already_known = {
                    let state = self.state.lock().unwrap();
                    state.radars.contains_key(from)
                };
                if !already_known {
                    log::info!("{}: Detected Garmin HD radar via {}", from, nic_addr);
                    let caps = GarminCapabilities::for_legacy_hd();
                    let ranges = hd_ranges();
                    self.register(detected_type, caps, ranges, from, nic_addr, radars, subsys);
                }
            }
            _ => {
                // Enhanced protocol: stash a pending entry and wait for 0x09B1 + 0x09B2.
                let mut state = self.state.lock().unwrap();
                if !state.radars.contains_key(from) {
                    log::info!(
                        "{}: Detected Garmin {} radar via {}, waiting for capability bitmap and range table",
                        from,
                        detected_type,
                        nic_addr
                    );
                    state.radars.insert(
                        *from,
                        RadarState::Pending {
                            detected_type,
                            capabilities: None,
                            ranges: None,
                        },
                    );
                }
            }
        }

        Ok(())
    }

    /// Parse a CDM `0x038E` heartbeat and stash the radar's identity and
    /// product_id.
    ///
    /// Returns whether this heartbeat was the first to identify the radar,
    /// which is the moment a radar waiting on its identity can be
    /// registered.
    fn handle_cdm_heartbeat(&self, report: &[u8], from: &SocketAddrV4) -> bool {
        // Our own outbound heartbeat comes back on the group, and is not a
        // device on the network.
        if crate::network::is_host_address(from.ip()) {
            return false;
        }
        let payload = &report[GMN_HEADER_LEN..];
        let hb = match discovery::parse(payload) {
            Some(h) => h,
            None => return false,
        };

        let mut state = self.state.lock().unwrap();
        let already = state.product_ids.get(from.ip()).copied();
        // Record the identity on every heartbeat, not just when the
        // product_id changes: registration may happen on the very first
        // one, and a radar keyed before its identity is known could never
        // be re-keyed.
        // A V1 heartbeat has no identifier, so the address is all there is:
        // the radar firmware keys V1 sources by address too.
        let identity = match hb.version {
            discovery::CDM_VERSION_V1 => Some(u32::from(*from.ip())),
            _ => hb.unique_id,
        };
        let identity_is_new =
            identity.is_some_and(|id| state.unique_ids.insert(*from.ip(), id).is_none());

        if already != Some(hb.product_id) {
            log::info!(
                "{}: Garmin CDM heartbeat: product_id=0x{:04x} ({})",
                from,
                hb.product_id,
                discovery::product_name(hb.product_id).unwrap_or("unknown"),
            );
            state.product_ids.insert(*from.ip(), hb.product_id);
        }

        identity_is_new
    }

    /// Parse a CDM `0x0392` product data message and stash the device's
    /// factory name.
    fn handle_cdm_product_data(&self, report: &[u8], from: &SocketAddrV4) {
        let payload = &report[GMN_HEADER_LEN..];
        let pd = match discovery::parse_product_data(payload) {
            Some(p) => p,
            None => return,
        };
        log::info!("{}: CDM product data: name={:?}", from, pd.device_name);
        let mut state = self.state.lock().unwrap();
        state.device_names.insert(*from.ip(), pd);
    }

    /// Handle a `MSG_CAPABILITY` packet that arrived for a pending
    /// radar (or for one we haven't seen any other packets from yet).
    fn handle_capability(
        &mut self,
        report: &[u8],
        from: &SocketAddrV4,
        nic_addr: &Ipv4Addr,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) {
        let payload = &report[GMN_HEADER_LEN..];
        let caps = match GarminCapabilities::parse(payload) {
            Some(c) => c,
            None => {
                log::warn!(
                    "{}: 0x09B1 capability message too short ({} bytes)",
                    from,
                    payload.len()
                );
                return;
            }
        };

        {
            let mut state = self.state.lock().unwrap();
            let entry = state.radars.entry(*from).or_insert(RadarState::Pending {
                detected_type: GarminRadarType::XHD,
                capabilities: None,
                ranges: None,
            });
            if let RadarState::Pending {
                capabilities,
                ranges,
                ..
            } = entry
            {
                *capabilities = Some(caps);
                log::info!(
                    "{}: capability bitmap received: dual_range={} motionscope={} \
                     sentry={} fantom={} (range_table_seen={})",
                    from,
                    caps.has_dual_range(),
                    caps.has_motionscope(),
                    caps.has_sentry_mode(),
                    caps.is_fantom(),
                    ranges.is_some(),
                );
            }
        }
        self.try_register_pending(from, nic_addr, radars, subsys);
    }

    /// Handle a `MSG_RANGE_TABLE` packet that arrived for a pending
    /// radar (or for one we haven't seen any other packets from yet).
    fn handle_range_table(
        &mut self,
        report: &[u8],
        from: &SocketAddrV4,
        nic_addr: &Ipv4Addr,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) {
        let payload = &report[GMN_HEADER_LEN..];
        let parsed = match range_table::parse(payload) {
            Some(r) => r,
            None => {
                log::warn!(
                    "{}: 0x09B2 range table malformed or too short ({} bytes)",
                    from,
                    payload.len()
                );
                return;
            }
        };

        {
            let mut state = self.state.lock().unwrap();
            let entry = state.radars.entry(*from).or_insert(RadarState::Pending {
                detected_type: GarminRadarType::XHD,
                capabilities: None,
                ranges: None,
            });
            if let RadarState::Pending {
                ranges,
                capabilities,
                ..
            } = entry
            {
                log::info!(
                    "{}: range table received ({} entries, capabilities_seen={})",
                    from,
                    parsed.all.len(),
                    capabilities.is_some(),
                );
                *ranges = Some(Box::new(parsed));
            }
        }
        self.try_register_pending(from, nic_addr, radars, subsys);
    }

    /// Whether the radar at `from` is registered and still known to mayara.
    /// A radar mayara has since forgotten (the host lost the address it was
    /// found on) loses its registration here, so it is registered anew.
    fn is_registered(&self, from: &SocketAddrV4, radars: &SharedRadars) -> bool {
        let registered = matches!(
            self.state.lock().unwrap().radars.get(from),
            Some(RadarState::Registered)
        );
        if !registered {
            return false;
        }
        if radars.is_radar_active_by_addr(&Brand::Garmin, from) {
            return true;
        }
        self.state.lock().unwrap().radars.remove(from);
        false
    }

    /// If the pending entry for this IP has both capabilities and a
    /// range table, build a `RadarInfo` and register it.
    fn try_register_pending(
        &mut self,
        from: &SocketAddrV4,
        nic_addr: &Ipv4Addr,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) {
        let (detected_type, caps, ranges) = {
            let state = self.state.lock().unwrap();
            match state.radars.get(from) {
                Some(RadarState::Pending {
                    detected_type,
                    capabilities: Some(caps),
                    ranges: Some(ranges),
                }) => (*detected_type, *caps, (**ranges).clone()),
                _ => return,
            }
        };
        self.register(detected_type, caps, ranges, from, nic_addr, radars, subsys);
    }

    /// Build a `RadarInfo` for the given radar and hand it off to the
    /// shared registry.
    #[allow(clippy::too_many_arguments)] // discovery params arrive flat from the locator; bundling has no real reuse
    fn register(
        &mut self,
        detected_type: GarminRadarType,
        capabilities: GarminCapabilities,
        ranges: Ranges,
        from: &SocketAddrV4,
        nic_addr: &Ipv4Addr,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) {
        let radar_send = SocketAddrV4::new(*from.ip(), COMMAND_PORT);
        let nic_addr = &crate::network::preferred_nic_addr(nic_addr, &radar_send);
        let report_addr = SocketAddrV4::new(Ipv4Addr::new(239, 254, 2, 0), REPORT_PORT);
        let spoke_data_addr = match detected_type {
            GarminRadarType::HD => report_addr,
            GarminRadarType::XHD => SocketAddrV4::new(Ipv4Addr::new(239, 254, 2, 0), DATA_PORT),
            _ => return,
        };

        // The heartbeat's unique id is the radar's own identity: stable
        // across power cycles and independent of its address. Garmin
        // assigns addresses by device role — every radar answers on
        // 172.16.2.0 — so the address distinguishes almost nothing.
        // Capability and range packets can arrive before the first
        // heartbeat, and a radar registered then could never be re-keyed.
        // Wait for the identity instead: heartbeats come every five
        // seconds, and each one retries registration.
        let hardware_id = {
            let state = self.state.lock().unwrap();
            match state.unique_ids.get(from.ip()) {
                Some(id) => format!("{:08x}", id),
                None => {
                    log::debug!("{}: waiting for a heartbeat to identify the radar", from);
                    return;
                }
            }
        };
        let state = self.state.lock().unwrap();
        let product_id = state.product_ids.get(from.ip()).copied();
        let device_info = state.device_names.get(from.ip()).cloned();
        drop(state);

        // Model name: prefer the factory name from 0x0392, fall back
        // to the product_id lookup, then infer from capability bits.
        let model_name = device_info
            .as_ref()
            .filter(|d| !d.device_name.is_empty())
            .map(|d| d.device_name.clone())
            .or_else(|| {
                product_id
                    .and_then(discovery::product_name)
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| detect_model_name(detected_type, &capabilities));

        let user_name = model_name.clone();

        let has_dual_range = capabilities.has_dual_range();
        let has_doppler = capabilities.has_motionscope();

        // Range A (or the only range in single-range mode)
        let dual_a = if has_dual_range { Some("A") } else { None };
        let mut radar_info = RadarInfo::new(
            radars,
            &self.args,
            Brand::Garmin,
            None,
            Some(hardware_id.as_str()),
            dual_a,
            detected_type.pixel_values(),
            detected_type.spokes_per_revolution(),
            detected_type.max_spoke_len(),
            *from,
            *nic_addr,
            spoke_data_addr,
            report_addr,
            radar_send,
            |id, tx| settings::new(id, tx, &self.args, detected_type, &capabilities, false),
            has_doppler,
            false,
        );
        if has_doppler {
            radar_info.set_doppler_levels(DOPPLER_LEVELS_PER_DIRECTION);
        }
        radar_info.controls.set_model_name(model_name.clone());
        radar_info.controls.set_user_name(user_name.clone());
        radar_info.set_ranges(ranges.clone());

        // Range B (dual-range only)
        let info_b = if has_dual_range {
            let mut info_b = RadarInfo::new(
                radars,
                &self.args,
                Brand::Garmin,
                None,
                Some(hardware_id.as_str()),
                Some("B"),
                detected_type.pixel_values(),
                detected_type.spokes_per_revolution(),
                detected_type.max_spoke_len(),
                *from,
                *nic_addr,
                spoke_data_addr,
                report_addr,
                radar_send,
                |id, tx| settings::new(id, tx, &self.args, detected_type, &capabilities, true),
                has_doppler,
                false,
            );
            if has_doppler {
                info_b.set_doppler_levels(DOPPLER_LEVELS_PER_DIRECTION);
            }
            let name_b = format!("{} B", model_name);
            let user_b = format!("{} B", user_name);
            info_b.controls.set_model_name(name_b);
            info_b.controls.set_user_name(user_b);
            info_b.set_ranges(ranges);
            // Range B transmits only in dual range, so `--transmit` must not
            // start it: that would switch the radar to dual range.
            info_b.shares_transmitter = true;
            Some(info_b)
        } else {
            None
        };

        self.state
            .lock()
            .unwrap()
            .radars
            .insert(*from, RadarState::Registered);
        self.found(radar_info, info_b, radars, subsys);
    }
}

/// Infer a model name from the capability bitmap when neither the CDM
/// product data (0x0392) nor the product_id lookup table gave us a name.
///
/// Only what the bitmap shows is named: Doppler marks a solid-state Fantom,
/// and the open-array bit the antenna. The model or generation within a
/// family cannot be told: a Fantom 18x dome reports the transmit channel and
/// second no-transmit zone once taken to mark a Fantom Pro, and a GMR xHD
/// lacks the pulse expansion once taken to mark an xHD2.
fn detect_model_name(detected_type: GarminRadarType, caps: &GarminCapabilities) -> String {
    let family = if detected_type == GarminRadarType::HD {
        "HD"
    } else if caps.has_motionscope() || caps.has_doppler_sensitivity() {
        "Fantom"
    } else {
        "xHD"
    };
    if caps.has_open_array_antenna() {
        format!("Garmin {} open array", family)
    } else {
        format!("Garmin {}", family)
    }
}

/// Build the hardcoded HD range table. HD radars do not broadcast a
/// range table — the MFD uses a fixed list. Mayara
/// publishes the union of the metric and nautical fractions used by
/// the GMR 18 HD / GMR 24 HD.
fn hd_ranges() -> Ranges {
    let mut all: Vec<i32> = GARMIN_HD_RANGES_METRIC.to_vec();
    for &r in GARMIN_HD_RANGES_NAUTICAL {
        if !all.contains(&r) {
            all.push(r);
        }
    }
    Ranges::new_by_distance(&all)
}

impl RadarLocator for GarminLocator {
    fn process(
        &mut self,
        message: &[u8],
        from: &SocketAddrV4,
        nic_addr: &Ipv4Addr,
        radars: &SharedRadars,
        subsys: &SubsystemHandle,
    ) -> Result<(), io::Error> {
        self.process_report(message, from, nic_addr, radars, subsys)
    }

    fn clone(&self) -> Box<dyn RadarLocator> {
        Box::new(Clone::clone(self))
    }
}

pub(super) fn new(args: &Cli, addresses: &mut Vec<LocatorAddress>) {
    if addresses.iter().any(|i| i.id == LocatorId::Garmin) {
        return;
    }

    // Build a single GarminLocator and clone it into both LocatorAddress
    // entries so the CDM listener and the report listener share the same
    // backing maps (radars + product_ids). The Arc<Mutex<...>> inside
    // makes the clones cheap and gives them a single source of truth.
    let locator = GarminLocator::new(args.clone());

    addresses.push(LocatorAddress::new(
        LocatorId::Garmin,
        &REPORT_ADDRESS,
        Brand::Garmin,
        vec![],
        Box::new(Clone::clone(&locator)),
    ));

    addresses.push(LocatorAddress::new(
        LocatorId::GarminCdm,
        &CDM_HEARTBEAT_ADDRESS,
        Brand::Garmin,
        vec![],
        Box::new(locator),
    ));

    // Announce mayara as a CDM device, and wake a radar that powered
    // itself down for want of a chartplotter: without the wake-up
    // frames it never sends anything for us to discover.
    //
    // Skip in replay mode (no network) and in emulator mode (no
    // physical radar to wake).
    if !args.is_replay() {
        #[cfg(feature = "emulator")]
        if args.emulator {
            return;
        }
        tokio::spawn(cdm_heartbeat::run());
        tokio::spawn(wake::run());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    pub(super) const RADAR: SocketAddrV4 =
        SocketAddrV4::new(Ipv4Addr::new(172, 16, 2, 0), REPORT_PORT);

    /// A locator that registered the radar at [`RADAR`] earlier on.
    fn locator_with_registered_radar(args: &Cli) -> GarminLocator {
        let locator = GarminLocator::new(args.clone());
        locator
            .state
            .lock()
            .unwrap()
            .radars
            .insert(RADAR, RadarState::Registered);
        locator
    }

    pub(super) fn garmin_radar_at(
        radars: &SharedRadars,
        args: &Cli,
        addr: SocketAddrV4,
    ) -> RadarInfo {
        let caps = GarminCapabilities::for_legacy_hd();
        RadarInfo::new(
            radars,
            args,
            Brand::Garmin,
            None,
            Some("0fd4c900"),
            None,
            GarminRadarType::HD.pixel_values(),
            GarminRadarType::HD.spokes_per_revolution(),
            GarminRadarType::HD.max_spoke_len(),
            addr,
            Ipv4Addr::new(172, 16, 3, 150),
            addr,
            addr,
            addr,
            |id, tx| settings::new(id, tx, args, GarminRadarType::HD, &caps, false),
            false,
            false,
        )
    }

    #[test]
    fn a_registered_radar_still_known_stays_registered() {
        let args = Cli::parse_from(["mayara-server"]);
        let radars = SharedRadars::new();
        radars.add(garmin_radar_at(&radars, &args, RADAR)).unwrap();
        let locator = locator_with_registered_radar(&args);

        assert!(locator.is_registered(&RADAR, &radars));
    }

    /// Once the host loses the address a radar was found on, mayara forgets
    /// it; the locator must then let the radar register again.
    #[test]
    fn a_forgotten_radar_is_registered_anew() {
        let args = Cli::parse_from(["mayara-server"]);
        let radars = SharedRadars::new();
        let locator = locator_with_registered_radar(&args);

        assert!(!locator.is_registered(&RADAR, &radars));
        assert!(
            !locator.state.lock().unwrap().radars.contains_key(&RADAR),
            "the stale registration must be dropped"
        );
    }

    /// The heartbeat mayara itself sends must not be taken for a device: it
    /// would be asked for its name.
    #[test]
    fn our_own_cdm_heartbeat_is_ignored() {
        let args = Cli::parse_from(["mayara-server"]);
        let locator = GarminLocator::new(args);
        let own = SocketAddrV4::new(Ipv4Addr::LOCALHOST, CDM_HEARTBEAT_PORT);

        assert!(!locator.handle_cdm_heartbeat(&cdm_heartbeat::build(0), &own));
        assert!(locator.state.lock().unwrap().product_ids.is_empty());
    }

    /// A GMR HD sends a V1 heartbeat, which carries no unique id; it must
    /// still identify the radar, or the radar never registers (#929).
    #[test]
    fn a_v1_heartbeat_identifies_the_radar_by_address() {
        let args = Cli::parse_from(["mayara-server"]);
        let locator = GarminLocator::new(args);
        let from = SocketAddrV4::new(*RADAR.ip(), CDM_HEARTBEAT_PORT);
        let heartbeat = [
            0x8e, 0x03, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, // GMN header, 16-byte body
            0x01, 0x02, 0x63, 0x02, 0x00, 0x00, 0x02, 0x01, //
            0x01, 0xe6, 0x83, 0x00, 0x01, 0x00, 0x02, 0x00,
        ];

        assert!(locator.handle_cdm_heartbeat(&heartbeat, &from));
        assert!(
            !locator.handle_cdm_heartbeat(&heartbeat, &from),
            "only the first heartbeat is new"
        );
        let state = locator.state.lock().unwrap();
        assert_eq!(
            state.unique_ids.get(RADAR.ip()),
            Some(&u32::from(*RADAR.ip()))
        );
        assert_eq!(state.product_ids.get(RADAR.ip()), Some(&0x0263));
    }

    #[test]
    fn detect_radar_type_recognizes_hd_packets() {
        assert_eq!(
            GarminLocator::detect_radar_type(MSG_HD_SPOKE),
            Some(GarminRadarType::HD)
        );
        assert_eq!(
            GarminLocator::detect_radar_type(MSG_HD_STATE),
            Some(GarminRadarType::HD)
        );
        assert_eq!(
            GarminLocator::detect_radar_type(MSG_HD_SETTINGS),
            Some(GarminRadarType::HD)
        );
    }

    #[test]
    fn detect_radar_type_recognizes_xhd_packets() {
        assert_eq!(
            GarminLocator::detect_radar_type(MSG_RANGE_A),
            Some(GarminRadarType::XHD)
        );
        assert_eq!(
            GarminLocator::detect_radar_type(MSG_TRANSMIT_MODE),
            Some(GarminRadarType::XHD)
        );
        assert_eq!(
            GarminLocator::detect_radar_type(MSG_SCANNER_STATE),
            Some(GarminRadarType::XHD)
        );
    }

    #[test]
    fn detect_radar_type_returns_none_for_unrelated_packets() {
        // The CDM heartbeat is handled separately, not via detect_radar_type.
        assert_eq!(GarminLocator::detect_radar_type(MSG_CDM_HEARTBEAT), None);
        assert_eq!(GarminLocator::detect_radar_type(0xdeadbeef), None);
    }

    #[test]
    fn hd_ranges_contains_metric_and_nautical_fractions() {
        let ranges = hd_ranges();
        let distances: Vec<i32> = ranges.all.iter().map(|r| r.distance()).collect();
        // Smallest is the 232 m (1/8 NM) entry shared by both tables.
        assert!(distances.contains(&232));
        // Both 250 m (metric) and 463 m (1/4 NM) appear, exercising the
        // dedupe path.
        assert!(distances.contains(&250));
        assert!(distances.contains(&463));
        // The largest entry is 88896 m (48 NM) — well within i32.
        assert!(distances.contains(&88896));
        // Ranges are sorted and deduped by new_by_distance.
        for w in distances.windows(2) {
            assert!(w[0] < w[1], "ranges should be sorted and deduped");
        }
    }

    #[test]
    fn radar_type_supported_only_for_hd_and_xhd() {
        assert!(GarminRadarType::HD.is_supported());
        assert!(GarminRadarType::XHD.is_supported());
        assert!(!GarminRadarType::XHD2.is_supported());
        assert!(!GarminRadarType::XHD3.is_supported());
        assert!(!GarminRadarType::Fantom.is_supported());
    }

    #[test]
    fn a_magnetron_xhd_is_named_xhd() {
        let caps = GarminCapabilities::parse(&capabilities::tests::SAMPLE_0X09B1_BODY).unwrap();
        assert_eq!(detect_model_name(GarminRadarType::XHD, &caps), "Garmin xHD");
    }

    /// The Fantom 18x reports what used to be taken for a Fantom Pro.
    #[test]
    fn a_fantom_dome_is_named_fantom() {
        let caps = GarminCapabilities::parse(&capabilities::tests::FANTOM_18X_0X09B1_BODY).unwrap();
        assert_eq!(
            detect_model_name(GarminRadarType::XHD, &caps),
            "Garmin Fantom"
        );
    }

    #[test]
    fn an_open_array_is_named_so() {
        use super::capabilities::cap;

        let mut caps =
            GarminCapabilities::parse(&capabilities::tests::FANTOM_18X_0X09B1_BODY).unwrap();
        caps.set(cap::ANTENNA_SIZE);
        assert_eq!(
            detect_model_name(GarminRadarType::XHD, &caps),
            "Garmin Fantom open array"
        );
    }

    #[test]
    fn an_hd_is_named_hd() {
        let caps = GarminCapabilities::for_legacy_hd();
        assert_eq!(detect_model_name(GarminRadarType::HD, &caps), "Garmin HD");
    }
}
