# Mayara for end users

Mayara gives you a radar display in any web browser. It works with most marine yacht radars from Navico, Raymarine, Furuno, and Garmin — see [README.md](README.md) for the full list of supported models.

## What you get

- A classic PPI (Plan Position Indicator) radar display in your browser
- Full radar control: power on/off, range, gain, sea clutter, rain clutter, interference rejection, and more
- ARPA target tracking with automatic CPA/TCPA calculation
- AIS overlay when connected to an AIS receiver (needs a heading source — see Troubleshooting)
- Dual-range display on radars that support it
- Doppler/MotionScope on supported radars

No MFD (multi-function display) is required — Mayara talks directly to the radar over your boat's Ethernet network. It also works alongside your existing MFD without interfering.

## Requirements

- A computer running Windows (x86_64), macOS, or Linux (x86_64 or ARM64)
- A wired Ethernet connection to the radar
- A web browser on any device that can reach the computer running Mayara

Mayara is lightweight: 32 MB of RAM and minimal disk space is enough. It runs well on a Raspberry Pi or similar small computer.

A common setup is to run Mayara on a small wired device (like a Raspberry Pi) connected to the radar's Ethernet network, and then access the radar display from a phone, tablet, or laptop over WiFi. Radar data uses multicast which does not work well over WiFi directly, but Mayara bridges this gap by serving the processed data over standard HTTP/WebSocket which works fine over any network.

## Download

