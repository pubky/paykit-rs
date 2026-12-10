import { readFileSync } from 'node:fs';
import path from 'node:path';

// Checks the prepared bindings in src/generated/ and cpp/generated/, which
// `npm run ubrn:generate` writes, against each other.

const packageDir = path.join(__dirname, '..', '..');

function read(...segments: string[]): string {
  return readFileSync(path.join(packageDir, ...segments), 'utf8');
}

/** Each callback interface's vtable keys, as TypeScript declares them. */
function typeScriptVTables(source: string): Map<string, string[]> {
  const vtables = new Map<string, string[]>();
  const types =
    /^export type UniffiVTableCallbackInterface(\w+) = \{\n([\s\S]*?)^\};$/gm;
  for (const [, name, body] of source.matchAll(types)) {
    const keys = body!
      .split('\n')
      .filter((line) => line.trim() !== '')
      .map((line) => {
        const key = /^ {2}(\w+): \w+;$/.exec(line)?.[1];
        if (key === undefined) {
          throw new Error(`unrecognised vtable member in ${name}: ${line}`);
        }
        return key;
      });
    vtables.set(name!, keys);
  }
  return vtables;
}

/** Each callback interface's vtable keys, as the C++ reads them from JS. */
function cppVTables(source: string): Map<string, string[]> {
  const vtables = new Map<string, string[]>();
  const builders =
    /^template <> struct Bridging<UniffiVTableCallbackInterface(\w+)> \{\n([\s\S]*?)^ {4}return rsObject;$/gm;
  for (const [, name, body] of source.matchAll(builders)) {
    const keys = [...body!.matchAll(/\bgetProperty\(rt, "(\w+)"\)/g)].map(
      ([, key]) => key!
    );
    vtables.set(name!, keys);
  }
  return vtables;
}

describe('generated bindings', () => {
  test('test_generated_bindings_cpp_reads_the_vtable_keys_typescript_registers', () => {
    // The C++ reads each host callback from the vtable object by the key
    // TypeScript registers it under; a key it doesn't find throws when the
    // package loads.
    const typeScript = typeScriptVTables(
      read('src', 'generated', 'paykit-ffi.ts')
    );
    const cpp = cppVTables(read('cpp', 'generated', 'paykit.cpp'));
    expect(typeScript.size).toBeGreaterThan(0);
    expect([...cpp.keys()].sort()).toEqual([...typeScript.keys()].sort());
    for (const [name, keys] of typeScript) {
      expect({ name, keys: cpp.get(name) }).toEqual({ name, keys });
    }
  });
});
