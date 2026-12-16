/** A monotonic clock and a one-shot alarm that returns its cancellation hook. */
interface Clock {
  now(): number;
  schedule(delayMs: number, wake: () => void): () => void;
}

const clock: Clock = {
  now: () => performance.now(),
  schedule(delayMs, wake) {
    const timer = setTimeout(wake, delayMs);
    return () => clearTimeout(timer);
  },
};

/** Track one open socket. Busy feeds only update a timestamp per message. */
export class IdleTimer {
  #deadline: number;
  #cancel?: () => void;

  constructor(
    private timeoutMs: number,
    private onIdle: () => void,
    private time: Clock = clock,
  ) {
    this.#deadline = time.now() + timeoutMs;
    this.#cancel = time.schedule(timeoutMs, this.#check);
  }

  received() {
    this.#deadline = this.time.now() + this.timeoutMs;
  }

  stop() {
    this.#cancel?.();
    this.#cancel = undefined;
  }

  #check = () => {
    if (!this.#cancel) return;
    const remaining = Math.ceil(this.#deadline - this.time.now());
    if (remaining > 0) {
      this.#cancel = this.time.schedule(remaining, this.#check);
      return;
    }
    this.#cancel = undefined;
    this.onIdle();
  };
}
