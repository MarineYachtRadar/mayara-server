# Showing a Radar on Another Brand's Chartplotter

A chartplotter only draws radar from a radar of its own brand. Mayara can close
that gap: started with `--emulate <brand>` it poses as a radar of that brand on
the plotter's network and feeds it the picture of the radar it found — a Furuno
DRS, a Navico HALO, a Raymarine Quantum, a Koden, or the built-in emulator. The
plotter discovers it by itself.

The controls work in both directions. Range, gain, sea clutter, rain clutter,
and the transmit button on the plotter change the setting on the real radar,
and a change made from Mayara's own GUI or another display shows up on the
plotter.

| Plotter brand         | Setting               | Mayara poses as | Tried on                        |
| --------------------- | --------------------- | --------------- | ------------------------------- |
| Garmin                | `--emulate garmin`    | GMR 18 xHD      | GPSMAP 723xsv                   |
| Simrad, B&G, Lowrance | `--emulate navico`    | HALO            | B&G Vulcan 12                   |
| Raymarine             | `--emulate raymarine` | Quantum Q24C, Q24D | Axiom+ 7 RV, LightHouse 4.11.16 |
| Furuno, TimeZero      | `--emulate furuno`    | DRS4DL+, DRS4D-NXT | TimeZero Professional, TZMAP9   |

Radars that were shown on a real plotter this way, and what was checked:

| Radar             | Garmin GPSMAP 723xsv | B&G Vulcan 12                               | Raymarine Axiom+ 7 RV                       | TimeZero Professional                       |
| ----------------- | -------------------- | ------------------------------------------- | ------------------------------------------- | ------------------------------------------- |
| Mayara's emulator | picture, controls, moving targets with MotionScope | picture, controls                           | picture, Doppler on and off with moving targets in the plotter's colours | not tried                                   |
| Garmin Fantom 18x | its own plotter      | picture, controls, distance of fixed echoes | picture, controls, distance of fixed echoes | not tried                                   |
| Furuno DRS2D-NXT  | picture, transmit, range and MotionScope on/off from the plotter, both ranges, distance of fixed echoes | picture, transmit, range and moving targets from the plotter, both ranges, distance of fixed echoes | picture, transmit from the plotter, distance of a fixed echo | its own display                             |
| Navico 4G         | picture, controls, distance of fixed echoes, both ranges | its own plotter                             | not tried                                   | picture, controls, distance of fixed echoes |
| Raymarine Quantum Q24D | picture, distance of a fixed echo | not tried | its own plotter | picture, distance of fixed echoes |
| ONWA KRA1009 | warm-up countdown | picture, controls, warm-up countdown | picture, controls | not tried |
| Koden MDS-51R | not tried | picture, controls | picture, controls | not tried |

Any other combination is expected to work and has not been tried.

A Furuno TZMAP9 showed the Navico 4G as a DRS4D-NXT: its picture and
controls, both ranges side by side and each set to its own distance,
transmit and standby of both from the display. It showed Mayara's emulator as a DRS4D-NXT with moving targets
marked. The display's own Target Analyzer switch was not tried, and the
distance of echoes was not measured there.

On a Garmin or Navico plotter a radar that is warming up is shown as warming
up, with the time it still needs when the radar reports that: Garmin, Koden,
Navico, ONWA radars and Raymarine magnetron radars do. An ONWA KRA1009 counted down on a
GPSMAP 723xsv and a B&G Vulcan 12. A Raymarine plotter shows such a radar as
in standby until it is ready: the Quantum that Mayara poses as has no warm-up.
A Furuno display is told that the radar warms up, without the time; that has
not been tried.

## Which radar is shown

A plotter gets one emulated radar. When Mayara finds a single radar, that is
the one. When it finds several it shows none and says so in the log, with the
id of each:

```text
--emulate: found several radars (nav1034A, nav1034B), showing none of them; say which with --emulate-radar <id>
```

Start it again with the one you want: `--emulate garmin --emulate-radar nav1034A`.
The other radars stay available through Mayara's own GUI and the Signal K API
as usual.

A dual range radar is two radars to Mayara, `fur1234A` and `fur1234B`. A
Garmin or Navico plotter is shown both, as the two ranges of one radar, so
there it counts as one radar: alone it needs no naming, and next to another
radar any of `fur1234A`, `fur1234B` and `fur1234` names it. The same goes for
a Furuno display. A Raymarine plotter is shown one range, which has to be
named.

