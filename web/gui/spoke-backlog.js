// Spokes that arrive long after the radar sent them are a backlog: a browser
// that froze the page (a hidden tab, a sleeping phone) delivers what piled up
// meanwhile all at once when the page comes back, and drawing it would replay
// seconds of sweeps at full speed. Such spokes are dropped.
//
// The radar's clock and this browser's need not agree, and a replay runs on
// the capture's clock, so a spoke's lateness is measured against the quickest
// delivery seen: the smallest difference between arrival and spoke time.

export { SpokeBacklog, MAX_LATENESS_MS, RESYNC_AFTER_MS };

// Lateness still drawn; a revolution takes 1 to 3 seconds
const MAX_LATENESS_MS = 1000;

// A run of late spokes this long is not a backlog but a clock that moved,
// or a link that is slower from now on: lateness is measured afresh.
const RESYNC_AFTER_MS = 10000;

class SpokeBacklog {
  #quickest = null;
  #lastSpokeTime = null;
  #lateSince = null;

  /**
   * @param {number|undefined} spokeTime - The spoke's time, ms since the epoch
   * @param {number} now - Arrival time on the same scale, e.g. Date.now()
   * @returns {boolean} true when the spoke is too late to draw
   */
  isLate(spokeTime, now) {
    if (typeof spokeTime !== "number") {
      return false;
    }
    const delay = now - spokeTime;
    // A spoke time that goes back is a replay starting over
    if (
      this.#quickest === null ||
      delay < this.#quickest ||
      spokeTime < this.#lastSpokeTime
    ) {
      this.#quickest = delay;
    }
    this.#lastSpokeTime = spokeTime;

    if (delay - this.#quickest <= MAX_LATENESS_MS) {
      this.#lateSince = null;
      return false;
    }
    this.#lateSince ??= now;
    if (now - this.#lateSince >= RESYNC_AFTER_MS) {
      this.#quickest = delay;
      this.#lateSince = null;
      return false;
    }
    return true;
  }
}
