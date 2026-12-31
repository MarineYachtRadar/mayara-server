export { SpokeProcessorFactory, SpokeProcessingMode };

import { shadeStrength } from "./local-view.js";

// Largest fraction of a revolution treated as a real sweep gap to fill. A
// larger jump is a duplicate angle, a backward step, or a discontinuity (mode
// switch, heading-source change), not a gap — filling it would repaint most of
// the PPI with one spoke.
// Mirrors NORTH_UP_MAX_FILL_FRACTION in ppi.js.
const MAX_GAP_FRACTION = 1 / 32;

/**
 * Angles from the last spoke to this one, or 0 when that is not a sweep gap.
 * Both angles are in the (display) space the rows are written in.
 */
function sweepGap(lastAngle, currentAngle, spokesPerRevolution) {
  // Forward distance around the circle. Anything beyond the clamp is
  // not a sweep gap: a duplicate angle (DRS4D sends each angle twice),
  // a backward step (north-up display angle moves against the sweep
  // while the boat yaws), or a discontinuity (mode switch, heading
  // source change). Filling those would repaint up to the whole PPI
  // with one spoke's data, so report "no gap" instead.
  const gap =
    (currentAngle - lastAngle + spokesPerRevolution) % spokesPerRevolution;
  return gap < spokesPerRevolution * MAX_GAP_FRACTION ? gap : 0;
}

/**
 * Spoke processing modes - use these constants instead of string literals.
 * Order matches server-side enum: 0=Clean, 1=Fill, 2=Reduce, 3=Smooth
 */
const SpokeProcessingMode = Object.freeze({
  CLEAN: "clean",
  FILL: "fill",
  REDUCE: "reduce",
  SMOOTH: "smooth",

  // Array for index-based lookup from server values
  fromIndex(index) {
    const modes = [this.CLEAN, this.FILL, this.REDUCE, this.SMOOTH];
    return modes[index] ?? this.CLEAN;
  },
});

/**
 * Base class for spoke processing strategies
 */
class SpokeProcessor {
  constructor(spokesPerRevolution, legend) {
    this.spokesPerRevolution = spokesPerRevolution;
    this.legend = legend;
    this.rotationCount = 0;
    this.lastSpokeAngle = -1;
    this.firstSpokeAngle = -1;
  }

  /**
   * Reset state when clearing display or changing range
   */
  reset() {
    this.rotationCount = 0;
    this.lastSpokeAngle = -1;
    this.firstSpokeAngle = -1;
  }

  /**
   * Update rotation tracking
   * @param {number} spokeAngle - Current spoke angle
   * @param {number} spokesPerRevolution - Total spokes per revolution
   * @returns {boolean} - True if rotation wrapped around
   */
  updateRotationTracking(spokeAngle, spokesPerRevolution) {
    if (this.firstSpokeAngle < 0) {
      this.firstSpokeAngle = spokeAngle;
    }

    // Detect when we wrap around from high angle to low angle
    const wrapped =
      this.lastSpokeAngle >= 0 &&
      spokeAngle < this.lastSpokeAngle - spokesPerRevolution / 2;

    if (wrapped) {
      this.rotationCount++;
    }

    this.lastSpokeAngle = spokeAngle;
    return wrapped;
  }

  /**
   * Check if processor needs to wait for a full rotation before displaying
   * after standby/range change (to flush stale buffered spokes)
   * @returns {boolean}
   */
  needsRotationWait() {
    return false; // Override in subclasses if needed
  }

  /**
   * Drop any state tracked in the write-angle (display) space. Called by
   * the PPI when the write frame changes without a full reset — e.g. a
   * head-up/north-up switch remaps the raster rows, so display-space
   * tracking from the old frame (like Fill's gap anchor) is meaningless.
   */
  resetWriteTracking() {}

  /**
   * Process spoke data into the buffer
   * @param {Uint8Array} buffer - Output buffer
   * @param {Object} spoke - Spoke data with angle and data
   * @param {number} spokesPerRevolution - Total spokes per revolution
   * @param {number} maxSpokeLength - Maximum spoke length
   * @param {number} [writeAngle] - Display row to write instead of
   *   spoke.angle (same units as spoke.angle). Used by north-up mode to
   *   place the spoke at its geographic bearing. All buffer indexing
   *   (row offset, neighbor rows, gap fill) must use this; per-sweep
   *   bookkeeping (reduce calibration, rotation tracking) must stay on
   *   the relative spoke.angle, which is monotonic while writeAngle is
   *   not when the boat yaws.
   */
  processSpoke(buffer, spoke, spokesPerRevolution, maxSpokeLength, writeAngle) {
    throw new Error("processSpoke must be implemented by subclass");
  }
}

