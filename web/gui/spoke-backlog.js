// Spokes that arrive long after the server stamped them are a backlog: a
// browser that froze the page (a hidden tab, a sleeping phone) delivers what
// piled up meanwhile all at once when the page comes back, and drawing it
// would replay seconds of sweeps at full speed. Such spokes are dropped.
//
// Lateness is read on the server's clock: the difference between it and this
// browser's is measured from the time the server reports in its status.

export {
  SpokeBacklog,
  serverClockOffset,
  MAX_LATENESS_MS,
  RESYNC_AFTER_MS,
  CLOCK_SAMPLES,
};

// Lateness still drawn: room for a slow link, under a revolution or two
const MAX_LATENESS_MS = 2000;

// A run of late spokes this long is not a backlog, which drains within a
// second or two, but a clock that was set or a link that stays slow
const RESYNC_AFTER_MS = 5000;

// Clock readings taken; the one with the quickest round trip is used
const CLOCK_SAMPLES = 3;

/**
 * How far the server's clock is ahead of this browser's.
 *
 * @param {function(): Promise<{time?: number}|null>} fetchStatus
 * @param {function(): number} [now] - This browser's clock, in ms
 * @returns {Promise<number|null>} ms to add to this browser's clock, or null
 *   when the server does not tell its time
 */
async function serverClockOffset(fetchStatus, now = () => Date.now()) {
  let best = null;
  for (let i = 0; i < CLOCK_SAMPLES; i++) {
    const sent = now();
    const status = await fetchStatus();
    const received = now();
    if (typeof status?.time !== "number") {
      return null;
    }
    // The server read its clock somewhere within the round trip
    const roundTrip = received - sent;
    if (best === null || roundTrip < best.roundTrip) {
      best = { roundTrip, offset: status.time - (sent + received) / 2 };
    }
  }
  return best.offset;
}

class SpokeBacklog {
  #offset = null;
  // Lateness accepted as the link's own after a resync
  #allowance = 0;
  #acceptNext = false;
  #lateSince = null;

  /** Start judging spokes, with the clock difference just measured. */
  setOffset(offset) {
    this.#offset = offset;
    this.#allowance = 0;
    this.#lateSince = null;
  }

  /**
   * Judge spokes again after a long run of late ones, with the clock
   * difference measured anew. Whatever lateness then remains is the link's.
   */
  resync(offset) {
    this.setOffset(offset);
    this.#acceptNext = true;
  }

  /**
   * @param {number|undefined} spokeTime - The spoke's stamp, ms since the
   *   epoch on the server's clock
   * @param {number} now - This browser's clock, e.g. Date.now()
   * @returns {boolean} true when the spoke is too late to draw
   */
  isLate(spokeTime, now) {
    if (this.#offset === null || typeof spokeTime !== "number") {
      return false;
    }
    let lateness = now + this.#offset - spokeTime - this.#allowance;
    if (this.#acceptNext) {
      this.#acceptNext = false;
      if (lateness > 0) {
        this.#allowance += lateness;
        lateness = 0;
      }
    }
    if (lateness <= MAX_LATENESS_MS) {
      this.#lateSince = null;
      return false;
    }
    this.#lateSince ??= now;
    return true;
  }

  /** True when spokes have been late too long to be a backlog. */
  wantsResync(now) {
    return this.#lateSince !== null && now - this.#lateSince >= RESYNC_AFTER_MS;
  }
}
