# Navico Radar Setup

Simrad, Lowrance, B&G and Northstar radars: the RDR1021MD 2 kW pulse radar, BR24, Broadband 3G and 4G, and all HALO models.

## Network Requirements

The radar and the Mayara machine must be on the same wired Ethernet network. There is no subnet requirement and no DHCP server is needed — the radar announces itself by multicast, which any unmanaged switch passes.

On a managed switch with IGMP snooping, turn snooping off. Otherwise the switch forgets after a few minutes that the radar listens to a multicast group. An IGMP querier on the network prevents that only if it sends its queries from a real address: a 4G does not answer queries from `0.0.0.0`, which some routers send. Mayara also calls radars by broadcast, so it still finds them, but a chartplotter may not.

## Full guide

The complete setup guide is served by Mayara itself, so it is available on the boat with no internet connection:

```
http://<mayara-host>:6502/gui/help/navico.html
```

It is also reachable from the "Network Configuration Help" panel on Mayara's radar list page. The source file is [`web/gui/help/navico.html`](../web/gui/help/navico.html) — edit that, not this file.

It covers the multicast groups and ports, supported models, heading data for HALO Doppler, dual range, and troubleshooting.

## See also

- [Radar networking](../web/gui/help/networking.html) — why the radar itself must be wired
- [Capturing Radar Traffic](./capturing-traffic.md) — packet captures for bug reports