Pre-built binaries are available on the [GitHub releases page](https://github.com/MarineYachtRadar/mayara-server/releases).

Choose the right file for your platform:

| Platform                      | File                                                     |
| ----------------------------- | -------------------------------------------------------- |
| Linux x86_64                  | `mayara-server-vX.X.X-x86_64-unknown-linux-musl.tar.gz`  |
| Linux ARM64 (Raspberry Pi)    | `mayara-server-vX.X.X-aarch64-unknown-linux-musl.tar.gz` |
| macOS (Apple Silicon & Intel) | `mayara-server-vX.X.X-universal-apple-darwin.tar.gz`     |
| Windows                       | `mayara-server-vX.X.X-x86_64-pc-windows.zip`             |

## Installation

### Linux / macOS

Download and extract the archive:

```sh
tar xzf mayara-server-vX.X.X-*.tar.gz
```

Optionally, move the binary to a directory in your PATH:

```sh
sudo mv mayara-server /usr/local/bin/
```

### Windows

Extract the zip file to a folder of your choice. No installer is needed.

## Running Mayara

### Quick start

Connect your computer to the same Ethernet network as your radar, then start Mayara:

```sh
mayara-server
```

Mayara will automatically detect any radar on the network. Open a web browser and go to:

```
http://localhost:6502
```

You should see a list of detected radars. If you are accessing from another device on the same network, replace `localhost` with the IP address of the computer running Mayara.

Click on a radar to open the PPI (radar display). If the radar is in standby, click the power button in the top left to start transmitting. Use the hamburger menu (top right) to adjust gain, sea clutter, range, and other settings.

### Try it without a radar

If you don't have a radar connected, you can try the built-in emulator:

```sh
mayara-server --emulator
```

This simulates a radar with moving targets so you can explore the interface.
When mayara also gets the boat's position from Signal K or NMEA 0183, the
emulated radar sits where that source puts the boat; otherwise it sails a boat
of its own.

### Common options

| Option       | Description                                     |
| ------------ | ----------------------------------------------- |
| `--emulator` | Run with a simulated radar (no hardware needed) |
| `-p 8080`    | Use a different port (default: 6502)            |
| `-b navico`  | Only look for a specific brand                  |
| `-v`         | Verbose logging (repeat for more detail: `-vv`) |

For the full list of options, run `mayara-server --help` or see [USAGE.md](USAGE.md).

### Anonymous usage stats

The first time you open Mayara's own page it asks one question:

> **Inform developers of successful deploy?**

Say yes and Mayara tells its developers, at most twice, that your radar works:
once when it first delivers a picture, and once when it first accepts a setting
you change. That is how we learn which radar models people actually get
working, and on which computers -- there is no other way for us to find out
that, say, a Garmin xHD on a Raspberry Pi stopped working in the latest
release.

A report holds the Mayara version, your operating system, how Mayara was
installed (as a container, a Signal K plugin, an OpenCPN plugin, or on its
own), whether it is a build we published or one somebody compiled themselves,
the brand and model of your radar, the hours it has transmitted over its life
if it counts those, and a random number that identifies
this installation so repeat runs are not counted as new users. It never holds your position, your vessel,
your radar's serial number or any network address.

You are asked **once**; the answer is kept in your settings. Say no and nothing
is ever sent. If Mayara cannot store its settings (see the warning above), it
does not ask and does not report -- it could not remember your answer, so it
does not pretend to.

If you use Mayara through Signal K and never open Mayara's own page, you are
never asked and nothing is sent. Whoever packages Mayara can answer for their
users by setting `MAYARA_TELEMETRY=true` or `MAYARA_TELEMETRY=false`; with
either set, the question is not asked. `--no-telemetry` on the command line
also keeps Mayara quiet.

### Docker

For more technically oriented users, Mayara is also available as a Docker image:

```sh
docker run -p 6502:6502 ghcr.io/marineyachtradar/mayara-server:latest mayara-server --emulator
```

For real radar use, you need `--net=host` so Mayara can see the multicast traffic from the radar. See [docs/docker.md](docs/docker.md) for details.

## Troubleshooting

**No radar detected:**
- Make sure the computer is connected via wired Ethernet to the same network as the radar.
- Click the _Network_ button on the main page to check whether your Ethernet card has an IPv4 address in the right range for your radar.
- Check that the radar is powered on.
- Try specifying the network interface: `mayara-server -i eth0`
- WiFi connections to the radar are generally not supported (except Furuno DRS4W and Raymarine Quantum). Mayara skips WiFi interfaces by default — use `--allow-wifi` if your radar connects via WiFi.

**Brand-specific network requirements:**
- **Garmin and Furuno** radars require the network card to have an IPv4 address in a specific range. The _Network_ page will show if this is missing.
- **Raymarine Quantum** radars require a DHCP server on the network. This can be a Raymarine chartplotter, a network router, or a DHCP service on the computer. A chartplotter is not needed.
- **Raymarine RD and HD radomes** give themselves a fixed `10.x.x.x` address, so the network card needs an address in that range as well.

**Browser can't connect:**
- Verify Mayara is running and note the port in the console output.
- If accessing from another device, use the computer's IP address instead of `localhost`.
- Check that no firewall is blocking port 6502.

**Radar sweep shows but no AIS or ARPA targets:**
- AIS and ARPA targets are placed relative to your own ship, so the display needs a **heading reference** to draw them. Mayara uses the radar's own heading if the radar reports it, or a heading from Signal K otherwise.
- Signal K can supply true heading (`navigation.headingTrue`) or magnetic heading (`navigation.headingMagnetic`). If only magnetic heading is published, Mayara converts it to true using the magnetic variation (`navigation.magneticVariation`) so targets are placed correctly — so a magnetic compass needs a variation source for the overlays to work.
- When no usable heading is available from any source, the **AIS** toggle is grayed out — that is the signal that a heading is missing, not that AIS is off.
- If you have a heading sensor, make sure it's feeding the radar or Signal K. The radar sweep itself does not need a heading, which is why it can show while targets stay hidden.

**Heading readout (true vs magnetic):**
- The position box shows the current heading as `HdgT` (true) or `HdgM` (magnetic). When both are available, click the heading line to switch which one is displayed; the choice is remembered in your browser. This only changes the readout — targets are always placed using true heading.

## Need help?

Join us on Discord: [discord.gg/kC6h6JVxxC](https://discord.gg/kC6h6JVxxC)
