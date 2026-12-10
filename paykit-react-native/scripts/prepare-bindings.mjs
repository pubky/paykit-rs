// Prepare the bindings that ubrn writes to src/generated/ (TypeScript) and
// cpp/generated/ (C++): the counterpart of paykit-ffi/prepare-bindings.py for
// this package. Every path that regenerates them runs it:
// `npm run ubrn:generate`, and the `postbuild:android` and `postbuild:ios`
// npm scripts after `npm run build:android` and `npm run build:ios`.
//
// Each step rewrites only a form it recognises and refuses the bindings when
// it finds the defect in any other form, so a new ubrn is never prepared
// silently. A prepared file has nothing left to rewrite, so running it again
// changes nothing.
//
// Usage: node scripts/prepare-bindings.mjs [directory...]
// The directories default to src/generated and cpp/generated.
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { packageDir } from './lib.mjs';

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

const STEPS = [
  {
    name: 'callback-object-return',
    extensions: ['.ts'],
    apply: callbackObjectReturn,
  },
  {
    name: 'cpp-keyword-names',
    extensions: ['.cpp', '.hpp'],
    apply: cppKeywordNames,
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
