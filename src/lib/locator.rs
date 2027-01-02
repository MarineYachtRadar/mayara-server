//
// The locator finds all radars by listening for known packets on the network.
//
// Some radars can only be found by this method because they use fluent multicast
// addresses, some are "easier" to locate by a fixed method, or just assuming they
// are present.
// Still, we use this location method for all radars so the process is uniform.
//

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use miette::Result;
use network_interface::{NetworkInterface, NetworkInterfaceConfig};
use tokio::sync::{broadcast, mpsc};
use tokio::{task::JoinSet, time::sleep};
use tokio_graceful_shutdown::SubsystemHandle;

use crate::brand::{LocatorId, RadarLocator, create_brand_listeners};
use crate::network::LinkKind;
use crate::radar::{ListenFor, RadarError, SharedRadars};
use crate::{Brand, Cli, InterfaceApi, InterfaceId, InterfaceStatus, RadarInterfaceApi, network};

// Long enough for any locator packet, with headroom for unrelated traffic
// sharing the port (e.g. nav data broadcasts on Furuno's UDP 10010): on
// Windows a datagram larger than the buffer fails the recv with WSAEMSGSIZE
// instead of being truncated.
const LOCATOR_PACKET_BUFFER_LEN: usize = 2048;

// Windows raw OS error for a datagram larger than the recv buffer.
const WSAEMSGSIZE: i32 = 10040;

// An Axiom wakes a radar with a burst of WOL packets roughly 20 ms apart, not
// a single datagram — multicast to a dozing WiFi radar is lossy, so singles
// are routinely missed. Space consecutive beacon-request packets the same way.
const BEACON_PACKET_SPACING: Duration = Duration::from_millis(20);

pub(crate) struct LocatorAddress {
    pub id: LocatorId,
    pub address: SocketAddr,
    pub brand: Brand,
    pub beacon_request_packets: Vec<&'static [u8]>, // Optional messages to send to ask radar for address
    // Multicast TTL for the beacon requests; None keeps the OS default (1,
    // link-local). Brands whose wake must be relayed across segments set this
    // per locator so the workaround doesn't leak into other brands' discovery.
    pub beacon_multicast_ttl: Option<u32>,
    // Send the beacon requests as a limited broadcast too. A switch with IGMP
    // snooping stops forwarding a multicast request to a radar it has not
    // heard a membership report from for some minutes; a broadcast reaches
    // every port.
    pub beacon_broadcast: bool,
    pub locator: Box<dyn RadarLocator>,
}

// The only part of RadioListenAddress that isn't Send is process, but since this is static it really
// is safe to send.
// unsafe impl Send for LocatorAddress {}

impl LocatorAddress {
    pub(crate) fn new(
        id: LocatorId,
        address: &SocketAddr,
        brand: Brand,
        beacon_request_packets: Vec<&'static [u8]>,
        locator: Box<dyn RadarLocator>,
    ) -> LocatorAddress {
        LocatorAddress {
            id,
            address: *address,
            brand,
            beacon_request_packets,
            beacon_multicast_ttl: None,
            beacon_broadcast: false,
            locator,
        }
    }

    pub(crate) fn with_beacon_multicast_ttl(mut self, ttl: u32) -> Self {
        self.beacon_multicast_ttl = Some(ttl);
        self
    }

    pub(crate) fn with_beacon_broadcast(mut self) -> Self {
        self.beacon_broadcast = true;
        self
    }
}

/// A beacon destination plus its request packets and optional multicast TTL,
/// extracted from [`LocatorAddress`] for the periodic send loop.
#[derive(Debug)]
struct BeaconRequests {
    brand: Brand,
    address: SocketAddr,
    packets: Vec<&'static [u8]>,
    multicast_ttl: Option<u32>,
}

/// Where to send which beacon requests, in the order of `listen_addresses`.
fn beacon_requests(listen_addresses: &[LocatorAddress]) -> Vec<BeaconRequests> {
    let mut requests = Vec::new();
    for x in listen_addresses {
        if x.beacon_request_packets.is_empty() {
            continue;
        }
        requests.push(BeaconRequests {
            brand: x.brand,
            address: x.address,
            packets: x.beacon_request_packets.clone(),
            multicast_ttl: x.beacon_multicast_ttl,
        });
        if x.beacon_broadcast {
            requests.push(BeaconRequests {
                brand: x.brand,
                address: SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), x.address.port()),
                packets: x.beacon_request_packets.clone(),
                multicast_ttl: None,
            });
        }
    }
    requests
}

