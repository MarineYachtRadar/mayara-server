# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 3.22.0 (2027-01-02)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(onwa): add tuning, alignment and long ranges by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1157
* feat(server): share a plotter's mayara with others by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1158
* feat(raymarine): add dual range on HD radars by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1163
* feat(koden): add bearing alignment by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1162
* feat(raymarine): add Cyclone status and dual range by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1164
### 🐛 Fixes
* fix(raymarine): keep sea curve set in standby by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1156
### 📦 Dependencies
* build(deps): bump the cargo-minor-patch group with 8 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/1161


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.21.1...v3.22.0

## 3.21.1 (2027-01-01)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🐛 Fixes
* fix(build): build for 32-bit MIPS again by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1151


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.21.0...v3.21.1

## 3.21.0 (2027-01-01)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(garmin): set MotionScope sensitivity by @negrusti in https://github.com/MarineYachtRadar/mayara-server/pull/1016
* feat(raymarine): log the Quantum's own targets by @negrusti in https://github.com/MarineYachtRadar/mayara-server/pull/1023
* feat(emulator): set the picture's spokes and length by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1028
* feat(emulate): show any radar on a Garmin chartplotter by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1033
* feat(emulate): show any radar on a Navico plotter by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1038
* feat(emulate): show any radar on a Raymarine plotter by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1051
* feat(koden): report the warm-up time left by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1056
* feat(emulate): show any radar in TimeZero by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1049
* feat(emulate): show a warm-up on a chartplotter by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1055
* feat(navico): report the warm-up time left by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1061
* feat(raymarine): read the settings of an HD radar by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1064
* perf(emulator): do the range maths once per picture by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1080
* feat(garmin): send boat speed for MotionScope by @negrusti in https://github.com/MarineYachtRadar/mayara-server/pull/1082
* feat(nmea): read extended class B AIS reports by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1092
* feat(emulate): pose as a HALO on Navico plotters by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1108
* feat(arpa): track more accurately, with fewer false targets by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1093
* feat(emulate): show both ranges on Navico plotters by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1109
* feat(emulate): show moving targets on Garmin plotters by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1110
* feat(emulate): pose as a Quantum 2 on Raymarine plotters by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1114
* feat(emulate): show both ranges on Garmin plotters by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1116
* feat(gui): work the radar picture from the keyboard by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1121
* feat(emulate): pose as a DRS4D-NXT on Furuno displays by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1117
* feat(gui): set sliders and zones from the keyboard by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1125
* feat(arpa): ignore fixed echoes on a shore radar by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1133
* feat(gui): show fixed echoes in their own color by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1135
* feat(gui): pan the radar picture with Shift and arrows by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1140
* feat(navdata): use the chart plotter's navigation when mayara has none by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1112
* feat(navico): support the RDR1021MD pulse radar by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1142
* feat(garmin): switch dual range on with range B by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1148
### 🐛 Fixes
* fix(raymarine): draw every Quantum 2 spoke by @negrusti in https://github.com/MarineYachtRadar/mayara-server/pull/1015
* fix(furuno): sweep smoothly, not in quarter turns by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/1019
* fix(raymarine): say a Quantum works without an MFD by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/1020
* fix(replay): stop drawing a circle at the edge of the range by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1032
* fix(radar): handle spokes that do not fit the radar by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1026
* fix(trails): keep true trails when the range changes by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1027
* fix(radar): keep receiving when a client leaves by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1043
* fix(navico): show echoes at their true distance by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1041
* fix(deps): bump url and libz-sys for advisories by @myhubstat in https://github.com/MarineYachtRadar/mayara-server/pull/1052
* fix(furuno): stop announcing mayara as a radar by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1053
* fix(raymarine): show a sleeping Quantum as Off by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1065
* fix(standby): do not count a failed power request by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1067
* fix(raymarine): follow a radar to a new address by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1066
* fix(furuno): show DRS4W echoes as Furuno's plotter does by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1072
* fix(alarms): keep radar error alarms current by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1070
* fix(alarms): end alarms a lagging client missed by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1073
* fix(build): build replay without Furuno support by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1079
* fix(emulate): give a plotter the range it asks for by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1094
* fix(ais): keep a vessel as long as its speed allows by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1087
* fix(nmea): refuse lines far too long for a sentence by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1088
* fix(nmea): start each connection with a clean parser by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1089
* fix(nmea): find a source by its sentence's checksum by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1090
* fix(gui): drop AIS vessels that stopped reporting by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1091
* fix(furuno): set Doppler on each range separately by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1123
* fix(navico): align the picture the right way round by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1139
* fix(furuno): align the picture the right way round by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1136
* fix(onwa): draw echoes at their true distance by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1137
* fix(garmin): let auto standby stop a Fantom by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1147
* fix(furuno): stop range A along with range B by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1144
* fix(garmin): show the whole picture of a Fantom by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1145
* fix(raymarine): correct gain and levels on HD radars by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1146
### 📦 Dependencies
* build(deps): bump the cargo-minor-patch group with 4 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/1034
* build(deps): use jiff for dates, not chrono by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1077
* build(deps): read TLS files without rustls-pemfile by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1075
* build(deps): serve the GUI without axum-embed by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1076
### Other
* docs(raymarine): say what each radar family needs today by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1024
* docs(raymarine): cite the target layout's source by @negrusti in https://github.com/MarineYachtRadar/mayara-server/pull/1025
* docs(readme): list every --emulate plotter brand by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1060
* docs(emulate): bring the radar tables up to date by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1062
* docs(api): say sendCachedValues keeps alarms by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1074
* docs(emulate): add the DRS2D-NXT's tested plotters by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1097
* docs(readme): list the Garmin Fantom as supported by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1124

## New Contributors
* @negrusti made their first contribution in https://github.com/MarineYachtRadar/mayara-server/pull/1015
* @myhubstat made their first contribution in https://github.com/MarineYachtRadar/mayara-server/pull/1052

**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.20.0...v3.21.0

## 3.20.0 (2026-12-21)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(raymarine): smooth the Quantum picture by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1009
* feat: restore factory defaults on Navico, Raymarine and Furuno radars by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1007
### 🐛 Fixes
* fix(gui): let the navigation warning be closed by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1010
* fix(garmin): keep xHD angles to a tenth of a degree by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1012


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.19.0...v3.20.0

## 3.19.0 (2026-12-20)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(garmin): add a button to restore the radar's factory defaults by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1004
### 🐛 Fixes
* fix(arpa): follow ships on a Raymarine Quantum by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/976
* fix(navico): find radars behind a snooping switch by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/978
* fix(garmin): show MotionScope directions the right way round by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/982
* fix(arpa): confirm only targets that move steadily by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/981
* fix(garmin): offer MotionScope as Off or On by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/983
* fix(garmin): show and set HD radar state and settings by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/986
* fix(gui): clear old echoes on radars with sparse spokes by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/987
* fix(gui): skip the sweeps missed while the page was hidden by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/990
* fix(furuno): send position, course and speed to the radar by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/992
* fix(controls): refuse a fraction for a whole-number control by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/994
* fix(garmin): show the error code of a faulty HD radar by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1003
* fix(network): keep the radar picture moving on Windows by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1002
* fix(garmin): set xHD angles to the degree asked for by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/1001
* fix(garmin): show bearing alignment and park position in degrees by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/995
* fix(gui): keep Doppler and trail colors in Smooth by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/988
### 📦 Dependencies
* build(deps): bump mdns-sd from 0.22.1 to 0.23.0 by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/997
* build(deps): bump the cargo-minor-patch group with 3 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/996


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.18.0...v3.19.0

## 3.18.0 (2026-12-15)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(koden): working support, tested on an MDS-51R by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/935
* feat(navdata): accept NMEA 0183 GGA for position by @jborburgh-fugro in https://github.com/MarineYachtRadar/mayara-server/pull/923
* feat(emulator): keep the settings a client sets by @susteranna in https://github.com/MarineYachtRadar/mayara-server/pull/945
* perf(gui): stop WebGL rebuilding the radar texture every update by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/962
* feat(arpa): show when target tracking is unavailable, and why by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/946
### 🐛 Fixes
* fix(ci): stop cross-building the windows-gnu target by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/916
* fix(raymarine): accept the 54-byte RD identity beacon by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/932
* fix(gui): present WebGL as working, not a warning by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/954
* fix(navico): hide boost and local IR a HALO lacks by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/961
* fix(navico): offer High target expansion on HALO by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/960
* fix(navico): offer only the HALO modes it declares by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/959
* fix(raymarine): find an RD radar shared by an E120 with subtype 0 by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/953
* fix(garmin): register GMR HD radars with a V1 heartbeat by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/952
* fix(replay): accept raw-IP captures by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/957
* fix(raymarine): send boat data a Quantum accepts by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/968
* fix(stream): announce controls a radar gains after discovery by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/966
* fix(raymarine): follow a Wi-Fi Quantum's own beacon by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/956
* fix(navico): no restart when Transmit is asked again by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/955
* fix(arpa): list only a radar's own targets by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/948
* fix(gui): restore a guard zone the server refused by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/963
* fix(raymarine): see one-direction Doppler as on by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/965
* fix(navico): select 4G Harbor or Offshore sea auto by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/958
* fix(raymarine): leave a Quantum's boat data to a plotter by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/971
### 📦 Dependencies
* build(deps): bump the cargo-minor-patch group with 2 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/913
* build(deps): bump nix from 0.31.3 to 0.32.0 by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/921
* build(deps): bump mdns-sd from 0.21.7 to 0.22.0 by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/920
* build(deps): bump the cargo-minor-patch group across 1 directory with 4 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/919
* build(deps): bump the cargo-minor-patch group across 1 directory with 5 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/930
* build(deps): bump windows from 0.62.2 to 0.101.0 by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/938
* build(deps): bump deku from 0.20.3 to 0.21.0 by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/940
* build(deps): bump the cargo-minor-patch group across 1 directory with 9 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/947
### Other
* build: remove unused dependencies by @emsruderer in https://github.com/MarineYachtRadar/mayara-server/pull/915
* build(tls): switch encryption to aws-lc-rs for post-quantum key exchange by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/942
* docs(api): correct ranges, deltas and bearings by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/969
* docs(api): add a guide for radar client implementors by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/967

