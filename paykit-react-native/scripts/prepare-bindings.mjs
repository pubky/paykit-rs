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
// `null` or `undefined`. src/hostCallbacks.ts holds the guards; this step
// makes every wrapper call use them: its `makeCall` goes through
// `guardHostCall` or `guardHostCallAsync`, and its `lowerString`, which
// lowers that text, becomes `lowerCallbackFailure`, which lowers only the
// fixed `host callback failed`. Every other argument stays as generated, so a
// declared error is still lowered as the host's own answer. A wrapper call in
// any other form, or any other use of `FfiConverterString.lower` as a value,
// refuses the bindings.
//
// Each wrapper's arguments, as the generated calls name them in comments.
const ARGS = 'makeCall,handleSuccess,handleError,lowerString';
const ARGS_WITH_ERROR =
  'makeCall,handleSuccess,handleError,isErrorType,lowerError,lowerString';
const CALLBACK_WRAPPERS = new Map([
  ['uniffiTraitInterfaceCall', { guard: 'guardHostCall', args: ARGS }],
  [
    'uniffiTraitInterfaceCallWithError',
    { guard: 'guardHostCall', args: ARGS_WITH_ERROR },
  ],
  [
    'uniffiTraitInterfaceCallAsync',
    { guard: 'guardHostCallAsync', args: ARGS },
  ],
  [
    'uniffiTraitInterfaceCallAsyncWithError',
    { guard: 'guardHostCallAsync', args: ARGS_WITH_ERROR },
  ],
]);
const MAKE_CALL = 'uniffiMakeCall';
const LOWER_STRING = 'FfiConverterString.lower';
const GUARDED_LOWER_STRING = `lowerCallbackFailure(${LOWER_STRING})`;
const HOST_CALLBACKS_IMPORT =
  /^import \{[^}]*\} from '\.\.\/hostCallbacks';\n/m;
const RUNTIME_IMPORT_END = "} from 'uniffi-bindgen-react-native';\n";

/** The offset just past the parenthesis that closes the one before `open`. */
function closingParen(source, open) {
  let depth = 1;
  for (let index = open; index < source.length; index++) {
    if (source[index] === '(') {
      depth++;
    } else if (source[index] === ')' && --depth === 0) {
      return index + 1;
    }
  }
  throw new Error('a callback wrapper call is not closed');
}

/**
 * The top-level arguments in `text`, which starts at `offset`, as their
 * comment `name` and their `value`, with its `start` and `end` offsets.
 */
function wrapperArgs(text, offset) {
  const args = [];
  let depth = 0;
  let start = 0;
  for (let index = 0; index <= text.length; index++) {
    const char = text[index];
    if (char === '(') {
      depth++;
    } else if (char === ')') {
      depth--;
    } else if (depth === 0 && (char === ',' || index === text.length)) {
      const arg = text.slice(start, index);
      if (arg.trim() !== '') {
        const found = /^(\s*\/\*(\w+):\*\/\s*)([\s\S]*?)\s*$/.exec(arg);
        const valueStart = offset + start + (found?.[1].length ?? 0);
        args.push({
          name: found?.[2],
          value: found?.[3],
          start: valueStart,
          end: valueStart + (found?.[3].length ?? 0),
        });
      }
      start = index + 1;
    }
  }
  return args;
}

