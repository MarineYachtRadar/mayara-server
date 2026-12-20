/**
 * Remembers the status message the user closed. mayara is asked for its
 * status every few seconds, and without this every answer would bring the
 * banner straight back for as long as the problem lasts.
 */
export class BannerDismissal {
  #closed = null;

  close(message) {
    this.#closed = message;
  }

  /** The message to show for what mayara reports, or null for none. */
  shown(message) {
    // A different message, or the problem gone, is news: show it again
    if (message !== this.#closed) this.#closed = null;
    return message === this.#closed ? null : message;
  }
}