Without `--multiple-radar` Mayara stops looking once it has found a radar, so
it does not see a second antenna and shows the first; the two ranges of a dual
range radar are found together. Naming a radar
keeps Mayara listening until that one is found. It goes on asking for radars
of the brands it has none of yet; if the named radar is of the same brand as
one already found and does not turn up, add `--multiple-radar`.

A radar of the plotter's own brand is never emulated: the plotter shows it as
it is.

The picture is sent only while a plotter is on the network. With no plotter
switched on, nobody is watching the radar through the emulation, and Mayara's
auto standby treats it that way.

# Garmin

## What you need

- An address on the Garmin Marine Network, `172.16.x.x` with netmask
  `255.240.0.0`, on the interface the plotter is reachable through. If the
  radar is on a different subnet — a Furuno on `172.31.x.x`, say — give the
  same interface both addresses:

  ```text
  enp0s13f0u2
    172.31.254.217/16   Furuno radar
    172.16.254.217/12   Garmin Marine Network
  ```

  Mayara picks the `172.16.x.x` address on the radar's own interface, or
  failing that on any other. Addresses in `172.17`–`172.31` are never used:
  that is where a Furuno radar and Docker bridges live, not Garmin equipment.

- Mayara and the plotter on the same network segment. Multicast is sent with a
  TTL of 1, so nothing crosses a router.

The log says which radar is shown and from where:

```text
fur1234: shown to Garmin chartplotters as a GMR xHD on 172.16.254.217
```

- A Mayara built with Garmin support, which the released binaries are.

- A network with only your own equipment on it. Like a real radar, the
  emulated one does what any device on its network tells it.

## With a real Garmin radar on the network

Do not use `--emulate garmin` on a boat that also has a real Garmin radar on
the same network: the emulated one uses the addresses and ports the real one
does. The plotter then reports "Radar Service Lost" over and over and shows
neither.

## What the plotter shows

The emulated radar reports itself as a GMR xHD, so the plotter offers the
controls an xHD has:

| Control       | Effect on the source radar                                     |
| ------------- | -------------------------------------------------------------- |
| Transmit      | Standby / Transmit                                              |
| Range         | Range, snapped by the radar to the nearest range it supports    |
| Gain          | Gain, manual or automatic                                       |
| Sea clutter   | Sea clutter: off, manual, or automatic                          |
| Rain clutter  | Rain clutter: off, or a level. Switching it on uses the level the radar had, or 50% |
| MotionScope   | Doppler on or off, for a radar that has it                      |
| Dual Range    | Shows the second range of a radar that has two                  |

Those are all the plotter offers. The emulated radar reports only the
features Mayara can actually pass on, so a control that would do nothing —
timed transmit, no-transmit zones, antenna rotation speed, a second range on a
radar with one — is absent rather than dead. Use Mayara's GUI or the Signal K API for those.

A GPSMAP asks the radar for twice the range it shows, to fill the corners of
its screen: 3/4 NM on the plotter sets the radar to 1.5 NM. A radar whose
spokes have a fixed number of samples shows less detail for it.

Ranges come from the xHD's own table (1/8 NM to 48 NM). The plotter can only
choose from that list; the radar then picks whatever it supports that is
closest. A radar that can range in nautical miles and in kilometres (Furuno)
takes whichever is closer, and switches its range units to match. On a radar
whose ranges do not line up with the plotter's, the range ring the plotter
draws can be a few percent off. The echoes stay in
the right place regardless — the picture is scaled by the distance the radar
says its samples cover, not by the range the plotter displays. Switching the
radar to nautical ranges in Mayara makes the two agree.

The plotter draws the radar's own spokes: as many a turn as the radar sends,
each as long as the radar makes it, up to the 1024 samples a GPSMAP draws. It
fills in between the spokes of a radar that sends few of them, so a Quantum's
250 spokes a turn give a full picture, only a coarser one.

A radar that marks moving targets — Navico VelocityTrack, Furuno Target
Analyzer, Raymarine Doppler — is shown with MotionScope, although a real xHD
has none: the plotter goes by what the radar says it can do. With MotionScope
on, the plotter draws approaching and receding targets in its own colours.
The plotter keeps the 16 strongest of its 256 sample values for those
colours, so such a radar's echo strength has 240 levels.
Furuno's rain classification has no place there and is drawn as a moderate
echo.

## What works with which radar

What each radar gives a Garmin plotter. The table follows from what Mayara
can do with each radar. Which radars were tried on a real plotter is in the
table at the top of this page.

Every radar: **Transmit** and **Standby** work, the plotter chooses ranges
from 1/8 NM to 48 NM.

