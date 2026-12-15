// Which target-tracking actions the server would refuse, from the read-only
// targetTracking control. No DOM access, so node tests can import it.

export { TRACKING_CONTROLS, trackingUnavailableReason, blockedTrackingActions, zoneEnabledChecked };

// From this value of targetTracking on, the server refuses guard zones,
// Doppler auto-track and MARPA acquisition.
const TRACKING_UNAVAILABLE = 2;

// The controls whose values decide what is blocked.
const TRACKING_CONTROLS = ["targetTracking", "guardZone1", "guardZone2", "dopplerAutoTrack"];

/**
 * Why target tracking cannot work, as the control describes it, or null when
 * it can or the radar has not said yet.
 * @param {object} values - control values by id, as received
 * @param {object} [control] - the targetTracking control's definition
 */
function trackingUnavailableReason(values, control) {
  const value = values.targetTracking?.value;
  if (value === undefined || value === null || value < TRACKING_UNAVAILABLE) {
    return null;
  }
  return control?.descriptions?.[value] ?? "Target tracking unavailable";
}

/**
 * Which actions to grey out while tracking is unavailable. A guard zone or
 * auto-track that is already on stays usable, so it can still be switched
 * off; the server allows that.
 */
function blockedTrackingActions(values, reason) {
  const unavailable = reason !== null;
  return {
    guardZone1: unavailable && values.guardZone1?.enabled !== true,
    guardZone2: unavailable && values.guardZone2?.enabled !== true,
    dopplerAutoTrack: unavailable && (values.dopplerAutoTrack?.value ?? 0) === 0,
    acquire: unavailable,
  };
}

/**
 * Whether a guard zone's Enabled checkbox stays ticked once its block is
 * applied. A blocked zone is off at the radar, so a tick given before the
 * block arrived is withdrawn rather than saved; a zone that is on keeps its
 * tick, so it can still be switched off.
 */
function zoneEnabledChecked(blocked, checked) {
  return checked && !blocked;
}