## New Contributors
* @emsruderer made their first contribution in https://github.com/MarineYachtRadar/mayara-server/pull/915
* @susteranna made their first contribution in https://github.com/MarineYachtRadar/mayara-server/pull/945

**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.17.6...v3.18.0

## 3.17.6 (2026-11-12)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🐛 Fixes
* fix(raymarine): wake a sleeping RD radome by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/879
* fix(garmin): reject a garbled CDM heartbeat by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/907
* fix(garmin): announce mayara as a display by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/909
* fix(radar): forget a radar that has gone silent by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/910
* fix(navico): log each discovery beacon at debug level by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/911


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.17.5...v3.17.6

## 3.17.5 (2026-11-11)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(emulator): give rain control an auto mode that clears noise by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/902
### 🐛 Fixes
* fix(emulator): calm the sea so auto sea leaves no speckle by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/903


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.17.4...v3.17.5

## 3.17.4 (2026-11-10)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* perf(replay): parse a capture as it is read by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/897
* feat(emulator): make gain and sea control change the picture by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/892
* feat(gui): let view-only viewers of the emulator set gain, sea and range locally by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/893
### 🐛 Fixes
* fix(furuno): acquire ordinary echoes with Target Analyzer on by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/894
* fix(gui): don't draw the route of a server mayara has left by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/895
* fix(furuno): paint fewer still echoes as approaching by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/898
* fix(arpa): keep moored boats' tracks off own ship's echo by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/899


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.17.3...v3.17.4

## 3.17.3 (2026-11-09)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🐛 Fixes
* fix(furuno): read whole reports and notice a closed session by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/890


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.17.2...v3.17.3

## 3.17.2 (2026-11-09)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(gui): show the active Signal K route on the radar by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/885


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.17.1...v3.17.2

## 3.17.1 (2026-11-08)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(emulator): echo buoys and beacons from a chart by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/880
* feat(emulator): paint land ragged and patchy as a radar does by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/881
### 🐛 Fixes
* fix(emulator): build the tests again on main by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/884
### 📦 Dependencies
* build(deps): bump rtnetlink from 0.23.0 to 0.24.0 by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/878
* build(deps): bump the cargo-minor-patch group with 2 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/877


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.17.0...v3.17.1

## 3.17.0 (2026-11-05)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(navdata): take true heading from NMEA PASHR by @jborburgh-fugro in https://github.com/MarineYachtRadar/mayara-server/pull/846
### 🐛 Fixes
* fix(furuno): show Doppler when replaying a Target Analyzer recording by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/853
* fix(navdata): skip a sender of only corrupt navigation data by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/850
* fix(controls): snap a reported range off the steps by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/862
* fix(navico): don't log sectors a 4G doesn't have by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/863
* fix(raymarine): offer Doppler after a restart by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/864
* fix(radar): don't undo a client's Transmit at once by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/866
* fix(raymarine): know RD radomes E92129 and E92131 by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/869
* fix(navdata): hear every NMEA 0183 device on UDP by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/868
* fix(navdata): drop NMEA nav once its source stops by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/870
* fix(furuno): show the serial number the radar reports by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/871
* fix(furuno): show a radar's new firmware after an update by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/874
* fix(furuno): offer Channel sea mode only on firmware 1.07+ by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/872
### 📦 Dependencies
* build(deps): bump the cargo-minor-patch group with 2 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/858
### Other
* docs(status): explain a headless radar watch by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/865


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.16.0...v3.17.0

## 3.16.0 (2026-10-30)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(furuno): report lost radar signals and supply rails by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/789
* feat(emulator): add an option to send sparse spokes by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/795
* feat(emulator): colour moving targets in Doppler mode by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/797
* feat(furuno): add auto sea mode and echo averaging by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/800
* feat(furuno): send the vessel's heading to the radar by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/801
* feat(emulator): follow the boat's position from Signal K by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/811
* feat(emulator): show AIS vessels as radar echoes by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/813
* feat(emulator): paint land from a GeoJSON file by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/814
* feat(furuno): range in statute miles and kiloyards by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/810
* feat(navdata): take AIS vessels from NMEA 0183 by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/816
* feat(stream): send own ship's course and speed to clients by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/817
* feat(gui): show data boxes for the targets that matter by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/821
* feat(arpa): track moving vessels with Doppler, not the coast by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/822
* feat(furuno): track Doppler echoes as ARPA targets by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/829
* feat(arpa): track Doppler echoes on Raymarine and Garmin radars by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/834
### 🐛 Fixes
* fix(furuno): identify a DRS2D-NXT as one by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/788
* fix(gui): fill spoke gaps only on radars that skip spokes by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/793
* fix(emulator): keep the emulator from going off after 30 s by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/796
* fix(radar): offer spoke processing only on radars that skip spokes by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/794
* fix(furuno): fix settings on DRS-NXT radars by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/791
* fix(furuno): offer the controls each pre-NXT DRS applies by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/792
* fix(furuno): use the heading the radar sends with its spokes by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/802
* fix(arpa): check track timeouts every revolution by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/803
* fix(furuno): take each spoke frame's range unit from the frame by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/805
* fix(furuno): plot echoes at the right distance in statute miles and kiloyards by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/809
* fix(emulator): draw echoes at their real distance by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/812
* fix(test): build the #722 rig with the emulator land option by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/819
* fix(arpa): confirm fewer false targets and show their real speed by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/824
* fix(arpa): answer an acquire request with the new target's id by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/827
* fix(arpa): keep Doppler Auto Track on across a restart by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/833
* fix(controls): keep target controls settable during a replay by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/836
* fix(garmin): show MotionScope on a dual-range radar's range B by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/835
* fix(arpa): alarm when a tracked target enters a guard zone by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/826
* fix(navdata): allow sharing UDP navigation port by @jborburgh-fugro in https://github.com/MarineYachtRadar/mayara-server/pull/845
* fix(arpa): don't alarm when a hand-acquired target clicked in overlapping zones leaves one by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/851
* fix(emulator): paint land from a chart as a strong return by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/855
### 📦 Dependencies
* build(deps): bump the cargo-minor-patch group with 5 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/807
### Other
* build(test): optimise the test profile by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/823

## New Contributors
* @jborburgh-fugro made their first contribution in https://github.com/MarineYachtRadar/mayara-server/pull/845

**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.15.0...v3.16.0

## 3.15.0 (2026-10-19)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat: add --version / -V by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/751
* feat(garmin): wake the radar without a chartplotter by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/764
* feat(navdata): find NMEA 0183 broadcasts on UDP 10110 by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/784
### 🐛 Fixes
* fix(windows): link the C runtime statically by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/749
* fix(arpa): join an echo across spokes the radar skips by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/755
* fix(gui): draw spokes whose length is not a multiple of 4 by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/757
* fix(gui): let the overview page scroll by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/752
* fix(gui): show the first-run tour only once by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/756
* fix(gui): place short spokes at their reported range by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/763
* fix(locator): rediscover radars after address loss by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/761
* fix(garmin): use the address on the radar's subnet by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/762
* fix(navdata): subscribe to AIS paths only, not every path by @inspirity in https://github.com/MarineYachtRadar/mayara-server/pull/758
* fix(navdata): take own ship from the hello, subscribe once by @inspirity in https://github.com/MarineYachtRadar/mayara-server/pull/759
* fix(garmin): report Range B transmitting while the radar transmits by @inspirity in https://github.com/MarineYachtRadar/mayara-server/pull/760
* fix(raymarine): command from the radar's subnet by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/768
* fix(raymarine): send NavData from its own port by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/769
* fix(locator): ignore our own packets from any address by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/770
* fix(garmin): show the radar's own model name by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/765
* fix(koden): keep mayara running when a Koden radar is found by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/778
* fix(network): prefer the routed on-subnet address by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/771
* fix(navdata): convert NMEA VTG speed to m/s correctly by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/780
* fix(raymarine): show the radar's own IP address by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/782
* fix(navdata): take SOG and COG from NMEA RMC by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/783
* fix(navdata): drop impossible headings and courses by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/786
### 📦 Dependencies
* build(deps): bump the cargo-minor-patch group with 6 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/754
* build(deps): bump the cargo-minor-patch group with 5 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/767

## New Contributors
* @inspirity made their first contribution in https://github.com/MarineYachtRadar/mayara-server/pull/758

**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.14.0...v3.15.0

## 3.14.0 (2026-10-09)

<!-- Release notes generated using configuration in .github/release.yml at main -->

