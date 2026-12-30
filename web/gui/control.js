/**
 * Capabilities-Driven Radar Control Panel
 *
 * Dynamically builds the control UI based on radar capabilities.
 * Control building and updating logic adapted from v1/gui/control.js.
 * WebSocket streaming uses Signal K v3 protocol.
 */

export {
  loadRadar,
  registerRadarCallback,
  registerControlCallback,
  registerStreamMessageCallback,
  setCurrentRange,
  getPowerState,
  getControl,
  getOperatingTime,
  isPlaybackMode,
  togglePower,
  zoomIn,
  zoomOut,
  getCurrentRangeDisplay,
  isAcquireTargetMode,
  setAcquireTargetMode,
  acquireTargetAtPosition,
  dropTarget,
  saveOpenEdit,
  cancelOpenEdit,
  isBeingEdited,
  registerAcquireTargetModeCallback,
  getRadarId,
};

import van from "./vendor/van-1.5.2.js";
import { toSI, toUser } from "./units.js";
import {
  fetchRadars,
  fetchRadarIds,
  fetchCapabilities,
  setControl as apiSetControl,
  acquireTarget as apiAcquireTarget,
  deleteTarget as apiDeleteTarget,
  detectMode,
  isStandaloneMode,
  isPlaybackRadar,
  wsBase,
} from "./api.js";
import { setZoneEditMode, setZoneCreateMode, setRectCreateMode, setSectorEditMode, updateZoneForEditing, updateRectForEditing, updateSectorForEditing } from "./viewer.js";
import { SpokeProcessingMode } from "./spoke_processor.js";
import { OpenEdit } from "./open-edit.js";
import { localView, refusesChanges } from "./local-view.js";
import { TRACKING_CONTROLS, blockedTrackingActions, trackingUnavailableReason, zoneEnabledChecked } from "./tracking.js";

const { div, label, input, button, select, option, span } = van.tags;

// State
let radarId = null;
let myr_capabilities = null;
let stateWebSocket = null;
let radarCallbacks = [];
let controlCallbacks = [];
let streamMessageCallbacks = [];
let playbackMode = false;
// Only the emulator lets a viewer who may not change it set gain, sea and
// range on their own screen: a real radar's picture is its own to set.
let emulated = false;
const EMULATOR_BRAND = "Emulator";
let acquireTargetMode = false;
let acquireTargetModeCallbacks = [];
let acquireTargetModeTimer = null;

// Control state (from v1)
let myr_control_values = {};
let myr_error_message = null;

// Current range (for viewer.js integration)
let currentRange = 1852;
let lastRangeUpdateTime = 0;
let rangeUpdateCount = {};
let rangeFromSpokeData = false;

const control_prefix = "myr_control_";
const auto_postfix = "_auto";
const end_postfix = "_end";
const enabled_postfix = "_enabled";

function registerRadarCallback(callback) {
  radarCallbacks.push(callback);
}

function registerControlCallback(callback) {
  controlCallbacks.push(callback);
}

function registerStreamMessageCallback(callback) {
  streamMessageCallbacks.push(callback);
}

// Called from viewer.js when spoke data contains range
function setCurrentRange(meters) {
  if (meters <= 0) return;

  const now = Date.now();
  if (now - lastRangeUpdateTime > 2000) {
    rangeUpdateCount = {};
  }
  lastRangeUpdateTime = now;
  rangeUpdateCount[meters] = (rangeUpdateCount[meters] || 0) + 1;

  let maxCount = 0;
  let dominantRange = currentRange;
  for (const [range, count] of Object.entries(rangeUpdateCount)) {
    if (count > maxCount) {
      maxCount = count;
      dominantRange = parseInt(range);
    }
  }

  if (maxCount >= 5 && dominantRange !== currentRange) {
    currentRange = dominantRange;
    rangeFromSpokeData = true;
    const ranges = myr_capabilities?.supportedRanges || [];
    const newIndex = ranges.findIndex((r) => Math.abs(r - dominantRange) < 50);
    if (newIndex >= 0) {
      userRequestedRangeIndex = newIndex;
    }
    rangeUpdateCount = {};
  }
}

// ============================================================================
// Helper Classes (from v1)
// ============================================================================

class TemporaryMessage {
  timeoutId;
  element;

  constructor(id) {
    this.element = document.getElementById(id);
    this.element.style.hidden = true;
  }

  raise(aMessage) {
    this.element.style.hidden = false;
    this.element.classList.remove("myr_vanish");
    this.element.innerHTML = aMessage;
    this.timeoutId = setTimeout(() => {
      this.cancel();
    }, 5000);
  }

  cancel() {
    if (typeof this.timeoutId === "number") {
      clearTimeout(this.timeoutId);
    }
    this.element.classList.add("myr_vanish");
  }
}

// ============================================================================
// Control Building (from v1, adapted for v3 CSS)
// ============================================================================

function convertControlsToUserUnits(controls) {
  const result = {};

  Object.entries(controls).forEach(([id, control]) => {
    result[id] = convertControlToUserUnits(id, control);
  });

  return result;
}

function convertControlToUserUnits(id, control) {
  const result = {};

  let cloned = { id, ...control };

  if (cloned.units) {
    let units = cloned.units;
    if (units === "m" && cloned.maxValue < 100) {
      // leave this in meters
    } else {
      ["minValue", "maxValue", "stepValue"].forEach((prop) => {
        if (prop in cloned) {
          [units, cloned[prop]] = toUser(cloned.units, cloned[prop]);
        }
      });
    }
    cloned.user_units = units;
  }

  return cloned;
}

// Decimal places needed to represent stepValue exactly as a string.
// Handles "0.25" -> 2 and scientific notation like "1e-7" -> 7.
function stepPrecision(stepValue) {
  const s = String(stepValue).toLowerCase();
  if (s.includes("e-")) return Number(s.split("e-")[1]);
  const dot = s.indexOf(".");
  return dot === -1 ? 0 : s.length - dot - 1;
}

/**
 * Rounds a number to the nearest multiple of stepValue starting from
 * baseValue (the capability's minValue), and trims trailing float
 * artifacts (e.g. 0.30000000000000004 -> 0.3) for display.
 *
 * Rounding relative to baseValue keeps capability values like
 * minValue=0.05, step=0.1 from snapping to a different grid (0.05
 * stays 0.05). Precision comes from the exact step magnitude so
 * step=0.25 keeps two decimals (1.25 stays 1.25, not 1.3).
 */
function roundToStep(value, stepValue, baseValue = 0) {
  value = Number(value);
  if (!Number.isFinite(value) || !Number.isFinite(stepValue)) return NaN;
  if (stepValue <= 0) return value;

  const base = Number.isFinite(baseValue) ? baseValue : 0;
  const rounded = Math.round((value - base) / stepValue) * stepValue + base;
  return Number(rounded.toFixed(stepPrecision(stepValue)));
}

// V1-style control builders adapted with v3 CSS classes
const ReadOnlyValue = (id, name) =>
  div(
    { class: "myr_control myr_readonly myr_info_stacked" },
    div({ class: "myr_control_label" }, name),
    div({ class: "myr_info_value", id: control_prefix + id })
  );

const StringValue = (id, name) =>
  div(
    { class: "myr_control myr_string_control" },
    span({ class: "myr_control_label" }, name),
    input({ type: "text", id: control_prefix + id, size: 20 }),
    button({ type: "button", onclick: (e) => do_button(e) }, "Set")
  );

const NumericValue = (id, name, control = {}) => {
  const attrs = {
    type: "number",
    id: control_prefix + id,
    onchange: (e) => do_change(e.target),
    oninput: (e) => do_input(e),
  };
  if (Number.isFinite(control.minValue)) attrs.min = control.minValue;
  if (Number.isFinite(control.maxValue)) attrs.max = control.maxValue;
  if (Number.isFinite(control.stepValue) && control.stepValue > 0) {
    attrs.step = control.stepValue;
  }
  return div(
    { class: "myr_control myr_number_control" },
    div(
      { class: "myr_control_header" },
      span({ class: "myr_control_label" }, name),
      span({
        class: "myr_control_value myr_numeric",
        id: control_prefix + id + "_display",
      })
    ),
    input(attrs)
  );
};

const RangeValue = (id, name, min, max, def) =>
  div(
    { class: "myr_control myr_number_control" },
    div(
      { class: "myr_control_header" },
      span({ class: "myr_control_label" }, name),
      span({
        class: "myr_control_value myr_description",
        id: control_prefix + id + "_desc",
      })
    ),
    input({
      type: "range",
      class: "myr_slider",
      id: control_prefix + id,
      min,
      max,
      value: def,
      onchange: (e) => do_change(e.target),
    })
  );

// Discrete slider with tick marks showing possible values
const DiscreteSliderValue = (id, name, min, max, def) => {
  const numSteps = max - min;
  const ticks = [];
  for (let i = 0; i <= numSteps; i++) {
    ticks.push(
      div({
        class: "myr_tick",
        "data-index": i,
      })
    );
  }

  return div(
    { class: "myr_control myr_number_control" },
    div(
      { class: "myr_control_header" },
      span({ class: "myr_control_label" }, name),
      span({
        class: "myr_control_value myr_description",
        id: control_prefix + id + "_desc",
      })
    ),
    div(
      { class: "myr_discrete_slider", id: control_prefix + id + "_container" },
      div({ class: "myr_slider_track" }),
      div({ class: "myr_tick_container" }, ...ticks),
      input({
        type: "range",
        class: "myr_slider myr_slider_discrete",
        id: control_prefix + id,
        min,
        max,
        value: def,
        onchange: (e) => do_change(e.target),
        oninput: (e) => updateTickMarks(e.target),
      })
    )
  );
};