/**
 * Clean processor - no smoothing, displays spokes as-is immediately
 */
class CleanSpokeProcessor extends SpokeProcessor {
  processSpoke(buffer, spoke, spokesPerRevolution, maxSpokeLength, writeAngle) {
    const angle = writeAngle ?? spoke.angle;
    const offset = angle * maxSpokeLength;
    const spokeLen = spoke.data.length;

    // Bounds check
    if (offset + spokeLen > buffer.length) {
      console.error(
        `Buffer overflow: offset=${offset}, data.len=${spokeLen}, buf.len=${buffer.length}`
      );
      return;
    }

    // Write spoke data directly without modification
    for (let i = 0; i < spokeLen; i++) {
      buffer[offset + i] = spoke.data[i];
    }

    // Clear remainder of spoke if data is shorter than max
    if (spokeLen < maxSpokeLength) {
      buffer.fill(0, offset + spokeLen, offset + maxSpokeLength);
    }
  }
}

/**
 * Fill processor - fills gaps between received spokes by repeating data
 * Used when radar reports more spokes than it actually sends. A radar that
 * sends every spoke leaves a gap only when a spoke message is lost (a slow
 * client falling behind); keeping the last sweep there beats painting one
 * spoke across it, so such a radar is drawn as Clean draws it.
 */
class FillSpokeProcessor extends SpokeProcessor {
  constructor(spokesPerRevolution, legend, sparseSpokes) {
    super(spokesPerRevolution, legend);
    this.sparseSpokes = sparseSpokes;
    this.lastProcessedAngle = -1;
  }

  reset() {
    super.reset();
    this.lastProcessedAngle = -1;
  }

  resetWriteTracking() {
    this.lastProcessedAngle = -1;
  }

  processSpoke(buffer, spoke, spokesPerRevolution, maxSpokeLength, writeAngle) {
    const angle = writeAngle ?? spoke.angle;
    const spokeLen = spoke.data.length;

    // Fill gaps by repeating spoke data for missing angles. Tracked in
    // the same (display) space the rows are written in, or the gap math
    // would fill the wrong rows in north-up mode.
    if (this.sparseSpokes && this.lastProcessedAngle >= 0) {
      const gap = sweepGap(
        this.lastProcessedAngle,
        angle,
        spokesPerRevolution
      );
      if (gap > 1) {
        this.#fillGap(
          buffer,
          spoke,
          this.lastProcessedAngle,
          gap,
          spokesPerRevolution,
          maxSpokeLength
        );
      }
    }
    this.lastProcessedAngle = angle;

    // Write the actual spoke
    const offset = angle * maxSpokeLength;

    // Bounds check
    if (offset + spokeLen > buffer.length) {
      console.error(
        `Buffer overflow: offset=${offset}, data.len=${spokeLen}, buf.len=${buffer.length}`
      );
      return;
    }

    for (let i = 0; i < spokeLen; i++) {
      buffer[offset + i] = spoke.data[i];
    }

    if (spokeLen < maxSpokeLength) {
      buffer.fill(0, offset + spokeLen, offset + maxSpokeLength);
    }
  }

  #fillGap(buffer, spoke, lastAngle, gap, spokesPerRevolution, maxSpokeLength) {
    const spokeLen = spoke.data.length;

    for (let i = 1; i < gap; i++) {
      const fillAngle = (lastAngle + i) % spokesPerRevolution;
      const offset = fillAngle * maxSpokeLength;

      if (offset + spokeLen > buffer.length) {
        continue;
      }

      for (let j = 0; j < spokeLen; j++) {
        buffer[offset + j] = spoke.data[j];
      }

      if (spokeLen < maxSpokeLength) {
        buffer.fill(0, offset + spokeLen, offset + maxSpokeLength);
      }
    }
  }
}

