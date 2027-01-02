# @synonymdev/paykit-browser

The start of the npm package for Paykit in a browser. It has the TypeScript types of what the crate
[`paykit-browser-js`](../paykit-browser-js/README.md) gives a page and takes from it, and of each of
its calls.

**It can't be used yet, and isn't published.** It has no code that runs a wallet: no worker, no client
for the page, no Homeserver reader and no WebAssembly module. `"private": true` in `package.json` makes
npm refuse to publish it.

What each call does, and what a page must do around it, is in the README of `paykit-browser-js` and in
the docs of the types:

| File | What it has |
| --- | --- |
| [`src/calls.ts`](src/calls.ts) | the functions that give a wallet, the wallet's calls, and the names of their arguments |
| [`src/types/host.ts`](src/types/host.ts) | what the host gives a wallet: its store, its Homeserver reader and its payment method, with what that is given |
| [`src/types/inputs.ts`](src/types/inputs.ts) | the objects that a page passes to a call |
| [`src/types/answers.ts`](src/types/answers.ts) | what the calls answer, and their errors |

## Keep the types right

The types are written by hand, and the Rust tests of `paykit-browser-js` hold them to the crate:

- They write samples of every object that the crate gives to `test/answers.gen.ts`, and of those that a
  page passes to a call to `test/inputs.gen.ts`. The compiler checks that the types allow each sample,
  and nothing that no sample has. It doesn't find a name that a page passes, such as a `kind`, whose type
  became any text.
- They write the names of the calls that the crate exports, and of their arguments, to
  `src/calls.gen.ts`. The compiler checks only that the interfaces in `src/calls.ts` have the same calls,
  each with as many arguments.
- Of what the host gives a wallet, and of a sign-in's `AuthRequest`, they compare only the names: those
  in `src/types` with those the crate reads.

Nothing else is compared, so compare these by hand:

- of each call in `src/calls.ts`, the order and the types of its arguments, and its answer: which type,
  whether it is a list, and whether it can be `null`. They are in
  [`paykit-browser-js/src/exports`](../paykit-browser-js/src/exports). `test/calls.test.ts` names the
  answers that can be `null`, also by hand;
- the types of the members that the host gives and of those of an `AuthRequest`, and the arguments and
  answers of the host's functions. They are in
  [`paykit-browser-js/src/host`](../paykit-browser-js/src/host) and
  [`src/input`](../paykit-browser-js/src/input).

Never edit the three files by hand. After a change of what crosses, the Rust tests fail until the files
are written again. From the root of the repository:

```bash
PAYKIT_BROWSER_WRITE_SHAPES=1 cargo test --locked -p paykit-browser-js --lib
```

Then run the checks below, and change the types and their docs until they pass.

## Check it

With the Node version in `.nvmrc`, in this folder:

```bash
npm ci --ignore-scripts
npm run typecheck
npm run lint
npm test
```

The `Browser` workflow (`.github/workflows/browser.yml`) runs the same. The Rust tests run with
`cargo test --locked -p paykit-browser-js`.