function updateTickMarks(slider) {
  const container = slider.closest(".myr_discrete_slider");
  if (!container) return;

  const min = parseInt(slider.min);
  const max = parseInt(slider.max);
  const value = parseInt(slider.value);

  const ticks = container.querySelectorAll(".myr_tick");
  ticks.forEach((tick, i) => {
    const tickValue = min + i;
    tick.classList.toggle("myr_tick_active", tickValue === value);
  });
}

// Buttons whose action cannot be taken back ask first
const BUTTON_CONFIRMATIONS = {
  restoreDefaults:
    "Put the radar's own settings back to factory defaults?\n\n" +
    "Installation settings such as bearing alignment, antenna height and " +
    "blanking may be reset too, and the radar may restart. This cannot be undone.",
};

const ButtonValue = (id, name) =>
  div(
    { class: "myr_control myr_button_control" },
    button(
      {
        type: "button",
        class: "myr_action_button",
        id: control_prefix + id,
        onclick: (e) => {
          const question = BUTTON_CONFIRMATIONS[id];
          if (question && !confirm(question)) return;
          do_change(e.target);
        },
      },
      name
    )
  );

const AutoButton = (id) =>
  label(
    { class: "myr_auto_switch" },
    input({
      type: "checkbox",
      class: "myr_auto_toggle",
      id: control_prefix + id + auto_postfix,
      onchange: (e) => do_toggle_auto(e.target),
    }),
    span({ class: "myr_auto_slider" }),
    " Auto"
  );

const EnabledButton = (id) =>
  div(
    { class: "myr_enabled_button" },
    label(
      { class: "myr_checkbox_label" },
      input({
        type: "checkbox",
        class: "myr_enabled",
        id: control_prefix + id + enabled_postfix,
        onchange: (e) => do_change_enabled(e.target),
      }),
      " Enabled"
    )
  );

const SelectValue = (id, name, validValues, descriptions) => {
  return div(
    { class: "myr_control myr_enum_control" },
    div(
      { class: "myr_control_header" },
      span({ class: "myr_control_label" }, name),
      span({
        class: "myr_control_value",
        id: control_prefix + id + "_desc",
      })
    ),
    select(
      {
        class: "myr_select",
        id: control_prefix + id,
        onchange: (e) => do_change(e.target),
      },
      validValues.map((v) => option({ value: v }, descriptions[v]))
    )
  );
};

// The zone, sector or rectangle being edited
const openEdit = new OpenEdit();

function openedEdit(id, save, cancel) {
  openEdit.open(id, save, cancel);
  // The Edit button would otherwise take the Enter that means Save
  document.activeElement?.blur();
}

/** Whether this zone, sector or rectangle is being edited. */
function isBeingEdited(id) {
  return openEdit.isOpen(id);
}

/** Save what is being edited. Returns whether anything was. */
function saveOpenEdit() {
  return openEdit.save();
}

/** Leave what is being edited as it was. Returns whether anything was. */
function cancelOpenEdit() {
  return openEdit.cancel();
}

// Enter and Escape in a field or on a checkbox of an edit section. On a
// button Enter presses that button.
function onEditKey(event) {
  if (event.key === "Escape") {
    cancelOpenEdit();
  } else if (event.key === "Enter" && event.target.tagName === "INPUT") {
    saveOpenEdit();
  } else {
    return;
  }
  event.preventDefault();
}

/**
 * Sector control - displays start and end angles with optional enabled checkbox
 * Server sends: value (start in radians), endValue (end in radians), enabled (optional)
 */
const SectorValue = (id, name, control) => {
  const prefix = `myr_control_${id}`;
  const hasEnabled = control.hasEnabled !== false;

  const min = control.minValue ?? -180;
  const max = control.maxValue ?? 180;
  // An angle in degrees to the control's step, which can be finer than one
  const toStep = (degrees) => roundToStep(degrees, control.stepValue ?? 1, min);

  function updateEditFields(sector) {
    // Update edit fields from sector data (radians)
    const startAngleDeg = toStep((sector.startAngle * 180) / Math.PI);
    const endAngleDeg = toStep((sector.endAngle * 180) / Math.PI);

    const startEl = document.getElementById(`${prefix}_edit_start`);
    const endEl = document.getElementById(`${prefix}_edit_end`);

    if (startEl) startEl.value = startAngleDeg;
    if (endEl) endEl.value = endAngleDeg;
  }

  function onDragEnd(newSector) {
    // Called when user finishes dragging a handle on the viewer
    updateEditFields(newSector);
  }

  function enterEditMode() {
    openedEdit(id, saveSector, exitEditMode);
    const container = document.getElementById(`myr_${id}`);
    const displaySection = container.querySelector(".myr_sector_display");
    const editSection = container.querySelector(".myr_sector_edit");

    // Copy current values to edit fields
    const cv = myr_control_values[id] || {};
    const [, startAngle] = toUser(control.units, cv.value);
    const [, endAngle] = toUser(control.units, cv.endValue);

    document.getElementById(`${prefix}_edit_start`).value = toStep(startAngle ?? 0);
    document.getElementById(`${prefix}_edit_end`).value = toStep(endAngle ?? 0);
    document.getElementById(`${prefix}_edit_enabled`).checked = cv.enabled ?? false;

    displaySection.style.display = "none";
    editSection.style.display = "block";

    // Enable drag handles on the viewer
    setSectorEditMode(id, true, onDragEnd);

    // Initialize sector preview, also for a sector that is switched off
    updateSectorPreview();
  }

  function updateSectorPreview() {
    const startDeg = parseFloat(document.getElementById(`${prefix}_edit_start`)?.value) || 0;
    const endDeg = parseFloat(document.getElementById(`${prefix}_edit_end`)?.value) || 0;
    updateSectorForEditing(id, {
      startAngle: (startDeg * Math.PI) / 180,
      endAngle: (endDeg * Math.PI) / 180,
    });
  }

  // Show the sector as the server has it
  function drawSavedSector() {
    const cv = myr_control_values[id] || {};
    updateSectorForEditing(
      id,
      cv.enabled ? { startAngle: cv.value ?? 0, endAngle: cv.endValue ?? 0 } : null
    );
  }

  function exitEditMode() {
    const container = document.getElementById(`myr_${id}`);
    const displaySection = container.querySelector(".myr_sector_display");
    const editSection = container.querySelector(".myr_sector_edit");

    displaySection.style.display = "block";
    editSection.style.display = "none";
    openEdit.closed(exitEditMode);

    // Disable drag handles on the viewer
    setSectorEditMode(id, false);
    drawSavedSector();
  }

  function saveSector() {
    const startDeg = parseFloat(document.getElementById(`${prefix}_edit_start`)?.value) || 0;
    const endDeg = parseFloat(document.getElementById(`${prefix}_edit_end`)?.value) || 0;
    const enabledVal = document.getElementById(`${prefix}_edit_enabled`)?.checked ?? false;

    // Convert degrees to radians for server
    const startRad = (startDeg * Math.PI) / 180;
    const endRad = (endDeg * Math.PI) / 180;

    // Optimistically update local state for consistency
    myr_control_values[id] = {
      ...myr_control_values[id],
      value: startRad,
      endValue: endRad,
      enabled: enabledVal,
    };

    apiSetControl(radarId, id, {
      value: startRad,
      endValue: endRad,
      enabled: enabledVal,
    });

    exitEditMode();
  }

  return div(
    { class: "myr_control myr_sector_control", id: `myr_${id}` },
    // Hidden input for get_element_by_server_id to find
    input({ type: "hidden", id: `${control_prefix}${id}` }),
    // Header with label and Edit button
    div(
      { class: "myr_control_header" },
      span({ class: "myr_control_label" }, name),
      button(
        {
          type: "button",
          class: "myr_zone_edit_btn",
          onclick: enterEditMode,
        },
        "Edit"
      )
    ),
    // Read-only display section (clickable to enter edit mode)
    div(
      { class: "myr_sector_display", onclick: enterEditMode },
      div(
        { class: "myr_sector_summary" },
        div(
          { class: "myr_zone_summary_row" },
          span({ class: "myr_zone_summary_label" }, "Angle: "),
          span({ id: `${prefix}_display_angle` }, "0° - 0°")
        )
      )
    ),
    // Edit section (hidden by default)
    div(
      { class: "myr_sector_edit", style: "display: none;", onkeydown: onEditKey },
      div(
        { class: "myr_zone_row" },
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_start` }, "Start°"),
          input({
            type: "number",
            id: `${prefix}_edit_start`,
            min: min,
            max: max,
            step: control.stepValue ?? 1,
            value: 0,
            oninput: updateSectorPreview,
          })
        ),
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_end` }, "End°"),
          input({
            type: "number",
            id: `${prefix}_edit_end`,
            min: min,
            max: max,
            step: control.stepValue ?? 1,
            value: 0,
            oninput: updateSectorPreview,
          })
        )
      ),
      hasEnabled
        ? div(
            { class: "myr_zone_enabled" },
            label(
              { class: "myr_checkbox_label" },
              input({
                type: "checkbox",
                id: `${prefix}_edit_enabled`,
              }),
              " Enabled"
            )
          )
        : null,
      div(
        { class: "myr_zone_buttons" },
        button(
          {
            type: "button",
            class: "myr_zone_cancel_btn",
            onclick: exitEditMode,
          },
          "Cancel"
        ),
        button(
          {
            type: "button",
            class: "myr_zone_save_btn",
            onclick: saveSector,
          },
          "Save"
        )
      )
    )
  );
};

