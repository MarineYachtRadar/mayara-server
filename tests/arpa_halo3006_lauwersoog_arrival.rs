#![cfg(feature = "pcap-replay")]

//! A ferry berthing in a harbour while a fast vessel leaves it, seen from
//! the quay: each passes moored ships, quays and buoys within a ship's
//! length, and the fast vessel turns hard on its way out.

#[path = "arpa/lauwersoog.rs"]
mod lauwersoog;

#[tokio::test]
async fn doppler_tracks_the_ferry_in_and_the_fast_vessel_out_of_lauwersoog() {
    lauwersoog::run(
        &lauwersoog::ARRIVAL,
        "tests/arpa/halo3006-lauwersoog-arrival-baseline.json",
    )
    .await;
}