| Radar | Range | Gain | Sea clutter | Rain clutter | Picture |
| ----- | ----- | ---- | ----------- | ------------ | ------- |
| Navico BR24, 3G, 4G | up to the radar's longest | manual, auto | off, manual, auto | off, level | 16 levels of echo strength |
| Navico HALO | up to the radar's longest | manual, auto | off, manual, auto | off, level | 16 levels; moving targets with MotionScope (a HALO 20 has none) |
| Furuno DRS-NXT | to 48 NM | manual, auto | off, manual, auto | off, level | full; moving targets with MotionScope, rain as moderate echoes |
| Furuno DRS, DRS X-Class, DRS4DL | to 36 NM | manual, auto | off, manual, auto | off, level | full |
| Furuno DRS4W | to 24 NM | manual, auto | off, manual, auto | off, level | full |
| Furuno FAR-15x3, FAR-3000 | to 48 NM | manual only | off, manual, auto | off, level | full |
| Furuno FAR-21x7, FAR-14x7, FAR-14x6 | to 48 NM | manual only | off, manual | off, level | full |
| Raymarine Quantum, Cyclone | to 48 NM | manual, auto | off, manual, auto | off, level; the level is kept while off | coarse: 250 spokes a turn; moving targets (Q24D, Cyclone) with MotionScope |
| Raymarine RD, HD, Magnum, open array | to 48 NM | manual, auto | off, manual, auto | off, level; the level is kept while off | full; 16 levels from an analogue radome |
| Koden | to 48 NM; MDS-51R to 36 NM | manual, auto | off, manual, auto | off, level | 8 levels of echo strength |
| ONWA KRA-1009 | to 36 NM | manual only | off, manual, auto | off, level | full |
| Built-in emulator | to 48 NM | manual, auto | off, manual, auto | off, level | 16 levels; moving targets with MotionScope |
| Garmin | not emulated: the plotter shows a Garmin radar as it is | | | | |

Limits that apply to several radars:

- **Range.** A range below 1/8 NM or above 48 NM cannot be chosen on the
  plotter; a radar set to one from elsewhere is shown at 1/8 NM or 48 NM. A
  range longer than the radar has gives the radar's longest.
- **Two ranges.** Both ranges of a Navico 4G, a HALO other than the HALO 20
  or a Furuno DRS-NXT are shown: switch **Dual Range** on under Options,
  Radar Setup, and choose the range to work with **Range Channel**. Each
  range has its own range, gain, sea and rain clutter and MotionScope. The
  plotter has one Transmit: it starts the second range too while Dual Range
  is on, and switching Dual Range off puts the second range in standby.
  Standby from the plotter puts both ranges in standby.
- **MotionScope.** On and off switch the radar's own Doppler. A radar with
  several Doppler modes (a HALO's approaching only, a Furuno's rain mode) is
  switched to its first and keeps the mode it is in when already on; choose
  another in Mayara's GUI. The plotter's MotionScope sensitivity is not
  offered: no other radar has a setting that means the same. A Furuno
  switches its gain to automatic while Target Analyzer is on.
- **Sea clutter modes.** Harbor and offshore on a Navico 4G, the sea state
  and the automatic offset on a HALO, and the automatic modes of a Furuno or
  Koden stay as they are set on the radar. The plotter only switches between
  off, manual and automatic.
- **Rain clutter.** Where the table does not say the level is kept, off sets
  the level to 0 and on gives 50%. Automatic rain clutter (Furuno DRS, FAR-15x3 and
  FAR-3000, the emulator) cannot be chosen, and any rain clutter change from
  the plotter switches it to manual.
- **Automatic sea clutter on a radar without it.** The plotter still offers
  it. An ONWA refuses it; on a Furuno FAR-21x7, FAR-14x7 or FAR-14x6 what the
  radar does with it is not known.
- **Warm-up.** A radar that warms up is shown as warming up. The plotter counts the seconds down for a Koden, Navico, ONWA or Raymarine magnetron radar; for
  other radars it shows no time. An ONWA refuses Transmit until its 100 seconds
  are over.
- **Koden.** Levels run to 99, so 100% is shown as 99%.

## Troubleshooting

**The plotter says "Radar Service Lost" and shows "Not Available".**
A plotter that has shown a real Garmin radar since it was switched on holds
on to that radar, also after the radar is gone. Switch the plotter off and on
again with Mayara running.

**The plotter never lists the radar.**
Check the log for `shown to Garmin chartplotters as a GMR xHD on …`. If it says no
address on the Garmin Marine Network was found, the host has no `172.16.x.x`
address. Otherwise, confirm the announcement is going out on the right
interface:

```sh
sudo tcpdump -i <interface> udp port 50050
```

