// The keys of the radar picture: what each one means, and how the arrow keys
// move things while they are held. No DOM access on import, so node tests can
// use it.

export { KEY_HELP, KeyMover, PictureKeys, SliderKeys, elementTakesKey, isSlider };

// One press of an arrow key, in pixels
const PRESS_STEP = 3;
// How long a key is held before it starts to move by itself, so that a single
// press stays a single step
const HOLD_DELAY_MS = 250;
// Movement while held: pixels per second at first, and what each further
// second adds
const HOLD_START_SPEED = 60;
const HOLD_ACCELERATION = 250;
const HOLD_MAX_SPEED = 600;

const ARROWS = {
  ArrowUp: { x: 0, y: -1 },
  ArrowDown: { x: 0, y: 1 },
  ArrowLeft: { x: -1, y: 0 },
  ArrowRight: { x: 1, y: 0 },
};

// The list of keys as the help shows it, by where they work
const PICTURE_KEYS = [
  ["← ↑ → ↓", "Move the cursor, or the VRM/EBL while adjusting it"],
  ["Shift with ← ↑ → ↓", "Pan the picture"],
  ["Home", "Put the boat back in the middle"],
  ["Enter, Space", "Make the echo at the cursor a target, or show the data of the target there"],
  ["Delete, Backspace", "Drop the target at the cursor"],
  ["M", "Adjust VRM/EBL 1, then VRM/EBL 2"],
  ["Esc", "Stop adjusting the VRM/EBL, or hide the cursor"],
  ["+, Page Up", "Shorter range"],
  ["−, Page Down", "Longer range"],
  ["I / O", "Enlarge / shrink the picture"],
  ["?", "Show this list"],
];
const SLIDER_KEYS = [
  ["← ↓ / ↑ →", "Decrease / increase the value"],
  ["Tab", "Go to the next setting"],
  ["Enter", "Keep the value and close the controls"],
  ["Esc", "Put the old value back and close the controls"],
];
const ZONE_KEYS = [
  ["← ↑ → ↓", "Move the inner start corner, or the outer end corner"],
  ["Space", "Change to the other corner"],
  ["Enter", "Save"],
  ["Esc", "Cancel"],
];
const KEY_HELP = [
  ["On the radar picture", PICTURE_KEYS],
  ["On a slider in the controls", SLIDER_KEYS],
  ["While editing a guard zone or no-transmit sector", ZONE_KEYS],
];

/** The arrow keys held down, turned into steps in pixels. */
class KeyMover {
  #held = new Map(); // key → time it was pressed
  #last = 0;

