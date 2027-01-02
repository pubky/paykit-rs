import js from "@eslint/js";
import { defineConfig, globalIgnores } from "eslint/config";
import tseslint from "typescript-eslint";

/** What the scripts use of Node's globals. */
const nodeGlobals = Object.fromEntries(
  ["Buffer", "console", "EventTarget", "MessageEvent", "process", "Response", "structuredClone", "URL"].map(
    (name) => [name, "readonly"],
  ),
);

export default defineConfig([
  globalIgnores(["dist/", "test-out/", "**/*.gen.ts"]),
  js.configs.recommended,
  {
    files: ["**/*.ts"],
    extends: [tseslint.configs.recommendedTypeChecked],
    languageOptions: {
      parserOptions: { projectService: true, tsconfigRootDir: import.meta.dirname },
    },
  },
  {
    files: ["scripts/**/*.mjs"],
    languageOptions: { globals: nodeGlobals },
  },
  {
    files: ["src/**"],
    rules: {
      // What the package handles is the user's, so none of it goes to the console.
      "no-console": "error",
      // A page's Content Security Policy refuses code made from text.
      "no-eval": "error",
    },
  },
  {
    files: ["test/**"],
    rules: {
      // The test runner itself waits for the promise of `test`.
      "@typescript-eslint/no-floating-promises": [
        "error",
        { allowForKnownSafeCalls: [{ from: "package", package: "node:test", name: "test" }] },
      ],
    },
  },
]);