/// The beacon requests to repeat while radars are still being looked for.
///
/// The Raymarine set contains the WOL wake burst, and repeating that would
/// re-wake a radar the user deliberately powered off from an MFD: an Axiom
/// sends one burst when "On" is pressed, then stays silent. So a brand that
/// has a radar is asked no more, unless every radar is wanted. Waking a
/// radar already found is done on demand from the power command instead.
/// The other brands are still asked: a Navico radar answers only when it
/// hears a request, and one named with `--emulate-radar` may start later.
fn requests_due<'a>(
    requests: &'a [BeaconRequests],
    every_radar: bool,
    found: &HashSet<Brand>,
) -> Vec<&'a BeaconRequests> {
    requests
        .iter()
        .filter(|r| every_radar || !found.contains(&r.brand))
        .collect()
}

struct LocatorSocket {
    sock: crate::replay::RadarSocket,
    nic_addr: Ipv4Addr,
    state: Box<dyn RadarLocator>,
}

struct InterfaceState {
    active_nic_addresses: Vec<Ipv4Addr>,
    inactive_nic_names: HashSet<String>,
    lost_nic_names: HashSet<String>,
    interface_api: InterfaceApi,
    first_loop: bool,
}

enum ResultType {
    Locator(LocatorSocket, SocketAddrV4, Vec<u8>),
    InterfaceRequest(mpsc::Sender<InterfaceApi>),
    /// A radar asked for the locator to look again; see
    /// [`SharedRadars::wake_locator`].
    Woken,
}

pub(crate) struct Locator {
    pub radars: SharedRadars,
    pub args: Cli,
}

impl Locator {
    pub(crate) fn new(args: Cli, radars: SharedRadars) -> Self {
        Locator { radars, args }
    }

