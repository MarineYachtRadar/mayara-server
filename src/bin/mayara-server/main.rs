extern crate tokio;

use clap::Parser;
use env_logger::Env;
use log::{info, warn};
#[cfg(feature = "pcap-replay")]
use miette::IntoDiagnostic;
use miette::Result;
use std::time::Duration;
use tokio_graceful_shutdown::{SubsystemBuilder, SubsystemHandle, Toplevel};
use web::Web;

mod web;

use mayara::recording::RecordingManager;
#[cfg(feature = "pcap-replay")]
use mayara::replay;
use mayara::{Cli, network};

/// Shut down the whole server once the `--parent` process is gone, so a
/// crashed chart plotter does not leave mayara behind holding its port.
async fn watch_parent(
    subsys: &mut SubsystemHandle,
    pid: u32,
) -> std::result::Result<(), web::WebError> {
    if !mayara::process::is_alive(pid) {
        warn!("Parent process {} is not running", pid);
    }

    tokio::select! {
        _ = subsys.on_shutdown_requested() => {}
        _ = mayara::process::wait_for_exit(pid) => {
            info!("Parent process {} has gone away, shutting down", pid);
            subsys.request_shutdown();
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Cli::parse();

    // Handle --openapi flag: output OpenAPI spec and exit
    if args.openapi {
        println!("{}", web::generate_openapi_json());
        return Ok(());
    }

    let log_level = args.verbose.log_level_filter();
    env_logger::Builder::from_env(Env::default())
        // Only log mayara and mayara_server modules at the selected level
        .filter_module("mayara_server", log_level)
        .filter_module("mayara", log_level)
        .filter_module("tower_http", log_level)
        .init();

    network::set_replay(args.is_replay());

    // A position off the globe is a typo, and a shore installation that
    // started anyway would simply never know where it is.
    if let Err(e) = args.validate_static_position() {
        return Err(miette::miette!("{}", e));
    }

    // Install the upstream Signal K token before any subsystem can read it
    // (start_session spawns the AIS Seed task in turn).
    if let Err(e) = mayara::install_signalk_token(&args) {
        return Err(miette::miette!("Failed to install Signal K token: {}", e));
    }

    #[cfg(feature = "pcap-replay")]
    if let Some(pcap_path) = args.pcap_file() {
        replay::init(std::path::Path::new(pcap_path)).into_diagnostic()?;
    }

    info!("Mayara {} loglevel {}", mayara::VERSION, log_level);
    if args.is_replay() {
        warn!("Replay mode activated, this does the following:");
        warn!(" * A circle is drawn at the last two pixels in each spoke");
        warn!(" * Timestamp on each spoke is as if received now");
        warn!(" * Any dual range of the radar is ignored and not reported");
    }
    if args.fake_errors {
        warn!("Fake error mode activated, this does the following:");
        warn!(" * Any control operation on Rain Clutter beyond values 0..10 will fail");
        warn!(" * Failure for value 11..13 are all different");
    }
    if args.allow_wifi {
        warn!("Allow WiFi mode activated, this does the following:");
        warn!(" * Radars will be detected even on WiFi interfaces");
    }
    if args.output {
        warn!("Output mode activated; 'protobuf' formatted RadarMessage sent to stdout");
    }
    if let Some(pid) = args.parent {
        warn!("Child process mode activated, this does the following:");
        if args.share {
            warn!(" * The web server can be reached from the network");
            warn!(" * Only this computer can stop Mayara or send it navigation");
        } else {
            warn!(" * The web server listens on localhost only");
            warn!(" * The web server is not advertised on mDNS");
        }
        warn!(" * Mayara stops as soon as process {} is gone", pid);
        warn!(" * Navigation and AIS sent by it are used while no other source gives them");
        mayara::navdata::enable_parent_feed();
    }
    if args.nmea0183 {
        warn!(
            "NMEA0183 mode activated; will load GPS position, heading and date/time from {}",
            args.navigation_address
                .as_ref()
                .unwrap_or(&"mDNS or UDP port 10110".to_string())
        );
    }

    RecordingManager::new().cleanup_orphaned_uploads();

    let parent_pid = args.parent;

    Toplevel::new(async move |s: &mut SubsystemHandle| {
        if let Some(pid) = parent_pid {
            s.start(SubsystemBuilder::new(
                "ParentWatch",
                async move |a: &mut SubsystemHandle| watch_parent(a, pid).await,
            ));
        }
        let web = Web::new(&*s, args).await;
        s.start(SubsystemBuilder::new(
            "Webserver",
            async move |a: &mut SubsystemHandle| web.run(a).await,
        ));
    })
    .catch_signals()
    .handle_shutdown_requests(Duration::from_millis(5000))
    .await
    .map_err(Into::into)
}
