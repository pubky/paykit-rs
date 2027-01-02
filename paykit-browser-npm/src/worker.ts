import { serve, type WorkerScope } from "./bridge/serve.js";
import type { PaymentRules } from "./types/host.js";
import init, * as engine from "./wasm/paykit.js";

declare const self: WorkerScope;
declare const DedicatedWorkerGlobalScope: (new () => WorkerScope) | undefined;

/** How the worker finds its files. */
export interface ServeOptions {
  /** The URL of the WebAssembly module, if it isn't beside the package's own files. */
  readonly wasmUrl?: string | URL;
}

let serving = false;

/**
 * Run the wallets of the page that started this worker. `rules` is the part of your payment method that
 * answers at once. The rest of it stays on the page.
 *
 * Call it once, in the script of a dedicated worker, before anything that the script waits for: a later
 * call can miss the page's first message. It throws in any other place, and the second time. An error
 * that nothing in the worker catches, also one of your own code, ends the worker and its wallets.
 */
export function servePaykit(rules: PaymentRules, { wasmUrl }: ServeOptions = {}): void {
  // By `typeof`: where there is no such worker, there is no such name.
  if (
    typeof DedicatedWorkerGlobalScope === "undefined" ||
    !(self instanceof DedicatedWorkerGlobalScope)
  ) {
    throw new Error("servePaykit runs only in a dedicated worker");
  }
  if (serving) throw new Error("servePaykit runs only once in a worker");
  serving = true;
  const load = async () => {
    await init({ module_or_path: wasmUrl });
    return engine;
  };
  serve(self, load, rules);
}
