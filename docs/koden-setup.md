# Koden Radar Setup

MDS-R series radars connected through a RADARpc Ethernet control box (MDS-5R, MDS-6R, MDS-11R).

## Supported models

The model is read from the radar. All models share one protocol; only the MDS-51R has been tested.

| Model code | Model | Power | Antenna | Control box | Tested |
|---|---|---|---|---|---|
| 0 | MDS-50R | 2 kW | Dome | MDS-5R | — |
| 1 | MDS-51R | 4 kW | Dome | MDS-5R | Yes |
| 2 | MDS-52R | 4 kW | Open array | MDS-5R | — |
| 3 | MDS-61R | 6 kW | Open array | MDS-6R | — |
| 4 | MDS-62R | 12 kW | Open array | MDS-6R | — |
| 5 | MDS-63R | 25 kW | Open array | MDS-6R | — |
| 6 | MDS-1R / 8R | 2 kW | Dome | — | — |
| 10 | MDS-10R | 4 kW | Open array | — | — |
| 14 | MDS-9R | 4 kW | Dome | — | — |
| 15 | MDS-5R | — | Interface only | MDS-5R | — |

Which model code the newer MDS-11R control box reports is unknown. If you have a model other than the MDS-51R, please get in touch.

## Network Requirements

Koden radars use UDP broadcast on port 10001, so the Mayara machine must be on the same subnet as the radar — typically `192.168.0.x`. Wired Ethernet only.

## Full guide

The complete setup guide is served by Mayara itself, so it is available on the boat with no internet connection:

```
http://<mayara-host>:6502/gui/help/koden.html
```

It is also reachable from the "Network Configuration Help" panel on Mayara's radar list page. The source file is [`web/gui/help/koden.html`](../web/gui/help/koden.html) — edit that, not this file.

It covers the network setup, the model-code table, the supported controls, and troubleshooting.

## See also

- [Radar networking](../web/gui/help/networking.html) — why the radar itself must be wired
- [Capturing Radar Traffic](./capturing-traffic.md) — packet captures for bug reports
