#![cfg(feature = "pcap-replay")]

//! Integration test: replay the Garmin GMR 18 HD pcap fixture.
//!
//! The original HD sends a V1 CDM heartbeat, which carries no unique id.
//! Verifies that it still registers, as an HD, that its spokes decode, and
//! that its power and settings follow what the radar reports.

mod common;

use mayara::radar::settings::ControlId;
use mayara::radar::{Power, SharedRadars};
use mayara::{Cli, replay};
use std::path::Path;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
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
        brand: Some(mayara::Brand::Garmin),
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

/// Wait until each of `wanted` has been sent to clients as a control's value.
/// The capture loops, so a value only held for a moment comes round again.
async fn wait_for_control_values(radars: &SharedRadars, wanted: &[(&str, &str, f64)]) {
    let mut deltas = radars.new_sk_client_subscription();
    let mut missing = wanted.to_vec();
    let search = async {
        while !missing.is_empty() {
            let delta = match deltas.recv().await {
                Ok(delta) => serde_json::to_value(delta).expect("delta as JSON"),
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            };
            for value in delta["updates"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|update| update["values"].as_array().into_iter().flatten())
            {
                missing.retain(|(control, field, expected)| {
                    let path = format!("radars.gar0200.controls.{control}");
                    let sent = &value["value"][field];
                    let sent = sent.as_f64().or(sent.as_bool().map(f64::from));
                    value["path"] != path.as_str() || sent != Some(*expected)
                });
            }
        }
    };
    let timed_out = tokio::time::timeout(Duration::from_secs(10), search)
        .await
        .is_err();
    assert!(!timed_out, "never sent to clients: {missing:?}");
}

#[tokio::test]
async fn replay_garmin_gmr18hd() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pcap")
        .join("garmin-gmr18hd.pcap.gz");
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
                    if let Some(info) = keys.first().and_then(|key| radars.get_by_key(key)) {
                        assert_eq!(keys.len(), 1, "a single-range radar: {:?}", keys);
                        assert_eq!(info.brand, mayara::Brand::Garmin);
                        // A V1 heartbeat has no unique id, so the radar is
                        // keyed on its address, 172.16.2.0.
                        assert_eq!(
                            info.hardware_id.as_deref(),
                            Some("ac100200"),
                            "identity must come from the V1 heartbeat's source"
                        );
                        assert_eq!(info.key(), "gar0200");
                        assert_eq!(info.controls.model_name().as_deref(), Some("GMR 18 HD"));
                        assert!(!info.doppler, "an HD has no Doppler");
                        assert!(!info.ranges.all.is_empty());

                        let spokes = common::collect_spokes(
                            &info,
                            info.spokes_per_revolution as usize,
                            Duration::from_secs(10),
                        )
                        .await;
                        common::assert_spokes(&info, &spokes);

                        // The plotter starts and stops the radar, and steps
                        // through the ranges while in standby. Only the
                        // settings report carries 8 NM and auto gain; the
                        // spokes are at 24 and 4 NM.
                        wait_for_control_values(
                            &radars,
                            &[
                                ("power", "value", f64::from(Power::Standby as i32)),
                                ("power", "value", f64::from(Power::Transmit as i32)),
                                ("range", "value", 8. * 1852.),
                                ("range", "value", 4. * 1852.),
                                ("gain", "value", 65.),
                                ("gain", "auto", 1.),
                            ],
                        )
                        .await;
                        let alignment = info
                            .controls
                            .get(&ControlId::BearingAlignment)
                            .and_then(|control| control.value)
                            .expect("a bearing alignment");
                        assert!((alignment.to_degrees() - 13.).abs() < 1e-6, "{alignment}");
                        break;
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
