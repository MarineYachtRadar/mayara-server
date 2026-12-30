// The one editor in the controls that Enter saves and Escape cancels. No DOM
// access, so node tests can use it.

export { OpenEdit };

class OpenEdit {
  #edit = null;

  /**
   * An editor opens. One that was still open is cancelled first: the keys
   * would otherwise move the one and save the other.
   */
  open(save, cancel) {
    this.cancel();
    this.#edit = { save, cancel };
  }

  /** The editor with this `cancel` has closed. */
  closed(cancel) {
    if (this.#edit?.cancel === cancel) this.#edit = null;
  }

  /** Returns whether an editor was open. */
  save() {
    const edit = this.#edit;
    edit?.save();
    return edit !== null;
  }

  /** Returns whether an editor was open. */
  cancel() {
    const edit = this.#edit;
    edit?.cancel();
    return edit !== null;
  }
}