/**
 * Reduce processor - reduces spoke count by counting actual spokes and resizing buffer
 * Counts actual spokes during first 2 revolutions, drawing as Fill meanwhile,
 * then resizes buffer and scales angles
 *
 * Furuno radars report 8192 spokes but send fewer (e.g., 2048). The angles still range
 * from 0 to ~8191 (spread across the full range), so we need to:
 * 1. Count how many spokes are actually sent per revolution
 * 2. Resize buffer to that count
 * 3. Scale incoming angles to fit the reduced buffer
 * 4. Fill the rows between two spokes: the angles step unevenly, so even with
 *    a row per spoke some rows are passed over each revolution
 *
 * On a radar that sends every spoke there is nothing to reduce or fill.
 */
class ReduceSpokeProcessor extends SpokeProcessor {
  constructor(spokesPerRevolution, legend, sparseSpokes) {
    super(spokesPerRevolution, legend);
    this.sparseSpokes = sparseSpokes;
    this.fill = new FillSpokeProcessor(spokesPerRevolution, legend, true);
    this.lastSpoke = null;
    this.lastWriteAngle = -1;
    this.calibrated = !sparseSpokes;
    this.calibrationRevolutions = 0;
    this.calibrationLastAngle = -1;
    this.revolutionCounts = [];
    this.currentRevolutionCount = 0;
    this.actualSpokesPerRevolution = spokesPerRevolution;
    this.reportedSpokesPerRevolution = spokesPerRevolution;
    this.onCalibrationComplete = null;
  }

  reset() {
    super.reset();
    // Don't reset calibration state - once we know the actual spoke count,
    // it doesn't change with range changes. Only reset tracking state.
    this.calibrationLastAngle = -1;
    this.currentRevolutionCount = 0;
    this.resetWriteTracking();
  }

  resetWriteTracking() {
    this.lastSpoke = null;
    this.lastWriteAngle = -1;
    this.fill.resetWriteTracking();
  }

  needsRotationWait() {
    return true;
  }

  /**
   * Set callback for when calibration completes and buffer resize is needed
   * @param {function(number): void} callback - Called with actualSpokesPerRevolution
   */
  setCalibrationCallback(callback) {
    this.onCalibrationComplete = callback;
  }

  processSpoke(buffer, spoke, spokesPerRevolution, maxSpokeLength, writeAngle) {
    // Track calibration during first 2 revolutions. Calibration must see
    // the relative spoke.angle, never the display writeAngle: heading
    // motion would fire false wrap detections and skew the spoke count,
    // and a miscalibration is sticky across range changes.
    if (!this.calibrated) {
      this.#updateCalibration(spoke.angle, spokesPerRevolution);
    }
    // The buffer keeps a row per reported angle until the PPI has resized it.
    if (
      !this.calibrated ||
      spokesPerRevolution !== this.actualSpokesPerRevolution
    ) {
      this.fill.processSpoke(
        buffer,
        spoke,
        spokesPerRevolution,
        maxSpokeLength,
        writeAngle
      );
      return;
    }

    // writeAngle is in the same reported units, so it scales identically.
    const angle = writeAngle ?? spoke.angle;
    const row = this.#rowOf(angle);
    let first = row;
    if (this.lastWriteAngle >= 0) {
      const lastRow = this.#rowOf(this.lastWriteAngle);
      // North-up repeats a spoke over the angles a turning boat skips, and
      // several of those share a row.
      if (spoke === this.lastSpoke && row === lastRow) {
        this.lastWriteAngle = angle;
        return;
      }
      const gap = sweepGap(
        this.lastWriteAngle,
        angle,
        this.reportedSpokesPerRevolution
      );
      if (this.sparseSpokes && gap > 0 && row !== lastRow) {
        first = (lastRow + 1) % spokesPerRevolution;
      }
    }
    this.lastSpoke = spoke;
    this.lastWriteAngle = angle;

    const count =
      ((row - first + spokesPerRevolution) % spokesPerRevolution) + 1;
    const rows = Array.from(
      { length: count },
      (_, i) => (first + i) % spokesPerRevolution
    );
    for (const r of rows) {
      const offset = r * maxSpokeLength;
      buffer.set(spoke.data, offset);
      buffer.fill(0, offset + spoke.data.length, offset + maxSpokeLength);
    }
    this.processRows(buffer, spoke, rows, spokesPerRevolution, maxSpokeLength);
  }