There should be a packet to `239.254.2.2` every second for the first half
minute, then every five seconds.

**The radar is listed but stays blank.**
The log says `a chartplotter is listening, sending it the picture` once the
plotter has asked the radar who it is; without that line the plotter's requests
to UDP port 50051 are not arriving. Beyond that, the source radar has to be
transmitting: press Transmit on the plotter, or
check the radar's power state in Mayara's GUI. If it is transmitting, watch the
sweep data with `tcpdump -i <interface> udp port 50102`.

**Range or gain buttons do nothing.**
Run `mayara-server -vv` and watch for `Garmin xHD command:` lines. They log the
command received, the control it was translated into, and any reason the radar
refused it.

## Under the hood

For the protocol details and how the translation works, see
[Emulating a Radar](internals/emulate.md).

# Simrad, B&G and Lowrance (Navico)

`--emulate navico` makes Mayara pose as a HALO. Which one depends on the
radar it shows:

| The radar has | Mayara poses as | Longest range on the plotter |
| ------------- | --------------- | ---------------------------- |
| no Doppler and one range | HALO 20 | 24 NM |
| Doppler or two ranges, and reaches 36 NM at most | HALO 20+ | 36 NM |
| Doppler or two ranges, and reaches 48 NM at most | HALO 24 | 48 NM |
| Doppler or two ranges, and reaches further | HALO 3000 | 96 NM |

A plotter offers its moving-target colours (VelocityTrack) and a second range
by the model of the radar, and the HALO 20 is the one HALO without either. A
radar with two ranges is therefore shown as a HALO 20+ or larger even without
Doppler.

## What you need

- Mayara and the plotter on the same network segment. A Navico radar and its
  plotter talk by multicast only, so the addresses need not be in the same
  range.
- The radar and the plotter on the same network port of the computer Mayara
  runs on. Mayara announces the emulated radar on the port the radar is on.
  With the built-in emulator there is no such port, so name the plotter's:
  `--interface eth1`. `--interface` also limits where Mayara looks for
  radars, so it cannot point at a plotter on another port than the radar's.

The log says which radar is shown and from where:

```text
fur1234: shown to Navico chartplotters as a HALO 24 on 169.254.1.2
```

A plotter that had another radar before keeps asking for that one and says
"No Radar". Choose the new one on the plotter: on the radar page, open the
menu, then **Sources**, and pick the radar named after the model, such as
`Halo24-001 A`. A radar with two ranges is listed twice, as `Halo24-001 A` and
`Halo24-001 B`: each is a range with its own picture and settings, as on a
real HALO.

Do not use `--emulate navico` on a network that also has a real Navico radar:
the emulated one uses the multicast addresses a real 4G or HALO does.

## What the plotter shows

| Control      | Effect on the source radar                                    |
| ------------ | ------------------------------------------------------------- |
| Transmit     | Standby / Transmit                                            |
| Range        | Range, snapped by the radar to the nearest range it supports  |
| Gain         | Gain, manual or automatic                                     |
| Sea clutter  | Sea clutter, manual or automatic (harbor and offshore alike)  |
| Rain clutter | Rain clutter level                                            |
| VelocityTrack | Doppler on or off; "Approaching only" marks approaching targets only, and those going away stay plain echoes |

The plotter's other HALO settings are accepted and do nothing: the mode, which
stays on Custom, the sea state, interference and noise rejection, target
boost, expansion and separation, fast scan, the VelocityTrack speed threshold,
Power Save, bearing alignment and the no-transmit sectors. Use Mayara's GUI or
the Signal K API for those.

A Navico spoke is always 1024 samples, so the radar's spokes are stretched or
shortened to that. They keep their own angles: the plotter fills the picture
whether the radar sends 250 spokes a turn or 8192. Samples have 16 levels of
echo strength. With VelocityTrack on, a HALO keeps two of the 16 for targets
coming closer and going away, so echo strength then has 14 levels, and the
plotter draws the moving targets of a Doppler radar in its own colours.

## What works with which radar

What each radar gives a Navico plotter. The table follows from what Mayara
can do with each radar. Which radars were tried on a real plotter is in the
table at the top of this page.

Every radar: **Transmit** and **Standby** work, the plotter chooses ranges
from 1/32 NM to the longest of the HALO posed as, 24 NM for a radar without
Doppler.

