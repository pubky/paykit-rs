// Prepare the bindings that ubrn writes to src/generated/ (TypeScript) and
// cpp/generated/ (C++): the counterpart of paykit-ffi/prepare-bindings.py for
// this package. Every path that regenerates them runs it:
// `npm run ubrn:generate`, and the `postbuild:android` and `postbuild:ios`
// npm scripts after `npm run build:android` and `npm run build:ios`.
//
// Each step rewrites only a form it recognises and refuses the bindings when
// it finds the defect in any other form, so a new ubrn is never prepared
// silently. A prepared file starts with `MARKER` and has nothing left to
// rewrite, so running it again changes nothing.
//
// Usage: node scripts/prepare-bindings.mjs [directory...]
// The directories default to src/generated and cpp/generated.
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { packageDir, repoRoot } from './lib.mjs';

const GENERATED = [
  path.join(packageDir, 'src', 'generated'),
  path.join(packageDir, 'cpp', 'generated'),
];

// A callback method that returns an object, such as `PaymentMethod.transfer`
// returning `Result<Arc<MethodTransfer>, MethodError>`
// (paykit-ffi/src/method.rs), is declared by ubrn 0.29.3-1 to return
// `PointerByReference`. That is a JNA name left in ubrn's TypeScript oracle
// for `FfiType::RustArcPtr` by reference
// (uniffi-bindgen-react-native/crates/ubrn_bindgen/src/bindings/gen_typescript/oracle.rs:99),
// and TypeScript doesn't know it. The vtable in paykit.ts returns a
// `UniffiResult<bigint>` holding the object's handle, and the C++ reads it
// as a `ReferenceHolder<void*>`, so only the declared type is wrong. With it
// fixed, `tsc` checks the vtable against the declared type again.
const CALLBACK_OBJECT_RETURN =
  /^(type UniffiCallbackInterface\w+ = \([^)]*\)\s*=>\s*)PointerByReference;/gm;
const UNIFFI_RESULT_IMPORT =
  /^import \{[^}]*\btype UniffiResult\b[^}]*\} from 'uniffi-bindgen-react-native';/m;

function callbackObjectReturn(source) {
  if (!source.includes('PointerByReference')) {
    return source;
  }
  if (!UNIFFI_RESULT_IMPORT.test(source)) {
    throw new Error('UniffiResult is not imported');
  }
  const prepared = source.replace(
    CALLBACK_OBJECT_RETURN,
    '$1UniffiResult<bigint>;'
  );
  if (prepared.includes('PointerByReference')) {
    throw new Error('PointerByReference outside a callback method return type');
  }
  return prepared;
}

// ubrn 0.29.3-1's runtime wrappers around a host callback hand Rust the text
// of what the callback threw, and throw again, or never answer, when it threw
// `null` or `undefined`. src/hostCallbacks.ts exports guarded drop-ins under
// the same names and signatures; this step makes the bindings import the
// wrappers from there instead of from ubrn's runtime. A wrapper this step
// doesn't know, a wrapper imported in any other form, and any qualified use
// of one, refuse the bindings.
const CALLBACK_WRAPPERS = new Set([
  'uniffiTraitInterfaceCall',
  'uniffiTraitInterfaceCallWithError',
  'uniffiTraitInterfaceCallAsync',
  'uniffiTraitInterfaceCallAsyncWithError',
]);
const RUNTIME_IMPORT =
  /^import \{\n([^}]*)\} from 'uniffi-bindgen-react-native';\n/m;
const HOST_CALLBACKS_IMPORT =
  /^import \{[^}]*\} from '\.\.\/hostCallbacks';\n/m;
const RUNTIME_IMPORT_END = "} from 'uniffi-bindgen-react-native';\n";

function hostCallbackGuards(source) {
  const used = new Set(
    [...source.matchAll(/\buniffiTraitInterface\w*/g)].map(([name]) => name)
  );
  for (const name of used) {
    if (!CALLBACK_WRAPPERS.has(name)) {
      throw new Error(`unknown callback wrapper ${name}`);
    }
  }
  if (used.size === 0) {
    return source;
  }
  if (/[.\]]\s*uniffiTraitInterface/.test(source)) {
    throw new Error('a callback wrapper used through an object');
  }
  if (/^import \* as\b|\brequire\(/m.test(source)) {
    throw new Error('a module imported other than by name');
  }
  const runtime = RUNTIME_IMPORT.exec(source);
  if (!runtime) {
    throw new Error('the ubrn runtime is not imported');
  }
  const kept = runtime[1]
    .split('\n')
    .filter((line) => !CALLBACK_WRAPPERS.has(line.trim().replace(/,$/, '')));
  if (kept.some((line) => /\buniffiTraitInterface/.test(line))) {
    throw new Error('a callback wrapper imported in an unrecognised form');
  }
  const prepared =
    source.slice(0, runtime.index) +
    `import {\n${kept.join('\n')}} from 'uniffi-bindgen-react-native';\n` +
    source.slice(runtime.index + runtime[0].length);
  const hostImport = `import { ${[...used].sort().join(', ')} } from '../hostCallbacks';\n`;
  return withImport(prepared, hostImport, HOST_CALLBACKS_IMPORT);
}