    pub async fn run(
        self,
        subsys: &mut SubsystemHandle,
        tx_ip_change: broadcast::Sender<()>,
        tx_interface_request: broadcast::Sender<Option<mpsc::Sender<InterfaceApi>>>,
    ) -> Result<(), RadarError> {
        let radars = &self.radars;

        // Handle emulator mode - create radar directly without network discovery
        #[cfg(feature = "emulator")]
        if self.args.emulator {
            log::info!("Emulator mode: creating emulator radar directly");
            crate::brand::emulator::create_emulator_radar(&self.args, radars, subsys);

            // Keep the locator running until shutdown — there is no other
            // event we could observe here, so just await the shutdown
            // signal directly instead of a single-arm select! inside a
            // loop (which clippy correctly flags as a loop that never
            // actually loops).
            subsys.on_shutdown_requested().await;
            log::debug!("Emulator locator shutdown");
            return Ok(());
        }

        log::debug!("Entering loop, listening for radars");
        let mut interface_state = InterfaceState {
            active_nic_addresses: Vec::new(),
            inactive_nic_names: HashSet::new(),
            lost_nic_names: HashSet::new(),
            interface_api: InterfaceApi {
                brands: HashSet::new(),
                interfaces: HashMap::new(),
            },
            first_loop: true,
        };

        let listen_addresses = self.compute_listen_addresses(&mut interface_state);

        // Make a copy of the beacon request packets to send them later, as LocatorAddress is not 'Send'.
        let beacon_messages = beacon_requests(&listen_addresses);
        log::debug!("beacon_messages = {:?}", beacon_messages);

        let cancellation_token = subsys.create_cancellation_token();
        network::spawn_wait_for_ip_addr_change(cancellation_token.clone(), tx_ip_change.clone())
            .await;

        loop {
            self.forget_lost_radars();

            let mut set = JoinSet::new();
            let cancellation_token = cancellation_token.clone();

            let listen_for = radars.listen_for(&self.args);
            if listen_for.any() {
                // actively listening for new radars, or for a silent one
                // that may have come back at another address
                for socket in match self.create_listen_sockets(
                    &listen_addresses,
                    &listen_for,
                    &mut interface_state,
                ) {
                    Err(e) => {
                        if self.args.interface.is_some() {
                            return Err(e);
                        }
                        log::debug!("No NIC addresses found");
                        // Still enter the main loop so we listen to subsys requests. The main
                        // loop will time out in 2 or 20 secs. We will get here again when the
                        // IP address change message causes the main loop to break.
                        Vec::new()
                    }
                    Ok(sockets) => sockets,
                } {
                    spawn_receive(&mut set, socket);
                }
            }
            set.spawn(async move {
                cancellation_token.cancelled().await;
                Err(RadarError::Shutdown)
            });
            let mut rx_ip_change = tx_ip_change.subscribe();
            set.spawn(async move { Err(address_change_outcome(rx_ip_change.recv().await)) });

            // Add a timeout to the task set to handle cases where no packets are received,
            // and we need to send a wakeup packet
            set.spawn(async move {
                sleep(Duration::from_secs(2)).await;
                Err(RadarError::Timeout)
            });

            // Spawn a task to listen for interface list requests from the clients
            spawn_interface_request_handler(&mut set, &tx_interface_request);
            spawn_wake(&mut set, radars);

            while let Some(join_result) = set.join_next().await {
                match join_result {
                    Ok(join_result) => {
                        match join_result {
                            Ok(ResultType::Locator(mut locator_socket, addr, buf)) => {
                                log::trace!(
                                    "{} via {} -> {:02X?}",
                                    addr,
                                    locator_socket.nic_addr,
                                    buf
                                );

                                if is_own_emulated_radar(&addr) {
                                    log::trace!(
                                        "{}: ignoring the radar we are emulating ourselves",
                                        addr
                                    );
                                } else {
                                    let _ = locator_socket.state.process(
                                        &buf,
                                        &addr,
                                        &locator_socket.nic_addr,
                                        radars,
                                        subsys,
                                    );
                                }
                                if radars.listen_for(&self.args) == listen_for {
                                    // Respawn this task
                                    spawn_receive(&mut set, locator_socket);
                                } else {
                                    if !radars.keep_looking(&self.args) && self.args.transmit {
                                        // we have found a radar
                                        radars.request_transmit_all();
                                    }
                                    break; // Restart the loop with the locators now wanted
                                }
                            }
                            Ok(ResultType::InterfaceRequest(reply_channel)) => {
                                // Send an answer to the request
                                self.reply_with_interface_state(&interface_state, reply_channel)
                                    .await;

                                // Respawn this task
                                spawn_interface_request_handler(&mut set, &tx_interface_request);
                            }
                            Ok(ResultType::Woken) => {
                                if radars.listen_for(&self.args) != listen_for {
                                    break; // Restart the loop with the locators now wanted
                                }
                                spawn_wake(&mut set, radars);
                            }
                            Err(e) => {
                                match e {
                                    RadarError::Shutdown => {
                                        log::debug!("Locator shutdown");
                                        return Ok(());
                                    }
                                    RadarError::IPAddressChanged => {
                                        // Loop, reread everything
                                        break;
                                    }
                                    RadarError::Timeout => {
                                        if !self.args.is_replay() && radars.keep_looking(&self.args)
                                        {
                                            let _ = send_beacon_requests(
                                                &requests_due(
                                                    &beacon_messages,
                                                    self.args.multiple_radar,
                                                    &radars.brands(),
                                                ),
                                                &interface_state.active_nic_addresses,
                                            )
                                            .await;
                                        }

                                        // Periodically request transmit mode for standby radars
                                        if self.args.transmit {
                                            radars.request_transmit_all();
                                        }

                                        // An address can vanish without the change
                                        // being signalled, and a radar falls silent
                                        // without any signal at all; searching
                                        // resumes only from the top of the loop.
                                        if self.forget_lost_radars() {
                                            break;
                                        }

                                        // A radar that fell silent may have
                                        // moved, and one heard again has not:
                                        // either changes what to listen for.
                                        if radars.listen_for(&self.args) != listen_for {
                                            break;
                                        }

                                        // Respawn this task
                                        set.spawn(async move {
                                            sleep(Duration::from_secs(20)).await;
                                            Err(RadarError::Timeout)
                                        });
                                    }
                                    _ => {
                                        log::warn!("receive error: {}", e);
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        log::debug!("JoinError: {}", e);
                    }
                };
            }
        }
    }

    /// Forget the radars that are gone, so that discovery looks for them
    /// again: those found via an interface address this host no longer has,
    /// and those silent for too long. True when any was forgotten.
    fn forget_lost_radars(&self) -> bool {
        // A replay's interface is made up, so it is never on the host, and
        // its radar is silent whenever the recording is.
        if self.args.is_replay() {
            return false;
        }
        let mut forgotten = false;
        if let Some(addresses) = network::host_ipv4_addresses() {
            for key in self
                .radars
                .remove_radars_without_address(|addr| addresses.contains(addr))
            {
                log::warn!(
                    "{}: this host lost the address the radar was found on; searching for it again",
                    key
                );
                forgotten = true;
            }
        }
        for key in self.radars.remove_silent_radars() {
            log::warn!(
                "{}: nothing received for {} minutes, so the radar is switched off or unplugged; forgetting it",
                key,
                SharedRadars::RADAR_FORGET_TIMEOUT.as_secs() / 60
            );
            forgotten = true;
        }
        forgotten
    }

    async fn reply_with_interface_state(
        &self,
        interface_state: &InterfaceState,
        reply_channel: mpsc::Sender<InterfaceApi>,
    ) {
        let mut interface_api = interface_state.interface_api.clone();

        for radar_interface_api in interface_api.interfaces.values_mut() {
            if let (Some(listeners), Some(ip)) =
                (&mut radar_interface_api.listeners, &radar_interface_api.ip)
            {
                for (brand, status) in listeners.iter_mut() {
                    if self.radars.is_radar_active_on_nic(brand, ip) {
                        *status = "Active".to_owned();
                    }
                }
            }
        }
        let _ = reply_channel.send(interface_api).await;
    }

    fn compute_listen_addresses(
        &self,
        interface_state: &mut InterfaceState,
    ) -> Vec<LocatorAddress> {
        let mut listen_addresses: Vec<LocatorAddress> = Vec::new();

        let brands = &mut interface_state.interface_api.brands;
        brands.clear();

        let args = &self.args;

        create_brand_listeners(&mut listen_addresses, brands, args);

        listen_addresses
    }

    fn create_listen_sockets(
        &self,
        listen_addresses: &Vec<LocatorAddress>,
        listen_for: &ListenFor,
        interface_state: &mut InterfaceState,
    ) -> Result<Vec<LocatorSocket>, RadarError> {
        // In pcap replay mode, skip real NIC enumeration and create a
        // fake interface with replay-backed sockets for all listen addresses.
        if crate::replay::is_active() {
            return self.create_replay_sockets(listen_addresses, interface_state);
        }

        let only_interface = &self.args.interface;
        let avoid_wifi = !self.args.allow_wifi;

        let if_api = &mut interface_state.interface_api.interfaces;
        if_api.clear();

        match NetworkInterface::show() {
            Ok(interfaces) => {
                log::trace!("getifaddrs() dump {:#?}", interfaces);
                let mut sockets = Vec::new();
                for itf in interfaces {
                    let mut active: bool = false;

                    if only_interface.is_none() || only_interface.as_ref() == Some(&itf.name) {
                        let link_kind = network::link_kind(&itf.name);
                        for nic_addr in itf.addr {
                            if let (IpAddr::V4(nic_ip), Some(IpAddr::V4(nic_netmask))) =
                                (nic_addr.ip(), nic_addr.netmask())
                            {
                                let ignored = match link_kind {
                                    LinkKind::Unusable => Some((
                                        InterfaceStatus::LinkTypeIgnored,
                                        "link type cannot carry radar traffic",
                                    )),
                                    LinkKind::Wireless if avoid_wifi => {
                                        Some((InterfaceStatus::WirelessIgnored, "wireless"))
                                    }
                                    _ => None,
                                };
                                if let Some((status, reason)) = ignored {
                                    log::trace!("Ignoring interface '{}': {}", itf.name, reason);
                                    if_api.insert(
                                        InterfaceId::new(&itf.name, Some(nic_ip)),
                                        RadarInterfaceApi::new(
                                            status,
                                            Some(nic_ip),
                                            Some(nic_netmask),
                                            None,
                                        ),
                                    );
                                    continue;
                                }
                                let mut listeners = HashMap::new();

                                if !nic_ip.is_loopback() || only_interface.is_some() {
                                    if interface_state.lost_nic_names.contains(&itf.name)
                                        || !interface_state.active_nic_addresses.contains(&nic_ip)
                                    {
                                        if interface_state.inactive_nic_names.remove(&itf.name) {
                                            log::info!(
                                                "Searching for radars on interface '{}' address {} (added/modified)",
                                                itf.name,
                                                nic_ip,
                                            );
                                        } else {
                                            log::info!(
                                                "Searching for radars on interface '{}' address {}",
                                                itf.name,
                                                nic_ip,
                                            );
                                        }
                                        interface_state.active_nic_addresses.push(nic_ip);
                                        interface_state.lost_nic_names.remove(&itf.name);
                                    }

                                    for radar_listen_address in listen_addresses
                                        .iter()
                                        .filter(|a| listen_for.includes(a.brand))
                                    {
                                        if let SocketAddr::V4(listen_addr) =
                                            radar_listen_address.address
                                        {
                                            // A limited broadcast never leaves the
                                            // link it was sent on, so it belongs to
                                            // every interface's subnet.
                                            if !listen_addr.ip().is_multicast()
                                                && !listen_addr.ip().is_broadcast()
                                                && !network::match_ipv4(
                                                    &nic_ip,
                                                    listen_addr.ip(),
                                                    &nic_netmask,
                                                )
                                                && only_interface.is_none()
                                            {
                                                listeners.insert(
                                                    radar_listen_address.brand,
                                                    format!("No match for {}", listen_addr.ip()),
                                                );
                                                continue;
                                            }

                                            let socket = crate::network::create_udp_listen(
                                                &listen_addr,
                                                &nic_ip,
                                                crate::network::SocketType::Any,
                                            );

                                            let status = match socket {
                                                Ok(socket) => {
                                                    sockets.push(LocatorSocket {
                                                        sock: socket,
                                                        nic_addr: nic_ip,
                                                        state: radar_listen_address.locator.clone(),
                                                    });
                                                    log::debug!(
                                                        "Listening on '{}' address {} for address {}",
                                                        itf.name,
                                                        nic_ip,
                                                        listen_addr,
                                                    );
                                                    "Listening".to_owned()
                                                }
                                                Err(e) => {
                                                    log::warn!(
                                                        "Cannot listen on '{}' address {} for address {}: {}",
                                                        itf.name,
                                                        nic_ip,
                                                        listen_addr,
                                                        e
                                                    );
                                                    e.to_string()
                                                }
                                            };
                                            listeners.insert(radar_listen_address.brand, status);
                                        } else {
                                            log::trace!(
                                                "Ignoring IPv6 address {:?}",
                                                radar_listen_address.address
                                            );
                                        }
                                    }
                                    active = true;
                                }

                                if_api.insert(
                                    InterfaceId::new(&itf.name, Some(nic_ip)),
                                    RadarInterfaceApi::new(
                                        InterfaceStatus::Ok,
                                        Some(nic_ip),
                                        Some(nic_netmask),
                                        Some(listeners),
                                    ),
                                );
                            }
                        }
                        if self.args.interface.is_some()
                            && interface_state.active_nic_addresses.is_empty()
                        {
                            return Err(RadarError::InterfaceNoV4(
                                self.args.interface.clone().unwrap(),
                            ));
                        }
                    }
                    if !active && only_interface.is_none() {
                        if interface_state
                            .inactive_nic_names
                            .insert(itf.name.to_owned())
                        {
                            if interface_state.first_loop {
                                log::trace!(
                                    "Interface '{}' does not have an IPv4 address",
                                    itf.name
                                );
                            } else {
                                log::warn!(
                                    "Interface '{}' became inactive or lost its IPv4 address",
                                    itf.name
                                );
                                interface_state.lost_nic_names.insert(itf.name.to_owned());
                            }
                        }
                        if_api.insert(
                            InterfaceId::new(&itf.name, None),
                            RadarInterfaceApi::new(
                                InterfaceStatus::NoIPv4Address,
                                None,
                                None,
                                None,
                            ),
                        );
                    }
                }
                interface_state.first_loop = false;

                if self.args.interface.is_some() && interface_state.active_nic_addresses.is_empty()
                {
                    return Err(RadarError::InterfaceNotFound(
                        self.args.interface.clone().unwrap(),
                    ));
                }

                log::trace!("lost_nic_names = {:?}", interface_state.lost_nic_names);
                log::trace!(
                    "active_nic_addresses = {:?}",
                    interface_state.active_nic_addresses
                );
                Ok(sockets)
            }
            Err(_) => Err(RadarError::EnumerationFailed),
        }
    }

    /// Create replay-backed sockets for all listen addresses using a
    /// fake interface. This bypasses real NIC enumeration entirely —
    /// in pcap replay mode, packets come from the dispatcher, not the
    /// network, so no real interface is needed.
    fn create_replay_sockets(
        &self,
        listen_addresses: &Vec<LocatorAddress>,
        interface_state: &mut InterfaceState,
    ) -> Result<Vec<LocatorSocket>, RadarError> {
        let fake_nic = Ipv4Addr::new(10, 0, 0, 1);
        let mut sockets = Vec::new();

        for addr in listen_addresses {
            if let SocketAddr::V4(listen_addr) = addr.address {
                match crate::network::create_udp_listen(
                    &listen_addr,
                    &fake_nic,
                    crate::network::SocketType::Any,
                ) {
                    Ok(socket) => {
                        sockets.push(LocatorSocket {
                            sock: socket,
                            nic_addr: fake_nic,
                            state: addr.locator.clone(),
                        });
                        log::debug!("Replay: listening for {}", listen_addr);
                    }
                    Err(e) => {
                        log::warn!("Replay: failed to create socket for {}: {}", listen_addr, e);
                    }
                }
            }
        }

        debug_assert!(
            !sockets.is_empty(),
            "Replay: no sockets created — listen_addresses may be empty"
        );

        interface_state.first_loop = false;
        interface_state.interface_api.interfaces.insert(
            InterfaceId::new("replay", Some(fake_nic)),
            RadarInterfaceApi::new(
                InterfaceStatus::Ok,
                Some(fake_nic),
                Some(Ipv4Addr::new(255, 0, 0, 0)),
                None,
            ),
        );

        Ok(sockets)
    }
}

fn spawn_interface_request_handler(
    set: &mut JoinSet<std::result::Result<ResultType, RadarError>>,
    tx_interface_request: &broadcast::Sender<Option<mpsc::Sender<InterfaceApi>>>,
) {
    let mut rx_interface_request = tx_interface_request.subscribe();
    set.spawn(async move {
        match rx_interface_request.recv().await {
            Ok(Some(reply_channel)) => Ok(ResultType::InterfaceRequest(reply_channel)),
            _ => Err(RadarError::Shutdown),
        }
    });
}

/// Wait for a radar to ask the locator to look again.
fn spawn_wake(
    set: &mut JoinSet<std::result::Result<ResultType, RadarError>>,
    radars: &SharedRadars,
) {
    let radars = radars.clone();
    set.spawn(async move {
        radars.locator_woken().await;
        Ok(ResultType::Woken)
    });
}

/// Whether a beacon came from the radar this mayara is emulating itself.
///
/// `--emulate` announces a radar that looks exactly like a real one, on
/// multicast groups this mayara is also listening to, so without this it
/// would discover its own emulation.
fn is_own_emulated_radar(addr: &SocketAddrV4) -> bool {
    crate::output::is_emulated_source(addr.ip())
}

fn spawn_receive(set: &mut JoinSet<Result<ResultType, RadarError>>, mut socket: LocatorSocket) {
    set.spawn(async move {
        let mut buf: Vec<u8> = Vec::with_capacity(LOCATOR_PACKET_BUFFER_LEN);
        loop {
            buf.clear();
            let res = socket.sock.recv_buf_from(&mut buf).await;

            match res {
                Ok((_, addr)) => match addr {
                    SocketAddr::V4(addr) => return Ok(ResultType::Locator(socket, addr, buf)),
                    // Radars are IPv4 only; ignore unrelated IPv6 traffic on the
                    // port and keep receiving instead of dropping the socket.
                    SocketAddr::V6(addr) => {
                        log::debug!("{}: ignoring IPv6 packet from {}", socket.nic_addr, addr);
                    }
                },
                // Windows-specific recoverable UDP recv errors; the socket is
                // still usable, so keep receiving instead of dropping it:
                // - ConnectionReset (WSAECONNRESET): an earlier send from this
                //   socket triggered an ICMP port unreachable.
                // - WSAEMSGSIZE: a datagram larger than the buffer, e.g.
                //   unrelated traffic sharing the port; Unix truncates
                //   silently, Windows fails the recv.
                Err(e)
                    if e.kind() == io::ErrorKind::ConnectionReset
                        || e.raw_os_error() == Some(WSAEMSGSIZE) =>
                {
                    log::debug!(
                        "{}: ignoring recoverable UDP recv error: {}",
                        socket.nic_addr,
                        e
                    );
                }
                Err(e) => return Err(RadarError::Io(e)),
            }
        }
    });
}

/// What an address-change notification means for the locator loop.
///
/// The channel carries a single slot, so a burst of changes -- a VPN bringing
/// up two tunnels in the same instant, a link bouncing -- overruns it and
/// `recv()` reports `Lagged`. That is still news of an address change, so it
/// asks for a rescan. Only a closed channel, meaning the sender and with it
/// the program is going away, is a shutdown: answering `Lagged` with one left
/// the locator gone for good, with the web server still up and its health
/// check green, and no radar found again until someone restarted the process.
fn address_change_outcome(result: Result<(), broadcast::error::RecvError>) -> RadarError {
    match result {
        Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => RadarError::IPAddressChanged,
        Err(broadcast::error::RecvError::Closed) => RadarError::Shutdown,
    }
}

async fn send_beacon_requests(
    beacon_messages: &[&BeaconRequests],
    interface_addresses: &Vec<Ipv4Addr>,
) -> io::Result<()> {
    for x in beacon_messages {
        for beacon_request in &x.packets {
            if let Err(e) = send_beacon_request(
                interface_addresses,
                &x.address,
                beacon_request,
                x.multicast_ttl,
            )
            .await
            {
                log::warn!("Failed to send beacon request to {}: {}", x.address, e);
            }
            sleep(BEACON_PACKET_SPACING).await;
        }
    }

    Ok(())
}

async fn send_beacon_request(
    interface_addresses: &Vec<Ipv4Addr>,
    addr: &SocketAddr,
    msg: &[u8],
    multicast_ttl: Option<u32>,
) -> io::Result<()> {
    if let SocketAddr::V4(addr) = addr {
        if addr.ip().is_multicast() {
            // Broadcast on all interfaces

            log::debug!("Sending beacon request to {} via all interfaces", addr);

            for nic_addr in interface_addresses {
                match network::create_connected_send(addr, nic_addr) {
                    Ok(sock) => {
                        sock.set_broadcast(true)?;
                        if let Some(ttl) = multicast_ttl {
                            sock.set_multicast_ttl_v4(ttl)?;
                        }
                        match sock.send(msg).await {
                            Ok(_) => {
                                log::debug!(
                                    "{} via {}: beacon request sent {:02X?}",
                                    addr,
                                    nic_addr,
                                    msg
                                );
                            }
                            Err(e) => {
                                log::warn!(
                                    "{} via {}: Failed to send beacon request: {}",
                                    addr,
                                    nic_addr,
                                    e
                                );
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "{} via {}: Failed to create send socket: {}",
                            addr,
                            nic_addr,
                            e
                        );
                    }
                }
            }
        } else if addr.ip().is_broadcast() {
            for (nic_addr, sent) in broadcast_from_each(interface_addresses, addr, msg) {
                match sent {
                    Ok(_) => {
                        log::debug!(
                            "{} via {}: beacon request sent {:02X?}",
                            addr,
                            nic_addr,
                            msg
                        )
                    }
                    Err(e) => log::warn!(
                        "{} via {}: Failed to send beacon request: {}",
                        addr,
                        nic_addr,
                        e
                    ),
                }
            }
        } else {
            let sock =
                std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))?;
            sock.set_broadcast(true)?;
            sock.send_to(msg, addr)?;
            log::debug!("{}: beacon request sent {:02X?}", addr, msg);
        }
    }
    Ok(())
}

/// Send `msg` to the limited broadcast `addr` from each card's address, with
/// the outcome for each. From an unbound socket it would leave only through
/// the default route's card; bound to a card's address, it leaves through
/// that card. One card failing must not keep it from the others.
fn broadcast_from_each(
    interface_addresses: &[Ipv4Addr],
    addr: &SocketAddrV4,
    msg: &[u8],
) -> Vec<(Ipv4Addr, io::Result<usize>)> {
    interface_addresses
        .iter()
        .map(|nic_addr| {
            let sent = std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(*nic_addr), 0))
                .and_then(|sock| {
                    sock.set_broadcast(true)?;
                    sock.send_to(msg, addr)
                });
            (*nic_addr, sent)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Navico radar answers only when it hears the request, and a switch
    /// with IGMP snooping may not pass it the multicast one (#975).
    #[cfg(feature = "navico")]
    #[test]
    fn navico_radars_are_called_by_broadcast_too() {
        use clap::Parser;
        let args = Cli::parse_from(["mayara-server", "--brand", "navico"]);
        let mut addresses = Vec::new();
        create_brand_listeners(&mut addresses, &mut HashSet::new(), &args);

        let sent_to: Vec<String> = beacon_requests(&addresses)
            .iter()
            .map(|r| r.address.to_string())
            .collect();
        assert_eq!(
            sent_to,
            [
                "236.6.7.5:6878",
                "255.255.255.255:6878",
                "236.6.7.4:6768",
                "255.255.255.255:6768"
            ]
        );
    }

    /// While a radar named with `--emulate-radar` is awaited, the brand of a
    /// radar already found is asked no more, so a Raymarine radar switched
    /// off is not woken again, but a Navico radar still hears its request.
    #[test]
    fn a_brand_that_has_a_radar_is_asked_no_more() {
        let request = |brand| BeaconRequests {
            brand,
            address: "236.6.7.5:6878".parse().unwrap(),
            packets: Vec::new(),
            multicast_ttl: None,
        };
        let requests = [request(Brand::Raymarine), request(Brand::Navico)];
        let asked = |every_radar, found: &[Brand]| -> Vec<Brand> {
            requests_due(&requests, every_radar, &found.iter().copied().collect())
                .iter()
                .map(|r| r.brand)
                .collect()
        };

        assert_eq!(asked(false, &[]), [Brand::Raymarine, Brand::Navico]);
        assert_eq!(asked(false, &[Brand::Raymarine]), [Brand::Navico]);
        assert_eq!(
            asked(true, &[Brand::Raymarine]),
            [Brand::Raymarine, Brand::Navico]
        );
    }

    /// Other brands keep to the addresses they had: a broadcast wakes or
    /// queries every device on the network, so a brand has to ask for it.
    #[cfg(feature = "raymarine")]
    #[test]
    fn a_brand_is_not_broadcast_to_unless_it_asks() {
        use clap::Parser;
        let args = Cli::parse_from(["mayara-server", "--brand", "raymarine"]);
        let mut addresses = Vec::new();
        create_brand_listeners(&mut addresses, &mut HashSet::new(), &args);

        let requests = beacon_requests(&addresses);
        assert!(!requests.is_empty());
        assert!(requests.iter().all(|r| r.address.ip().is_multicast()));
    }

    /// A limited broadcast is tried from every card, and a card that cannot
    /// send it, here an address no card has, does not stop the next.
    #[test]
    fn a_broadcast_beacon_is_tried_from_every_card() {
        const NO_CARD: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
        let broadcast = SocketAddrV4::new(Ipv4Addr::BROADCAST, 10001);

        let outcomes = broadcast_from_each(&[NO_CARD, Ipv4Addr::LOCALHOST], &broadcast, &[0]);

        let tried: Vec<Ipv4Addr> = outcomes.iter().map(|(nic, _)| *nic).collect();
        assert_eq!(tried, vec![NO_CARD, Ipv4Addr::LOCALHOST]);
        assert!(outcomes[0].1.is_err(), "no card has {NO_CARD}");
    }

    #[test]
    fn an_address_change_asks_for_a_rescan() {
        assert!(matches!(
            address_change_outcome(Ok(())),
            RadarError::IPAddressChanged
        ));
    }

    /// Two interfaces coming up at once overrun the single-slot channel; the
    /// locator must rescan, not stop.
    #[tokio::test]
    async fn a_burst_of_changes_still_asks_for_a_rescan() {
        let (tx, mut rx) = broadcast::channel::<()>(1);
        tx.send(()).unwrap();
        tx.send(()).unwrap();

        let outcome = address_change_outcome(rx.recv().await);
        assert!(
            matches!(outcome, RadarError::IPAddressChanged),
            "a lagged receiver means rescan, got {outcome}"
        );
    }

    /// Only the sender going away is a shutdown.
    #[tokio::test]
    async fn a_closed_channel_is_a_shutdown() {
        let (tx, mut rx) = broadcast::channel::<()>(1);
        drop(tx);

        let outcome = address_change_outcome(rx.recv().await);
        assert!(matches!(outcome, RadarError::Shutdown), "got {outcome}");
    }
}
