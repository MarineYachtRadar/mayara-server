#![cfg(feature = "pcap-replay")]

//! Integration test: replay a Raymarine Quantum 2 (Q24D) switching Doppler.
//!
//! The radar starts with Doppler on, is switched off and on again, and then
//! marks echoes both approaching and receding. The capture plays on its own
//! clock, so every spoke carries the time its frame was captured and can be
//! held against what the radar last said about Doppler, however fast the
//! replay runs.

use mayara::protos::RadarMessage::RadarMessage;
use mayara::radar::RadarInfo;
use mayara::radar::settings::ControlId;
use mayara::{Cli, pcap, replay};
use protobuf::Message;
use std::path::Path;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle, Toplevel};

/// Long enough to hold one of each report the radar sends every second, and
/// over before Doppler is switched off.
const DISCOVERY: Duration = Duration::from_secs(2);

/// How long to wait for the radar, and for the capture to finish playing.
const PATIENCE: Duration = Duration::from_secs(30);

const SPOKE_ID: [u8; 4] = [0x03, 0x00, 0x28, 0x00];
const DOPPLER_STATUS_ID: [u8; 4] = [0x30, 0x00, 0x28, 0x00];

/// Spokes are sent in batches stamped with their first frame's time, and the
/// last batch of a capture is never completed. This much of the end, a few
/// batches, is not waited for; it holds no Doppler echo.
const TAIL: Duration = Duration::from_millis(500);

/// How many pixels of each class the radar marked in the capture: `0xff` is
/// approaching, `0xfe` receding. They differ, so swapping the two shows. One
/// more of each falls on a spoke's last pixel, which a replay draws over.
const APPROACHING_PIXELS: usize = 13;
const RECEDING_PIXELS: usize = 28;

fn test_args() -> Cli {
    Cli {
        verbose: <clap_verbosity_flag::Verbosity<clap_verbosity_flag::InfoLevel>>::default(),
        port: 0,
        tls_cert: None,
        tls_key: None,
        parent: None,
        interface: None,
        brand: Some(mayara::Brand::Raymarine),
        targets: mayara::TargetMode::None,
        navigation_address: None,
        nmea0183: false,
        output: false,
        replay: false,
        pcap: Some("fixture".to_string()),
        repeat: false,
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

/// What the capture says, read from the packets themselves.
struct Expected {
    /// Every time the radar's Doppler state changed, and to what.
    doppler: Vec<(u64, bool)>,
    /// A batch of spokes this late means the capture has played.
    end: u64,
}

impl Expected {
    fn read(fixture: &Path) -> Self {
        let (packets, start) = pcap::parse_file_anchored(fixture).expect("parse fixture");
        let mut expected = Expected {
            doppler: Vec::new(),
            end: 0,
        };
        for packet in &packets {
            let time = (start + packet.timestamp).as_millis() as u64;
            if packet.payload.starts_with(&SPOKE_ID) {
                expected.end = time - TAIL.as_millis() as u64;
            } else if packet.payload.starts_with(&DOPPLER_STATUS_ID) {
                let on = packet.payload[4] != 0;
                if expected.doppler.last().is_none_or(|(_, was)| *was != on) {
                    expected.doppler.push((time, on));
                }
            }
        }
        expected
    }

    fn doppler_at(&self, time: u64) -> Option<bool> {
        let (_, on) = self.doppler.iter().rfind(|(since, _)| *since <= time)?;
        Some(*on)
    }
}

fn doppler_control(info: &RadarInfo) -> Option<bool> {
    let value = info.controls.get(&ControlId::Doppler)?.value()?.as_f64()?;
    Some(value != 0.0)
}

async fn wait_for_doppler_control(radars: &mayara::radar::SharedRadars) -> RadarInfo {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        if let Some(info) = radars.get_keys().first().and_then(|k| radars.get_by_key(k))
            && doppler_control(&info).is_some()
        {
            return info;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no radar with a Doppler control within {PATIENCE:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn check(info: &RadarInfo, expected: &Expected) {
    assert_eq!(
        info.controls.model_name().as_deref(),
        Some("Quantum Q24D"),
        "the radar is identified"
    );
    let legend = info.get_legend();
    let pixels_in = |range: Option<(u8, u8)>| {
        let (first, levels) = range.expect("a Doppler radar has Doppler legend entries");
        move |data: &[u8]| {
            data.iter()
                .filter(|&&p| p >= first && p - first < levels)
                .count()
        }
    };
    let approaching_in = pixels_in(legend.doppler_approaching);
    let receding_in = pixels_in(legend.doppler_receding);

    let mut rx = info.message_tx.subscribe();
    info.wake_up();
    replay::release_replay();

    let mut control = Vec::new();
    let (mut approaching, mut receding) = (0, 0);
    let mut spokes_while_off = 0;
    let play = async {
        loop {
            let bytes = match rx.recv().await {
                Ok(bytes) => bytes,
                Err(RecvError::Lagged(missed)) => panic!("{missed} spoke messages missed"),
                Err(RecvError::Closed) => panic!("the capture stopped before its end"),
            };
            let on = doppler_control(info).expect("the control stays");
            if control.last() != Some(&on) {
                control.push(on);
            }
            let message = RadarMessage::parse_from_bytes(&bytes).expect("decode RadarMessage");
            for spoke in message.spokes {
                let time = spoke.time.expect("a spoke has a time");
                let marked = (approaching_in(&spoke.data), receding_in(&spoke.data));
                if expected.doppler_at(time) == Some(false) {
                    spokes_while_off += 1;
                    assert_eq!(marked, (0, 0), "Doppler pixels while Doppler is off");
                }
                approaching += marked.0;
                receding += marked.1;
                if time >= expected.end {
                    return;
                }
            }
        }
    };
    tokio::time::timeout(PATIENCE, play)
        .await
        .expect("the capture plays to its end");

    let reported: Vec<bool> = expected.doppler.iter().map(|(_, on)| *on).collect();
    assert_eq!(reported, [true, false, true], "the capture has the toggle");
    assert_eq!(control, reported, "the control follows the radar");
    assert!(
        spokes_while_off > 0,
        "spokes keep coming while Doppler is off"
    );
    assert_eq!(approaching, APPROACHING_PIXELS, "approaching pixels");
    assert_eq!(receding, RECEDING_PIXELS, "receding pixels");
}

#[tokio::test]
async fn replay_raymarine_quantum_doppler() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pcap")
        .join("raymarine-quantum-doppler.pcap.gz");
    if !fixture.exists() {
        panic!(
            "Fixture not found: {}. Run: cargo run --features pcap-replay --example generate-fixtures",
            fixture.display()
        );
    }
    let expected = Expected::read(&fixture);

    replay::init(&fixture).expect("init replay");
    replay::set_instant_timing();
    replay::use_capture_clock(Vec::new(), DISCOVERY);
    let args = test_args();

    Toplevel::new(async move |s: &mut SubsystemHandle| {
        let (radars, _) = mayara::start_session(s, args).await;

        s.start(SubsystemBuilder::new(
            "test",
            async move |subsys: &mut SubsystemHandle| {
                let info = wait_for_doppler_control(&radars).await;
                check(&info, &expected).await;
                subsys.request_shutdown();
                Ok::<(), miette::Report>(())
            },
        ));
    })
    .handle_shutdown_requests(Duration::from_millis(2000))
    .await
    .expect("toplevel");
}
