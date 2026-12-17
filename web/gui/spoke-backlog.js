// Spokes that arrive long after the server stamped them are a backlog: a
// browser that froze the page (a hidden tab, a sleeping phone) delivers what
// piled up meanwhile all at once when the page comes back, and drawing it
// would replay seconds of sweeps at full speed. Such spokes are dropped.
//
// Lateness is read on the server's clock: the difference between it and this
// browser's is measured from the time the server reports in its status.

export {
  SpokeBacklog,
  ClockReader,
  dropLateSpokes,
  serverClockOffset,
  MAX_LATENESS_MS,
  RESYNC_AFTER_MS,
  CLOCK_SAMPLES,
  CLOCK_RETRIES,
  CLOCK_RETRY_MS,
};

// Lateness still drawn: room for a slow link, under a revolution or two
const MAX_LATENESS_MS = 2000;

// A run of late spokes this long is not a backlog, which drains within a
// second or two, but a clock that was set or a link that stays slow; a run of
// early ones is a clock that was set forward
const RESYNC_AFTER_MS = 5000;

// Clock readings taken; the one with the quickest round trip is used
const CLOCK_SAMPLES = 3;

// A reading that failed is tried again this often, each wait twice the last
const CLOCK_RETRIES = 3;
const CLOCK_RETRY_MS = 10000;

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
  // Since when spokes have come too late, or too early to be right
  #wrongSince = null;

  /** Start judging spokes, with the clock difference just measured. */
  setOffset(offset) {
    this.#offset = offset;
    this.#allowance = 0;
    this.#wrongSince = null;
  }

  /**
   * Judge spokes again after a long run of late ones, with the clock
   * difference measured anew, or the old one when it could not be read.
   * Whatever lateness then remains is the link's.
   */
  resync(offset) {
    this.setOffset(offset ?? this.#offset);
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
    const delay = now + this.#offset - spokeTime;
    // A link that got quicker again is held to it
    this.#allowance = Math.max(0, Math.min(this.#allowance, delay));
    let lateness = delay - this.#allowance;
    if (this.#acceptNext) {
      this.#acceptNext = false;
      if (lateness > 0) {
        this.#allowance += lateness;
        lateness = 0;
      }
    }
    // A spoke from the future means the server's clock was set forward:
    // drawn, but the clocks must be compared again
    if (lateness < -MAX_LATENESS_MS) {
      this.#wrongSince ??= now;
      return false;
    }
    if (lateness <= MAX_LATENESS_MS) {
      this.#wrongSince = null;
      return false;
    }
    this.#wrongSince ??= now;
    // A backlog drains within a second or two; late for this long, it is the
    // clocks that moved. Draw again at once rather than wait for the status,
    // which may be slow or fail, while the clocks are compared anew.
    if (now - this.#wrongSince >= RESYNC_AFTER_MS) {
      this.#allowance += lateness;
      return false;
    }
    return true;
  }

  /**
   * True when spokes have been late too long to be a backlog, or early for
   * as long: the clocks no longer differ as measured.
   */
  wantsResync(now) {
    return this.#wrongSince !== null && now - this.#wrongSince >= RESYNC_AFTER_MS;
  }
}

/**
 * Reads the server's clock into a SpokeBacklog, trying again a few times when
 * the status cannot be had. A server that answers without a time is older
 * than the clock reading and is left alone.
 */
class ClockReader {
  #backlog;
  #fetchStatus;
  #schedule;
  #reading = null;

  /**
   * @param {SpokeBacklog} backlog
   * @param {function(): Promise<object|null>} fetchStatus - null on failure
   * @param {function(function(), number): void} [schedule]
   */
  constructor(backlog, fetchStatus, schedule = (run, ms) => setTimeout(run, ms)) {
    this.#backlog = backlog;
    this.#fetchStatus = fetchStatus;
    this.#schedule = schedule;
  }

  /** Read the clock; with resync, after a long run of late spokes. */
  read(resync = false, attempt = 0) {
    if (this.#reading) return this.#reading;
    let failed = false;
    const fetchStatus = async () => {
      const status = await this.#fetchStatus();
      failed ||= status === null;
      return status;
    };
    this.#reading = serverClockOffset(fetchStatus)
      .then((offset) => {
        if (resync) {
          this.#backlog.resync(offset);
        } else if (offset !== null) {
          this.#backlog.setOffset(offset);
        } else if (failed && attempt < CLOCK_RETRIES) {
          this.#schedule(
            () => this.read(false, attempt + 1),
            CLOCK_RETRY_MS * 2 ** attempt
          );
        }
      })
      .finally(() => {
        this.#reading = null;
      });
    return this.#reading;
  }
}

/**
 * Whether to drop a message of spokes stamped `spokeTime`, asking for the
 * server's clock again when spokes have looked wrong for long, whether they
 * are dropped (late) or drawn (early).
 *
 * @param {SpokeBacklog} backlog
 * @param {ClockReader} serverClock
 * @param {number|undefined} spokeTime
 * @param {number} now
 * @returns {boolean} true to drop the message
 */
function dropLateSpokes(backlog, serverClock, spokeTime, now) {
  const late = backlog.isLate(spokeTime, now);
  if (backlog.wantsResync(now)) serverClock.read(true);
  return late;
}
