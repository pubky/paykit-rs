import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import ts from "typescript";
import { VERSION } from "../src/index.js";

// The tests run compiled, from test-out/test.
const packageRoot = new URL("../../", import.meta.url);

interface Manifest {
  version: string;
  private?: unknown;
  publishConfig?: unknown;
  files?: string[];
  exports: Record<string, string | Record<string, string>>;
  scripts?: Record<string, string>;
  dependencies?: Record<string, string>;
  devDependencies?: Record<string, string>;
  optionalDependencies?: Record<string, string>;
  peerDependencies?: Record<string, string>;
}

interface Lockfile {
  version: string;
  packages: Record<string, { version?: string }>;
}

function read(path: string): string {
  return readFileSync(new URL(path, packageRoot), "utf8");
}

const manifest = JSON.parse(read("package.json")) as Manifest;

/** The version in the `[workspace.package]` table of a Cargo.toml. */
function workspaceVersion(cargoToml: string): string | undefined {
  const table = cargoToml.split(/^(?=\[)/m).find((part) => part.startsWith("[workspace.package]\n"));
  return table?.match(/^version = "(.*)"$/m)?.[1];
}

/** What would let npm publish the package, or run a script of it that nobody asked for. */
function publishProblems({ private: isPrivate, publishConfig, scripts = {} }: Manifest): string[] {
  const problems = [];
  if (isPrivate !== true) problems.push("private");
  if (publishConfig) problems.push("publishConfig");
  for (const [name, command] of Object.entries(scripts)) {
    if (/^(pre|post|install$)|publish/.test(name) || command.includes("publish")) problems.push(name);
  }
  return problems;
}

/** The dependencies a page would have to load too, and those that aren't one exact version. */
function dependencyProblems(found: Manifest): string[] {
  const atRuntime = { ...found.dependencies, ...found.optionalDependencies, ...found.peerDependencies };
  const loose = Object.entries(found.devDependencies ?? {})
    .filter(([, version]) => !/^\d+\.\d+\.\d+(-[\w.-]+)?$/.test(version))
    .map(([name]) => name);
  return [...Object.keys(atRuntime), ...loose];
}

/** The entries of `exports` without types or code, and the files they name that aren't `built`. */
function exportProblems({ exports }: Manifest, built: ReadonlySet<string>): string[] {
  const problems = [];
  for (const [entry, target] of Object.entries(exports)) {
    if (entry === "./package.json" && target === entry) continue;
    const files = typeof target === "string" ? { default: target } : target;
    for (const condition of ["types", "default"]) {
      if (!(condition in files)) problems.push(`${entry} ${condition}`);
    }
    problems.push(...Object.values(files).filter((file) => !built.has(file)));
  }
  return problems;
}

/** The files that the build makes of each source, as `exports` names them. */
function builtFiles(): Set<string> {
  const sources = readdirSync(new URL("src/", packageRoot), { encoding: "utf8", recursive: true });
  // A declaration among the sources is only read.
  const compiled = sources.filter((file) => /(?<!\.d)\.ts$/.test(file));
  const names = compiled.map((file) => file.slice(0, -3));
  return new Set(names.flatMap((name) => [`./dist/${name}.js`, `./dist/${name}.d.ts`]));
}

/** The declarations that the build makes, by their path in dist. */
function declarations(): Map<string, string> {
  const root = fileURLToPath(packageRoot);
  const read = ts.readConfigFile(`${root}tsconfig.build.json`, (path) => ts.sys.readFile(path));
  const { fileNames, options } = ts.parseJsonConfigFileContent(read.config, ts.sys, root);
  const program = ts.createProgram(fileNames, { ...options, emitDeclarationOnly: true });
  const made = new Map<string, string>();
  program.emit(undefined, (path, text) => made.set(path.slice(`${root}dist/`.length), text));
  return made;
}

/** The files that declarations import and that aren't among them. */
function missingImports(made: ReadonlyMap<string, string>): string[] {
  const missing = [];
  for (const [path, text] of made) {
    for (const [, from] of text.matchAll(/(?:from |import\()"(.+?)"/g)) {
      const file = new URL(from ?? "", `file:///${path}`).pathname.slice(1).replace(/\.js$/, ".d.ts");
      if (!made.has(file)) missing.push(`${path}: ${from}`);
    }
  }
  return missing;
}

test("every version is that of the workspace", () => {
  const lockfile = JSON.parse(read("package-lock.json")) as Lockfile;
  const expected = workspaceVersion(read("../Cargo.toml"));
  assert(expected);
  assert.equal(manifest.version, expected);
  assert.equal(lockfile.version, expected);
  assert.equal(lockfile.packages[""]?.version, expected);
  assert.equal(VERSION, expected);
});

test("the workspace version is read from its own table only", () => {
  const other = '[package]\nversion = "1.0.0"\n';
  const workspace = '[workspace.package]\nrust-version = "1.91.1"\nversion = "2.0.0-rc1"\n';
  assert.equal(workspaceVersion(other + workspace + other), "2.0.0-rc1");
  assert.equal(workspaceVersion(`[workspace.package]\nedition = "2021"\n${other}`), undefined);
  assert.equal(workspaceVersion(other), undefined);
});

test("the package can't be published", () => {
  assert.deepEqual(publishProblems(manifest), []);
});

test("whatever could publish the package is found", () => {
  const broken = (change: Partial<Manifest>) => publishProblems({ ...manifest, ...change });
  assert.deepEqual(broken({ private: undefined }), ["private"]);
  assert.deepEqual(broken({ private: "true" }), ["private"]);
  assert.deepEqual(broken({ publishConfig: {} }), ["publishConfig"]);
  const names = ["prepare", "prepack", "pretest", "posttest", "install", "publish", "to-publish"];
  for (const name of names) {
    assert.deepEqual(broken({ scripts: { test: "tsc", [name]: "tsc" } }), [name]);
  }
  assert.deepEqual(broken({ scripts: { release: "npm publish" } }), ["release"]);
});

test("the package has no runtime dependency, and pins the others", () => {
  assert.deepEqual(dependencyProblems(manifest), []);
});

test("a runtime dependency and a loose version are found", () => {
  const broken = (change: Partial<Manifest>) => dependencyProblems({ ...manifest, ...change });
  for (const kind of ["dependencies", "optionalDependencies", "peerDependencies"]) {
    assert.deepEqual(broken({ [kind]: { typescript: "5.8.3" } }), ["typescript"]);
  }
  assert.deepEqual(broken({ devDependencies: { a: "1.2.3-rc.1" } }), []);
  const loose = ["^5.8.3", "~5.8.3", ">=5.8.3", "5.8", "5.8.x", "5.8.3 || 6.0.0", "*", "latest", ""];
  for (const version of loose) {
    assert.deepEqual(broken({ devDependencies: { a: version } }), ["a"], version);
  }
});

test("exports names only what the build makes, and dist is packed", () => {
  assert.deepEqual(exportProblems(manifest, builtFiles()), []);
  assert.deepEqual(manifest.files, ["dist"]);
});

test("an export without its files is found", () => {
  const built = new Set(["./dist/index.js", "./dist/index.d.ts"]);
  const broken = (exports: Manifest["exports"]) => exportProblems({ ...manifest, exports }, built);
  const types = "./dist/index.d.ts";
  const code = "./dist/index.js";
  assert.deepEqual(broken({ ".": { types, default: "./dist/other.js" } }), ["./dist/other.js"]);
  assert.deepEqual(broken({ ".": { types: "./src/index.ts", default: code } }), ["./src/index.ts"]);
  assert.deepEqual(broken({ ".": { default: code } }), [". types"]);
  assert.deepEqual(broken({ ".": { types } }), [". default"]);
  assert.deepEqual(broken({ ".": code }), [". types"]);
  assert.deepEqual(broken({ "./package.json": "./a.json" }), ["./package.json types", "./a.json"]);
});

test("a declaration needs no file that the build doesn't make", () => {
  const made = declarations();
  assert(made.has("index.d.ts") && made.has("worker.d.ts"));
  assert.deepEqual(missingImports(made), []);
});

test("a declaration that needs another file is found", () => {
  const made = (text: string) => new Map([["a/b.d.ts", text], ["c.d.ts", ""]]);
  assert.deepEqual(missingImports(made('export type * from "../c.js";')), []);
  const other = 'export type * from "./c.js";';
  assert.deepEqual(missingImports(made(other)), ["a/b.d.ts: ./c.js"]);
  const inline = 'export declare const c: import("../d.js").D;';
  assert.deepEqual(missingImports(made(inline)), ["a/b.d.ts: ../d.js"]);
});
