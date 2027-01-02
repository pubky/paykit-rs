import type { WorkerScope } from "../src/bridge/serve.js";

/** A stand-in for the global of a dedicated worker. */
export class WorkerGlobal extends EventTarget implements WorkerScope {
  /** How often it was closed. */
  closed = 0;

  /** With the listeners of `WorkerScope`, which get more than an `Event`. */
  override addEventListener(type: string, listener: unknown): void {
    super.addEventListener(type, listener as EventListener);
  }

  close(): void {
    this.closed += 1;
  }

  /** Get `data` from the page, on the worker itself. */
  receive(data: unknown): void {
    this.dispatchEvent(new MessageEvent("message", { data }));
  }

  /** Report a rejection that nothing handles. */
  reject(reason: unknown): void {
    this.dispatchEvent(Object.assign(new Event("unhandledrejection"), { reason }));
  }
}
