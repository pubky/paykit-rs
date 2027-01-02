import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test, type TestContext } from "node:test";
import type { PaymentRules } from "../src/index.js";
import { VERSION } from "../src/version.js";
import { loads } from "./glue.js";
import { WorkerGlobal } from "./worker-global.js";

registerHooks({
  resolve: (specifier, context, next) =>
    specifier === "./wasm/paykit.js"
      ? next("./glue.js", { ...context, parentURL: import.meta.url })
      : next(specifier, context),
});

const rules = {} as PaymentRules;
let workers = 0;

/** A new copy of the worker's entry, where the global is `self`. */
async function entry(t: TestContext, self: object) {
  Object.assign(globalThis, { self, DedicatedWorkerGlobalScope: WorkerGlobal });
  t.after(() => {
    Reflect.deleteProperty(globalThis, "self");
    Reflect.deleteProperty(globalThis, "DedicatedWorkerGlobalScope");
  });
  workers += 1;
  return (await import(`../src/worker.js?${workers}`)) as typeof import("../src/worker.js");
}

/** The next message that comes to `port`. */
function next(port: MessagePort): Promise<unknown> {
  return new Promise((resolve) => {
    port.onmessage = ({ data }: MessageEvent<unknown>) => resolve(data);
  });
}

test("the worker loads the module and runs the page's calls", async (t) => {
  for (const wasmUrl of [undefined, new URL("https://example.com/paykit.wasm")]) {
    const self = new WorkerGlobal();
    const { servePaykit } = await entry(t, self);
    servePaykit(rules, wasmUrl && { wasmUrl });
    // It listens already.
    const { port1, port2 } = new MessageChannel();
    t.after(() => port1.close());
    self.receive({ type: "paykit:hello", version: VERSION, port: port2 });
    assert.deepEqual(await next(port1), { type: "ready", version: VERSION });
    assert.deepEqual(loads.splice(0), [{ module_or_path: wasmUrl }]);
    const call = { type: "call", id: 1, wallet: null, name: "beginEnrollment", callbacks: [] };
    port1.postMessage({ ...call, args: [{}, "ref", {}] });
    assert.deepEqual(await next(port1), { type: "answer", id: 1, ok: true, value: "begun" });
  }
});

test("importing the worker's entry does nothing", async (t) => {
  const self = new WorkerGlobal();
  const listens = t.mock.method(self, "addEventListener");
  const { servePaykit } = await entry(t, self);
  assert.deepEqual([listens.mock.callCount(), loads], [0, []]);
  servePaykit(rules);
  assert.equal(listens.mock.callCount(), 1);
  assert.equal(loads.splice(0).length, 1);
});

test("a worker serves only once", async (t) => {
  const { servePaykit } = await entry(t, new WorkerGlobal());
  servePaykit(rules);
  assert.throws(() => servePaykit(rules), { message: "servePaykit runs only once in a worker" });
  assert.equal(loads.splice(0).length, 1);
});

test("nothing but a dedicated worker serves", async (t) => {
  const message = "servePaykit runs only in a dedicated worker";
  const { servePaykit } = await entry(t, new EventTarget());
  assert.throws(() => servePaykit(rules), { message });
  // A page has no such name at all.
  Reflect.deleteProperty(globalThis, "DedicatedWorkerGlobalScope");
  assert.throws(() => servePaykit(rules), { message });
  assert.deepEqual(loads, []);
});
