#![cfg(feature = "pcap-replay")]

//! The Lauwersoog arrival with both ranges of the radar tracking as one
//! (`--merge-targets`): every vessel within the short range is seen by both,
//! and must still be one target, confirmed no sooner than by one radar.

#[path = "arpa/lauwersoog.rs"]
mod lauwersoog;

#[tokio::test]
async fn two_ranges_tracking_as_one_follow_the_ferry_and_the_fast_vessel() {
    lauwersoog::run_merged(
        &lauwersoog::ARRIVAL,
        "tests/arpa/halo3006-lauwersoog-arrival-merged-baseline.json",
    )
    .await;
}