/**
 * `source` with `line` after the import of ubrn's runtime, unless the import
 * `existing` matches is there already, which must then be `line`.
 */
function withImport(source, line, existing) {
  const found = existing.exec(source);
  if (found) {
    if (found[0] !== line) {
      throw new Error(`unexpected ${found[0].trim()}`);
    }
    return source;
  }
  const runtimeImport = source.indexOf(RUNTIME_IMPORT_END);
  if (runtimeImport === -1) {
    throw new Error('the ubrn runtime is not imported');
  }
  const at = runtimeImport + RUNTIME_IMPORT_END.length;
  return source.slice(0, at) + line + source.slice(at);
}

// Kotlin and Swift describe every record, every enum with fields and every
// error redacted, except the public types that paykit-ffi/prepare-bindings.py
// names in `public_types` (Paykit spec 7.2, "Generated bindings keep endpoint
// payloads, payment references, proof data and nested method errors out of
// ordinary diagnostic output"). This step does the same for TypeScript: it
// passes the converter of each of those types through `redactLifted` in
// src/redaction.ts, which redacts every value the converter lifts. The list
// is read from the Python, where Kotlin spells an error `...Exception` and
// Rust, Swift and TypeScript spell it `...Error`.
//
// It refuses the bindings when a record or enum has no converter in the form
// ubrn 0.29.3-1 writes, when a converter is for anything else, and when an
// error's message could hold a field: ubrn would put such a message in the
// error's `message` and `stack`, which no redaction of the value reaches.
const PYTHON_PREPARE = path.join(repoRoot, 'paykit-ffi', 'prepare-bindings.py');
const CONVERTER =
  /^const FfiConverterType(\w+) = \(\(\) => \{\n[\s\S]*?^\}\)\(\);$/gm;
const CONVERTER_RETURN = '\n  return new FFIConverter();\n})();';
const REDACTION_IMPORT = /^import \{[^}]*\} from '\.\.\/redaction';\n/m;

/** The types whose values Kotlin and Swift describe in full. */
function publicTypes() {
  const python = readFileSync(PYTHON_PREPARE, 'utf8');
  const found = /^ *public_types = \{([^}\n]*)\}$/m.exec(python);
  if (!found) {
    throw new Error(`no public_types in ${PYTHON_PREPARE}`);
  }
  return new Set(
    [...found[1].matchAll(/"(\w+)"/g)].map(([, name]) =>
      name.replace(/Exception$/, 'Error')
    )
  );
}