  /**
   * Work on the rows a spoke was just written to: its own row last, after the
   * rows passed over to get there. Every other row holds the spoke written
   * there last.
   */
  processRows(buffer, spoke, rows, spokesPerRevolution, maxSpokeLength) {}

  // From the reported range to the actual buffer size, e.g., if
  // reported=8192, actual=2048, angle 4096 -> 1024.
  #rowOf(angle) {
    return Math.floor(
      (angle * this.actualSpokesPerRevolution) / this.reportedSpokesPerRevolution
    );
  }

  #updateCalibration(angle, spokesPerRevolution) {
    // Detect revolution completion (angle wraps from high to low)
    if (this.calibrationLastAngle >= 0) {
      const wrapThreshold = spokesPerRevolution / 2;
      if (this.calibrationLastAngle > wrapThreshold && angle < wrapThreshold) {
        // Revolution completed
        const revolutionSpokeCount = this.currentRevolutionCount;
        this.currentRevolutionCount = 0;

        this.revolutionCounts.push(revolutionSpokeCount);
        this.calibrationRevolutions++;

        console.log(
          `Reduce processor: calibration revolution ${this.calibrationRevolutions} ` +
            `had ${revolutionSpokeCount} unique angles (reported ${spokesPerRevolution})`
        );

        // After 2 revolutions, calibrate
        if (this.calibrationRevolutions === 2) {
          // Use the maximum spoke count seen across revolutions
          const actualSpokes = Math.max(...this.revolutionCounts);

          this.calibrated = true;
          this.actualSpokesPerRevolution = actualSpokes;
          this.reportedSpokesPerRevolution = spokesPerRevolution;

          console.log(
            `Reduce processor: calibrated to ${actualSpokes} spokes per revolution ` +
              `(reported was ${spokesPerRevolution}, ratio ${(spokesPerRevolution / actualSpokes).toFixed(2)})`
          );

          if (this.onCalibrationComplete) {
            this.onCalibrationComplete(actualSpokes);
          }
        }
      }
    }

    // The DRS4D-NXT sends each angle twice in consecutive sweeps (observed
    // angles step 7560, 7560, 7574, 7574, ...). Counting both copies would
    // double the calibrated spoke count and leave every other slot empty
    // in the reduced buffer, producing radial striping across the PPI.
    // Only count an angle as a new spoke when it differs from the last.
    if (angle !== this.calibrationLastAngle) {
      this.currentRevolutionCount++;
    }
    this.calibrationLastAngle = angle;
  }

  getActualSpokesPerRevolution() {
    return this.actualSpokesPerRevolution;
  }

  isCalibrated() {
    return this.calibrated;
  }
}

/**
 * Smoothing processor - strengthens an echo its neighbours share, and weakens
 * or drops one that stands alone. The neighbours must be spokes the radar
 * really sent, hence on top of the reduced rows, and without the copies that
 * fill the rows passed over: an echo would support itself.
 */
class SmoothingSpokeProcessor extends ReduceSpokeProcessor {
  constructor(spokesPerRevolution, legend, sparseSpokes) {
    super(spokesPerRevolution, legend, sparseSpokes);
    // Per row, 1 when it repeats the spoke of the next row that is not a copy
    this.copies = new Uint8Array(0);
    this.smoothedSpoke = null;
    this.smoothedRow = -1;
    this.copiesSince = 0;
  }

  resetWriteTracking() {
    super.resetWriteTracking();
    this.copies = new Uint8Array(0);
    this.smoothedSpoke = null;
    this.smoothedRow = -1;
    // The rows kept from before, after a resize or a switch between head-up
    // and north-up, are not marked
    this.copiesSince = this.rotationCount;
  }

  processRows(buffer, spoke, rows, spokesPerRevolution, maxSpokeLength) {
    const row = rows[rows.length - 1];
    this.#markCopies(spoke, rows, spokesPerRevolution);

    // Until a whole revolution has passed since a clear, some neighbours are
    // missing to judge an echo by, or not yet known to be copies, so it is
    // drawn as it arrives.
    if (this.rotationCount - this.copiesSince < 2) {
      return;
    }

    const prev = this.#receivedRows(row, -1);
    const next = this.#receivedRows(row, 1);
    this.#smartFiltering(buffer, spoke, row, prev, next, maxSpokeLength);

    // The filter may have changed the two nearest spokes on either side too
    for (const r of [row, prev[0], prev[1], next[0], next[1]]) {
      this.#updateCopies(buffer, r, maxSpokeLength);
    }
  }