/**
 * Update sector control UI from server state (read-only display)
 */
function updateSectorUI(id, control, cv) {
  const prefix = `myr_control_${id}`;

  // Update display values
  const angleDisplay = document.getElementById(`${prefix}_display_angle`);

  if (angleDisplay) {
    let [, startAngle] = toUser(control.units, cv.value);
    let [, endAngle] = toUser(control.units, cv.endValue);
    if (control.stepValue) {
      const base = control.minValue ?? 0;
      startAngle = roundToStep(startAngle ?? 0, control.stepValue, base);
      endAngle = roundToStep(endAngle ?? 0, control.stepValue, base);
    }
    angleDisplay.textContent = `${startAngle ?? 0}° - ${endAngle ?? 0}°`;
  }

  // Hide display section when not enabled
  const container = document.getElementById(`myr_${id}`);
  const displaySection = container?.querySelector(".myr_sector_display");
  if (displaySection) {
    displaySection.style.display = cv.enabled ? "block" : "none";
  }
}

/**
 * Zone control - displays start/end angles and start/end distances
 * Shows read-only summary with Edit button; edit mode shows all fields with Cancel/Save
 * Server sends: value (start angle in radians), endValue (end angle in radians),
 *               startDistance (meters), endDistance (meters), enabled
 */
const ZoneValue = (id, name, control) => {
  const prefix = `myr_control_${id}`;

  const minAngle = control.minValue ?? -180;
  const maxAngle = control.maxValue ?? 180;
  const maxDist = control.maxDistance ?? 100000;

  function updateEditFields(zone) {
    // Update edit fields from zone data (radians/meters)
    const startAngleDeg = Math.round((zone.startAngle * 180) / Math.PI);
    const endAngleDeg = Math.round((zone.endAngle * 180) / Math.PI);

    const startAngleEl = document.getElementById(`${prefix}_edit_start_angle`);
    const endAngleEl = document.getElementById(`${prefix}_edit_end_angle`);
    const startDistEl = document.getElementById(`${prefix}_edit_start_dist`);
    const endDistEl = document.getElementById(`${prefix}_edit_end_dist`);

    if (startAngleEl) startAngleEl.value = startAngleDeg;
    if (endAngleEl) endAngleEl.value = endAngleDeg;
    if (startDistEl) startDistEl.value = Math.round(zone.startDistance);
    if (endDistEl) endDistEl.value = Math.round(zone.endDistance);
  }

  function onDragEnd(newZone) {
    // Called when user finishes dragging a handle on the viewer
    updateEditFields(newZone);
  }

  function onDragMove(newZone) {
    // Called during dragging - update edit fields in real time
    updateEditFields(newZone);
  }

  function onZoneCreated(zone) {
    // Called when user finishes drawing a zone via click-drag
    updateEditFields(zone);
    // Exit create mode, enter regular edit mode for adjustments
    setZoneCreateMode(id, false);
    setZoneEditMode(id, true, onDragEnd, onDragMove);
    // Enable the zone checkbox since user drew it, unless tracking is unavailable
    const enabled = document.getElementById(`${prefix}_edit_enabled`);
    if (!enabled.disabled) enabled.checked = true;
  }

  function startDrawMode() {
    // First ensure we're in edit mode (shows the edit section)
    const container = document.getElementById(`myr_${id}`);
    const editSection = container.querySelector(".myr_zone_edit");
    if (editSection.style.display === "none") {
      enterEditMode();
    }
    // Disable regular edit handles, enable create mode
    setZoneEditMode(id, false);
    setZoneCreateMode(id, true, onZoneCreated);
  }

  function updateZonePreview() {
    // Called when edit fields change - update the zone preview on the viewer
    const startDeg = parseInt(document.getElementById(`${prefix}_edit_start_angle`)?.value) || 0;
    const endDeg = parseInt(document.getElementById(`${prefix}_edit_end_angle`)?.value) || 0;
    const startDist = parseInt(document.getElementById(`${prefix}_edit_start_dist`)?.value) || 0;
    const endDist = parseInt(document.getElementById(`${prefix}_edit_end_dist`)?.value) || 0;

    // Convert degrees to radians for the viewer
    const startRad = (startDeg * Math.PI) / 180;
    const endRad = (endDeg * Math.PI) / 180;

    updateZoneForEditing(id, {
      startAngle: startRad,
      endAngle: endRad,
      startDistance: startDist,
      endDistance: endDist,
      enabled: true, // Always draw during editing
    });
  }

  function enterEditMode() {
    openedEdit(id, saveZone, exitEditMode);
    const container = document.getElementById(`myr_${id}`);
    const displaySection = container.querySelector(".myr_zone_display");
    const editSection = container.querySelector(".myr_zone_edit");

    // Copy current values to edit fields
    const cv = myr_control_values[id] || {};
    const [, startAngle] = toUser(control.units, cv.value);
    const [, endAngle] = toUser(control.units, cv.endValue);

    document.getElementById(`${prefix}_edit_start_angle`).value = startAngle ?? 0;
    document.getElementById(`${prefix}_edit_end_angle`).value = endAngle ?? 0;
    document.getElementById(`${prefix}_edit_start_dist`).value = Math.round(cv.startDistance ?? 0);
    document.getElementById(`${prefix}_edit_end_dist`).value = Math.round(cv.endDistance ?? 0);
    document.getElementById(`${prefix}_edit_enabled`).checked = cv.enabled ?? false;

    displaySection.style.display = "none";
    editSection.style.display = "block";

    // Enable drag handles on the viewer
    setZoneEditMode(id, true, onDragEnd, onDragMove);

    // Initialize zone preview
    updateZonePreview();
  }

  function exitEditMode() {
    const container = document.getElementById(`myr_${id}`);
    const displaySection = container.querySelector(".myr_zone_display");
    const editSection = container.querySelector(".myr_zone_edit");

    displaySection.style.display = "block";
    editSection.style.display = "none";
    openEdit.closed(exitEditMode);

    // Disable drawing and drag handles on the viewer
    setZoneCreateMode(id, false);
    setZoneEditMode(id, false);
    drawSavedZone();
  }

  function isEditing() {
    const container = document.getElementById(`myr_${id}`);
    return container.querySelector(".myr_zone_edit").style.display === "block";
  }

  // Show the zone as the server has it
  function drawSavedZone() {
    const cv = myr_control_values[id] || {};
    if (cv.enabled) {
      updateZoneForEditing(id, {
        startAngle: cv.value ?? 0,
        endAngle: cv.endValue ?? 0,
        startDistance: cv.startDistance ?? 0,
        endDistance: cv.endDistance ?? 0,
        enabled: true,
      });
    } else {
      // Zone was not enabled, clear it
      updateZoneForEditing(id, null);
    }
  }

  function saveZone() {
    const startDeg = parseInt(document.getElementById(`${prefix}_edit_start_angle`)?.value) || 0;
    const endDeg = parseInt(document.getElementById(`${prefix}_edit_end_angle`)?.value) || 0;
    const startDist = parseInt(document.getElementById(`${prefix}_edit_start_dist`)?.value) || 0;
    const endDist = parseInt(document.getElementById(`${prefix}_edit_end_dist`)?.value) || 0;
    const enabledVal = document.getElementById(`${prefix}_edit_enabled`)?.checked ?? false;

    // Convert degrees to radians for server
    const startRad = (startDeg * Math.PI) / 180;
    const endRad = (endDeg * Math.PI) / 180;

    // Optimistically update local state so exitEditMode() uses the new values
    // The server will confirm via WebSocket, but this prevents the race condition
    // where exitEditMode() restores the old values before the WebSocket arrives
    const previous = myr_control_values[id];
    const optimistic = {
      ...previous,
      value: startRad,
      endValue: endRad,
      startDistance: startDist,
      endDistance: endDist,
      enabled: enabledVal,
    };
    myr_control_values[id] = optimistic;

    apiSetControl(radarId, id, {
      value: startRad,
      endValue: endRad,
      startDistance: startDist,
      endDistance: endDist,
      enabled: enabledVal,
    }).then(({ ok, status }) => {
      if (ok) return;
      // Refused, e.g. switching it on while target tracking is unavailable:
      // the server kept its zone, so show that one again. A zone the stream
      // brought in the meantime is newer than either and stands.
      if (myr_control_values[id] === optimistic) myr_control_values[id] = previous;
      // Edit may have been opened again since; that edit is the user's
      if (!isEditing()) drawSavedZone();
      myr_error_message?.raise(
        status === 0
          ? `${name}: no answer from the server, so it may not be saved`
          : `${name} was not saved: the server refused it`
      );
    });

    exitEditMode();
  }

  return div(
    { class: "myr_control myr_zone_control", id: `myr_${id}` },
    // Hidden input for get_element_by_server_id to find
    input({ type: "hidden", id: `${control_prefix}${id}` }),
    // Header with label and Edit button
    div(
      { class: "myr_control_header" },
      span({ class: "myr_control_label" }, name),
      button(
        {
          type: "button",
          class: "myr_zone_edit_btn",
          onclick: enterEditMode,
        },
        "Edit"
      )
    ),
    // Read-only display section (clickable to enter edit mode)
    div(
      { class: "myr_zone_display", onclick: enterEditMode },
      div(
        { class: "myr_zone_summary" },
        div(
          { class: "myr_zone_summary_row" },
          span({ class: "myr_zone_summary_label" }, "Angle: "),
          span({ id: `${prefix}_display_angle` }, "0° - 0°")
        ),
        div(
          { class: "myr_zone_summary_row" },
          span({ class: "myr_zone_summary_label" }, "Distance: "),
          span({ id: `${prefix}_display_dist` }, "0 - 0 m")
        )
      )
    ),
    // Edit section (hidden by default)
    div(
      { class: "myr_zone_edit", style: "display: none;", onkeydown: onEditKey },
      div(
        { class: "myr_zone_row" },
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_start_angle` }, "Start°"),
          input({
            type: "number",
            id: `${prefix}_edit_start_angle`,
            min: minAngle,
            max: maxAngle,
            value: 0,
            oninput: updateZonePreview,
          })
        ),
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_end_angle` }, "End°"),
          input({
            type: "number",
            id: `${prefix}_edit_end_angle`,
            min: minAngle,
            max: maxAngle,
            value: 0,
            oninput: updateZonePreview,
          })
        )
      ),
      div(
        { class: "myr_zone_row" },
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_start_dist` }, "Inner (m)"),
          input({
            type: "number",
            id: `${prefix}_edit_start_dist`,
            min: 0,
            max: maxDist,
            value: 0,
            oninput: updateZonePreview,
          })
        ),
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_end_dist` }, "Outer (m)"),
          input({
            type: "number",
            id: `${prefix}_edit_end_dist`,
            min: 0,
            max: maxDist,
            value: 0,
            oninput: updateZonePreview,
          })
        )
      ),
      div(
        { class: "myr_zone_enabled" },
        label(
          { class: "myr_checkbox_label" },
          input({
            type: "checkbox",
            id: `${prefix}_edit_enabled`,
          }),
          " Enabled"
        )
      ),
      div(
        { class: "myr_zone_buttons" },
        button(
          {
            type: "button",
            class: "myr_zone_draw_btn",
            onclick: startDrawMode,
            title: "Click and drag on radar to draw zone",
          },
          "Draw"
        ),
        button(
          {
            type: "button",
            class: "myr_zone_cancel_btn",
            onclick: exitEditMode,
          },
          "Cancel"
        ),
        button(
          {
            type: "button",
            class: "myr_zone_save_btn",
            onclick: saveZone,
          },
          "Save"
        )
      )
    )
  );
};

