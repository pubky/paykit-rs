/*
 * Check what `npm pack` packs, after `npm run build`: the list of its files, that no code is made from
 * text, and that a TypeScript project can use it as the examples of the README do. Prints the sizes. It
 * works offline, and publishes nothing.
 */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { brotliCompressSync, gzipSync } from "node:zlib";

const packageRoot = path.dirname(import.meta.dirname);
const tsc = path.join(packageRoot, "node_modules/typescript/bin/tsc");

/** All that the tarball has: what the build makes of each source, the module, and what npm adds. */
function expectedFiles() {
  const sources = readdirSync(path.join(packageRoot, "src"), { recursive: true });
  // A declaration among the sources is only read.
  const names = sources.filter((file) => /(?<!\.d)\.ts$/.test(file)).map((file) => file.slice(0, -3));
  return [
    "LICENSE",
    "README.md",
    "package.json",
    "dist/wasm/paykit.js",
    "dist/wasm/paykit_bg.wasm",
    ...names.flatMap((name) => [`dist/${name}.js`, `dist/${name}.d.ts`]),
  ].sort();
}

// The worker's script is checked with the worker's types too, as a host may keep it in a project of its
// own.
const workerScript = `
import { servePaykit } from "@synonymdev/paykit-browser/worker";

servePaykit(
  {
    selectEndpoints: (candidates) => ({ payable: candidates.map(({ id }) => id), undecided: [] }),
    transfer: (identifier, payload, amount) => amount,
    settlementId: () => null,
  },
  { wasmUrl: new URL("https://example.com/paykit_bg.wasm") },
);
// @ts-expect-error A rule is missing.
servePaykit({ selectEndpoints: () => ({ payable: [], undecided: [] }), transfer: () => null });
`;
const page = `
import {
  connectPaykit,
  isPaykitError,
  type PaymentOptions,
  type RequestId,
  type WalletHost,
} from "@synonymdev/paykit-browser";
import { pubkyHomeserver, type PubkySdk } from "@synonymdev/paykit-browser/homeserver";

export function hostWith(sdk: PubkySdk, host: WalletHost): WalletHost {
  return { ...host, homeserver: pubkyHomeserver(sdk) };
}

export async function pay(worker: Worker, host: WalletHost, id: RequestId, options: PaymentOptions) {
  const paykit = await connectPaykit(worker);
  try {
    const wallet = await paykit.openWallet(host, "app");
    // @ts-expect-error A payment names what the user approved.
    await wallet.payRequest(id);
    const { outcome } = await wallet.payRequest(id, options);
    return outcome.paid;
  } catch (error) {
    return isPaykitError(error) ? error.code : null;
  } finally {
    await paykit.close();
  }
}
`;

// What the README's examples import from the host's own files.
const hostFiles = {
  "payment-rules.d.ts": `
import type { PaymentRules } from "@synonymdev/paykit-browser";

export declare const selectEndpoints: PaymentRules["selectEndpoints"];
export declare const transfer: PaymentRules["transfer"];
export declare const settlementId: PaymentRules["settlementId"];
`,
  "app.d.ts": `
import type { PaymentMethod, WalletEvent } from "@synonymdev/paykit-browser";

export declare const paymentMethod: PaymentMethod;
export declare function storeEvents(events: readonly WalletEvent[]): Promise<void>;
`,
};

/** The TypeScript examples in `readme`, by the file name in the first line of each. */
function examplesOf(readme) {
  const blocks = [...readme.matchAll(/^```ts\n(.*?)^```$/gms)].map(([, code]) => code);
  return Object.fromEntries(blocks.map((code) => [/^\/\/ (\S+\.ts)\n/.exec(code)?.[1], code]));
}

/** Type-check `files` of `project` strictly, also the declarations of the package, without Node's types. */
function typecheck(project, libs, files) {
  for (const [module, moduleResolution] of [
    ["nodenext", "nodenext"],
    ["esnext", "bundler"],
  ]) {
    const options = { module, moduleResolution, target: "es2022", lib: ["es2022", ...libs], types: [] };
    const compilerOptions = { ...options, strict: true, skipLibCheck: false, noEmit: true };
    writeFileSync(path.join(project, "tsconfig.json"), JSON.stringify({ compilerOptions, files }));
    execFileSync(process.execPath, [tsc, "-p", project], { stdio: "inherit" });
  }
}

const temporary = mkdtempSync(path.join(tmpdir(), "paykit-browser-pack-"));
try {
  /** Run npm offline in `cwd`, and give what it prints. The user's own cache gets no test tarball. */
  const npm = (cwd, ...args) => {
    const options = ["--offline", "--no-update-notifier", "--ignore-scripts"];
    const all = [...args, ...options, "--cache", path.join(temporary, "cache")];
    return execFileSync("npm", all, { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] });
  };
  const [pack] = JSON.parse(npm(packageRoot, "pack", "--json", "--pack-destination", temporary));
  assert.deepEqual(pack.files.map((file) => file.path).sort(), expectedFiles());

  const project = path.join(temporary, "project");
  mkdirSync(project);
  const manifest = { name: "consumer", version: "1.0.0", private: true, type: "module" };
  writeFileSync(path.join(project, "package.json"), JSON.stringify(manifest));
  const tarball = path.join(temporary, pack.filename);
  npm(project, "install", tarball, "--prefix", project, "--no-audit", "--no-fund");

  const installed = path.join(project, "node_modules", pack.name);
  const read = (file) => readFileSync(path.join(installed, file));
  assert.equal(JSON.parse(read("package.json")).private, true, "npm would publish the package");
  for (const { path: file } of pack.files.filter((file) => file.path.endsWith(".js"))) {
    assert.doesNotMatch(read(file).toString(), /\b(?:eval|Function)\s*\(/, file);
  }

  const pubky = "node_modules/@synonymdev/pubky";
  symlinkSync(path.join(packageRoot, pubky), path.join(project, pubky));
  const examples = examplesOf(read("README.md").toString());
  assert.deepEqual(Object.keys(examples), ["paykit.worker.ts", "wallet.ts"]);
  const sources = { "page.ts": page, "worker.ts": workerScript, ...examples, ...hostFiles };
  for (const [file, text] of Object.entries(sources)) {
    writeFileSync(path.join(project, file), text);
  }
  typecheck(project, ["dom"], ["page.ts", "worker.ts", "paykit.worker.ts"]);
  typecheck(project, ["webworker"], ["worker.ts", "paykit.worker.ts"]);
  // The types of the Pubky SDK need more than this package's do.
  typecheck(project, ["dom", "esnext.disposable"], ["wallet.ts"]);

  const wasm = read("dist/wasm/paykit_bg.wasm");
  const sizes = {
    "the tarball": pack.size,
    "all its files": pack.unpackedSize,
    "the .wasm": wasm.length,
    "the .wasm, gzip": gzipSync(wasm, { level: 9 }).length,
    "the .wasm, brotli": brotliCompressSync(wasm).length,
  };
  for (const { path: file } of pack.files) console.log(file);
  for (const [name, bytes] of Object.entries(sizes)) console.log(`${name}: ${bytes} bytes`);
} finally {
  rmSync(temporary, { recursive: true, force: true });
}
