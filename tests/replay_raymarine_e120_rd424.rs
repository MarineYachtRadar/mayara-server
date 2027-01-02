#![cfg(feature = "pcap-replay")]

//! Integration test: replay a Raymarine E120 Classic sharing an RD424.
//!
//! The fixture (MarineYachtRadar/mayara-server#926) is an E-Series Classic
//! MFD publishing a cabled analogue RD424 radome over SeaTalkHS. Unlike the
//! E120 in #579 its identity beacon carries subtype 0x00, which mayara used
//! to discard, so every address beacon after it was dropped and the radar
//! never appeared. Replaying it must discover the radar, identify it as a
//! SeaTalkHS radar and deliver a revolution of spokes.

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
async fn replay_raymarine_e120_rd424() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pcap")
        .join("raymarine-e120-rd424.pcap.gz");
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

                        if info.controls.model_name() == Some("SeaTalkHS".to_string())
                            && !info.ranges.all.is_empty()
                        {
                            assert_eq!(info.brand, mayara::Brand::Raymarine);
                            assert_eq!(
                                info.report_addr,
                                SocketAddrV4::new(Ipv4Addr::new(224, 29, 148, 101), 2564)
                            );
                            assert_eq!(
                                info.send_command_addr,
                                SocketAddrV4::new(Ipv4Addr::new(10, 0, 236, 163), 2057),
                                "the command port radar_pi drives this radar on"
                            );
                            let spokes = common::collect_spokes(
                                &info,
                                info.spokes_per_revolution as usize,
                                Duration::from_secs(10),
                            )
                            .await;
                            common::assert_spokes(&info, &spokes);

                            break;
                        }
                    }
                    if tokio::time::Instant::now() > deadline {
                        panic!("Timeout: no radar detected within 5 seconds");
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