/**
 * Update zone control UI from server state (read-only display)
 */
function updateZoneUI(id, control, cv) {
  const prefix = `myr_control_${id}`;

  // Update display values
  const angleDisplay = document.getElementById(`${prefix}_display_angle`);
  const distDisplay = document.getElementById(`${prefix}_display_dist`);

  if (angleDisplay) {
    let [, startAngle] = toUser(control.units, cv.value);
    let [, endAngle] = toUser(control.units, cv.endValue);
    if (control.stepValue) {
      const base = control.minValue ?? 0;
      startAngle = roundToStep(startAngle ?? 0, control.stepValue, base);
      endAngle = roundToStep(endAngle ?? 0, control.stepValue, base);
    }
    angleDisplay.textContent = `${startAngle ?? 0}° - ${endAngle ?? 0}°`;
  }
  if (distDisplay) {
    const startDist = Math.round(cv.startDistance ?? 0);
    const endDist = Math.round(cv.endDistance ?? 0);
    distDisplay.textContent = `${startDist} - ${endDist} m`;
  }

  // Hide display section when not enabled
  const container = document.getElementById(`myr_${id}`);
  const displaySection = container?.querySelector(".myr_zone_display");
  if (displaySection) {
    displaySection.style.display = cv.enabled ? "block" : "none";
  }
}

/**
 * Rect control - displays corner-based rectangular exclusion zones
 * Two corners (x1,y1), (x2,y2) define one edge, width is perpendicular
 * Shows read-only summary with Edit button; edit mode shows all fields with Cancel/Save
 */
