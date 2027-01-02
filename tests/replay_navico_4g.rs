#![cfg(feature = "pcap-replay")]

//! Integration test: replay Navico 4G pcap fixture.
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
async fn replay_navico_4g() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pcap")
        .join("navico-4g.pcap.gz");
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
                            assert_eq!(info.controls.model_name().unwrap(), "4G");
                            for id in [
                                ControlId::TargetBoost,
                                ControlId::LocalInterferenceRejection,
                            ] {
                                assert!(info.controls.contains_key(&id), "a 4G has {id}");
                            }
                            assert!(!info.doppler, "4G should not support Doppler");
                            assert_eq!(info.spokes_per_revolution, 2048);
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

                // The 4G beacon advertises two scanners. Replay keeps only
                // range A (see SharedRadars::add), but that instance must
                // carry the dual-range antenna data.
                let a = radars.get_by_key("nav2452A").expect("range A discovered");
                assert!(a.dual_range, "4G should be dual-range capable");
                assert_eq!(a.dual.as_deref(), Some("A"));
                // A 4G chooses between Harbor and Offshore auto sea clutter
                // through Sea State (#950). Range A's sea is manual here; the
                // captured Harbor is range B's, which replay drops.
                assert!(a.controls.get(&ControlId::SeaState).is_some());
                // Discovery comes before the first report, which sets auto
                let report_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                let sea_auto = loop {
                    let auto = a.controls.get(&ControlId::Sea).unwrap().auto;
                    if auto.is_some() || tokio::time::Instant::now() > report_deadline {
                        break auto;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                };
                assert_eq!(sea_auto, Some(false));

                subsys.request_shutdown();
                Ok::<(), miette::Report>(())
            },
        ));
    })
    .handle_shutdown_requests(Duration::from_millis(2000))
    .await
    .expect("toplevel");
}