  #markCopies(spoke, rows, spokesPerRevolution) {
    if (this.copies.length !== spokesPerRevolution) {
      this.copies = new Uint8Array(spokesPerRevolution);
    }
    const row = rows[rows.length - 1];
    for (const r of rows) {
      this.copies[r] = 1;
    }
    // North-up repeats a spoke over the angles a turning boat skips
    if (spoke === this.smoothedSpoke) {
      this.copies[this.smoothedRow] = 1;
    }
    this.copies[row] = 0;
    this.smoothedSpoke = spoke;
    this.smoothedRow = row;
  }

  // The rows of the four nearest other spokes in one direction, nearest first
  #receivedRows(row, step) {
    const count = this.copies.length;
    const received = [];
    let r = row;
    while (received.length < 4) {
      do {
        r = (r + step + count) % count;
      } while (this.copies[r]);
      received.push(r);
    }
    return received;
  }

  #updateCopies(buffer, row, maxSpokeLength) {
    const count = this.copies.length;
    const start = row * maxSpokeLength;
    for (
      let r = (row + count - 1) % count;
      this.copies[r];
      r = (r + count - 1) % count
    ) {
      buffer.copyWithin(r * maxSpokeLength, start, start + maxSpokeLength);
    }
  }

  #smartFiltering(buffer, spoke, row, prev, next, maxSpokeLength) {
    // Smart filtering
    // - Strong signals with neighbor support get amplified aggressively (wide check ±4)
    // - Isolated weak signals (scatter) get killed
    // - Doppler and trails are colors, not strengths, so they stay as they are.
    //   As a neighbor, a moving target is a solid echo; a trail is nothing.
    //   A fixed echo's shade does tell its strength.
    const { strongReturn, mediumReturn, specialStart } = this.legend;
    const maxNormal = specialStart - 1;
    const offset = row * maxSpokeLength;
    const spokeLen = spoke.data.length;
    const { historyStart, staticBackground: fixed } = this.legend;
    const strength = (value) => {
      if (value < specialStart) return value;
      const shade = value - fixed?.first;
      if (shade >= 0 && shade < fixed.count) {
        return shadeStrength(shade, fixed.count, maxNormal);
      }
      return historyStart > 0 && value >= historyStart ? 0 : strongReturn;
    };

    // Wide neighbor check for strong signals: ±4 spokes
    const [prev1Offset, prev2Offset, prev3Offset, prev4Offset] = prev.map(
      (r) => r * maxSpokeLength
    );
    const [next1Offset, next2Offset, next3Offset, next4Offset] = next.map(
      (r) => r * maxSpokeLength
    );

    for (let i = 0; i < spokeLen; i++) {
      const val = spoke.data[i];
      if (val >= specialStart) {
        buffer[offset + i] = val;
        continue;
      }

      // Check neighbor support (from previous rotation's data still in buffer)
      const prev1 = strength(buffer[prev1Offset + i]);
      const prev2 = strength(buffer[prev2Offset + i]);
      const prev3 = strength(buffer[prev3Offset + i]);
      const prev4 = strength(buffer[prev4Offset + i]);
      const next1 = strength(buffer[next1Offset + i]);
      const next2 = strength(buffer[next2Offset + i]);
      const next3 = strength(buffer[next3Offset + i]);
      const next4 = strength(buffer[next4Offset + i]);

      // For strong signals: use wide sum (±4)
      const wideSum =
        prev1 + prev2 + prev3 + prev4 + next1 + next2 + next3 + next4;
      const wideMax = Math.max(
        prev1,
        prev2,
        prev3,
        prev4,
        next1,
        next2,
        next3,
        next4
      );
      // For weak signals: use narrow sum (±2)
      const narrowSum = prev1 + prev2 + next1 + next2;
      const narrowMax = Math.max(prev1, prev2, next1, next2);

      let outputVal;

      if (val > strongReturn) {
        // Strong signal: use wide neighbor check (±4)
        if (wideSum > 3 * strongReturn) {
          // Solid mass - boost hard and spread to neighbors
          outputVal = Math.min(maxNormal, Math.floor(val * 1.35));
          // Boost immediate neighbors to fill gaps
          if (prev1 > mediumReturn && buffer[prev1Offset + i] < specialStart)
            buffer[prev1Offset + i] = Math.min(
              maxNormal,
              Math.floor(prev1 * 1.15)
            );
          if (next1 > mediumReturn && buffer[next1Offset + i] < specialStart)
            buffer[next1Offset + i] = Math.min(
              maxNormal,
              Math.floor(next1 * 1.15)
            );
          if (prev2 > mediumReturn && buffer[prev2Offset + i] < specialStart)
            buffer[prev2Offset + i] = Math.min(
              maxNormal,
              Math.floor(prev2 * 1.1)
            );
          if (next2 > mediumReturn && buffer[next2Offset + i] < specialStart)
            buffer[next2Offset + i] = Math.min(
              maxNormal,
              Math.floor(next2 * 1.1)
            );
        } else if (wideMax > mediumReturn) {
          // Some support - moderate boost
          outputVal = Math.min(maxNormal, Math.floor(val * 1.2));
        } else {
          // Strong but isolated - suspicious, reduce
          outputVal = Math.floor(val * 0.8);
        }
      } else if (val > mediumReturn) {
        // Medium signal: needs good neighbor support
        if (narrowSum > 3 * mediumReturn) {
          // Good support - boost it
          outputVal = Math.min(maxNormal, Math.floor(val * 1.2));
        } else if (narrowMax > 2 * mediumReturn) {
          // Some support - keep
          outputVal = val;
        } else {
          // Isolated medium - likely scatter, punish hard
          outputVal = Math.floor(val * 0.4);
        }
      } else if (val > 1) {
        // Weak signal: kill it unless very well supported
        if (narrowSum > 3 * mediumReturn) {
          // Strong neighbors - this might be edge of real target
          outputVal = val;
        } else if (narrowMax > strongReturn) {
          // Next to something strong - keep faint
          outputVal = Math.floor(val * 0.5);
        } else {
          // Isolated weak signal - kill it
          outputVal = 0;
        }
      } else {
        outputVal = val;
      }

      buffer[offset + i] = outputVal;
    }
  }
}