const RectValue = (id, name, control) => {
  const prefix = `myr_control_${id}`;
  const maxDist = control.maxValue ?? 100000;

  function updateEditFields(rect) {
    const x1El = document.getElementById(`${prefix}_edit_x1`);
    const y1El = document.getElementById(`${prefix}_edit_y1`);
    const x2El = document.getElementById(`${prefix}_edit_x2`);
    const y2El = document.getElementById(`${prefix}_edit_y2`);
    const widthEl = document.getElementById(`${prefix}_edit_width`);

    if (x1El) x1El.value = Math.round(rect.x1 ?? 0);
    if (y1El) y1El.value = Math.round(rect.y1 ?? 0);
    if (x2El) x2El.value = Math.round(rect.x2 ?? 0);
    if (y2El) y2El.value = Math.round(rect.y2 ?? 0);
    if (widthEl) widthEl.value = Math.round(rect.width ?? 0);
  }

  function onRectCreated(rect) {
    updateEditFields(rect);
    setRectCreateMode(id, false);
    document.getElementById(`${prefix}_edit_enabled`).checked = true;
  }

  function startDrawMode() {
    const container = document.getElementById(`myr_${id}`);
    const editSection = container.querySelector(".myr_rect_edit");
    if (editSection.style.display === "none") {
      enterEditMode();
    }
    setRectCreateMode(id, true, onRectCreated);
  }

  function updateRectPreview() {
    const x1 = parseFloat(document.getElementById(`${prefix}_edit_x1`)?.value) || 0;
    const y1 = parseFloat(document.getElementById(`${prefix}_edit_y1`)?.value) || 0;
    const x2 = parseFloat(document.getElementById(`${prefix}_edit_x2`)?.value) || 0;
    const y2 = parseFloat(document.getElementById(`${prefix}_edit_y2`)?.value) || 0;
    const width = parseFloat(document.getElementById(`${prefix}_edit_width`)?.value) || 0;

    updateRectForEditing(id, {
      x1,
      y1,
      x2,
      y2,
      width,
      enabled: true,
    });
  }

  function enterEditMode() {
    openedEdit(id, saveRect, exitEditMode);
    const container = document.getElementById(`myr_${id}`);
    const displaySection = container.querySelector(".myr_rect_display");
    const editSection = container.querySelector(".myr_rect_edit");

    const cv = myr_control_values[id] || {};
    document.getElementById(`${prefix}_edit_x1`).value = Math.round(cv.x1 ?? 0);
    document.getElementById(`${prefix}_edit_y1`).value = Math.round(cv.y1 ?? 0);
    document.getElementById(`${prefix}_edit_x2`).value = Math.round(cv.x2 ?? 0);
    document.getElementById(`${prefix}_edit_y2`).value = Math.round(cv.y2 ?? 0);
    document.getElementById(`${prefix}_edit_width`).value = Math.round(cv.width ?? 0);
    document.getElementById(`${prefix}_edit_enabled`).checked = cv.enabled ?? false;

    displaySection.style.display = "none";
    editSection.style.display = "block";

    updateRectPreview();
  }

  function exitEditMode() {
    const container = document.getElementById(`myr_${id}`);
    const displaySection = container.querySelector(".myr_rect_display");
    const editSection = container.querySelector(".myr_rect_edit");

    displaySection.style.display = "block";
    editSection.style.display = "none";
    openEdit.closed(exitEditMode);

    setRectCreateMode(id, false);

    const cv = myr_control_values[id] || {};
    if (cv.enabled) {
      updateRectForEditing(id, {
        x1: cv.x1 ?? 0,
        y1: cv.y1 ?? 0,
        x2: cv.x2 ?? 0,
        y2: cv.y2 ?? 0,
        width: cv.width ?? 0,
        enabled: true,
      });
    } else {
      updateRectForEditing(id, null);
    }
  }

  function saveRect() {
    const x1 = parseFloat(document.getElementById(`${prefix}_edit_x1`)?.value) || 0;
    const y1 = parseFloat(document.getElementById(`${prefix}_edit_y1`)?.value) || 0;
    const x2 = parseFloat(document.getElementById(`${prefix}_edit_x2`)?.value) || 0;
    const y2 = parseFloat(document.getElementById(`${prefix}_edit_y2`)?.value) || 0;
    const width = parseFloat(document.getElementById(`${prefix}_edit_width`)?.value) || 0;
    const enabledVal = document.getElementById(`${prefix}_edit_enabled`)?.checked ?? false;

    myr_control_values[id] = {
      ...myr_control_values[id],
      x1,
      y1,
      x2,
      y2,
      width,
      enabled: enabledVal,
    };

    apiSetControl(radarId, id, {
      x1,
      y1,
      x2,
      y2,
      width,
      enabled: enabledVal,
    });

    exitEditMode();
  }

  return div(
    { class: "myr_control myr_rect_control", id: `myr_${id}` },
    input({ type: "hidden", id: `${control_prefix}${id}` }),
    div(
      { class: "myr_control_header" },
      span({ class: "myr_control_label" }, name),
      button(
        {
          type: "button",
          class: "myr_zone_edit_btn",
          onclick: enterEditMode,
        },
        "Edit"
      )
    ),
    div(
      { class: "myr_rect_display", onclick: enterEditMode },
      div(
        { class: "myr_zone_summary" },
        div(
          { class: "myr_zone_summary_row" },
          span({ class: "myr_zone_summary_label" }, "Edge: "),
          span({ id: `${prefix}_display_edge` }, "(0,0) - (0,0)")
        ),
        div(
          { class: "myr_zone_summary_row" },
          span({ class: "myr_zone_summary_label" }, "Width: "),
          span({ id: `${prefix}_display_width` }, "0 m")
        )
      )
    ),
    div(
      { class: "myr_rect_edit", style: "display: none;", onkeydown: onEditKey },
      div(
        { class: "myr_zone_row" },
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_x1` }, "X1 (m)"),
          input({
            type: "number",
            id: `${prefix}_edit_x1`,
            min: -maxDist,
            max: maxDist,
            value: 0,
            oninput: updateRectPreview,
          })
        ),
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_y1` }, "Y1 (m)"),
          input({
            type: "number",
            id: `${prefix}_edit_y1`,
            min: -maxDist,
            max: maxDist,
            value: 0,
            oninput: updateRectPreview,
          })
        )
      ),
      div(
        { class: "myr_zone_row" },
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_x2` }, "X2 (m)"),
          input({
            type: "number",
            id: `${prefix}_edit_x2`,
            min: -maxDist,
            max: maxDist,
            value: 0,
            oninput: updateRectPreview,
          })
        ),
        div(
          { class: "myr_zone_field" },
          label({ for: `${prefix}_edit_y2` }, "Y2 (m)"),
          input({
            type: "number",
            id: `${prefix}_edit_y2`,
            min: -maxDist,
            max: maxDist,
            value: 0,
            oninput: updateRectPreview,
          })
        )
      ),
      div(
        { class: "myr_zone_row" },
        div(
          { class: "myr_zone_field myr_zone_field_wide" },
          label({ for: `${prefix}_edit_width` }, "Width (m)"),
          input({
            type: "number",
            id: `${prefix}_edit_width`,
            min: 0,
            max: maxDist,
            value: 0,
            oninput: updateRectPreview,
          })
        )
      ),
      div(
        { class: "myr_zone_enabled" },
        label(
          { class: "myr_checkbox_label" },
          input({
            type: "checkbox",
            id: `${prefix}_edit_enabled`,
          }),
          " Enabled"
        )
      ),
      div(
        { class: "myr_zone_buttons" },
        button(
          {
            type: "button",
            class: "myr_zone_draw_btn",
            onclick: startDrawMode,
            title: "Click 3 times on radar: corner 1, corner 2, then width",
          },
          "Draw"
        ),
        button(
          {
            type: "button",
            class: "myr_zone_cancel_btn",
            onclick: exitEditMode,
          },
          "Cancel"
        ),
        button(
          {
            type: "button",
            class: "myr_zone_save_btn",
            onclick: saveRect,
          },
          "Save"
        )
      )
    )
  );
};

/**
 * Update rect control UI from server state (read-only display)
 */
function updateRectUI(id, control, cv) {
  const prefix = `myr_control_${id}`;

  const edgeDisplay = document.getElementById(`${prefix}_display_edge`);
  const widthDisplay = document.getElementById(`${prefix}_display_width`);

  if (edgeDisplay) {
    const x1 = Math.round(cv.x1 ?? 0);
    const y1 = Math.round(cv.y1 ?? 0);
    const x2 = Math.round(cv.x2 ?? 0);
    const y2 = Math.round(cv.y2 ?? 0);
    edgeDisplay.textContent = `(${x1},${y1}) - (${x2},${y2})`;
  }
  if (widthDisplay) {
    const width = Math.round(cv.width ?? 0);
    widthDisplay.textContent = `${width} m`;
  }

  const container = document.getElementById(`myr_${id}`);
  const displaySection = container?.querySelector(".myr_rect_display");
  if (displaySection) {
    displaySection.style.display = cv.enabled ? "block" : "none";
  }
}

function buildControls() {
  let controlsEl = document.getElementById("myr_controls");
  if (!controlsEl) return;
  // Its fields go with the old controls, and the new ones start at zero
  cancelOpenEdit();
  controlsEl.innerHTML = "";

  // First, collect all controls and sort by id
  const sortById = (a, b) => (a.id || 0) - (b.id || 0);
  const allControls = Object.entries(myr_capabilities.controls)
    .filter(([k]) => k !== "power" && k !== "range")
    .map(([k, v]) => ({ ...v, controlId: k }))
    .sort(sortById);

  // Group controls by category, preserving order of first occurrence
  const categories = {};
  const categoryOrder = [];

  for (const control of allControls) {
    const category = control.category || "basic";

    if (!categories[category]) {
      categories[category] = [];
      categoryOrder.push(category);
    }
    categories[category].push(control);
  }

  // Build sections for each category in order
  for (const category of categoryOrder) {
    const categoryTitle = category.charAt(0).toUpperCase() + category.slice(1);
    const section = div(
      { class: `myr_control_section myr_${category}_section` },
      div({ class: "myr_section_header" }, categoryTitle)
    );
    van.add(controlsEl, section);

    for (const control of categories[category]) {
      const k = control.controlId;
      const v = control;

      van.add(section, buildSingleControl(k, v));

      // Add auto/enabled buttons
      if (v.hasAuto) {
        van.add(get_element_by_server_id(k).parentNode, AutoButton(k));
      }
      if (v.hasEnabled && !v.isReadOnly && v.dataType !== "sector" && v.dataType !== "zone") {
        van.add(get_element_by_server_id(k).parentNode, EnabledButton(k));
      }
    }

    // Add "Acquire Target" button to the targets section
    if (category === "targets") {
      van.add(section, buildAcquireTargetControl());
    }
  }
  updateTrackingActions();
}

/**
 * Build the Acquire Target control with button and status text
 */
function buildAcquireTargetControl() {
  return div(
    { class: "myr_control myr_acquire_target_control" },
    button(
      {
        type: "button",
        class: "myr_action_button myr_acquire_target_btn",
        id: "myr_acquire_target_btn",
        onclick: () => setAcquireTargetMode(!acquireTargetMode),
      },
      "Acquire targets"
    ),
    div(
      {
        class: "myr_acquire_target_status",
        id: "myr_acquire_target_status",
        style: "display: none;",
      },
      ""
    )
  );
}

function buildSingleControl(k, v) {
  if (v.isReadOnly || v.readOnly) {
    return ReadOnlyValue(k, v.name);
  } else if (v.dataType === "button") {
    return ButtonValue(k, v.name);
  } else if (v.dataType === "string") {
    return StringValue(k, v.name);
  } else if (v.dataType === "sector") {
    return SectorValue(k, v.name, v);
  } else if (v.dataType === "zone") {
    return ZoneValue(k, v.name, v);
  } else if (v.dataType === "rect") {
    return RectValue(k, v.name, v);
  } else if ("validValues" in v && "descriptions" in v) {
    return SelectValue(k, v.name, v.validValues, v.descriptions);
  } else if (
    "maxValue" in v &&
    v.maxValue <= 100 &&
    (!v.units || (v.units !== "m/s" && v.units !== "m" && v.units !== "deg"))
  ) {
    const min = v.minValue || 0;
    const max = v.maxValue;
    const numSteps = max - min;
    // Use discrete slider with tick marks for controls with few values (2-10)
    if (numSteps >= 1 && numSteps <= 9) {
      return DiscreteSliderValue(k, v.name, min, max, 0);
    }
    return RangeValue(k, v.name, min, max, 0);
  } else {
    return NumericValue(k, v.name, v);
  }
}

// ============================================================================
// Control Value Setting (from v1 setControl)
// ============================================================================

/**
 * Render a control the radar has not reported a value for. The display shows
 * a dash rather than a number, and any input is left untouched so it does not
 * present an invented setting as the current one.
 */
function showUnsetControl(i, control, cv) {
  if (control.isReadOnly || control.readOnly) {
    i.innerHTML = "&mdash;";
    return;
  }
  if (
    control.dataType === "sector" ||
    control.dataType === "zone" ||
    control.dataType === "rect"
  ) {
    return;
  }
  const n =
    document.getElementById(control_prefix + cv.id + "_display") ||
    i.parentNode.querySelector(".myr_numeric");
  if (n) {
    n.innerHTML = "&mdash;";
  }
  const d =
    document.getElementById(control_prefix + cv.id + "_desc") ||
    i.parentNode.querySelector(".myr_description");
  if (d) {
    d.innerHTML = "";
  }
}

function setControlValue(cv) {
  myr_control_values[cv.id] = cv;

  let i = get_element_by_server_id(cv.id);
  let control = getControl(cv.id);
  let units = undefined;
  var value;

  // Update DOM elements if they exist
  if (i && control) {
    if (control.hasAutoAdjustable && cv.auto) {
      value = cv.autoValue;
    } else {
      value = cv.value;
    }

    // A control the radar has not reported yet carries no value at all — a
    // Furuno dual-range B channel has no range until its first command
    // activates it. Only the value rendering is skipped: `undefined` reaching
    // innerHTML shows the literal text "undefined" (or "undefined m" once
    // units are appended). Everything below — auto and enabled state, the
    // allowed flag, errors, and the callbacks — still applies, because those
    // are independent of whether a value has arrived.
    const unset = value === undefined || value === null;
    if (unset) {
      showUnsetControl(i, control, cv);
    }

    let html = value;
    if (!unset && control.units && cv.id !== "range") {
      [units, value] = toUser(control.units, value);
      if (control.stepValue) {
        value = roundToStep(value, control.stepValue, control.minValue ?? 0);
      }
      // Floor time values displayed in hours (operating time, transmit time)
      if (units === "h") {
        value = Math.floor(value);
      }
      html = value + " " + units;
    }

    // For read-only controls, update the element directly (it's a span with myr_info_value)
    if (control.isReadOnly || control.readOnly) {
      // showUnsetControl already wrote the placeholder here.
      if (!unset) i.innerHTML = control.descriptions?.[value] ?? html;
    } else if (control && control.dataType === "sector") {
      updateSectorUI(cv.id, control, cv);
    } else if (control && control.dataType === "zone") {
      updateZoneUI(cv.id, control, cv);
    } else if (control && control.dataType === "rect") {
      updateRectUI(cv.id, control, cv);
    } else {
      // Update numeric display
      let n = document.getElementById(control_prefix + cv.id + "_display");
      if (!n) {
        n = i.parentNode.querySelector(".myr_numeric");
      }
      if (n && !unset) {
        n.innerHTML = html;
      }

      // Update description display
      let d = document.getElementById(control_prefix + cv.id + "_desc");
      if (!d) {
        d = i.parentNode.querySelector(".myr_description");
      }
      // The slider's bounds follow the auto mode, not the value: switching
      // auto on an auto-adjustable control changes which range the slider
      // spans. Applied even when unset, so a control still waiting for its
      // first report has the right bounds the moment a value arrives — and
      // regardless of whether a description element exists to render into.
      if (control.hasAutoAdjustable) {
        if (cv.auto) {
          i.min = control.autoAdjustMinValue;
          i.max = control.autoAdjustMaxValue;
        } else {
          i.min = control.minValue;
          i.max = control.maxValue;
        }
      }

      if (d && !unset) {
        let description = control.descriptions
          ? control.descriptions[value]
          : undefined;
        if (!description && control.hasAutoAdjustable && cv.auto) {
          description =
            "A" + (value > 0 ? "+" + value : "") + (value < 0 ? value : "");
        }
        if (!description) {
          description = html;
        }
        d.innerHTML = description;
      }

      // Set input value after setting min/max. Left alone when unset, so the
      // slider does not present an invented position as the current setting.
      if (!unset) i.value = value;

      // Update tick marks for discrete sliders
      if (i.classList.contains("myr_slider_discrete")) {
        updateTickMarks(i);
      }

      // Handle auto toggle switch
      if (control.hasAuto && "auto" in cv) {
        let autoCheckbox = i.parentNode.querySelector(".myr_auto_toggle");
        if (autoCheckbox) {
          autoCheckbox.checked = cv.auto;
        }
        let display = cv.auto && !control.hasAutoAdjustable ? "none" : "block";
        if (n) n.style.display = display;
        if (d) d.style.display = display;
        i.style.display = display;
      }

      // Handle enabled checkbox
      if ("enabled" in cv) {
        let checkbox = i.parentNode.querySelector(".myr_enabled");
        if (checkbox) {
          checkbox.checked = cv.enabled;
        }
        let display = cv.enabled ? "block" : "none";
        if (n) n.style.display = display;
        if (d) d.style.display = display;
        i.style.display = display;
      }

      // Special handling for Spoke Processing control - update PPI
      if (cv.id === "spokeProcessing" && window.ppi?.setProcessingMode) {
        window.ppi.setProcessingMode(SpokeProcessingMode.fromIndex(cv.value));
      }

      // Handle allowed/disallowed state
      if (cv.hasOwnProperty("allowed")) {
        let p = i.parentNode;
        if (!cv.allowed) {
          p.classList.add("myr_readonly");
          i.disabled = true;
        } else {
          p.classList.remove("myr_readonly");
          i.disabled = false;
        }
      }
    }

    // Show error if present
    if (cv.error && myr_error_message) {
      myr_error_message.raise(cv.error);
    }
  }

  if (TRACKING_CONTROLS.includes(cv.id)) {
    updateTrackingActions();
  }

  // Always notify control callbacks (even if no DOM element exists)
  controlCallbacks.forEach((cb) => {
    cb(cv.id, cv);
  });
}

/**
 * Grey out, but keep showing, what the server would refuse while target
 * tracking is unavailable, with the reason as tooltip.
 */
function updateTrackingActions() {
  const reason = trackingUnavailableReason(
    myr_control_values,
    myr_capabilities?.controls?.targetTracking
  );
  const blocked = blockedTrackingActions(myr_control_values, reason);
  const block = (el, greyed, off) => {
    if (!el) return;
    el.disabled = off;
    el.title = off ? reason : "";
    greyed.classList.toggle("myr_unavailable", off);
    greyed.title = el.title;
  };

  for (const id of ["guardZone1", "guardZone2"]) {
    const checkbox = document.getElementById(`${control_prefix}${id}_edit_enabled`);
    block(checkbox, checkbox?.parentNode, blocked[id]);
    if (checkbox) checkbox.checked = zoneEnabledChecked(blocked[id], checkbox.checked);
  }

  const autoTrack = get_element_by_server_id("dopplerAutoTrack");
  block(autoTrack, autoTrack?.closest(".myr_control"), blocked.dopplerAutoTrack);

  const acquire = document.getElementById("myr_acquire_target_btn");
  block(acquire, acquire, blocked.acquire);
  if (blocked.acquire && acquireTargetMode) {
    setAcquireTargetMode(false);
  }
}

// ============================================================================
// Event Handlers (from v1)
// ============================================================================

function do_change(v) {
  let id = html_to_server_id(v.id);

  let control = getControl(id);
  let update = myr_control_values[id] ?? { id };
  let message = {};
  let value = v.value;

  if ("user_units" in control && id !== "range") {
    message.units = control.user_units;
    value = Number(value);
  }

  // The wire/server convention is SI; setControlValue converts SI -> user
  // for display. The input here is in user_units, so convert back to SI
  // before storing in `update`, otherwise setControlValue would re-apply the
  // SI -> user conversion (e.g. 30 deg -> 1718 deg).
  let storeValue = value;
  if (
    "user_units" in control &&
    control.user_units &&
    control.units &&
    control.user_units !== control.units
  ) {
    [, storeValue] = toSI(control.user_units, value);
  }

  // Check if auto mode is active from current control state
  let auto = update.auto || false;
  update.auto = auto;
  message.auto = auto;
  if (auto && control.hasAutoAdjustable) {
    update.autoValue = storeValue;
    message.autoValue = value;
  } else {
    update.value = storeValue;
    message.value = value;
  }

  let checkbox = document.getElementById(v.id + enabled_postfix);
  if (checkbox) {
    update.enabled = checkbox.checked;
    message.enabled = checkbox.checked;
  }

  setControlValue(update);
  sendControlToServer(id, message);
}

function do_toggle_auto(checkbox) {
  let id = html_to_server_id(checkbox.id);

  let update = myr_control_values[id] || { id: id };
  update.auto = checkbox.checked;
  setControlValue(update);

  sendControlToServer(id, { id: id, auto: checkbox.checked });
}

function do_change_enabled(checkbox) {
  let v = document.getElementById(html_to_value_id(checkbox.id));
  do_change(v);
}

function do_button(e) {
  let v = e.target.previousElementSibling;
  let id = html_to_server_id(v.id);
  sendControlToServer(id, { id: id, value: v.value });
}

function do_input() {
  // Real-time feedback while dragging (optional)
}

// How long the radar gets to report a setting back before the GUI stops
// presenting it as applied.
const CONTROL_CONFIRM_TIMEOUT_MS = 5000;

// Controls whose value the radar reports over the state stream, learned as
// those reports arrive. A write-only action such as "clear trails" never comes
// back with a value, so it must never be judged unconfirmed.
const reportedControls = new Set();

// controlId -> pending confirmation timer
const unconfirmedTimers = new Map();

/** The `.myr_control` box a control lives in, or null if it is not on screen. */
function controlElement(controlId) {
  const el =
    get_element_by_server_id(controlId) ||
    document.getElementById(`myr_${controlId}`);
  return el ? el.closest(".myr_control") : null;
}

/**
 * Flag a control as not applied. The GUI updates a control optimistically the
 * moment the user moves it, so without this a request the radar never adopted
 * — or never even received — stays on screen looking like the live setting.
 */
function markControlUnconfirmed(controlId, reason) {
  clearConfirmationTimer(controlId);

  console.warn(`Control ${controlId} unconfirmed: ${reason}`);
  const box = controlElement(controlId);
  if (box) {
    box.classList.add("myr_control_unconfirmed");
    box.title = reason;
  }
}

function clearConfirmationTimer(controlId) {
  const timer = unconfirmedTimers.get(controlId);
  if (timer !== undefined) {
    clearTimeout(timer);
    unconfirmedTimers.delete(controlId);
  }
}

/** Called when the radar reports a value: the control is live again. */
function confirmControl(controlId) {
  reportedControls.add(controlId);
  clearConfirmationTimer(controlId);

  const box = controlElement(controlId);
  if (box) {
    box.classList.remove("myr_control_unconfirmed");
    box.removeAttribute("title");
  }
}

async function sendControlToServer(controlId, message) {
  if (playbackMode) {
    console.log(`Playback mode: ignoring control ${controlId}`);
    return;
  }

  if (localView.active && localView.handles(controlId)) {
    showLocally(controlId, message);
    return;
  }

  console.log(`Sending control: ${controlId} = ${JSON.stringify(message)}`);

  if (reportedControls.has(controlId)) {
    clearConfirmationTimer(controlId);
    unconfirmedTimers.set(
      controlId,
      setTimeout(
        () =>
          markControlUnconfirmed(
            controlId,
            "The radar did not confirm this setting"
          ),
        CONTROL_CONFIRM_TIMEOUT_MS
      )
    );
  }

  const { ok, status } = await apiSetControl(radarId, controlId, message);
  if (ok) return;
  if (!emulated || !refusesChanges(status)) {
    markControlUnconfirmed(controlId, "Could not reach mayara to set this");
    return;
  }

  clearConfirmationTimer(controlId);
  if (!localView.active) {
    localView.activate();
    myr_error_message?.raise(VIEW_ONLY_MESSAGE);
  }
  if (localView.handles(controlId)) {
    showLocally(controlId, message);
  } else {
    markControlUnconfirmed(controlId, VIEW_ONLY_REASON);
  }
}

const VIEW_ONLY_REASON = "This login may watch the radar but not change it";
const VIEW_ONLY_MESSAGE =
  "You may watch this radar but not change it. Gain, sea and range now change this screen only.";

/** Applies a setting to this screen's picture instead of the radar. */
function showLocally(controlId, message) {
  const { units, ...settings } = message;
  const cv = localView.set({
    ...myr_control_values[controlId],
    ...settings,
    id: controlId,
  });
  confirmControl(controlId);
  setControlValue(cv);
}

// ============================================================================
// ID Conversion Helpers
// ============================================================================

function get_element_by_server_id(id) {
  let did = control_prefix + id;
  return document.getElementById(did);
}

function html_to_server_id(id) {
  let r = id;
  if (r.startsWith(control_prefix)) {
    r = r.substr(control_prefix.length);
  }
  return html_to_value_id(r);
}

function html_to_value_id(id) {
  let r = id;
  if (r.endsWith(auto_postfix)) {
    r = r.substr(0, r.length - auto_postfix.length);
  }
  if (r.endsWith(enabled_postfix)) {
    r = r.substr(0, r.length - enabled_postfix.length);
  }
  return r;
}

// ============================================================================
// WebSocket State Streaming (v2 Signal K protocol)
// ============================================================================

let reconnectAttempts = 0;
let reconnectTimer = null;
const MAX_RECONNECT_DELAY = 30000;
const BASE_RECONNECT_DELAY = 1000;

function connectStateStream(streamUrl, radarIdParam) {
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  // Only show DISCONNECTED if the state stream wasn't already open.
  // When loadRadar restarts the spoke stream it also calls connectStateStream,
  // which may replace a working state connection. Showing DISCONNECTED in that
  // case causes a visible flash while waiting for the server to re-send power
  // state — Firefox is slower to complete this round-trip than Chrome/Safari.
  const wasConnected = stateWebSocket?.readyState === WebSocket.OPEN;
  if (stateWebSocket) {
    stateWebSocket.close();
    stateWebSocket = null;
  }

  const streamUrlWithParams = streamUrl.includes("?")
    ? `${streamUrl}&subscribe=none`
    : `${streamUrl}?subscribe=none`;

  console.log(`Connecting to state stream: ${streamUrlWithParams}`);

  const ws = new WebSocket(streamUrlWithParams);
  stateWebSocket = ws;

  ws.onopen = () => {
    console.log("State stream connected");
    reconnectAttempts = 0;
    // Power state will be updated when we receive the first control values
  };

  if (!wasConnected) {
    notifyDisconnected();
  }

  ws.onmessage = (event) => {
    try {
      const message = JSON.parse(event.data);

      if (message.updates) {
        // A control's definition can change while we are connected — the
        // server marks controls read-only when it discovers the radar cannot
        // be commanded, and settable again when it can. Rebuild the panel when
        // that happens rather than leaving stale widgets on screen.
        let metaChanged = false;
        for (const update of message.updates) {
          if (update.meta) {
            for (const item of update.meta) {
              const pathParts = item.path.split(".");
              if (
                pathParts.length === 4 &&
                pathParts[0] === "radars" &&
                pathParts[1] === radarIdParam &&
                pathParts[2] === "controls"
              ) {
                const controlId = pathParts[pathParts.length - 1];

                let control = convertControlToUserUnits(controlId, item.value);
                let newc = JSON.stringify(control);
                let oldc = JSON.stringify(myr_capabilities.controls[controlId]);
                if (oldc != newc) {
                  console.log(
                    `meta data changed: ${controlId} from ${oldc} to ${newc}`
                  );
                  myr_capabilities.controls[controlId] = control;
                  metaChanged = true;
                } else {
                  console.log(`No change to meta data for ${controlId}`);
                }
              }
            }
          }
          if (update.values) {
            for (const item of update.values) {
              const pathParts = item.path.split(".");
              if (
                pathParts.length === 4 &&
                pathParts[0] === "radars" &&
                pathParts[1] === radarIdParam &&
                pathParts[2] === "controls"
              ) {
                const controlId = pathParts[pathParts.length - 1];

                console.log(
                  `Receiving control value: ${controlId} = ${JSON.stringify(
                    item.value
                  )}`
                );

                const cv = { ...item.value, id: controlId };
                confirmControl(controlId);
                setControlValue(localView.radarReported(cv));
                // Only what the radar reports changes the spokes that arrive
                if (controlId === "imageResolution" && window.ppi?.setImageResolution) {
                  window.ppi.setImageResolution(cv.value);
                }
              }
              // Notify stream message callbacks for all values (targets, etc.)
              streamMessageCallbacks.forEach((cb) => {
                cb(item.path, item.value);
              });
            }
          }
        }
        if (metaChanged) {
          // Rebuilding empties the panel, so put the values we already know
          // straight back; the stream only re-sends them when they change.
          buildControls();
          Object.values(myr_control_values).forEach(setControlValue);
        }
      } else if (message.name && message.version) {
        console.log("Connected to " + message.name + " v" + message.version);

        const subscription = {
          subscribe: [
            {
              path: `radars.${radarIdParam}.controls.*`,
              policy: "instant",
            },
            {
              path: `radars.${radarIdParam}.targets.*`,
              policy: "instant",
            },
            {
              path: `notifications.radar.${radarIdParam}.*`,
              policy: "instant",
            },
          ],
        };

        console.log("Subscribing to radar controls, targets and notifications:", subscription);
        ws.send(JSON.stringify(subscription));
      }
    } catch (err) {
      console.error("Error processing state stream message:", err);
    }
  };

  ws.onerror = (error) => {
    console.error("State stream error:", error);
    notifyDisconnected();
  };

  ws.onclose = () => {
    if (stateWebSocket !== ws) {
      return; // Superseded by a newer connection
    }
    console.log("State stream closed");
    stateWebSocket = null;
    notifyDisconnected();

    reconnectAttempts++;
    const delay = Math.min(
      BASE_RECONNECT_DELAY * Math.pow(2, reconnectAttempts - 1),
      MAX_RECONNECT_DELAY
    );

    console.log(
      `Reconnecting state stream in ${delay}ms (attempt ${reconnectAttempts})`
    );
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      if (radarId) {
        connectStateStream(streamUrl, radarIdParam);
      }
    }, delay);
  };
}

function disconnectStateStream() {
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (stateWebSocket) {
    stateWebSocket.close();
    stateWebSocket = null;
  }
  reconnectAttempts = 0;
}

/**
 * Notify callbacks that connection to the server is lost
 */
function notifyDisconnected() {
  controlCallbacks.forEach((cb) => {
    cb("power", { id: "power", value: "disconnected" });
  });
}

// ============================================================================
// Initialization
// ============================================================================

setTimeout(() => {
  if (radarCallbacks.length === 0) {
    window.onload = function () {
      const urlParams = new URLSearchParams(window.location.search);
      const id = urlParams.get("id");
      loadRadar(id);
    };
  }
}, 0);

async function loadRadar(id) {
  try {
    await detectMode();

    if (!id) {
      const ids = await fetchRadarIds();
      if (ids.length > 0) {
        id = ids[0];
      }
    }

    if (!id) {
      console.error("No radar found");
      showError("No radar found. Please check connection.");
      setTimeout(() => loadRadar(null), 10000);
      return;
    }

    radarId = id;

    const radars = await fetchRadars();
    const radarInfo = radars[radarId];
    // Server marks playback radars via the `replay` flag. Fall back to the
    // legacy `playback-` key prefix for older recordings or stale clients.
    playbackMode = (radarInfo && radarInfo.replay === true) || isPlaybackRadar(id);
    emulated = radarInfo?.brand === EMULATOR_BRAND;
    console.log(
      `Loading radar: ${radarId}${playbackMode ? " (playback mode)" : ""}`
    );

    myr_capabilities = await fetchCapabilities(radarId);
    console.log("Capabilities:", myr_capabilities);

    // Convert to user units
    myr_capabilities.controls = convertControlsToUserUnits(
      myr_capabilities.controls || {}
    );
    myr_error_message = new TemporaryMessage("myr_error");

    // Build UI
    buildControls();

    // Connect to state stream
    let controlStreamUrl = radarInfo?.streamUrl;
    if (!controlStreamUrl) {
      controlStreamUrl = wsBase("/signalk/v1/stream");
    }
    connectStateStream(controlStreamUrl, radarId);

    // Get spokeDataUrl
    let spokeDataUrl = radarInfo?.spokeDataUrl;
    if (!spokeDataUrl) {
      spokeDataUrl = wsBase(
        `/signalk/v2/api/vessels/self/radars/${radarId}/spokes`
      );
    }

    // Notify callbacks
    radarCallbacks.forEach((cb) =>
      cb({
        id: radarId,
        name: `${myr_capabilities.make} ${myr_capabilities.model}`,
        capabilities: myr_capabilities,
        spokeDataUrl: spokeDataUrl,
      })
    );
  } catch (err) {
    console.error("Failed to load radar:", err);
    showError(`Failed to load radar: ${err.message}`);
    setTimeout(() => loadRadar(id), 10000);
  }
}

function showError(message) {
  const errorEl = document.getElementById("myr_error");
  if (errorEl) {
    errorEl.textContent = message;
    errorEl.style.visibility = "visible";
    setTimeout(() => {
      errorEl.style.visibility = "hidden";
    }, 5000);
  }
}

// ============================================================================
// Exported Helper Functions
// ============================================================================

function getControl(controlId) {
  return myr_capabilities.controls[controlId];
}

function getPowerState() {
  return myr_control_values.power?.value || 0;
}

function convertTimeToSeconds(value, units) {
  switch (units) {
    case "h":
      return value * 3600;
    case "min":
      return value * 60;
    case "s":
    default:
      return value;
  }
}

function getOperatingTime() {
  const onTimeControl = getControl("operatingTime");
  const txTimeControl = getControl("transmitTime");

  return {
    onTime: onTimeControl
      ? convertTimeToSeconds(
          myr_control_values.operatingTime?.value || 0,
          onTimeControl.units || "s"
        )
      : null,
    txTime: txTimeControl
      ? convertTimeToSeconds(
          myr_control_values.transmitTime?.value || 0,
          txTimeControl.units || "s"
        )
      : null,
  };
}

function isPlaybackMode() {
  return playbackMode;
}

// Power states: 0 = off, 1 = standby, 2 = transmit.
const POWER_STANDBY = 1;
const POWER_TRANSMIT = 2;

function togglePower() {
  // The power icon is a transmit toggle: transmit <-> standby. It must not
  // cycle into Off even when the radar advertises Off as a valid value
  // (Quantum does) — powering a radar down is a deliberate action done via
  // the API, not something a single click should do by accident.
  const currentValue = Number(myr_control_values.power?.value ?? 0);
  const nextValue =
    currentValue === POWER_TRANSMIT ? POWER_STANDBY : POWER_TRANSMIT;

  sendControlToServer("power", { value: nextValue });
}

// ============================================================================
// Range Zoom Functions
// ============================================================================

/**
 * Get current range value and valid values
 */
function getRangeInfo() {
  const controlId = "range";

  const control = myr_capabilities.controls[controlId];
  const currentValue = myr_control_values[controlId]?.value;
  const validValues = control?.validValues || [];

  return { controlId, control, currentValue, validValues };
}

/**
 * Zoom in - go to shorter range (previous in validValues, smaller value)
 */
function zoomIn() {
  const info = getRangeInfo();
  if (!info || info.validValues.length === 0) return;

  const { controlId, currentValue, validValues } = info;

  if (localView.active) {
    const next = localView.nextRange(validValues, Number(currentValue), false);
    if (next !== undefined) sendControlToServer(controlId, { value: next });
    return;
  }

  // Find current index
  const currentIndex = validValues.findIndex(
    (v) => Number(v) === Number(currentValue)
  );

  // No range reported yet (range B of a dual-range radar stays unknown until
  // its first command activates it) — send the shortest range to start from.
  if (currentIndex === -1) {
    sendControlToServer(controlId, { value: validValues[0] });
    return;
  }

  // Go to previous (shorter) range
  if (currentIndex > 0) {
    const newValue = validValues[currentIndex - 1];
    sendControlToServer(controlId, { value: newValue });
  }
}

/**
 * Zoom out - go to longer range (next in validValues, larger value)
 */
function zoomOut() {
  const info = getRangeInfo();
  if (!info || info.validValues.length === 0) return;

  const { controlId, currentValue, validValues } = info;

  if (localView.active) {
    const next = localView.nextRange(validValues, Number(currentValue), true);
    if (next !== undefined) sendControlToServer(controlId, { value: next });
    return;
  }

  // Find current index
  const currentIndex = validValues.findIndex(
    (v) => Number(v) === Number(currentValue)
  );

  // No range reported yet (range B of a dual-range radar stays unknown until
  // its first command activates it) — send the shortest range to start from.
  if (currentIndex === -1) {
    sendControlToServer(controlId, { value: validValues[0] });
    return;
  }

  // Go to next (longer) range
  if (currentIndex < validValues.length - 1) {
    const newValue = validValues[currentIndex + 1];
    sendControlToServer(controlId, { value: newValue });
  }
}

/**
 * Get current range display text
 */
function getCurrentRangeDisplay() {
  const info = getRangeInfo();
  if (!info) return "";

  const { control, currentValue } = info;
  if (control?.descriptions && control.descriptions[currentValue]) {
    return control.descriptions[currentValue];
  }
  return currentValue ? `${currentValue} m` : "";
}

// ============================================================================
// Target Acquisition Mode
// ============================================================================

/**
 * Get the current radar ID
 */
function getRadarId() {
  return radarId;
}

/**
 * Check if acquire target mode is active
 */
function isAcquireTargetMode() {
  return acquireTargetMode;
}

/**
 * Set acquire target mode
 * @param {boolean} enabled - Whether to enable acquire target mode
 */
function setAcquireTargetMode(enabled) {
  acquireTargetMode = enabled;
  console.log(`setAcquireTargetMode: ${enabled}, ${acquireTargetModeCallbacks.length} callbacks registered`);

  // Clear any existing auto-revert timer
  if (acquireTargetModeTimer) {
    clearTimeout(acquireTargetModeTimer);
    acquireTargetModeTimer = null;
  }

  // Set auto-revert timer when enabling
  if (enabled) {
    acquireTargetModeTimer = setTimeout(() => {
      setAcquireTargetMode(false);
    }, 20000);
  }

  // Update button state
  const btn = document.getElementById("myr_acquire_target_btn");
  if (btn) {
    btn.classList.toggle("myr_acquire_active", enabled);
  }

  // Update status text
  const status = document.getElementById("myr_acquire_target_status");
  if (status) {
    status.textContent = enabled ? "Click in PPI to acquire" : "";
    status.style.display = enabled ? "block" : "none";
  }

  // Notify callbacks
  acquireTargetModeCallbacks.forEach((cb) => cb(enabled));
}

/**
 * Register callback for acquire target mode changes
 * @param {function} callback - Callback function(enabled: boolean)
 */
function registerAcquireTargetModeCallback(callback) {
  acquireTargetModeCallbacks.push(callback);
}

/**
 * Acquire a target at the specified bearing and distance from radar
 * @param {number} bearing - Bearing in radians true [0, 2π)
 * @param {number} distance - Distance in meters
 * @returns {Promise<{targetId: number, radarId: string}|null>}
 */
async function acquireTargetAtPosition(bearing, distance) {
  if (!radarId) {
    console.error("No radar loaded");
    return null;
  }

  if (playbackMode) {
    console.log("Playback mode: ignoring target acquisition");
    return null;
  }

  const bearingDeg = (bearing * 180) / Math.PI;
  console.log(`Acquiring target at bearing ${bearingDeg.toFixed(1)}° (${bearing.toFixed(3)} rad), distance ${distance.toFixed(0)}m`);

  const result = await apiAcquireTarget(radarId, bearing, distance);

  // Reset the auto-revert timer after each target acquisition
  if (acquireTargetMode && acquireTargetModeTimer) {
    clearTimeout(acquireTargetModeTimer);
    acquireTargetModeTimer = setTimeout(() => {
      setAcquireTargetMode(false);
    }, 20000);
  }

  return result;
}

/**
 * Stop tracking a target of the loaded radar
 * @param {number} targetId
 * @returns {Promise<boolean>} Whether the server accepted it
 */
async function dropTarget(targetId) {
  if (!radarId || playbackMode) return false;
  return apiDeleteTarget(radarId, targetId);
}