## What's Changed
### 🚀 Features
* feat(i18n): publish ui-strings.json for client translations by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/702
* feat(raymarine): hold a Quantum back until it reports its capabilities by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/714
* feat(gui): forward taps to App Dock when framed by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/721
* feat(furuno): add bearing alignment by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/736
* feat(furuno): add transmit channel selection by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/737
* feat(onwa): add ONWA KRA-1009 radar support by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/746
### 🐛 Fixes
* fix(raymarine): discover Quantum announcing identity subtype 0x4c by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/703
* fix(raymarine): offer the Doppler control only to radars that have it by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/707
* fix(raymarine): correct the feature bit mask by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/712
* fix(raymarine): recognise the whole Quantum family at discovery by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/713
* fix(raymarine): let the radar's features report decide Doppler capability by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/711
* fix(arpa): drive the tracker revolution clock from the antenna by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/724
* fix(arpa): size measurement noise from range and beam width by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/725
* fix(arpa): gate target associations on an ellipse, not a circle by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/726
* fix(arpa): treat a guard zone with equal angles as the full circle by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/728
* fix(arpa): never merge away a manually acquired target by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/727
* fix(raymarine): scale RD gain, sea, rain and FTC to the radar's range by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/733
* fix(raymarine): make RD auto, rain, FTC, MBS, IR and target expansion work by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/735
* fix(furuno): show the radar's antenna height by @dirkwa in https://github.com/MarineYachtRadar/mayara-server/pull/738
* fix(raymarine): show Quantum sea clutter at its real level by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/734
* fix(raymarine): offer only interference rejection levels an RD accepts by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/741
* fix(network): hear 255.255.255.255 broadcasts on every interface by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/744
* fix(gui): stop a rotating heading and frozen north-up without compass by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/747
### 📦 Dependencies
* chore(deps): bump mdns-sd from 0.21.3 to 0.21.4 in the cargo-minor-patch group by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/717
* chore(deps): bump utoipa from 5.5.0 to 6.0.0 by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/718
* chore(deps): bump the cargo-minor-patch group with 6 updates by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/731
* chore(deps): bump utoipa-swagger-ui from 9.0.2 to 10.0.1 by @dependabot[bot] in https://github.com/MarineYachtRadar/mayara-server/pull/732
### Other
* docs: correct the CodeRabbit CLI invocation in AGENTS.md by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/704
* docs: add qtVlm to the clients list by @keesverruijt in https://github.com/MarineYachtRadar/mayara-server/pull/719


**Full Changelog**: https://github.com/MarineYachtRadar/mayara-server/compare/v3.13.2...v3.14.0

## [3.13.2] - 2026-09-22

### Fixed