function hostCallbackGuards(source) {
  const calls = [...source.matchAll(/\b(uniffiTraitInterfaceCall\w*)\s*\(/g)];
  const edits = [];
  const guards = new Set();
  for (const call of calls) {
    const wrapper = CALLBACK_WRAPPERS.get(call[1]);
    if (!wrapper) {
      throw new Error(`unknown callback wrapper ${call[1]}`);
    }
    const open = call.index + call[0].length;
    const close = closingParen(source, open);
    const args = wrapperArgs(source.slice(open, close - 1), open);
    const byName = Object.fromEntries(args.map((arg) => [arg.name, arg]));
    const makeCall = byName.makeCall?.value;
    const lowerString = byName.lowerString?.value;
    if (
      args.map((arg) => arg.name).join() !== wrapper.args ||
      ![MAKE_CALL, `${wrapper.guard}(${MAKE_CALL})`].includes(makeCall) ||
      ![LOWER_STRING, GUARDED_LOWER_STRING].includes(lowerString)
    ) {
      throw new Error(
        `a ${call[1]} call at line ${lineAt(source, call.index)} is not in a recognised form`
      );
    }
    edits.push(
      { ...byName.makeCall, value: `${wrapper.guard}(${MAKE_CALL})` },
      { ...byName.lowerString, value: GUARDED_LOWER_STRING }
    );
    guards.add(wrapper.guard);
  }
  let prepared = source;
  for (const { start, end, value } of edits.sort((a, b) => b.start - a.start)) {
    prepared = prepared.slice(0, start) + value + prepared.slice(end);
  }

  const occurrences = (text) => prepared.split(text).length - 1;
  const makeCalls =
    occurrences(`/*makeCall:*/ guardHostCall(${MAKE_CALL})`) +
    occurrences(`/*makeCall:*/ guardHostCallAsync(${MAKE_CALL})`);
  const lowerStrings = occurrences(`/*lowerString:*/ ${GUARDED_LOWER_STRING}`);
  if (makeCalls !== calls.length || lowerStrings !== calls.length) {
    throw new Error(
      `${makeCalls} guarded makeCall and ${lowerStrings} guarded lowerString arguments for ${calls.length} callback wrapper calls`
    );
  }
  // Outside the guard, `FfiConverterString.lower` is only ever called on a
  // value, never handed to a wrapper to lower what a callback threw.
  if (
    /FfiConverterString\.lower\b(?!\s*\()/.test(
      prepared.replaceAll(GUARDED_LOWER_STRING, '')
    )
  ) {
    throw new Error('FfiConverterString.lower passed on unguarded');
  }

  if (calls.length === 0) {
    return prepared;
  }
  const hostImport = `import { ${[...guards, 'lowerCallbackFailure'].sort().join(', ')} } from '../hostCallbacks';\n`;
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
// member names are not part of the C ABI, and JavaScript still sees the
// names in the string literals that the C++ looks the callbacks up by.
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

// The first line of every prepared file; pack-check.mjs refuses generated
// bindings without it.
export const MARKER =
  '// Prepared by paykit-react-native/scripts/prepare-bindings.mjs';

function marker(source) {
  return source.startsWith(`${MARKER}\n`) ? source : `${MARKER}\n${source}`;
}

const STEPS = [
  {
    name: 'callback-object-return',
    extensions: ['.ts'],
    apply: callbackObjectReturn,
  },
  {
    name: 'host-callback-guards',
    extensions: ['.ts'],
    apply: hostCallbackGuards,
  },
  {
    name: 'redact-wallet-values',
    extensions: ['.ts'],
    apply: redactWalletValues,
  },
  {
    name: 'cpp-keyword-names',
    extensions: ['.cpp', '.hpp'],
    apply: cppKeywordNames,
  },
  {
    name: 'marker',
    extensions: ['.ts', '.cpp', '.hpp'],
    apply: marker,
  },
];

function stepsFor(name) {
  return STEPS.filter((step) => step.extensions.includes(path.extname(name)));
}

/** Prepare every binding file in `directories`; throw on a refusal. */
export function prepareBindings(directories = GENERATED) {
  for (const directory of directories) {
    const files = readdirSync(directory).filter(
      (name) => stepsFor(name).length > 0
    );
    if (files.length === 0) {
      throw new Error(`no generated bindings in ${directory}`);
    }
    for (const name of files) {
      const file = path.join(directory, name);
      const source = readFileSync(file, 'utf8');
      let prepared = source;
      for (const step of stepsFor(name)) {
        try {
          prepared = step.apply(prepared);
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