/**
 * Factory for creating spoke processors
 */
class SpokeProcessorFactory {
  /**
   * Create a spoke processor
   * @param {string} mode - SpokeProcessingMode value or "auto"
   * @param {number} spokesPerRevolution - Number of spokes per revolution
   * @param {Object} legend - Legend with strongReturn, mediumReturn, etc.
   * @param {boolean} sparseSpokes - Radar sends fewer spokes than it reports
   * @returns {SpokeProcessor}
   */
  static create(mode, spokesPerRevolution, legend, sparseSpokes) {
    if (mode === "auto") {
      // Auto-detect: <= 2048 spokes use clean, > 2048 use smooth
      mode =
        spokesPerRevolution <= 2048
          ? SpokeProcessingMode.CLEAN
          : SpokeProcessingMode.SMOOTH;
    }

    switch (mode) {
      case SpokeProcessingMode.CLEAN:
        return new CleanSpokeProcessor(spokesPerRevolution, legend);
      case SpokeProcessingMode.FILL:
        return new FillSpokeProcessor(spokesPerRevolution, legend, sparseSpokes);
      case SpokeProcessingMode.REDUCE:
        return new ReduceSpokeProcessor(spokesPerRevolution, legend, sparseSpokes);
      case SpokeProcessingMode.SMOOTH:
        return new SmoothingSpokeProcessor(spokesPerRevolution, legend, sparseSpokes);
      default:
        console.warn(`Unknown spoke processor mode: ${mode}, using clean`);
        return new CleanSpokeProcessor(spokesPerRevolution, legend);
    }
  }

  /**
   * Get list of available modes in order
   * @returns {string[]}
   */
  static getModes() {
    return [
      SpokeProcessingMode.CLEAN,
      SpokeProcessingMode.FILL,
      SpokeProcessingMode.REDUCE,
      SpokeProcessingMode.SMOOTH,
    ];
  }
}