  /** A key went down. Returns the step of that single press. */
  press(key, now) {
    if (this.#held.size === 0) this.#last = now;
    this.#held.set(key, now);
    const { x, y } = ARROWS[key];
    return { x: x * PRESS_STEP, y: y * PRESS_STEP };
  }

  release(key) {
    this.#held.delete(key);
  }

  releaseAll() {
    this.#held.clear();
  }

  isHeld(key) {
    return this.#held.has(key);
  }

  get moving() {
    return this.#held.size > 0;
  }

  /** The movement of the held keys since the last call. */
  step(now) {
    const step = { x: 0, y: 0 };
    for (const [key, pressed] of this.#held) {
      const start = pressed + HOLD_DELAY_MS;
      const from = Math.max(this.#last, start);
      if (now <= from) continue;
      const held = (now - start) / 1000;
      const speed = Math.min(HOLD_START_SPEED + HOLD_ACCELERATION * held, HOLD_MAX_SPEED);
      const pixels = (speed * (now - from)) / 1000;
      step.x += ARROWS[key].x * pixels;
      step.y += ARROWS[key].y * pixels;
    }
    this.#last = now;
    return step;
  }
}

/**
 * Whether the focused element has its own use for a key: a field or slider
 * for all of them, a button or checkbox for the two that press it.
 */
function elementTakesKey(element, key) {
  if (!element) return false;
  if (element.isContentEditable) return true;
  switch (element.tagName) {
    case "INPUT":
      if (!["button", "checkbox", "radio"].includes(element.type)) return true;
      break;
    case "SELECT":
    case "TEXTAREA":
      return true;
    case "BUTTON":
    case "A":
    case "SUMMARY":
      break;
    default:
      return false;
  }
  return key === "Enter" || key === " ";
}

/**
 * Turns key events into actions on the radar picture.
 *
 * `actions` has `move(x, y)` and `pan(x, y)` in pixels, `recentre()`,
 * `enter()`, `space()`, `drop()`, `nextMarker()`, `escape()`, `rangeIn()`,
 * `rangeOut()`, `enlarge()`, `shrink()`, `help()`, and `blocked()`, which says
 * whether something on top of the picture has the keyboard.
 */
class PictureKeys {
  #actions;
  #requestFrame;
  #mover = new KeyMover();
  #framePending = false;
  #panning = false;

  constructor(actions, requestFrame = (callback) => requestAnimationFrame(callback)) {
    this.#actions = actions;
    this.#requestFrame = requestFrame;
  }

  keyDown(event, focused, now = performance.now()) {
    // Combinations belong to the browser. On a Mac the key-up of a key held
    // with Cmd never arrives, so nothing may stay held.
    if (event.ctrlKey || event.metaKey || event.altKey) {
      this.release();
      return;
    }
    if (event.defaultPrevented || this.#actions.blocked() || elementTakesKey(focused, event.key)) {
      this.release();
      return;
    }

    if (event.key in ARROWS) {
      event.preventDefault();
      // A repeat of a key that is no longer held is left over from a movement
      // that has ended
      if (event.repeat || this.#mover.isHeld(event.key)) return;
      this.#panning = event.shiftKey === true;
      // A button clicked earlier would otherwise get the Enter meant for the
      // cursor
      focused?.blur?.();
      const { x, y } = this.#mover.press(event.key, now);
      this.#shift(x, y);
      this.#scheduleFrame();
      return;
    }

    const action = this.#actionFor(event.key);
    if (!action) return;
    event.preventDefault();
    if (!event.repeat) action();
  }

  keyUp(event) {
    this.#mover.release(event.key);
    // Going on without Shift would turn panning into moving the cursor
    if (event.key === "Shift" && this.#panning) this.release();
  }

  /** Forget held keys, for when their key-up may go elsewhere. */
  release() {
    this.#mover.releaseAll();
  }

  #shift(x, y) {
    if (this.#panning) {
      this.#actions.pan(x, y);
    } else {
      this.#actions.move(x, y);
    }
  }

  #actionFor(key) {
    const actions = this.#actions;
    switch (key) {
      case "Enter":
        return () => actions.enter();
      case " ":
        return () => actions.space();
      case "Delete":
      case "Backspace":
        return () => actions.drop();
      case "Escape":
        return () => actions.escape();
      case "Home":
        return () => actions.recentre();
      // `=` is the key that has the plus on many keyboards
      case "+":
      case "=":
      case "PageUp":
        return () => actions.rangeIn();
      case "-":
      case "PageDown":
        return () => actions.rangeOut();
      case "?":
        return () => actions.help();
    }
    switch (key.toLowerCase()) {
      case "m":
        return () => actions.nextMarker();
      case "i":
        return () => actions.enlarge();
      case "o":
        return () => actions.shrink();
    }
    return null;
  }

  #scheduleFrame() {
    if (this.#framePending) return;
    this.#framePending = true;
    this.#requestFrame((now) => {
      this.#framePending = false;
      // Something may have opened on top while the key was held
      if (this.#actions.blocked()) this.release();
      if (!this.#mover.moving) return;
      const { x, y } = this.#mover.step(now);
      if (x !== 0 || y !== 0) this.#shift(x, y);
      this.#scheduleFrame();
    });
  }
}

function isSlider(element) {
  return element?.tagName === "INPUT" && element.type === "range";
}

// What a slider's value stands for: with the auto mode of its setting on, the
// same slider can be the adjustment to it, with other bounds
function sliderMode(slider) {
  const auto = slider.parentNode?.querySelector(".myr_auto_toggle")?.checked ?? false;
  return `${auto} ${slider.min} ${slider.max}`;
}

/**
 * Enter and Escape on a slider. The browser itself moves a slider with the
 * arrow keys, and every step is sent to the radar, so Escape has to send the
 * value the slider had when it got the keyboard.
 */
class SliderKeys {
  #close;
  #slider = null;
  #oldValue = null;
  #mode = null;

  constructor(close) {
    this.#close = close;
  }

  focus(element) {
    this.#slider = isSlider(element) ? element : null;
    this.#remember();
  }

  #remember() {
    this.#oldValue = this.#slider?.value;
    this.#mode = this.#slider && sliderMode(this.#slider);
  }

  keyDown(event) {
    if (!this.#slider || event.target !== this.#slider) return;
    // The radar can switch the setting between manual and automatic, and the
    // old value means nothing in the other mode
    if (sliderMode(this.#slider) !== this.#mode) this.#remember();
    if (event.key === "Escape") {
      if (this.#slider.value !== this.#oldValue) {
        this.#slider.value = this.#oldValue;
        this.#slider.dispatchEvent(new Event("change", { bubbles: true }));
      }
    } else if (event.key !== "Enter") {
      return;
    }
    event.preventDefault();
    this.#close();
  }
}
