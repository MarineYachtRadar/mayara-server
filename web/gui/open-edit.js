// The one editor in the controls that Enter saves and Escape cancels. No DOM
// access, so node tests can use it.

export { OpenEdit };

class OpenEdit {
  #edit = null;

  /**
   * The editor of a control opens. One that was still open is cancelled first: the keys
   * would otherwise move the one and save the other.
   */
  open(id, save, cancel) {
    this.cancel();
    this.#edit = { id, save, cancel };
  }

  /** The editor with this `cancel` has closed. */
  closed(cancel) {
    if (this.#edit?.cancel === cancel) this.#edit = null;
  }

  /** Whether the editor of this control is open. */
  isOpen(id) {
    return this.#edit?.id === id;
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