| Radar | Range | Gain | Sea clutter | Rain clutter | Picture |
| ----- | ----- | ---- | ----------- | ------------ | ------- |
| Furuno DRS-NXT | 1/16 NM to the radar's longest | manual, auto | manual, auto | level | full; moving targets in the plotter's colours, rain as moderate echoes |
| Furuno DRS, DRS X-Class, DRS4DL | 1/16 NM to 24 NM | manual, auto | manual, auto | level | full |
| Furuno DRS4W | 1/8 NM to 24 NM | manual, auto | manual, auto | level | full |
| Furuno FAR-15x3, FAR-3000 | 1/8 NM to 24 NM | manual only | manual, auto | level | full |
| Furuno FAR-21x7, FAR-14x7, FAR-14x6 | 1/8 NM to 24 NM | manual only | manual only | level | full |
| Raymarine Quantum, Cyclone | the radar's ranges, to 24 NM without Doppler | manual, auto | manual, auto | level; 0 switches it off | coarse: 250 spokes a turn; moving targets (Q24D, Cyclone) in the plotter's colours |
| Raymarine RD, HD, Magnum, open array | 1/8 NM to 24 NM | manual, auto | manual, auto | level; 0 switches it off | full |
| Garmin HD | 1/8 NM to 24 NM | manual, auto | manual, auto | level | every echo equally strong: the radar sends one bit a sample |
| Garmin xHD, Fantom | the radar's ranges, to 24 NM without Doppler | manual, auto | manual, auto | level | full; moving targets (Fantom) in the plotter's colours |
| Koden | 1/8 NM to 24 NM | manual, auto | manual, auto | level | 8 levels of echo strength |
| ONWA KRA-1009 | 1/8 NM to 24 NM | manual only | manual, auto | level | full |
| Built-in emulator | to 48 NM | manual, auto | manual, auto | level | full; moving targets in the plotter's colours |
| Navico | not emulated: the plotter shows a Navico radar as it is | | | | |

Limits that apply to several radars:

- **Range.** A range above the longest of the HALO posed as cannot be chosen
  on the plotter. A range shorter or longer than the radar has gives the
  radar's nearest.
- **Moving targets.** VelocityTrack switches the radar's own Doppler on and
  off: Target Analyzer on a Furuno, MotionScope on a Garmin. The radar decides
  what counts as moving; the plotter's speed threshold is not passed on. A
  Furuno switches its gain to automatic while Target Analyzer is on.
- **Two ranges.** Both ranges of a Furuno DRS-NXT or a dual range Garmin are
  shown, as ranges A and B of the HALO. Switching the second range on and off
  is the radar's own setting, in Mayara's GUI.
- **Sea clutter modes.** The plotter's automatic sea clutter is the radar's;
  the offset a HALO lets you give it is not passed on. The automatic modes of a Furuno or Koden stay as they are set
  on the radar.
- **Automatic gain or sea clutter on a radar without it.** The plotter still
  offers it. An ONWA refuses it; on a Furuno FAR what the radar does with it
  is not known.
- **Rain clutter.** Automatic rain clutter (Furuno DRS, FAR-15x3 and FAR-3000, the
  emulator) cannot be chosen, and any rain clutter change from the plotter
  switches it to manual.
- **Warm-up.** A radar that warms up is shown as warming up. The plotter counts the seconds down for a Garmin, Koden, ONWA or Raymarine magnetron radar; for
  other radars it shows no time. An ONWA refuses Transmit until its 100 seconds
  are over.
- **Koden.** Levels run to 99, so 100% is shown as 99%.

# Raymarine

`--emulate raymarine` makes Mayara pose as a Quantum on a cable. A plotter
offers Doppler by the model of the radar, so Mayara chooses between two:

| The radar has | Mayara poses as                  |
| ------------- | -------------------------------- |
| no Doppler    | Quantum Q24C                     |
| Doppler       | Quantum 2 Doppler, the Q24D      |

Either is shown with one range.

## What you need

- An address on the plotters' network, `198.18.0.0` with netmask
  `255.255.248.0`, on the interface the plotter is reachable through. An Axiom
  numbers itself from `198.18.0.32` up and hands out `198.18.4.0` and above;
  `198.18.0.2` to `198.18.0.19` is left for other equipment, so take one of
  those. A plotter sends its commands straight to the radar's address, so
  without such an address Mayara does not start the emulation, and says so.
  With `--interface`, the address has to be on that interface.

- Mayara and the plotter on the same wired network segment. Multicast is sent
  with a TTL of 1, so nothing crosses a router, and a second plotter that is
  linked to the first by Wi-Fi does not get the picture.

The log says which radar is shown and from where:

```text
fur1234: shown to Raymarine chartplotters as a Quantum on 198.18.0.2
```

For a radar with Doppler it says `Quantum 2 Doppler`.

