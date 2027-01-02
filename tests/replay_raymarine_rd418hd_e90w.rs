#![cfg(feature = "pcap-replay")]

//! Integration test: replay an RD418HD radome behind an E90W.
//!
//! This radome announces itself with a 54-byte "Digital Radar" identity
//! beacon (subtype 0x0a), two bytes shorter than the usual 56. Replaying it
//! must still discover the radar from that beacon (issue #928).

use mayara::radar::Power;
use mayara::radar::settings::ControlId;
mod common;

use mayara::{Cli, replay};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;
use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle, Toplevel};

fn test_args() -> Cli {
    Cli {
        verbose: <clap_verbosity_flag::Verbosity<clap_verbosity_flag::InfoLevel>>::default(),
        port: 0,
        tls_cert: None,
        tls_key: None,
        parent: None,
        share: false,
        interface: None,
        brand: Some(mayara::Brand::Raymarine),
        targets: mayara::TargetMode::None,
        navigation_address: None,
        nmea0183: false,
        output: false,
        replay: false,
        pcap: Some("fixture".to_string()),
        // Loop the fixture: the radar only exists once discovery has run, so a
        // test that subscribes then would otherwise find the dispatcher
        // already finished and never see a spoke.
        repeat: true,
        fake_errors: false,
        allow_wifi: false,
        stationary: false,
        static_position: None,
        multiple_radar: false,
        openapi: false,
        transmit: false,
        accept_invalid_certs: false,
        signalk_token: None,
        signalk_token_file: None,
        emulator: false,
        emulator_sparse_spokes: false,
        emulator_spokes: 2048,
        emulator_spoke_len: 1024,
        emulate: None,
        emulate_radar: None,
        emulator_land: None,
        emulator_marks: None,
        merge_targets: false,
        no_websocket_compression: false,
        mdns_hostname: None,
        no_telemetry: false,
        no_mdns: true,
        pcap_max_time: None,
    }
}

#[tokio::test]
async fn replay_raymarine_rd418hd_e90w() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pcap")
        .join("raymarine-rd418hd-e90w.pcap.gz");
    if !fixture.exists() {
        panic!(
            "Fixture not found: {}. Run: cargo run --features pcap-replay --example generate-fixtures",
            fixture.display()
        );
    }

    replay::init(&fixture).expect("init replay");
    replay::set_instant_timing();
    let args = test_args();

    Toplevel::new(async move |s: &mut SubsystemHandle| {
        let (radars, _) = mayara::start_session(s, args).await;

        s.start(SubsystemBuilder::new(
            "test",
            async move |subsys: &mut SubsystemHandle| {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                loop {
                    let keys = radars.get_keys();
                    if !keys.is_empty() {
                        let key = &keys[0];
                        let info = radars.get_by_key(key).expect("radar info");
                        let power = info
                            .controls
                            .get(&ControlId::Power)
                            .and_then(|c| c.value())
                            .and_then(|v| v.as_f64());

                        // The radome transmits throughout the capture
                        if info.controls.model_name() == Some("RD418HD".to_string())
                            && !info.ranges.all.is_empty()
                            && power == Some(Power::Transmit as i32 as f64)
                        {
                            // The key comes from the link_id in the 54-byte
                            // identity beacon (0xb9402e20). The "A" is for
                            // the first of its two ranges: the radar was
                            // held back until its features report told of
                            // the dual range bit, and only then shown.
                            assert_eq!(key, "ray2e20A");
                            assert!(radars.get_by_key("ray2e20").is_none());
                            assert_eq!(info.brand, mayara::Brand::Raymarine);
                            // The radar's own settings, from the block of the
                            // range in use in the HD status report.
                            let gain = info.controls.get(&ControlId::Gain).expect("gain");
                            assert_eq!((gain.value, gain.auto), (Some(65.), Some(false)));
                            let sea = info.controls.get(&ControlId::Sea).expect("sea");
                            assert_eq!((sea.value, sea.auto), (Some(10.), Some(false)));
                            // Offered because the features report has the 48 RPM
                            // bit, and on in this capture.
                            let scan_speed = info.controls.get(&ControlId::ScanSpeed);
                            assert_eq!(scan_speed.and_then(|c| c.value), Some(1.));
                            assert_eq!(info.serial_no.as_deref(), Some("7164511"));
                            assert_eq!(info.spokes_per_revolution, 2048);
                            assert_eq!(info.max_spoke_len, 1024);
                            assert_eq!(
                                info.report_addr,
                                SocketAddrV4::new(Ipv4Addr::new(224, 98, 178, 226), 2572)
                            );
                            assert_eq!(
                                info.send_command_addr,
                                SocketAddrV4::new(Ipv4Addr::new(10, 3, 21, 151), 2573)
                            );
                            let spokes = common::collect_spokes(
                                &info,
                                info.spokes_per_revolution as usize,
                                Duration::from_secs(10),
                            )
                            .await;
                            common::assert_spokes(&info, &spokes);

                            // Range B is beside it. Dual range is off in this
                            // capture: range B has its own settings from the
                            // status report, all the spokes are range A's,
                            // and range B stands by while the radar transmits.
                            assert_eq!(info.dual.as_deref(), Some("A"));
                            assert!(info.controls.user_name().ends_with(" A"));
                            let b = radars.get_by_key("ray2e20B").expect("range B");
                            assert_eq!(b.dual.as_deref(), Some("B"));
                            assert_eq!(b.controls.model_name().as_deref(), Some("RD418HD"));
                            assert_eq!(b.ranges.all.len(), info.ranges.all.len());
                            let standby = Some(Power::Standby as i32 as f64);
                            while b.controls.get(&ControlId::Power).and_then(|c| c.value) != standby
                            {
                                assert!(
                                    tokio::time::Instant::now() < deadline,
                                    "range B should stand by while dual range is off"
                                );
                                tokio::time::sleep(Duration::from_millis(100)).await;
                            }
                            let gain = b.controls.get(&ControlId::Gain).expect("gain");
                            assert!(gain.value.is_some(), "range B reads its own block");
                            assert!(b.controls.get(&ControlId::ScanSpeed).is_none());

                            break;
                        }
                    }
                    if tokio::time::Instant::now() > deadline {
                        panic!("Timeout: no RD418HD transmitting within 5 seconds");
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }

                subsys.request_shutdown();
                Ok::<(), miette::Report>(())
            },
        ));
    })
    .handle_shutdown_requests(Duration::from_millis(2000))
    .await
    .expect("toplevel");
}
