#![cfg(feature = "pcap-replay")]

//! A ferry leaving her berth and passing the entrance buoys, seen from the
//! quay: a track that takes a buoy for the ship, or the ship for the quay,
//! is lost here (#1030).

#[path = "arpa/lauwersoog.rs"]
mod lauwersoog;

#[tokio::test]
async fn doppler_tracks_the_ferry_out_of_lauwersoog() {
    lauwersoog::run(
        &lauwersoog::DEPARTURE,
        "tests/arpa/halo3006-lauwersoog-departure-baseline.json",
    )
    .await;
}