The plotter lists the radar as `Quantum Radome`, followed by a serial number
that Mayara makes from its address: `(-00002)` for `198.18.0.2`. A plotter
that had another radar before keeps that one selected and shows it as
"Off/Not connected". Choose the new one on the plotter: in the radar app, tap
**Change scanner** and pick the `Quantum Radome`.

## With a real Quantum on the network

Do not use `--emulate raymarine` on a boat that also has a real Quantum on
the same network. It was tried only with the real Quantum switched off; a
plotter is expected to cope with one Quantum at a time.

## What the plotter shows

| Control      | Effect on the source radar                                    |
| ------------ | ------------------------------------------------------------- |
| Transmit     | Standby / Transmit                                            |
| Range        | Range, snapped by the radar to the nearest range it supports  |
| Gain         | Gain, manual or automatic                                     |
| Sea clutter  | Sea clutter, manual or automatic                              |
| Rain clutter | Rain clutter: off, or a level                                 |
| Doppler      | Doppler on or off, for a radar shown as a Q24D                |

The plotter's other Quantum settings — mode (harbor, coastal, offshore,
weather), colour gain, interference rejection, target expansion, bearing
alignment, and **Off**, which puts a real Quantum to sleep — are not passed
on. Use Mayara's GUI or the Signal K API for what the radar has of those.

A Quantum sends 250 spokes a turn of 252 samples, so the radar's spokes are
merged and shortened to that, keeping the strongest echo of every group. The
picture is as coarse as a Quantum's, whatever the radar. With Doppler on, the
plotter draws the moving targets of a Doppler radar in its own colours for
targets that come closer and that go away; with Doppler off they are strong
echoes.

Ranges come from the Quantum's own table, 1/32 NM to 64 NM. The radar picks
whatever it supports that is closest, and the plotter is told the table range
nearest to that. A radar that can range in nautical miles and in kilometres
(Furuno) takes whichever is closer, and switches its range units to match. On a
radar whose ranges do not line up with the plotter's, the range rings can be
off; the echoes stay at their true distance, because
every spoke is scaled to the range the plotter was told.

## What works with which radar

What each radar gives a Raymarine plotter. The table follows from what Mayara
can do with each radar. Which radars were tried on a real plotter is in the
table at the top of this page.

Every radar: **Transmit** and **Standby** work, a range chosen on the plotter
gives the radar's nearest, and the picture has a Quantum's 250 spokes a turn.

| Radar | Gain | Sea clutter | Rain clutter | Picture |
| ----- | ---- | ----------- | ------------ | ------- |
| Navico BR24, 3G, 4G | manual, auto | manual, auto | level; off is level 0 | 16 levels of echo strength |
| Navico HALO | manual, auto | manual, auto | level; off is level 0 | 16 levels; moving targets in the plotter's colours (a HALO 20 has none) |
| Furuno DRS-NXT | manual, auto | manual, auto | level; off is level 0 | moving targets in the plotter's colours, rain as moderate echoes |
| Furuno DRS, DRS X-Class, DRS4DL | manual, auto | manual, auto | level; off is level 0 | full |
| Furuno DRS4W | manual, auto | manual, auto | level; off is level 0 | full |
| Furuno FAR-15x3, FAR-3000 | manual only | manual, auto | level; off is level 0 | full |
| Furuno FAR-21x7, FAR-14x7, FAR-14x6 | manual only | manual only | level; off is level 0 | full |
| Garmin HD | manual, auto | manual, auto | level; off is level 0 | every echo equally strong: the radar sends one bit a sample |
| Garmin xHD, Fantom | manual, auto | manual, auto | level; off is level 0 | full; moving targets (Fantom) in the plotter's colours |
| Koden | manual, auto | manual, auto | level; off is level 0 | 8 levels of echo strength |
| ONWA KRA-1009 | manual only | manual, auto | level; off is level 0 | full |
| Built-in emulator | manual, auto | manual, auto | level; off is level 0 | 16 levels; moving targets in the plotter's colours |
| Raymarine | not emulated: the plotter shows a Raymarine radar as it is | | | |

Limits that apply to several radars:

- **Range.** The plotter decides how far its range buttons go, from what it
  knows of a Quantum, which reaches 24 NM. Only 3/4 NM and 1 NM were tried.
- **Doppler.** On and off switch the radar's own Doppler: Target Analyzer on
  a Furuno, MotionScope on a Garmin, VelocityTrack on a HALO. A radar with
  several Doppler modes keeps the one it is in. A Q24D's own target tracking
  and its second range are not offered. Tried on an Axiom+ 7 RV with Mayara's
  emulator as the radar.
