// How long an AIS vessel may stay silent before it is taken off the picture.
// The server keeps to the same times (`src/lib/ais.rs`), and like Signal K
// it never says a vessel is gone: whoever shows vessels ages them out.

// The speed in m/s (3 kn) from which every class of AIS transponder reports
// as a vessel under way: every 30 s or more often.
const UNDER_WAY_SPEED = (3 * 1852) / 3600;
const TIMEOUT_UNDER_WAY_MS = 180_000;
// A vessel that lies still reports only every 3 minutes; this lets one
// report go missing. A vessel of unknown speed gets the same.
const TIMEOUT_SLOW_MS = 420_000;

export function aisTimeoutMs(sog) {
  return typeof sog === "number" && sog >= UNDER_WAY_SPEED
    ? TIMEOUT_UNDER_WAY_MS
    : TIMEOUT_SLOW_MS;
}

// The MMSIs in `vessels` (MMSI → { sog, lastSeen }) heard nothing of for
// longer than their speed allows at `now`, both in ms.
export function silentAisVessels(vessels, now) {
  const silent = [];
  for (const [mmsi, vessel] of vessels) {
    if (now - vessel.lastSeen > aisTimeoutMs(vessel.sog)) silent.push(mmsi);
  }
  return silent;
}