- **locator:** survive a burst of address changes (#697) ([PR #697](https://github.com/MarineYachtRadar/mayara-server/pull/697))
- **locator:** skip VPN tunnels on every platform (#698) ([PR #698](https://github.com/MarineYachtRadar/mayara-server/pull/698))

## [3.13.1] - 2026-09-21

### Changed

- **navico:** encode and decode packets with deku (#680) ([PR #680](https://github.com/MarineYachtRadar/mayara-server/pull/680))
- **garmin:** encode and decode packets with deku (#682) ([PR #682](https://github.com/MarineYachtRadar/mayara-server/pull/682))
- **raymarine:** encode and decode packets with deku (#684) ([PR #684](https://github.com/MarineYachtRadar/mayara-server/pull/684))
- **furuno:** encode and decode packets with deku (#691) ([PR #691](https://github.com/MarineYachtRadar/mayara-server/pull/691))

### Fixed

- **raymarine:** RD heater hour count is in tenths of an hour (#676) ([PR #676](https://github.com/MarineYachtRadar/mayara-server/pull/676))
- **raymarine:** don't crash on a truncated spoke (#685) ([PR #685](https://github.com/MarineYachtRadar/mayara-server/pull/685))
- allow negative numbers in --static-position (#686) ([PR #686](https://github.com/MarineYachtRadar/mayara-server/pull/686))
- **cli:** reject a static position off the globe (#687) ([PR #687](https://github.com/MarineYachtRadar/mayara-server/pull/687))
- **furuno:** stop malformed replies crashing the receiver (#688) ([PR #688](https://github.com/MarineYachtRadar/mayara-server/pull/688))
- **furuno:** stop a no-transmit sector collapsing its neighbour (#694) ([PR #694](https://github.com/MarineYachtRadar/mayara-server/pull/694))
- **furuno:** accept a power value sent by name (#693) ([PR #693](https://github.com/MarineYachtRadar/mayara-server/pull/693))

## [3.13.0] - 2026-09-08

### Added

- **pcap:** reassemble fragmented UDP datagrams (#654) ([PR #654](https://github.com/MarineYachtRadar/mayara-server/pull/654))
- **navico:** let an unwatched radar stand down after a set time (#663) ([PR #663](https://github.com/MarineYachtRadar/mayara-server/pull/663))
- **raymarine:** let an unwatched radar stand down after a set time (#668) ([PR #668](https://github.com/MarineYachtRadar/mayara-server/pull/668))
- **furuno:** stand down a radar that transmits on mayara's behalf (#669) ([PR #669](https://github.com/MarineYachtRadar/mayara-server/pull/669))
- **koden:** let an unwatched radar stand down after a set time (#670) ([PR #670](https://github.com/MarineYachtRadar/mayara-server/pull/670))
- **garmin:** stand down a radar that transmits on mayara's behalf (#671) ([PR #671](https://github.com/MarineYachtRadar/mayara-server/pull/671))

### Changed

- **usage:** document the flags mayara actually accepts (#657) ([PR #657](https://github.com/MarineYachtRadar/mayara-server/pull/657))
- **furuno:** use the shared transmit claim helper (#672) ([PR #672](https://github.com/MarineYachtRadar/mayara-server/pull/672))

### Fixed

- **fixtures:** leave a fixture alone when its packets are unchanged (#651) ([PR #651](https://github.com/MarineYachtRadar/mayara-server/pull/651))
- **replay:** count listeners, not the addresses they listen on (#659) ([PR #659](https://github.com/MarineYachtRadar/mayara-server/pull/659))
- **garmin:** record the transmit channel mode instead of refusing it (#660) ([PR #660](https://github.com/MarineYachtRadar/mayara-server/pull/660))
- **controls:** let a value-only report leave the auto flag standing (#662) ([PR #662](https://github.com/MarineYachtRadar/mayara-server/pull/662))

## [3.12.5] - 2026-09-04

### Fixed

- **navdata:** let a fixed position outrank the navigation source (#642) ([PR #642](https://github.com/MarineYachtRadar/mayara-server/pull/642))
- **stream:** deliver fixed-policy subscriptions on schedule (#632) ([PR #632](https://github.com/MarineYachtRadar/mayara-server/pull/632))
- **navdata:** accept a host name as a navigation address (#643) ([PR #643](https://github.com/MarineYachtRadar/mayara-server/pull/643))
- **replay:** register both ranges of a dual-range radar (#644) ([PR #644](https://github.com/MarineYachtRadar/mayara-server/pull/644))
- **stream:** honour policy, period and minPeriod on navigation (#646) ([PR #646](https://github.com/MarineYachtRadar/mayara-server/pull/646))
- **stream:** honour subscription terms on a self or all stream (#648) ([PR #648](https://github.com/MarineYachtRadar/mayara-server/pull/648))

## [3.12.4] - 2026-09-03

### Added

- **telemetry:** report the radar's lifetime transmit hours (#637) ([PR #637](https://github.com/MarineYachtRadar/mayara-server/pull/637))
- **telemetry:** report build origin instead of compiled-in brands (#638) ([PR #638](https://github.com/MarineYachtRadar/mayara-server/pull/638))

## [3.12.3] - 2026-09-01

### Fixed

- **raymarine:** bring up a radar shared over SeaTalkHS (#626) ([PR #626](https://github.com/MarineYachtRadar/mayara-server/pull/626))
- **controls:** store Doppler Auto Track writes from clients (#628) ([PR #628](https://github.com/MarineYachtRadar/mayara-server/pull/628))
- **trails:** report the trails motion mode a client just set (#629) ([PR #629](https://github.com/MarineYachtRadar/mayara-server/pull/629))
- **trails:** accept a heading from navdata for true motion (#630) ([PR #630](https://github.com/MarineYachtRadar/mayara-server/pull/630))

### build

- drop the unused reqwest build-dependency (#624) ([PR #624](https://github.com/MarineYachtRadar/mayara-server/pull/624))
- remove the npm GUI download (#625) ([PR #625](https://github.com/MarineYachtRadar/mayara-server/pull/625))

## [3.12.2] - 2026-08-31

### Fixed

- **windows:** detect wireless and unusable interfaces correctly (#617) ([PR #617](https://github.com/MarineYachtRadar/mayara-server/pull/617))
- **windows:** keep the OVERLAPPED alive and re-arm address changes (#618) ([PR #618](https://github.com/MarineYachtRadar/mayara-server/pull/618))

## [3.12.1] - 2026-08-30

### Fixed

- **navico:** decode 3G spokes with the Gen3+ header (#612) ([PR #612](https://github.com/MarineYachtRadar/mayara-server/pull/612))

## [3.12.0] - 2026-08-30

### Added

- **gui:** ask what radar to expect when none turns up (#605) ([PR #605](https://github.com/MarineYachtRadar/mayara-server/pull/605))

### Fixed

- **controls:** broadcast an auto change the radar reports on its own (#601) ([PR #601](https://github.com/MarineYachtRadar/mayara-server/pull/601))
- **navico:** send the mode when a Sea request changes mode and level (#603) ([PR #603](https://github.com/MarineYachtRadar/mayara-server/pull/603))

## [3.11.0] - 2026-08-29

### Added

- **radar:** mark a radar read-only when it cannot be commanded (#569) ([PR #569](https://github.com/MarineYachtRadar/mayara-server/pull/569))
- **config:** warn when settings are not being saved (#588) ([PR #588](https://github.com/MarineYachtRadar/mayara-server/pull/588))
- **telemetry:** ask once, then report that this install works (#587) ([PR #587](https://github.com/MarineYachtRadar/mayara-server/pull/587))

### Changed

- **raymarine:** explain which addresses a Raymarine network uses (#570) ([PR #570](https://github.com/MarineYachtRadar/mayara-server/pull/570))

### Fixed

- **network:** pin multicast sends to the intended interface (#574) ([PR #574](https://github.com/MarineYachtRadar/mayara-server/pull/574))
- **atomics:** support platforms without native 64-bit atomics (#580) ([PR #580](https://github.com/MarineYachtRadar/mayara-server/pull/580))
- **config:** keep running when settings cannot be stored (#585) ([PR #585](https://github.com/MarineYachtRadar/mayara-server/pull/585))
- **gui:** repair the merge that broke the discovery page (#591) ([PR #591](https://github.com/MarineYachtRadar/mayara-server/pull/591))

## [3.10.0] - 2026-08-20

### Added

- **gui:** choose which radar or radars to view (#529) ([PR #529](https://github.com/MarineYachtRadar/mayara-server/pull/529))

### Changed

- **api:** drop the dual and dualGroup radar fields (#530) ([PR #530](https://github.com/MarineYachtRadar/mayara-server/pull/530))
- **gui:** serve radar setup guides from Mayara itself (#562) ([PR #562](https://github.com/MarineYachtRadar/mayara-server/pull/562))

### Fixed

- **raymarine:** always listen on the Quantum discovery group (#561) ([PR #561](https://github.com/MarineYachtRadar/mayara-server/pull/561))
- **raymarine:** warn when the radar is on an unreachable subnet (#565) ([PR #565](https://github.com/MarineYachtRadar/mayara-server/pull/565))

## [3.9.0] - 2026-08-14

### Added

- **furuno:** identify radars by MAC when they report no serial (#509) ([PR #509](https://github.com/MarineYachtRadar/mayara-server/pull/509))
- **gui:** side-by-side view for dual-range radars (#479) ([PR #479](https://github.com/MarineYachtRadar/mayara-server/pull/479))
- **controls:** snap a numeric value to the nearest settable one (#515) ([PR #515](https://github.com/MarineYachtRadar/mayara-server/pull/515))
- **api:** accept a bulk PUT on /controls (#516) ([PR #516](https://github.com/MarineYachtRadar/mayara-server/pull/516))
- **radar:** identify radars from their own protocol, not their address (#510) ([PR #510](https://github.com/MarineYachtRadar/mayara-server/pull/510))
- **mdns:** let the advertised host name be renamed or turned off (#524) ([PR #524](https://github.com/MarineYachtRadar/mayara-server/pull/524))
- **gui:** welcome first-time users with a tour of the PPI (#531) ([PR #531](https://github.com/MarineYachtRadar/mayara-server/pull/531))
- **stream:** answer a Signal K put over the stream (#542) ([PR #542](https://github.com/MarineYachtRadar/mayara-server/pull/542))

### Changed

- **ais:** drop vestigial AisVessel::status field (#498) ([PR #498](https://github.com/MarineYachtRadar/mayara-server/pull/498))
- **readme:** list the applications that use Mayara for radar (#540) ([PR #540](https://github.com/MarineYachtRadar/mayara-server/pull/540))

### Fixed

- **raymarine:** draw RD/HD echoes at their true distance (#495) ([PR #495](https://github.com/MarineYachtRadar/mayara-server/pull/495))
- **ais:** stop the timeout sweep dropping vessels that just reported (#499) ([PR #499](https://github.com/MarineYachtRadar/mayara-server/pull/499))
- **targets:** alarm guard zones on target promotion, not first blob (#502) ([PR #502](https://github.com/MarineYachtRadar/mayara-server/pull/502))
- **controls:** keep guard zone range when only the angle is changed (#504) ([PR #504](https://github.com/MarineYachtRadar/mayara-server/pull/504))
- **api:** list radars in a stable order (#512) ([PR #512](https://github.com/MarineYachtRadar/mayara-server/pull/512))
- **controls:** stop numeric controls reporting a value they never had (#520) ([PR #520](https://github.com/MarineYachtRadar/mayara-server/pull/520))
- **gui:** give every REST request a deadline (#517) ([PR #517](https://github.com/MarineYachtRadar/mayara-server/pull/517))
- **gui:** flag controls the radar never confirmed (#518) ([PR #518](https://github.com/MarineYachtRadar/mayara-server/pull/518))
- **navico:** apply sea clutter auto adjustments on HALO (#532) ([PR #532](https://github.com/MarineYachtRadar/mayara-server/pull/532))
- **api:** accept numbers sent as strings (#534) ([PR #534](https://github.com/MarineYachtRadar/mayara-server/pull/534))
- **api:** answer requests the way a Signal K server does (#537) ([PR #537](https://github.com/MarineYachtRadar/mayara-server/pull/537))
- **stream:** say nothing to a client that subscribed to nothing (#539) ([PR #539](https://github.com/MarineYachtRadar/mayara-server/pull/539))
- **signalk:** introduce the server the way Signal K servers do (#543) ([PR #543](https://github.com/MarineYachtRadar/mayara-server/pull/543))
- **stream:** let a radar wildcard reach that radar's targets (#545) ([PR #545](https://github.com/MarineYachtRadar/mayara-server/pull/545))
- **stream:** let overlapping subscriptions compose (#550) ([PR #550](https://github.com/MarineYachtRadar/mayara-server/pull/550))

## [3.8.1] - 2026-08-04

### Fixed

- **web:** make /quit stop the whole server (#489) ([PR #489](https://github.com/MarineYachtRadar/mayara-server/pull/489))

## [3.8.0] - 2026-08-04

### Added

- **network:** advertise web server via mDNS (#483) ([PR #483](https://github.com/MarineYachtRadar/mayara-server/pull/483))
- **server:** add --parent for running under a chart plotter (#485) ([PR #485](https://github.com/MarineYachtRadar/mayara-server/pull/485))

### Fixed

- **raymarine:** support RD418D radomes (discovery and decoding) (#465) ([PR #465](https://github.com/MarineYachtRadar/mayara-server/pull/465))
- add cmake to docker build tools (#469) ([PR #469](https://github.com/MarineYachtRadar/mayara-server/pull/469))
- **raymarine:** support RD418HD radomes (discovery and decoding) (#470) ([PR #470](https://github.com/MarineYachtRadar/mayara-server/pull/470))
- **raymarine:** log the whole RD status datagram (#481) ([PR #481](https://github.com/MarineYachtRadar/mayara-server/pull/481))

## [3.7.0] - 2026-07-20

### Added

- **raymarine:** wake, control and power radars behind an Axiom (#427) ([PR #427](https://github.com/MarineYachtRadar/mayara-server/pull/427))
- **radar:** show powered-off radars as off when they go silent (#455) ([PR #455](https://github.com/MarineYachtRadar/mayara-server/pull/455))

### Changed

- **target:** reduce ARPA CPU usage ~3.5x (#444) ([PR #444](https://github.com/MarineYachtRadar/mayara-server/pull/444))

### Fixed

- **raymarine:** surface discovered radars so an asleep Quantum is visible (#422) ([PR #422](https://github.com/MarineYachtRadar/mayara-server/pull/422))
- **raymarine:** correct Quantum model names for E70210 and E70344 (#420) ([PR #420](https://github.com/MarineYachtRadar/mayara-server/pull/420))
- **gui:** stabilize north-up to true north via per-spoke bearing (#429) ([PR #429](https://github.com/MarineYachtRadar/mayara-server/pull/429))
- **clippy:** resolve new lints from Rust 1.97 clippy (#437) ([PR #437](https://github.com/MarineYachtRadar/mayara-server/pull/437))
- **clippy:** clean up 79 warnings from clippy 1.97 (#438) ([PR #438](https://github.com/MarineYachtRadar/mayara-server/pull/438))
- **target:** bound blob detector memory for never-completing blobs (#435) ([PR #435](https://github.com/MarineYachtRadar/mayara-server/pull/435))
- **navico:** clean and disambiguate radar names (#451) ([PR #451](https://github.com/MarineYachtRadar/mayara-server/pull/451))
- **locator:** survive UDP recv errors on Windows (#449) ([PR #449](https://github.com/MarineYachtRadar/mayara-server/pull/449))
- **radar:** key by IP when serial number is empty (#448) ([PR #448](https://github.com/MarineYachtRadar/mayara-server/pull/448))
- **navico:** correct Doppler-mode colour palette (#456) ([PR #456](https://github.com/MarineYachtRadar/mayara-server/pull/456))
- **trail:** correct target-trail colours (#457) ([PR #457](https://github.com/MarineYachtRadar/mayara-server/pull/457))

## [3.6.0] - 2026-06-19

### Added

- **raymarine:** send WiFi wake nudge to idle Quantum radars (#341) ([PR #341](https://github.com/MarineYachtRadar/mayara-server/pull/341))
- **gui:** add Network Diagnostics download button (#352) ([PR #352](https://github.com/MarineYachtRadar/mayara-server/pull/352))
- **navico:** surface radar errors and a Fault power state (#346) ([PR #346](https://github.com/MarineYachtRadar/mayara-server/pull/346))
- **gui:** show radar notifications and a fault power state (#347) ([PR #347](https://github.com/MarineYachtRadar/mayara-server/pull/347))
- **raymarine:** surface Quantum self-test faults and decode per-item results (#385) ([PR #385](https://github.com/MarineYachtRadar/mayara-server/pull/385))
- **garmin:** send CDM V2 heartbeat to wake Fantom radars (#156) (#267) ([PR #267](https://github.com/MarineYachtRadar/mayara-server/pull/267))
- **web:** add --no-websocket-compression flag (#393) ([PR #393](https://github.com/MarineYachtRadar/mayara-server/pull/393))
- **replay:** add --pcap-max-time flag (#395) ([PR #395](https://github.com/MarineYachtRadar/mayara-server/pull/395))
- **client-examples:** add --duration load-driver mode to spoke_viewer (#396) ([PR #396](https://github.com/MarineYachtRadar/mayara-server/pull/396))

### Changed

- **agents:** require user-facing description first in issues and PRs (#373) ([PR #373](https://github.com/MarineYachtRadar/mayara-server/pull/373))
- drop magic numbers when sending Power control values (#377) ([PR #377](https://github.com/MarineYachtRadar/mayara-server/pull/377))
- consolidate NM and knot conversion constants (#381) ([PR #381](https://github.com/MarineYachtRadar/mayara-server/pull/381))
- **radar:** pre-size serialization buffer for spoke broadcasts (#394) ([PR #394](https://github.com/MarineYachtRadar/mayara-server/pull/394))
- **web:** tune permessage-deflate for radar streams (#398) ([PR #398](https://github.com/MarineYachtRadar/mayara-server/pull/398))
- **radar:** broadcast serialized spokes as Bytes, not Vec<u8> (#399) ([PR #399](https://github.com/MarineYachtRadar/mayara-server/pull/399))
- **radar:** coalesce spokes into ~1/32-revolution batches (#400) ([PR #400](https://github.com/MarineYachtRadar/mayara-server/pull/400))
- correct and expand the server description (#339) ([PR #339](https://github.com/MarineYachtRadar/mayara-server/pull/339))
- **internals:** document radar status model (#410) ([PR #410](https://github.com/MarineYachtRadar/mayara-server/pull/410))

### Fixed

- **raymarine:** decode Quantum self-test fault status (#335) ([PR #335](https://github.com/MarineYachtRadar/mayara-server/pull/335))
- **raymarine:** correct Quantum interference-rejection byte and gain-value id (#337) ([PR #337](https://github.com/MarineYachtRadar/mayara-server/pull/337))
- **clippy:** make  warning-clean and gate it in CI + pre-commit (#358) ([PR #358](https://github.com/MarineYachtRadar/mayara-server/pull/358))
- **settings:** parse_path: split on `.controls.`, route to the right radar (#367) ([PR #367](https://github.com/MarineYachtRadar/mayara-server/pull/367))
- **raymarine:** bound-check Quantum frame and RLE markers (#369) ([PR #369](https://github.com/MarineYachtRadar/mayara-server/pull/369))
- **settings:** resolve enum labels by HashMap key, not iteration index (#371) ([PR #371](https://github.com/MarineYachtRadar/mayara-server/pull/371))
- **stream:** keep throttle deadline when dropping a too-soon update (#375) ([PR #375](https://github.com/MarineYachtRadar/mayara-server/pull/375))
- **raymarine:** do not draw targets in doppler color when doppler is off (#379) ([PR #379](https://github.com/MarineYachtRadar/mayara-server/pull/379))
- **raymarine:** Add support for Quantum via WiFi (#348) ([PR #348](https://github.com/MarineYachtRadar/mayara-server/pull/348))
- **docker:** make docker/Dockerfile actually build (#391) ([PR #391](https://github.com/MarineYachtRadar/mayara-server/pull/391))
- **navdata:** keep own ship out of the AIS overlay (#408) ([PR #408](https://github.com/MarineYachtRadar/mayara-server/pull/408))

## [3.5.4] - 2026-06-02

### Added

- **gui:** gray out AIS toggle when no heading source is available (#297) ([PR #297](https://github.com/MarineYachtRadar/mayara-server/pull/297))
- **gui:** support magnetic heading with true/magnetic readout toggle (#315) ([PR #315](https://github.com/MarineYachtRadar/mayara-server/pull/315))
- surface upstream nav/token/AIS status in the radar GUI (#326) ([PR #326](https://github.com/MarineYachtRadar/mayara-server/pull/326))
- **docker:** add container healthcheck probing /signalk (#329) ([PR #329](https://github.com/MarineYachtRadar/mayara-server/pull/329))

### Changed

- **enduser:** explain heading requirement for AIS/ARPA overlays (#302) ([PR #302](https://github.com/MarineYachtRadar/mayara-server/pull/302))
- **internals:** add radar_pi comparison guide for C++ developers (#266) ([PR #266](https://github.com/MarineYachtRadar/mayara-server/pull/266))
- **building:** update feature list to match Cargo.toml (#307) ([PR #307](https://github.com/MarineYachtRadar/mayara-server/pull/307))
- **logging:** drop env_logger regex feature (#305) ([PR #305](https://github.com/MarineYachtRadar/mayara-server/pull/305))
- fix incorrect GitHub URLs in ENDUSER and BUILDING (#306) ([PR #306](https://github.com/MarineYachtRadar/mayara-server/pull/306))
- **radar:** make the idle-decode gate brand-agnostic (#321) ([PR #321](https://github.com/MarineYachtRadar/mayara-server/pull/321))

### Fixed

- **ci:** force-switch to main when committing the regenerated CHANGELOG (#280) ([PR #280](https://github.com/MarineYachtRadar/mayara-server/pull/280))
- **furuno:** detect dead control socket so first PUT after idle succeeds (#282) ([PR #282](https://github.com/MarineYachtRadar/mayara-server/pull/282))
- **furuno:** skip spoke decode in idle mode to free ~1.5 cores at idle (#284) ([PR #284](https://github.com/MarineYachtRadar/mayara-server/pull/284))
- **navdata:** exponential backoff on Signal K reconnect when no own-ship nav (#285) ([PR #285](https://github.com/MarineYachtRadar/mayara-server/pull/285))
- **arpa:** tracker, IMM, CPA and dedup improvements per design plan (#275) ([PR #275](https://github.com/MarineYachtRadar/mayara-server/pull/275))
- **gui:** plot AIS using radar heading when SignalK true heading absent (#296) ([PR #296](https://github.com/MarineYachtRadar/mayara-server/pull/296))
- **gui:** plot ARPA targets using radar heading when true heading absent (#298) ([PR #298](https://github.com/MarineYachtRadar/mayara-server/pull/298))
- **gui:** show own-ship nav and heading UI without a heading subscription (#313) ([PR #313](https://github.com/MarineYachtRadar/mayara-server/pull/313))
- **gui:** hide ON-TIME/TX-TIME when the radar does not report them (#316) ([PR #316](https://github.com/MarineYachtRadar/mayara-server/pull/316))

## [3.5.3] - 2026-05-29

### Added

- **gui:** show active renderer (webgpu/webgl) in the controls header (#252) ([PR #252](https://github.com/MarineYachtRadar/mayara-server/pull/252))
- **arpa:** emit Signal K notifications for guard-zone target acquisition (#260) ([PR #260](https://github.com/MarineYachtRadar/mayara-server/pull/260))

### Changed

- **agents:** note the GUI must use relative API/WS base paths (#272) ([PR #272](https://github.com/MarineYachtRadar/mayara-server/pull/272))

### Fixed

- **gui:** keep PPI sized to the visible viewport on mobile (#249) ([PR #249](https://github.com/MarineYachtRadar/mayara-server/pull/249))
- **gui:** exponential backoff for heading and AIS reconnects (#254) ([PR #254](https://github.com/MarineYachtRadar/mayara-server/pull/254))
- **signalk:** skip upstream servers that accept then go silent (#256) ([PR #256](https://github.com/MarineYachtRadar/mayara-server/pull/256))
- **signalk:** require own-ship navigation before trusting an upstream (#258) ([PR #258](https://github.com/MarineYachtRadar/mayara-server/pull/258))
- **signalk:** match notifications.* in subscription filter (#262) ([PR #262](https://github.com/MarineYachtRadar/mayara-server/pull/262))
- **web:** respect X-Forwarded-Proto and Host port for advertised WS URLs (#264) ([PR #264](https://github.com/MarineYachtRadar/mayara-server/pull/264))
- **gui:** don't reset canvas bitmap on transform-only redraws (#268) ([PR #268](https://github.com/MarineYachtRadar/mayara-server/pull/268))
- **gui:** address API and WebSocket URLs relative to the GUI mount (#270) ([PR #270](https://github.com/MarineYachtRadar/mayara-server/pull/270))

## [3.5.2] - 2026-05-25

### Added

- **gui:** subscribe AIS overlay to Signal K vessels.* directly (#211) ([PR #211](https://github.com/MarineYachtRadar/mayara-server/pull/211))
- **signalk:** support bearer-token auth for upstream Signal K (#227) ([PR #227](https://github.com/MarineYachtRadar/mayara-server/pull/227))
- **gui:** add VRM/EBL markers with two-color drag interaction (#239) ([PR #239](https://github.com/MarineYachtRadar/mayara-server/pull/239))
- **furuno:** draw oversampled spoke samples past the outer range ring (#241) ([PR #241](https://github.com/MarineYachtRadar/mayara-server/pull/241))

### Changed

- **furuno:** correct DRS to DRS2D in supported radars list (#204) ([PR #204](https://github.com/MarineYachtRadar/mayara-server/pull/204))
- add capturing-traffic guide and cross-links (#230) ([PR #230](https://github.com/MarineYachtRadar/mayara-server/pull/230))
- document --signalk-token / --signalk-token-file (#235) ([PR #235](https://github.com/MarineYachtRadar/mayara-server/pull/235))

### Fixed

- **furuno:** skip set_value for unsupported controls (#190) ([PR #190](https://github.com/MarineYachtRadar/mayara-server/pull/190))
- **recordings:** clean up orphaned .upload files at startup (#192) ([PR #192](https://github.com/MarineYachtRadar/mayara-server/pull/192))
- **gui:** inscribe PPI in canvas so full range is visible (#200) ([PR #200](https://github.com/MarineYachtRadar/mayara-server/pull/200))
- **furuno:** clamp spoke alignment overshoot on last sweep (#202) ([PR #202](https://github.com/MarineYachtRadar/mayara-server/pull/202))
- **gui:** keep guard-zone buttons inside the card on narrow panels (#212) ([PR #212](https://github.com/MarineYachtRadar/mayara-server/pull/212))
- **deps:** migrate to tokio-graceful-shutdown 0.19 closure API (#215) ([PR #215](https://github.com/MarineYachtRadar/mayara-server/pull/215))
- **deps:** use system-configuration's core-foundation re-export (#218) ([PR #218](https://github.com/MarineYachtRadar/mayara-server/pull/218))
- **macos:** handle Option return from SCDynamicStoreBuilder::build (#221) ([PR #221](https://github.com/MarineYachtRadar/mayara-server/pull/221))
- **raymarine:** prime command_sender at discovery so Quantum wired wakes without an MFD (#232) ([PR #232](https://github.com/MarineYachtRadar/mayara-server/pull/232))
- **web:** send Cache-Control: no-cache on embedded GUI assets (#237) ([PR #237](https://github.com/MarineYachtRadar/mayara-server/pull/237))
- **gui:** round VRM/EBL distance readout to navigator-useful precision (#243) ([PR #243](https://github.com/MarineYachtRadar/mayara-server/pull/243))

## [3.5.0] - 2026-05-09

### Added

- **furuno:** add anti-jamming filter control (0xE8) (#102) ([PR #102](https://github.com/MarineYachtRadar/mayara-server/pull/102))
- **replay:** pcap replay infrastructure for all radar brands (#99) ([PR #99](https://github.com/MarineYachtRadar/mayara-server/pull/99))
- **furuno:** 252-level palette, Tile echo decoder, and EchoFormat control (#108) ([PR #108](https://github.com/MarineYachtRadar/mayara-server/pull/108))
- **navico:** scanner type identification, capability bitmasks, and deferred radar visibility (#116) ([PR #116](https://github.com/MarineYachtRadar/mayara-server/pull/116))
- **navdata:** seed --static-position for real radars (#119) ([PR #119](https://github.com/MarineYachtRadar/mayara-server/pull/119))
- **furuno:** wire 3-band Target Analyzer Doppler format into wire_to_legend (#131) ([PR #131](https://github.com/MarineYachtRadar/mayara-server/pull/131))
- **furuno:** add NND file replay support (#133) ([PR #133](https://github.com/MarineYachtRadar/mayara-server/pull/133))
- **koden:** add Koden RADARpc radar support (#134) ([PR #134](https://github.com/MarineYachtRadar/mayara-server/pull/134))
- **navdata:** add Signal K discovery protocol and WebSocket transport (#43) ([PR #43](https://github.com/MarineYachtRadar/mayara-server/pull/43))
- **recording:** faithful playback with source brand identity (#168) ([PR #168](https://github.com/MarineYachtRadar/mayara-server/pull/168))

### Changed

- **furuno:** add FAR radar setup guide (#85) ([PR #85](https://github.com/MarineYachtRadar/mayara-server/pull/85))
- **contributing:** add workflow guide, CodeRabbit config, scoped changelog (#95) ([PR #95](https://github.com/MarineYachtRadar/mayara-server/pull/95))
- add end-user guide, brand setup pages, and restructure documentation (#113) ([PR #113](https://github.com/MarineYachtRadar/mayara-server/pull/113))
- reduce pub visibility to pub(crate) and fix warnings (#123) ([PR #123](https://github.com/MarineYachtRadar/mayara-server/pull/123))
- rename PixelToBlob to WireToLegend (#125) ([PR #125](https://github.com/MarineYachtRadar/mayara-server/pull/125))
- **furuno:** clarify DRS4W network setup and model identification (#129) ([PR #129](https://github.com/MarineYachtRadar/mayara-server/pull/129))
- **examples:** add Python ARPA/MARPA target viewer (#146) ([PR #146](https://github.com/MarineYachtRadar/mayara-server/pull/146))
- add new-brand guide and fix markdown formatting (#150) ([PR #150](https://github.com/MarineYachtRadar/mayara-server/pull/150))

### Fixed

- prefer spoke heading over stale global heading in antenna offset (#82) ([PR #82](https://github.com/MarineYachtRadar/mayara-server/pull/82))
- **emulator:** propagate RangeUnits set_value errors (#83) ([PR #83](https://github.com/MarineYachtRadar/mayara-server/pull/83))
- **stream:** dedupe per-client radar metadata tracking (#87) ([PR #87](https://github.com/MarineYachtRadar/mayara-server/pull/87))
- **stream:** handle navigation and target paths in desubscribe (#88) ([PR #88](https://github.com/MarineYachtRadar/mayara-server/pull/88))
- **furuno:** restore DRS4W short ranges (1/8, 1/4, 1/2 NM) (#93) ([PR #93](https://github.com/MarineYachtRadar/mayara-server/pull/93))
- **cliff:** anchor CodeRabbit-fixup skip rules to commit subject (#96) ([PR #96](https://github.com/MarineYachtRadar/mayara-server/pull/96))
- **furuno:** handle 0x7D as radar alarm, not DRS4W heartbeat (#100) ([PR #100](https://github.com/MarineYachtRadar/mayara-server/pull/100))
- **furuno:** handle 0xAF as ARPA alarm, not heartbeat (#101) ([PR #101](https://github.com/MarineYachtRadar/mayara-server/pull/101))
- **furuno:** sqrt echo curve for DRS4W low-power radars (#111) ([PR #111](https://github.com/MarineYachtRadar/mayara-server/pull/111))
- **network:** remove overly strict broadcast address assertion (#118) ([PR #118](https://github.com/MarineYachtRadar/mayara-server/pull/118))
- **arpa:** stop flooding broadcast channel with per-blob target updates (#120) ([PR #120](https://github.com/MarineYachtRadar/mayara-server/pull/120))
- **garmin:** add warmup time control and fix formatting (#135) ([PR #135](https://github.com/MarineYachtRadar/mayara-server/pull/135))
- **koden:** remove unused fields to silence dead_code warnings (#142) ([PR #142](https://github.com/MarineYachtRadar/mayara-server/pull/142))
- **target:** wrap negative guard-zone angles (#144) ([PR #144](https://github.com/MarineYachtRadar/mayara-server/pull/144))
- **controls:** round instead of truncate in value conversions (#151) ([PR #151](https://github.com/MarineYachtRadar/mayara-server/pull/151))
- **gui:** replace Auto button with toggle switch (#154) ([PR #154](https://github.com/MarineYachtRadar/mayara-server/pull/154))
- **gui:** convert user units to SI in do_change (#158) ([PR #158](https://github.com/MarineYachtRadar/mayara-server/pull/158))
- **gui:** show feedback when heading missing in acquire mode (#159) ([PR #159](https://github.com/MarineYachtRadar/mayara-server/pull/159))
- **gui:** apply min/max/step to numeric controls (#157) ([PR #157](https://github.com/MarineYachtRadar/mayara-server/pull/157))
- **furuno:** rebuild wire-to-legend LUT after legend reshape (#165) ([PR #165](https://github.com/MarineYachtRadar/mayara-server/pull/165))
- **furuno:** defer spoke decode until Target Analyzer state is known (#167) ([PR #167](https://github.com/MarineYachtRadar/mayara-server/pull/167))

## [3.4.2] - 2026-04-10

### Added

- **recording:** Re-implement radar recording and playback ([PR #33](https://github.com/MarineYachtRadar/mayara-server/pull/33))
- add Docker setup with CI and production hardening
- add optional TLS support
- **arpa:** require 4 updates for promotion, revolution-based deletion, dedup
- **arpa:** strong-return blobs, Doppler auto-track, ClearTargets command
- **arpa:** persist doppler_auto_track setting across restarts
- **furuno:** add DRS4W model detection
- **emulator:** loop simulation when targets leave radar range (closes #38)
- **web:** listen on IPv6 dual-stack socket for IPv4+IPv6 support
- **furuno:** add range units support for NM and km modes
- **furuno:** add dual range support for NXT models
- **furuno:** add per-model capabilities, tuning, and new command IDs
- **furuno:** add timed idle (watchman) controls for NXT radars
- **furuno:** add DRS4W full spoke support (#48)
- **navico:** add antenna offset controls (forward/starboard)
- **radar:** apply antenna offset to spoke positions
- **garmin:** comprehensive Garmin radar support
- **furuno:** display current pulse width from radar
- **furuno:** API support current pulse width from radar ([PR #71](https://github.com/MarineYachtRadar/mayara-server/pull/71))
- **furuno:** send guard zone geometry to radar hardware
- **furuno:** send guard zone geometry to radar hardware ([PR #70](https://github.com/MarineYachtRadar/mayara-server/pull/70))
- **furuno:** add STC curve controls for sea clutter suppression (#74) ([PR #74](https://github.com/MarineYachtRadar/mayara-server/pull/74))

### Changed

- **api:** unwrap /radars response, remove version wrapper
- **agents:** require CHANGELOG entry for each change
- **docker:** add deployment instructions for Docker
- **furuno:** clarify start_data_socket control flow
- **furuno:** simplify run() retry loop
- **target:** include result in blob processing log
- update USAGE.md for navigation address formats
- replace 2*PI with TAU
- add ARPA target tracking overview
- **furuno:** add wire protocol reference and dual range architecture
- **furuno:** add TCP command reference and convert capture files
- **furuno:** update research docs with live DRS4D-NXT findings
- **furuno:** add source attribution and dual range pcap capture
- **target:** use detector-wide spatial index for blob adjacency
- **changelog:** add Furuno DRS4D-NXT image quality fixes
- **navico:** replace fixed beacon structs with dynamic parser
- **navico:** rename state packet structs to match NRP protocol names
- **navico:** collect protocol constants in a dedicated module
- **furuno:** consolidate protocol constants into protocol.rs
- **furuno:** consolidate protocol constants into protocol.rs #68 ([PR #68](https://github.com/MarineYachtRadar/mayara-server/pull/68))
- **agents:** add CR review and test requirements before PR

### Fixed

- **openapi:** align schema names and readOnly fields with openApi.ts
- Show all IPv4 addresses per interface in Interfaces API
- **api:** correct HTTP status codes and improve error messages
- return 404 for NoSuchRadar and InvalidControlId errors
- TLS compatibility for WebSocket URLs and handlers
- make TLS certificate bypass opt-in in client examples
- **ws:** resume spokes stream on broadcast lag instead of disconnecting
- **navico:** accept 0xc2 as valid spoke status (#27)
- **docker:** add writable mount for recordings data directory
- **furuno:** retry spoke data sockets on creation failure ([PR #44](https://github.com/MarineYachtRadar/mayara-server/pull/44))
- **controls:** set timestamps on all control value changes
- **controls:** skip button controls in state broadcasts
- **controls:** prevent duplicate broadcasts for unchanged values
- **spoke:** decouple blob detection from spoke broadcasting
- **navico:** use correct nibble in doppler lookup table
- **spoke:** validate pixel values against full legend size
- **gui:** show disconnected state and fix standby overlay
- **replay:** allow target controls to be set in replay mode
- **gui:** correct target acquire endpoint URL
- **target:** increase max blob size to 1000m
- **controls:** handle all target controls in process_control_update
- **spoke:** broadcast heading from spoke data for GUI
- **navdata:** convert NMEA HDT heading to radians
- **navdata:** validate heading and COG range
- **gui:** log heading changes and loss
- **nmea:** convert VTG COG from degrees to radians
- **tracker:** use Kalman SOG for turn rejection speed gate
- **furuno:** accept non-NM range display units
- **gui:** handle do_change before control state is received from server
- **gui:** clear known targets when radar goes to disconnected state
- **spoke:** replace panic with error log in pixel validation
- **spoke:** replace panic with error log in pixel validation
- **navico:** accept HALO20+ spoke status 0xC2
- **gui:** avoid DISCONNECTED flash when spoke stream restarts in Firefox
- **network:** set IP_MULTICAST_IF for reliable multicast on multi-homed hosts
- **raymarine:** add main bang suppression control for HD models (fixes #35)
- **recordings:** add missing upload endpoint
- **recordings:** add missing upload endpoint ([PR #45](https://github.com/MarineYachtRadar/mayara-server/pull/45))
- **furuno:** correct spoke frame header field extraction
- **furuno:** correct dual range spoke routing and header parsing
- **furuno:** correct drid field positions for dual range commands
- **furuno:** pad short spokes and correct drid field positions
- **furuno:** stretch DRS4W spokes to FURUNO_SPOKE_LEN
- **range:** classify 125m as metric so it doesn't pollute the nautical list
- **furuno:** size FURUNO_SPOKE_LEN for DRS4D-NXT sweep_len=884
- **webui:** count unique angles in Reduce processor calibration
- **target:** circular arithmetic for blob spoke extent and center
- **web:** use numeric input for meter and degree controls
- **navico:** use i32 (not u16) for antenna height
- **navico:** align HALO heading/nav transmission with real MFDs
- **navico:** align HALO heading/nav/speed transmission with radar_pi
- **furuno:** DRS4W per-wire-index effective sample count
- **furuno:** use header scale field for spoke-to-range mapping
- **furuno:** apply 2x software gain for DRS4W/DRS echo intensity
- **furuno:** preserve control state when updating definitions at model detection
- **furuno:** handle auto-only control requests and address CR feedback
- **furuno:** restrict DRS4W range table to hardware-supported ranges
- **furuno:** restrict DRS4W range table to hardware-supported ranges #67 ([PR #67](https://github.com/MarineYachtRadar/mayara-server/pull/67))
- **furuno:** guard length check on $N70 guard status notification
- **ci:** use PR for changelog commit to respect branch protection (#73) ([PR #73](https://github.com/MarineYachtRadar/mayara-server/pull/73))
- **ci:** fall back to immediate merge when auto-merge not needed (#77) ([PR #77](https://github.com/MarineYachtRadar/mayara-server/pull/77))

[3.13.2]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.13.1...v3.13.2
[3.13.1]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.13.0...v3.13.1
[3.13.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.12.5...v3.13.0
[3.12.5]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.12.4...v3.12.5
[3.12.4]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.12.3...v3.12.4
[3.12.3]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.12.2...v3.12.3
[3.12.2]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.12.1...v3.12.2
[3.12.1]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.12.0...v3.12.1
[3.12.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.11.0...v3.12.0
[3.11.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.10.0...v3.11.0
[3.10.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.9.0...v3.10.0
[3.9.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.8.1...v3.9.0
[3.8.1]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.8.0...v3.8.1
[3.8.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.7.0...v3.8.0
[3.7.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.6.0...v3.7.0
[3.6.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.5.4...v3.6.0
[3.5.4]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.5.3...v3.5.4
[3.5.3]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.5.2...v3.5.3
[3.5.2]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.5.1...v3.5.2
[3.5.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.4.2...v3.5.0
[3.4.2]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.4.1...v3.4.2



## [3.4.1]

### Added

- Optional TLS support (`--tls-cert` and `--tls-key` flags) (#36, #37)
- Furuno DRS4W model detection and full spoke support (#48)
- ARPA target tracking documentation (`docs/arpa.md`)
- Furuno range units support: Nautical (NM) and Metric (km) modes with per-model range tables
- Furuno dual range support for NXT models: two independent radar instances (Range A/B) with shared TCP/UDP connections
- Furuno per-model capability system: controls are now enabled based on the detected radar model
- Furuno tuning control (auto/manual) for all models that support it
- New Furuno command IDs: PulseWidth, Tune, TrailMode, RingSuppression, Heartbeat, NN3Command
- Timed idle (watchman) controls for Furuno NXT radars: on/off toggle and transmit period
- Navico HALO antenna offset controls (forward/starboard) — read from StateProperties (0xC406) and settable via 0xC130 tag 4
- Navico spoke positions are now adjusted by the antenna offset (rotated by vessel heading) so ARPA targets appear at the antenna's actual ground position
- Navico protocol constants collected in a dedicated `protocol.rs` module with named opcode/command/multicast constants

### Changed

- Navico beacon parsing uses dynamic device/service format for all models (BR24, 3G, 4G, HALO) — replaces the previous fixed-size struct discrimination by length
- Navico state packet structs renamed to match the NRP protocol names (StateMode, StateSetup, StateConfig, StateFeatures, StateProperties, StateInstallation)
- Navico antenna height now uses i32 (was u16) — matches the wire protocol and supports heights >65 m
- Navico HALO heading/navigation/speed transmitter rewritten to match the radar_pi reference implementation: correct heading scale (0..0xF800 = 0..360°), correct SOG units (cm/s for navigation, dm/s for speed), separate timers per packet type (heading 100 ms, navigation 250 ms, speed 250 ms), 10-second listen-and-defer timeout
- GUI uses numeric input instead of sliders for meter and degree valued controls
- Emulator loops continuously: boat and targets reverse course when targets leave radar range, then turn back at the starting position (closes #38)
- Web server listens on IPv6 dual-stack socket, accepting both IPv4 and IPv6 connections
- WebSocket URLs use `wss://` scheme when TLS is enabled
- Client examples accept `--insecure`/`-k` flag for self-signed certificates (opt-in, no longer default)

### Fixed

- Target tracker pegged one CPU core on noisy feeds: the blob detector now uses a single detector-wide `(spoke, pixel) -> blob id` spatial index, so adjacency and contour lookups are O(1) in both blob size and number of active blobs
- Target tracker reported wrong size and center for blobs spanning spoke 0: `BlobInProgress` tracked spoke extents with linear min/max, so a wrap-around blob would report a center on the opposite side of the revolution and a size covering nearly the whole circle. Replaced with on-demand smallest-covering-arc computation that handles the circular spoke domain correctly (#58)
- Furuno DRS4D-NXT: raised FURUNO_SPOKE_LEN from 883 to 1024 — the DRS4D-NXT reports sweep_len=884, so each spoke's last sample overflowed into the next angle's slot and produced a slowly rotating ring/moiré pattern on the PPI
- Furuno DRS4D-NXT: Reduce processor calibration now counts unique angles — the radar sends each angle twice in consecutive sweeps, so the old count was roughly 2× the true unique-angle count and left every other reduced-buffer slot empty, producing tangential striping across rendered targets
- Furuno range zoom was stuck at 1/16 NM (116m) after the closest-match `lookup_wire_index` change: the 125m km-table entry was misclassified as nautical by the metric heuristic and polluted the nautical range list, so zooming out from 116m sent 125m which then mapped back to wire index 21 (116m) — a no-op. 125m is now special-cased as metric
- Furuno dual range: Route TCP report responses (Status, Gain, Sea, Rain, Tune) to the correct range (A or B) based on dual_range_id in the response
- Furuno dual range: correct drid field positions for all per-range commands (Status, Gain, Sea, Rain) — verified against live Wireshark captures
- Furuno dual range: Range response now correctly reads unit from field 1 (was field 2, which is actually drid)
- Furuno spoke header: dual_range_id is at byte 15 bit 6 (was incorrectly at byte 11 bits 6-7, which are always 0b11)
- Furuno dual range: Range B spoke interleaving is no longer auto-activated at init; it starts after the first explicit Range B range command sent by the client
- Furuno tune control max increased from 100 to 2000 to accommodate raw radar values
- Furuno DRS4W: pad short spokes to sweep_len — compressed data on compact WiFi radars can produce fewer samples than expected (#48)
- Furuno spoke distance rendering: use the `scale` field from the UDP frame header (bytes 14-15) as the effective sample count instead of `sweep_len`. The radar always transmits `sweep_len` total samples but only the first `scale` of them cover the configured display range — using `sweep_len` caused targets to render at `scale/sweep_len` (~56%) of their true radial distance on all Furuno models (#48)
- Furuno DRS4W/DRS echo intensity: apply 2× software gain to compensate for the lower raw echo values produced by low-power magnetron antennas (max ~124 vs NXT's ~252), so the full color palette (blue→green→yellow→red) is utilised instead of only the lower half (#48)
- Furuno Gain/Sea/Rain control definitions now preserve runtime state (value, auto) when updated at model-detection time
- Furuno dual range: Range B ModelName is now vendor-accurate (the " B" suffix is only in UserName)
- Furuno spoke header: heading_valid now correctly read from byte 11 bit 5 (was reading byte 15 bits 4-5)
- Furuno spoke header: range wire index masked to 6 bits, angle/heading masked to 13 bits
- Furuno frequent heartbeat ($NAF) and NN3 diagnostic ($NF5) messages no longer cause log noise
- Raymarine HD main bang suppression control was missing, causing error in logs (#35)
- Multicast reception on multi-homed interfaces (multiple IPs on one NIC) (#51)
- Furuno range report no longer rejects radars set to km or sm display units
- All control values now include timestamps in state broadcasts
- Button controls (clearTrails, clearTargets) no longer sent in state broadcasts
- Unchanged control values no longer re-broadcast to clients
- Blob detection no longer blocks spoke broadcasting to clients
- Navico doppler lookup used wrong nibble for HighBoth mode
- Spoke pixel validation checks full legend size, not just normal colors
- Spoke pixel validation no longer panics in debug builds, logs error and clamps instead
- GUI shows "DISCONNECTED" when server connection is lost
- GUI standby overlay always shows ON-TIME/TX-TIME
- GUI WebSocket reconnect no longer creates duplicate connections
- Target controls (guard zones, exclusion zones) are writable in replay mode
- GUI target acquire used wrong REST endpoint URL
- Guard zones, exclusion rects, and other target controls returned 400 despite succeeding
- NMEA HDT heading was sent in degrees instead of radians
- NMEA VTG COG was sent in degrees instead of radians
- Slow/stationary targets repeatedly lost and reacquired due to turn rejection using noisy measured speed instead of Kalman-estimated speed
- Targets now require 4 updates before being promoted to tracking and displayed, reducing noise from clutter blobs
- Large vessels no longer produce multiple duplicate tracks; young targets within 100m are merged at each revolution end
- Lost targets deleted after 4 revolutions (was 30s); stationary targets after 10 revolutions
- Blob detection now requires strong return (not medium) and at least 25 pixels to suppress wave/clutter arcs
- Doppler-approaching targets tracked everywhere when doppler_auto_track is enabled, not only inside guard zones
- clearTargets button now actually clears all targets immediately from both backend and GUI
- doppler_auto_track setting is now persisted across restarts
- GUI do_change no longer crashes with TypeError when a control is changed before its state is received from the server
- GUI clears all displayed targets when radar connection is lost
- GUI showed DISCONNECTED in Firefox after server restart due to unnecessary state reset when spoke stream reconnect triggered a redundant state stream reconnect
- Heading extracted from spoke data for GUI when no external heading source available
- Furuno spoke data sockets retry on failure instead of silently staying dead
- Recording file upload from the GUI (add missing `POST /recordings/files/upload` route)
- Accept 0xc2 as valid Navico spoke status for HALO20+ compatibility (#27)
- Move inline `display: none` style to CSS for WebGPU warning element
- `NoSuchRadar` returns 404 (was 500), response includes list of valid radar IDs
- `InvalidControlId` returns 404 (was 400/500)
- Unmatched `/signalk/` paths return 404 with list of all valid API endpoints (generated from OpenAPI spec)
- Empty spoke messages no longer broadcast to WebSocket clients
- Spoke WebSocket stream no longer disconnects on broadcast lag (#31)

### Removed

- Duplicate protobuf.js library copies in `web/imports/` and `web/protobuf/` (only `web/gui/protobuf/` is used)

## [3.4.0]

### Changed

- **API version bumped to 3.2.0** (Signal K Radar API)
- `GET /signalk/v2/api/vessels/self/radars` returns bare radar map (removed `version`/`radars` wrapper)
- All REST endpoints now return unwrapped responses — no wrapper on any endpoint
- OpenAPI schema: `allowed`, `error`, and `timestamp` fields on ControlValue marked `readOnly`
- OpenAPI schema: renamed `RadarApiV3` to `RadarInfo`, `ArpaTargetApi` to `ArpaTarget`

### Removed

- `RadarsResponse`, `FullSignalKResponse`, and `wrap_response()` — no longer needed

## [3.3.0]

### Added

- `timestamp` field on control values, set whenever a value changes
- `hasSparseSpokes` capability field
- `GET /quit` endpoint for clean server shutdown
- `GET /signalk` endpoint for Signal K service discovery
- `SIGNALK_RADAR_API_VERSION` constant in `Cargo.toml [package.metadata]`, used at compile time
- Docker support: Dockerfile, Dockerfile.ci, docker-compose.yml, GitHub Actions workflow for multi-arch builds (#28)
- Integration test suite: 18 REST API tests and 10 WebSocket stream tests
- `tests/run-integration.sh` to start emulator, run all tests, and stop server
- `make test` now runs full integration tests against the emulator
- Client examples: Python, JavaScript, and Bash (`client-examples/`)
- `CLIENT.md` documenting the client examples
- Server logs PID on startup for test harness
- OpenAPI spec version patched at runtime from `SIGNALK_RADAR_API_VERSION`
- Network IPv4 requirements documented in USAGE.md

### Changed

- **API version bumped to 3.1.0** (Signal K Radar API)
- `GET /` redirects to `/gui/` instead of content-negotiating HTML vs JSON
- `GET /signalk` serves the endpoints JSON (moved from `/`)
- Unwrapped REST responses for consistency:
  - `GET .../interfaces` returns bare `InterfaceApi` instead of `{ version, radars: { interfaces: ... } }`
  - `GET .../{id}/capabilities` returns bare `Capabilities` instead of `{ version, radars: { id: { capabilities: ... } } }`
  - `GET .../{id}/controls` returns bare controls map instead of `{ version, radars: { id: { controls: ... } } }`
  - `GET .../{id}/controls/{control_id}` returns bare `ControlValue` (unchanged, was already unwrapped)
  - `GET .../{id}/targets` returns bare array instead of `{ timestamp, targets: [...] }`
- Only `GET /signalk/v2/api/vessels/self/radars` retains the `{ version, radars }` wrapper
- Renamed `lastChanged` to `timestamp` on control values
- GUI `api.js` and `mayara.js` updated for unwrapped responses
- Updated link to releases page in USAGE.md (#25)

### Removed

- Dead code cleanup

### Fixed

- Emulator `/interfaces` endpoint returns empty JSON instead of error text

## [3.2.0]

### Fixed

- Fix recursive call of error handler (#23)

### Added

- Garmin support for old Garmin radars (HD, xHD) (#21)

## [3.1.0]

First semver version. From here on all additions and fixes will be
logged as GitHub issues.

### Added

- Target tracking

## Versions

[3.4.1]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.4.0...v3.4.1
[3.4.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.3.0...v3.4.0
[3.3.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.2.0...v3.3.0
[3.2.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.1.0...v3.2.0
[3.1.0]: https://github.com/MarineYachtRadar/mayara-server/compare/v3.0.0...v3.1.0