- **Two ranges.** A radar with two ranges (Navico 4G and HALO except the HALO 20, Furuno DRS-NXT, some Garmin) shows one of them, the one named with
  `--emulate-radar`.
- **Sea clutter modes.** Harbor and offshore on a Navico 4G, the sea state on
  a HALO, and the automatic modes of a Furuno or Koden stay as they are set on
  the radar. The plotter only switches between manual and automatic.
- **Automatic gain or sea clutter on a radar without it.** The plotter still
  offers it. An ONWA refuses it; on a Furuno FAR what the radar does with it
  is not known.
- **Rain clutter.** On these radars the plotter's rain switch is always shown
  as on, and switching it off sets the level to 0. Automatic rain clutter
  (Furuno DRS, FAR-15x3 and FAR-3000, the emulator) cannot be chosen, and any rain
  clutter change from the plotter switches it to manual.
- **Warm-up.** A radar that warms up is shown as in standby until it is
  ready. An ONWA refuses Transmit until its 100 seconds are over.
- **Koden.** Levels run to 99, so 100% is shown as 99%.

## Troubleshooting

**The plotter never lists the radar.**
Check the log for `shown to Raymarine chartplotters as a Quantum on …`. If it
says there is no address on the Raymarine network, give the interface one.
Otherwise confirm the announcements leave on the right interface, six packets
a second:

```sh
sudo tcpdump -i <interface> udp port 5800 and src host <mayara's address>
```

**The radar is listed but stays blank.**
The log says `a chartplotter is listening, sending it the picture` once the
plotter sends the radar its heartbeat; without that line the plotter cannot
reach UDP port 2575 on Mayara's address. Beyond that, the source radar has to
be transmitting: press Transmit on the plotter.

**A control does nothing.**
Run `mayara-server -v` and watch for `Quantum command:` lines. They log the
command received, the control it was translated into, and any reason the
radar refused it.

# Furuno and TimeZero

`--emulate furuno` makes Mayara pose as a DRS radome. TimeZero and the NavNet
displays offer Target Analyzer and a second range by the model of the radar,
and on a Furuno the two come together, so Mayara chooses between two models:

| The radar has                          | Shown as  |
| -------------------------------------- | --------- |
| neither Doppler nor a second range     | DRS4DL+   |
| Doppler, a second range, or both       | DRS4D-NXT |

A display reads the model when it connects. A radar that says only after a
while that it has Doppler (a Raymarine Quantum 2) is a DRS4DL+ until then;
the log says when that changes, and the display sees it when it connects
again.

## What you need

- An address on the Furuno network, `172.31.x.x` with netmask `255.255.0.0`,
  on the interface the display is reachable through. Furuno equipment numbers
  itself in that network and a display connects to the radar's address, so
  without such an address Mayara does not start the emulation, and says so.
  With `--interface`, the address has to be on that interface.

- TCP ports 10010 and 10100 and UDP port 10010 free on that address, and
  open in the host's firewall: unlike a plotter of the other brands, a Furuno
  display works its radar over a TCP connection it opens itself.

- TimeZero on another computer than Mayara. TimeZero does not connect to a
  radar at its own address.

The log says which radar is shown and from where:

```text
nav1234: shown to Furuno displays as a DRS4DL+ on 172.31.3.150
```

The display lists the radar under the host name `MAYARA` and shows it as a
`DRS4DL` or a `DRS4D-NXT`. A TZMAP9 that had shown Mayara as a `DRS4DL` before
kept that name in its list for a `DRS4D-NXT`. In TimeZero, choose it under **Options > Radar > Radar Initial
Setup > Radar Host**. On a TZtouch or TZMAP display, choose it under
**Settings > Radar > User Settings > Radar Source**. The display may first
ask whether the device may connect; allow it.

## What the display shows

| Control      | Effect on the source radar                                    |
| ------------ | ------------------------------------------------------------- |
| Transmit     | Standby / Transmit                                            |
| Range        | Range, snapped by the radar to the nearest range it supports  |
| Gain         | Gain, manual or automatic                                     |
| Sea clutter  | Sea clutter, manual or automatic                              |
| Rain clutter | Rain clutter level; 0 is off                                  |
| Target Analyzer | Doppler on or off, for a radar shown as a DRS4D-NXT        |
| Dual range   | Shows the second range of a radar that has two                |

The display's other radar settings — interference rejection, echo stretch,
tuning, antenna height, sector blanking, bearing alignment and the rest — are
not passed on and are not answered. Use Mayara's GUI or the Signal K API for
what the radar has of those.

