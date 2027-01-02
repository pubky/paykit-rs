/*
 * Check the built package against its real WebAssembly module, after `npm run build`.
 *
 * It runs dist/ under Node, with the page and its worker in one thread. Node has no Origin Private File
 * System, so no store opens there. The check ends where one would: it proves that the module loads, that
 * it has the calls of the package, and that the host's objects and the arguments cross. It opens no
 * wallet, so it runs none of a wallet's calls and none of the host's functions.
 */
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { registerHooks } from "node:module";
import { test } from "node:test";
import ts from "typescript";
import { paykitCalls, walletCalls } from "../dist/calls.js";
import { walletError } from "../dist/errors.js";
import { connectPaykit, isPaykitError } from "../dist/index.js";

const dist = new URL("../dist/", import.meta.url);
const declaredGlue = new URL("../src/wasm/paykit.d.ts", import.meta.url);

// A worker has its own copy of every file, so each import of one with a new query is a new copy, with
// that of all it imports.
registerHooks({
  resolve(specifier, context, next) {
    const resolved = next(specifier, context);
    const { search } = new URL(context.parentURL ?? "file:///");
    return search && resolved.url.startsWith(dist.href)
      ? { ...resolved, url: new URL(search, resolved.url).href }
      : resolved;
  },
});

/** Where the module was fetched from, each time. Node's own `fetch` reads no file. */
const fetched = [];
const moduleBytes = await readFile(new URL("wasm/paykit_bg.wasm", dist));
globalThis.fetch = (url) => {
  fetched.push(url.href);
  const headers = { "content-type": "application/wasm" };
  return Promise.resolve(new Response(moduleBytes, { headers }));
};

/** A stand-in for the global of a dedicated worker. */
class WorkerGlobal extends EventTarget {
  close() {}
}
globalThis.DedicatedWorkerGlobalScope = WorkerGlobal;

let workers = 0;

/** A client of a new worker, whose script calls `servePaykit` with `rules` and `options`. */
async function connect(t, rules, options) {
  workers += 1;
  const { servePaykit } = await import(`../dist/worker.js?${workers}`);
  const scope = new WorkerGlobal();
  globalThis.self = scope;
  servePaykit(rules, options);
  const worker = Object.assign(new EventTarget(), {
    postMessage(message, transfer) {
      const data = structuredClone(message, { transfer });
      scope.dispatchEvent(new MessageEvent("message", { data }));
    },
    terminate() {},
  });
  const paykit = await connectPaykit(worker);
  t.after(() => paykit.terminate());
  return paykit;
}

const unused = () => assert.fail("no wallet opens under Node, so nothing calls the host");
const rules = { selectEndpoints: unused, transfer: unused, settlementId: unused };
const host = {
  storeName: "module-check",
  wrappingKey: "origin",
  homeserver: { get: unused },
  paymentMethod: {
    declaration: {
      idempotent: true,
      history: true,
      historySurvivesRestore: false,
      longestCompletionMs: 1,
      paymentTimeToleranceMs: 0,
    },
    endpoints: [{ identifier: "btc-lightning-bolt11", statesPayer: true }],
    pay: unused,
    payment: unused,
    verify: unused,
    paidBy: unused,
  },
};
const id = (bytes) => Buffer.alloc(bytes, 1).toString("base64url");
/** Arguments that the module takes, by their names in the tables of calls. */
const valid = {
  host,
  reference: id(16),
  scopes: { pay: true },
  authRequest: { clientId: "wallet.example", clientKey: id(32), secret: id(32), capabilities: "" },
  identity: "y".repeat(52),
  claim: "AA",
  appId: id(16),
};

/** `object` with `value` at `path`. */
function changed(object, [name, ...rest], value) {
  return { ...object, [name]: rest.length > 0 ? changed(object[name], rest, value) : value };
}

/** The error that `call` rejects with. */
async function refusal(call) {
  const error = await call.then(
    () => assert.fail("it resolved"),
    (error) => error,
  );
  assert(isPaykitError(error));
  return error;
}

