//! Where the emulator's boats truly are, for a test to score tracking
//! against. Nobody else listens, and then nothing is sent.

use std::sync::OnceLock;
use tokio::sync::broadcast;

/// The id of the first boat heading east; the others of each kind follow,
/// counted from the one that starts nearest own ship.
pub const EASTBOUND: u32 = 1000;
/// The id of the first boat crossing southward.
pub const CROSSING: u32 = 2000;
/// The id of the first fast boat.
pub const FAST: u32 = 3000;
/// The id of the boat that circles.
pub const CIRCLING: u32 = 4000;

/// One boat of the emulator's test scenario.
#[derive(Clone, Debug)]
pub struct Boat {
    /// See [`EASTBOUND`] and the constants after it.
    pub id: u32,
    pub lat: f64,
    pub lon: f64,
    /// Course over ground, radians true.
    pub cog: f64,
    /// Speed over ground, m/s.
    pub sog: f64,
}

/// The scenario at the end of a rotation.
#[derive(Clone, Debug)]
pub struct Truth {
    /// The time the rotation's last spoke was stamped with, milliseconds
    /// since the Unix epoch.
    pub time_ms: u64,
    /// Own ship's latitude and longitude.
    pub own: (f64, f64),
    pub boats: Vec<Boat>,
}

/// Rotations a listener may fall behind before it misses one. A test reads
/// them as they come, so this is far more than it needs.
const ROTATIONS_KEPT: usize = 4096;

static LISTENERS: OnceLock<broadcast::Sender<Truth>> = OnceLock::new();

/// Every rotation's truth from now on. Call before the emulator starts.
pub fn subscribe() -> broadcast::Receiver<Truth> {
    LISTENERS
        .get_or_init(|| broadcast::channel(ROTATIONS_KEPT).0)
        .subscribe()
}

/// Sends what `truth` returns, if a test listens.
pub(super) fn publish(truth: impl FnOnce() -> Truth) {
    if let Some(listeners) = LISTENERS.get() {
        let _ = listeners.send(truth());
    }
}