Ranges come from Furuno's own table, 1/16 NM to 120 NM, in the unit the
display is set to. The radar picks whatever it supports that is closest, and
the display is told the table range nearest to that. Every spoke is scaled
to the range the display was told, so echoes stay at their true distance
also where the two do not line up.

With Target Analyzer on, the display draws targets that come closer in its
own colour. A Furuno has no colour for targets that go away: those are drawn
as strong echoes, as they are with Target Analyzer off. The display's choice
between the Target and Rain modes is not passed on.

Each range has its own Target Analyzer, as on a real NXT: switching it
switches Doppler on that range of the radar only.

The heading goes with the picture when Mayara has one, from the radar or
from the boat's navigation data. Without it TimeZero shows "No Heading
received from Radar" and draws the picture head-up.

The display is told that no sector is blanked, whatever the radar's own
no-transmit sectors are.

While gain or sea clutter is automatic, TimeZero shows the level the radar
has stored for manual use, not what the radar is doing.

## What works with which radar

What each radar gives a Furuno display. The table follows from what Mayara
can do with each radar. Which radars were tried on a real plotter is in the
table at the top of this page.

Every radar: **Transmit** and **Standby** work, and a range chosen on the
display gives the radar's nearest.

| Radar | Gain | Sea clutter | Rain clutter | Picture |
| ----- | ---- | ----------- | ------------ | ------- |
| Navico BR24, 3G, 4G | manual, auto | manual, auto | level | 16 levels of echo strength |
| Navico HALO | manual, auto | manual, auto | level | 16 levels; Target Analyzer (a HALO 20 has none) |
| Raymarine Quantum, Cyclone | manual, auto | manual, auto | level; 0 switches it off | coarse: 250 spokes a turn; Target Analyzer (Q24D, Cyclone) |
| Raymarine RD, HD, Magnum, open array | manual, auto | manual, auto | level; 0 switches it off | full; 16 levels from an analogue radome |
| Garmin HD | manual, auto | manual, auto | level | every echo equally strong: the radar sends one bit a sample |
| Garmin xHD, Fantom | manual, auto | manual, auto | level | full; Target Analyzer (Fantom) |
| Koden | manual, auto | manual, auto | level | 8 levels of echo strength |
| ONWA KRA-1009 | manual only | manual, auto | level | full |
| Built-in emulator | manual, auto | manual, auto | level | 16 levels; Target Analyzer |
| Furuno | not emulated: the display shows a Furuno radar as it is | | | |

Limits that apply to several radars:

- **Two ranges.** Both ranges of a Navico 4G, a HALO other than the HALO 20
  or a dual range Garmin are shown. A Furuno radar has no switch for its
  second range: Mayara sends it from the moment the display sets a range on
  it or has it transmit, and it then transmits and stands by with the first.
  Standby is for both ranges, whichever the display names.
- **A second range the radar lacks.** A radar with Doppler and one range (a
  Garmin Fantom in single range, a Raymarine Quantum 2) is a DRS4D-NXT too,
  so the display offers a second range. It stays in standby and empty.
- **Target Analyzer the radar lacks.** A Navico 4G is a DRS4D-NXT for its two
  ranges. The display offers Target Analyzer; switching it does nothing.
- **Sea clutter modes.** Harbor and offshore on a Navico 4G, the sea state on
  a HALO, and the automatic modes of a Koden stay as they are set on the
  radar. The display only switches between manual and automatic.
- **Automatic gain or sea clutter on a radar without it.** The display still
  offers it; an ONWA refuses it.
- **Rain clutter.** Automatic rain clutter cannot be chosen from the display,
  and any rain clutter change from it is a manual level.
- **Warm-up.** The display is told that the radar warms up, without the
  time; that has not been tried. An ONWA refuses Transmit until its 100 seconds
  are over.
- **Koden.** Levels run to 99, so 100% is shown as 99%.

## Troubleshooting

**The display never finds the radar.**
A display shows the radar it had selected before until another is chosen;
look for `MAYARA` in its list of radar hosts. Check the log for `shown to Furuno displays as a … on …`. If it says
there is no address on the Furuno network, give the interface one. Otherwise
confirm the radar names itself on the right interface, once every 16 seconds
and whenever a display asks:

```sh
sudo tcpdump -i <interface> udp port 10010 and src host <mayara's address>
```

**The radar is found but stays blank.**
The log says `DRS: display <address> connected` when a display opens its
command connection; without that line the display cannot reach TCP ports
10010 and 10100 on Mayara's address. Beyond that, the source radar has to be
transmitting.

**A control does nothing.**
Run `mayara-server -v` and watch for `DRS command:` lines. They log the
line received, the control it was translated into, and any reason the radar
refused it.