/** Check that `call` is refused for `field`, with the same members as an error of the package itself. */
async function refusedFor(field, call) {
  const error = await refusal(call);
  assert.deepEqual(error, { ...walletError("InvalidInput", null, error.context), field });
}

/** The number of arguments of each function in `functions` but the `others`, by its name. */
function arities(functions, others = []) {
  const names = Object.getOwnPropertyNames(functions).filter((name) => !others.includes(name));
  return Object.fromEntries(names.map((name) => [name, functions[name].length]));
}

test("the module exports the calls that the package makes and declares", async () => {
  const glue = await import("../dist/wasm/paykit.js");
  // wasm-bindgen adds `default` and `initSync` to every module, and some methods to every class.
  assert.deepEqual(arities(glue, ["default", "initSync", "Wallet"]), arities(paykitCalls));
  const added = ["constructor", "free", "__destroy_into_raw"];
  assert.deepEqual(arities(glue.Wallet.prototype, added), arities(walletCalls));

  const source = ts.createSourceFile("paykit.d.ts", await readFile(declaredGlue, "utf8"), {
    languageVersion: ts.ScriptTarget.ES2022,
  });
  const declared = source.statements.filter(ts.isFunctionDeclaration).map((declaration) => {
    const isDefault = declaration.modifiers.some(({ kind }) => kind === ts.SyntaxKind.DefaultKeyword);
    return [isDefault ? "default" : declaration.name.text, declaration.parameters];
  });
  assert.deepEqual(arities(Object.fromEntries(declared)), arities(glue, ["initSync", "Wallet"]));
});

test("the worker loads the module from beside its own files, or from wasmUrl", async (t) => {
  const elsewhere = new URL("https://example.com/paykit.wasm");
  for (const [options, file] of [
    [undefined, new URL("wasm/paykit_bg.wasm", dist)],
    [{ wasmUrl: elsewhere }, elsewhere],
  ]) {
    fetched.length = 0;
    await connect(t, rules, options);
    assert.deepEqual(fetched, [file.href]);
  }
});

test("every function takes its arguments in their order, up to the opening of the store", async (t) => {
  const paykit = await connect(t, rules);
  for (const [name, names] of Object.entries(paykitCalls)) {
    const call = (given) => paykit[name](...names.map((argument) => given[argument]));
    const error = await refusal(call(valid));
    assert.deepEqual([error.kind, error.code], ["Storage", "other"], name);
    for (const argument of names.slice(1)) {
      const field = argument === "authRequest" ? "secret" : argument;
      await refusedFor(field, call({ ...valid, [argument]: null }));
    }
  }
});

test("the module names what the host left out, or gave wrongly", async (t) => {
  const paykit = await connect(t, rules);
  const method = (...path) => ["paymentMethod", ...path];
  const required = [
    ["storeName"],
    ["wrappingKey"],
    ["homeserver"],
    ["homeserver", "get"],
    ["paymentMethod"],
    ...["pay", "payment", "verify", "paidBy", "endpoints", "declaration"].map((name) => method(name)),
    ...Object.keys(host.paymentMethod.declaration).map((name) => method("declaration", name)),
  ];
  for (const path of required) {
    await refusedFor(path.at(-1), paykit.openWallet(changed(host, path, undefined), valid.appId));
  }
  const [endpoint] = host.paymentMethod.endpoints;
  const wrong = [
    [["extraPorts"], [0]],
    [method("declaration", "idempotencyRetentionMs"), -1],
    [method("declaration", "historyRetentionMs"), -1],
  ];
  for (const [path, value] of wrong) {
    await refusedFor(path.at(-1), paykit.openWallet(changed(host, path, value), valid.appId));
  }
  for (const name of ["identifier", "fractionDigits", "statesPayer"]) {
    const endpoints = [{ ...endpoint, [name]: "" }];
    const given = changed(host, method("endpoints"), endpoints);
    await refusedFor(name, paykit.openWallet(given, valid.appId));
  }
});

test("the module names a rule that the worker's script left out", async (t) => {
  for (const name of Object.keys(rules)) {
    const paykit = await connect(t, { ...rules, [name]: undefined });
    await refusedFor(name, paykit.openWallet(host, valid.appId));
  }
});