function redactWalletValues(source) {
  const names = (pattern) =>
    new Set([...source.matchAll(pattern)].map((match) => match[1]));
  const records = names(/\buniffiCreateRecord<\s*(\w+),/g);
  const withFields = names(/^export enum (\w+)_Tags \{$/gm);
  const flat = names(/^export enum (\w+) \{$/gm);
  if (/\bUniffiThrownObject\b/.test(source)) {
    throw new Error(
      'an object is thrown as an error, described in its message'
    );
  }
  const errorMessage = /\bsuper\(\s*'\w+',\s*'\w+'(?!\s*\))/.exec(source);
  if (errorMessage) {
    throw new Error(
      `an error is given a message at line ${lineAt(source, errorMessage.index)}`
    );
  }

  const exempt = publicTypes();
  const redacted = new Set();
  const prepared = source.replace(CONVERTER, (converter, name) => {
    if (flat.has(name)) {
      return converter;
    }
    if (!records.has(name) && !withFields.has(name)) {
      throw new Error(`a converter for ${name}, not a record or an enum`);
    }
    if (exempt.has(name)) {
      return converter;
    }
    redacted.add(name);
    const preparedReturn = `\n  return redactLifted('${name}', new FFIConverter());\n})();`;
    if (converter.endsWith(preparedReturn)) {
      return converter;
    }
    if (!converter.endsWith(CONVERTER_RETURN)) {
      throw new Error(`the converter for ${name} is not in a recognised form`);
    }
    return converter.slice(0, -CONVERTER_RETURN.length) + preparedReturn;
  });
  const unredacted = [...records, ...withFields].filter(
    (name) => !exempt.has(name) && !redacted.has(name)
  );
  if (unredacted.length > 0) {
    throw new Error(`no converter to redact for ${unredacted.join(', ')}`);
  }
  if (redacted.size === 0) {
    return prepared;
  }
  return withImport(
    prepared,
    "import { redactLifted } from '../redaction';\n",
    REDACTION_IMPORT
  );
}

// ubrn 0.29.3-1 writes Rust names into the C++ unescaped, so a Rust name that
// is a C++ keyword doesn't compile. paykit-ffi has two: the `namespace`
// parameter of every `WalletStore` method (paykit-ffi/src/store.rs), in the
// callback typedefs and the method declarations, and the `delete` method of
// `WalletHomeserver` (paykit-ffi/src/environment.rs), a member of its vtable
// struct. Renaming them in Rust would change the Swift and Kotlin argument
// labels, so the C++ names get a trailing underscore instead. Parameter and
// member names are not part of the C ABI. This step skips string literals,
// so the keys that the C++ looks the callbacks up by are left to
// cppPropertyKeys.
const RENAMED_CPP_KEYWORDS = ['namespace', 'delete'];
// The C++ keywords that are valid Rust identifiers, so may be Rust names.
const CPP_KEYWORDS = `alignas alignof and and_eq asm auto bitand bitor bool
  case catch char char8_t char16_t char32_t class compl concept consteval
  constexpr constinit const_cast co_await co_return co_yield decltype default
  delete double dynamic_cast explicit export float friend goto inline int long
  mutable namespace new noexcept not not_eq nullptr operator or or_eq private
  protected public register reinterpret_cast requires short signed sizeof
  static_assert static_cast switch template this thread_local throw typedef
  typeid typename union unsigned using void volatile wchar_t xor xor_eq`.split(
  /\s+/
);
// Words that a keyword can follow as an expression, as in `return this;`.
const EXPRESSION_LEADS = new Set(['return', 'throw', 'case', 'else']);
// Comments and string and character literals, which the C++ steps skip.
const NOT_CODE =
  /\/\/[^\n]*|\/\*[\s\S]*?\*\/|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'/g;
const RAW_STRING = /R"[^\s()\\"]{0,16}\(/;

/** `source` with comments and literals blanked; offsets and lines kept. */
function codeOnly(source) {
  return source.replace(NOT_CODE, (text) => text.replace(/[^\n]/g, ' '));
}

/**
 * Where `keywords` are used as names in the two forms ubrn writes them: a
 * declarator after its type (`RustBuffer namespace,`, `Method2 delete;`) and
 * a member access (`rsObject.delete`).
 */
function keywordNames(code, keywords) {
  const alternatives = keywords.join('|');
  const declarator = new RegExp(
    String.raw`\b([A-Za-z_]\w*)(\s*[*&]\s*|\s+)(${alternatives})(?=\s*(?:[,;)[]|=(?!=)))`,
    'g'
  );
  const member = new RegExp(String.raw`(?:\.|->)\s*(${alternatives})\b`, 'g');
  const names = [];
  for (const match of code.matchAll(declarator)) {
    if (!EXPRESSION_LEADS.has(match[1])) {
      const index = match.index + match[1].length + match[2].length;
      names.push({ index, keyword: match[3] });
    }
  }
  for (const match of code.matchAll(member)) {
    const index = match.index + match[0].length - match[1].length;
    names.push({ index, keyword: match[1] });
  }
  return names;
}

function lineAt(source, index) {
  return source.slice(0, index).split('\n').length;
}

function cppKeywordNames(source) {
  if (RAW_STRING.test(source)) {
    throw new Error('raw string literal, which the step cannot skip');
  }
  let prepared = source;
  const renames = keywordNames(codeOnly(source), RENAMED_CPP_KEYWORDS).sort(
    (a, b) => b.index - a.index
  );
  for (const { index, keyword } of renames) {
    const end = index + keyword.length;
    prepared = `${prepared.slice(0, end)}_${prepared.slice(end)}`;
  }
  const code = codeOnly(prepared);
  const left = keywordNames(code, CPP_KEYWORDS);
  // `namespace` is otherwise only ever followed by the namespace's name.
  for (const match of code.matchAll(/\bnamespace\b(?!\s+[A-Za-z_])/g)) {
    left.push({ index: match.index, keyword: 'namespace' });
  }
  if (left.length > 0) {
    const { index, keyword } = left.sort((a, b) => a.index - b.index)[0];
    throw new Error(
      `C++ keyword \`${keyword}\` used as a name at line ${lineAt(prepared, index)}`
    );
  }
  return prepared;
}

// ubrn 0.29.3-1 names a vtable field in TypeScript with `rewrite_keywords`
// (uniffi-bindgen-react-native/crates/ubrn_bindgen/src/bindings/gen_typescript/oracle.rs:230),
// which adds a trailing underscore to a TypeScript keyword, but writes the
// unescaped name as the key the C++ reads the field by
// (gen_cpp/templates/Struct.cpp:30). So paykit.ts registers
// `WalletHomeserver.delete` as `delete_`, the C++ reads `"delete"`, finds
// nothing, and loading the package throws. This step makes the C++ read the
// key TypeScript writes: it escapes the keywords below in the
// `getProperty(rt, "...")` form ubrn writes, and refuses the bindings if a
// keyword is a string literal in any other form. ubrn formats the C++ with
// clang-format where it is installed, which breaks a long literal, such as a
// function's exported name, into pieces that C++ joins. So a piece is judged
// as part of its whole literal, never as a key of its own.
const TS_KEYWORDS = new Set(
  `break case catch class const continue debugger default delete do else enum
  export extends false finally for function if import in instanceof new null
  return super switch this throw true try typeof var void while with as
  implements interface let package private protected public static yield`.split(
    /\s+/
  )
);
const PROPERTY_LOOKUP = 'getProperty(rt, ';
const STRING = String.raw`"(?:\\.|[^"\\\n])*"`;
const PIECES_OR_NOT_CODE = new RegExp(
  String.raw`${STRING}(?:\s+${STRING})+|${NOT_CODE.source}`,
  'g'
);

function cppPropertyKeys(source) {
  return source.replace(PIECES_OR_NOT_CODE, (text, index) => {
    const joined = text.replace(/"\s+"/g, '');
    const key = /^"(\w+)"$/.exec(joined)?.[1];
    if (key === undefined || !TS_KEYWORDS.has(key)) {
      return text;
    }
    if (text !== joined || !source.slice(0, index).endsWith(PROPERTY_LOOKUP)) {
      throw new Error(
        `TypeScript keyword "${key}" outside a property lookup at line ${lineAt(source, index)}`
      );
    }
    return `"${key}_"`;
  });
}

// The first line of every prepared file; pack-check.mjs refuses generated
// bindings without it.
export const MARKER =
  '// Prepared by paykit-react-native/scripts/prepare-bindings.mjs';

function marker(source) {
  return source.startsWith(`${MARKER}\n`) ? source : `${MARKER}\n${source}`;
}

// The steps for each kind of file, in order.
const TS_STEPS = [
  callbackObjectReturn,
  hostCallbackGuards,
  redactWalletValues,
  marker,
];
const CPP_STEPS = [cppKeywordNames, cppPropertyKeys, marker];
const STEPS = { '.ts': TS_STEPS, '.cpp': CPP_STEPS, '.hpp': CPP_STEPS };

/** Prepare every binding file in `directories`; throw on a refusal. */
export function prepareBindings(directories = GENERATED) {
  for (const directory of directories) {
    const files = readdirSync(directory).filter(
      (name) => STEPS[path.extname(name)]
    );
    if (files.length === 0) {
      throw new Error(`no generated bindings in ${directory}`);
    }
    for (const name of files) {
      const file = path.join(directory, name);
      const source = readFileSync(file, 'utf8');
      let prepared = source;
      for (const step of STEPS[path.extname(name)]) {
        try {
          prepared = step(prepared);
        } catch (refusal) {
          throw new Error(`${step.name}: ${name}: ${refusal.message}`, {
            cause: refusal,
          });
        }
      }
      if (prepared !== source) {
        writeFileSync(file, prepared);
        console.log(`Prepared ${file}`);
      }
    }
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  try {
    const directories = process.argv.slice(2);
    prepareBindings(directories.length > 0 ? directories : undefined);
  } catch (refusal) {
    console.error(`prepare-bindings.mjs: ${refusal.message}`);
    process.exit(1);
  }
}
