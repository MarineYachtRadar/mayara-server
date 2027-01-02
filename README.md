# Mayara

**Ma**rine **Ya**cht **Ra**dar server — unlocking the capabilities of marine yacht radars through open protocols.

Mayara translates proprietary radar network protocols into a well-described, open API based on the [Signal K](https://signalk.org) marine data standard. Your software communicates with Mayara over HTTP and WebSocket to control radars and receive spoke data, without needing to understand the vendor-specific wire formats. Mayara works alongside the brand's own MFD — it does not replace it.

## Features

- Classic PPI radar display (built-in reference GUI)
- Radar control: power, range, gain, sea/rain clutter, filters, modes
- Spoke data streaming via WebSocket
- ARPA target tracking with CPA/TCPA
- AIS integration
- Dual-range support (where the radar supports it)
- Doppler (Navico HALO, Garmin Fantom, Raymarine Quantum 2, Furuno DRS NXT)

Mayara can serve multiple clients simultaneously — PPI displays, chart applications with radar overlay, or autonomous navigation systems that act on the radar image.

## Clients

Besides Mayara's own GUI, these applications use it for radar support:

- [**mayara_pi**](https://github.com/opencpn-radar-pi/mayara_pi) — OpenCPN plugin that draws the radar as a chart overlay and in a PPI window
- [**Freeboard-SK**](https://github.com/SignalK/freeboard-sk) — Signal K chart plotter with a radar overlay
- [**Binnacle**](https://github.com/NearlCrews/signalk-binnacle) — WebGL chart plotter for Signal K with a radar overlay and controls
- [**signalk-beluga-core**](https://github.com/matztam/signalk-beluga-core) — Signal K plugin that forwards Mayara's radar to the ORCA app
- [**qtVlm**](https://www.meltemus.com/index.php/en/qtvlm-en) — navigation and weather routing application with a radar overlay

## Radar support

Fully supported and tested with real hardware:

- [**Navico**](docs/navico-setup.md) — BR24, 3G, 4G, HALO 20, HALO 20+, HALO 24, HALO 2000–6000
- [**Raymarine**](docs/raymarine-setup.md) — Quantum and Quantum 2 (with or without a chartplotter), RD and HD radomes, analogue radomes shared by an E-Series Classic chartplotter
- [**Furuno**](docs/furuno-setup.md) — DRS-NXT series (DRS4D-NXT, DRS6A-NXT, DRS12A-NXT, DRS25A-NXT) including dual range, DRS4W WiFi ("1st Watch"), FAR-2xx7 series
- [**Garmin**](docs/garmin-setup.md) — Fantom 18x, including dual range and MotionScope (Doppler). We expect every other Fantom, such as the Fantom 24 and the Fantom Pro series, to work as well: Mayara reads from the radar itself what it can do, and offers the controls that go with it
- [**ONWA**](docs/onwa-setup.md) — KRA-1009, as used with K-ASTRAL chartplotters
- [**Koden**](docs/koden-setup.md) — RADARpc MDS-51R

Implemented but awaiting real-hardware validation:

- [**Garmin**](docs/garmin-setup.md) — HD, xHD, xHD2, xHD3
- [**Furuno**](docs/furuno-setup.md) — DRS2D, DRS4DL, DRS6A X-Class, FAR-15x3, FAR-3000
- [**Koden**](docs/koden-setup.md) — RADARpc series: MDS-50R, MDS-52R, MDS-61R, MDS-62R, MDS-63R, MDS-1R/8R, MDS-9R, MDS-10R, through an MDS-5R, MDS-6R or MDS-11R control box
- [**Raymarine**](docs/raymarine-setup.md) — Open Array HD/SHD, Magnum; dual range on the HD radomes and the open arrays; Cyclone, Cyclone Pro and Cyclone Ultra, of which Mayara has never seen a radar or a capture: all it does with one, its finer picture and dual range included, is built from the software of a Raymarine chartplotter

If your radar is not on the fully supported list, contact us to help with testing!

Mayara can also work the other way around: with `--emulate garmin`,
`navico`, `raymarine` or `furuno` it
[poses as a radar of that brand](docs/emulate.md), so a Garmin, Simrad, B&G,
Lowrance, Raymarine or Furuno chartplotter, or TimeZero, can display the
picture of a radar of any other supported brand.

## End users

Mayara runs on Windows, macOS, and Linux (including Raspberry Pi). Download a pre-built binary, start it, and open a web browser — no programming required.

See [ENDUSER.md](ENDUSER.md) for download links, installation, and how to get started.

## Developers

See [DEVELOPER.md](DEVELOPER.md) for build instructions, command line usage, and the client API.

## Help us

We're on Discord: [join the channel](https://discord.gg/kC6h6JVxxC)
