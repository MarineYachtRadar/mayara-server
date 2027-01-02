#![cfg(feature = "pcap-replay")]

//! Integration test: replay Navico HALO20+ pcap fixture.
//!
//! Verifies that replaying the fixture through the full pipeline
//! detects the radar with the correct brand, model, and capabilities.

mod common;

use mayara::radar::settings::ControlId;
use mayara::{Cli, replay};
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
        brand: Some(mayara::Brand::Navico),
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
async fn replay_navico_halo20plus() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pcap")
        .join("navico-halo20plus.pcap.gz");
    if !fixture.exists() {
        panic!(
            "Fixture not found: {}. Run: cargo run --features pcap-replay --example generate-fixtures",
            fixture.display()
        );
    }

    let _ = env_logger::builder().is_test(true).try_init();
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

                        // Wait until the model has been identified
                        if info.controls.model_name().is_some() && !info.ranges.all.is_empty() {
                            assert!(key.starts_with("nav"), "expected Navico key, got: {}", key);
                            assert_eq!(info.brand, mayara::Brand::Navico);
                            assert_eq!(info.controls.model_name().unwrap(), "HALO20+");
                            // Its capability report flags both as unavailable
                            for id in [
                                ControlId::TargetBoost,
                                ControlId::LocalInterferenceRejection,
                            ] {
                                assert!(!info.controls.contains_key(&id), "{id} is offered");
                            }
                            assert!(info.doppler, "HALO20+ should support Doppler");
                            // Custom, Harbor, Offshore, Weather and Bird, as a B&G Zeus3 offers
                            assert_eq!(
                                common::valid_values(&info, &ControlId::Mode),
                                [0, 1, 2, 4, 5]
                            );
                            assert_eq!(info.spokes_per_revolution, 2048);
                            // Off, Low, Medium and High: the capability report does not limit it
                            assert_eq!(
                                common::valid_values(&info, &ControlId::TargetExpansion),
                                [0, 1, 2, 3]
                            );
                            let spokes = common::collect_spokes(
                                &info,
                                info.spokes_per_revolution as usize,
                                Duration::from_secs(10),
                            )
                            .await;
                            common::assert_spokes(&info, &spokes);
                            // This capture carries HALO heading info.
                            common::assert_heading_present(&info, &spokes);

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
