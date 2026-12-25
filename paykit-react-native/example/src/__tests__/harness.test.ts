// Runs in the package's own Jest (`npm test` in paykit-react-native), without
// installing the example. The package is replaced by its generated bindings,
// whose records, enums and errors are plain TypeScript; nothing here calls
// into the native library.
jest.mock(
  '@synonymdev/react-native-paykit',
  () => jest.requireActual('../../../src/generated/paykit'),
  { virtual: true }
);

const { StoreWrite } = require('@synonymdev/react-native-paykit');
const { InMemoryWalletStore, compareBytes } = require('../mocks/walletStore');
const {
  ThrowingGrants,
  ThrowingHomeserver,
  ThrowingMethod,
  ThrowingStore,
} = require('../mocks/throwingHost');
const { parseLaunchConfig } = require('../launchConfig');

const NAMESPACE = 'wallet';
const OTHER = 'other';

function buffer(...bytes: number[]): ArrayBuffer {
  return new Uint8Array(bytes).buffer;
}

function list(value: ArrayBuffer | undefined): number[] | undefined {
  return value && [...new Uint8Array(value)];
}

function put(key: number[], value: number[]) {
  return new StoreWrite.Put({ key: buffer(...key), value: buffer(...value) });
}

/** A store that `owner` holds the namespace of. */
function heldStore(owner = buffer(1)) {
  const store = new InMemoryWalletStore();
  expect(store.acquire(NAMESPACE, owner)).toBe(true);
  return store;
}

function scanKeys(
  store: typeof InMemoryWalletStore,
  prefix: number[],
  after?: number[],
  limit = 10
): number[][] {
  return store
    .scan(NAMESPACE, buffer(...prefix), after && buffer(...after), limit)
    .map((entry: { key: ArrayBuffer }) => list(entry.key));
}

describe('example wallet store', () => {
  test('test_wallet_store_acquire_excludes_every_other_writer', () => {
    const store = heldStore(buffer(1));
    expect(store.acquire(NAMESPACE, buffer(2))).toBe(false);
    // The same owner can't acquire twice either.
    expect(store.acquire(NAMESPACE, buffer(1))).toBe(false);
    expect(store.acquire(OTHER, buffer(2))).toBe(true);
  });

  test('test_wallet_store_release_needs_the_owner', () => {
    const store = heldStore(buffer(1));
    store.release(NAMESPACE, buffer(2));
    expect(store.acquire(NAMESPACE, buffer(2))).toBe(false);
    store.release(NAMESPACE, buffer(1));
    expect(store.acquire(NAMESPACE, buffer(2))).toBe(true);
  });

  test('test_wallet_store_commit_if_refuses_another_owner', () => {
    const store = heldStore(buffer(1));
    expect(store.commitIf(NAMESPACE, buffer(2), [put([5], [6])])).toBe(false);
    expect(store.commitIf(OTHER, buffer(1), [put([5], [6])])).toBe(false);
    expect(store.get(NAMESPACE, buffer(5))).toBeUndefined();
    store.release(NAMESPACE, buffer(1));
    // A released owner can't commit.
    expect(store.commitIf(NAMESPACE, buffer(1), [put([5], [6])])).toBe(false);
    expect(store.get(NAMESPACE, buffer(5))).toBeUndefined();
  });

  test('test_wallet_store_commit_if_applies_every_write', () => {
    const owner = buffer(1);
    const store = heldStore(owner);
    expect(
      store.commitIf(NAMESPACE, owner, [
        put([1, 1], [10]),
        put([1, 2], [11]),
        put([2], [12]),
        put([3], [13]),
      ])
    ).toBe(true);
    expect(
      store.commitIf(NAMESPACE, owner, [
        new StoreWrite.DeletePrefix({ prefix: buffer(1) }),
        new StoreWrite.Delete({ key: buffer(2) }),
        put([3], [14]),
      ])
    ).toBe(true);
    expect(scanKeys(store, [])).toEqual([[3]]);
    expect(list(store.get(NAMESPACE, buffer(3)))).toEqual([14]);
  });

  test('test_wallet_store_scans_in_unsigned_key_order', () => {
    const owner = buffer(1);
    const store = heldStore(owner);
    const keys = [[0xff], [0x80, 1], [0x01], [0x80], [0x7f, 0xff], [0x80, 0]];
    expect(
      store.commitIf(
        NAMESPACE,
        owner,
        keys.map((key) => put(key, [0]))
      )
    ).toBe(true);
    expect(scanKeys(store, [])).toEqual([
      [0x01],
      [0x7f, 0xff],
      [0x80],
      [0x80, 0],
      [0x80, 1],
      [0xff],
    ]);
    expect(scanKeys(store, [0x80])).toEqual([[0x80], [0x80, 0], [0x80, 1]]);
    expect(scanKeys(store, [0x80], [0x80])).toEqual([
      [0x80, 0],
      [0x80, 1],
    ]);
    expect(scanKeys(store, [], [0x7f], 2)).toEqual([[0x7f, 0xff], [0x80]]);
    expect(store.scan(OTHER, buffer(), undefined, 10)).toEqual([]);
  });

  test('test_wallet_store_copies_values_in_and_out', () => {
    const owner = buffer(1);
    const store = heldStore(owner);
    const value = new Uint8Array([7, 8]);
    store.commitIf(NAMESPACE, owner, [
      new StoreWrite.Put({ key: buffer(4), value: value.buffer }),
    ]);
    value.fill(0);
    const read = store.get(NAMESPACE, buffer(4));
    new Uint8Array(read).fill(0);
    expect(list(store.get(NAMESPACE, buffer(4)))).toEqual([7, 8]);
  });

  test('test_compare_bytes_orders_shorter_prefix_first', () => {
    const order = (a: number[], b: number[]) =>
      Math.sign(compareBytes(new Uint8Array(a), new Uint8Array(b)));
    expect(order([1], [1, 0])).toBe(-1);
    expect(order([0xff], [0x00, 0xff])).toBe(1);
    expect(order([2, 3], [2, 3])).toBe(0);
  });
});

describe('example throwing host', () => {
  // What a callback throws or rejects with, or `returned` if it returned.
  async function failure(call: () => unknown): Promise<unknown> {
    try {
      await call();
    } catch (thrown) {
      return thrown;
    }
    return 'returned';
  }

  test('test_throwing_host_fails_every_callback_without_a_declared_error', async () => {
    const hosts = [
      new ThrowingStore(),
      new ThrowingHomeserver(),
      new ThrowingMethod(),
      new ThrowingGrants(),
    ];
    const kinds = new Set<string>();
    for (const host of hosts) {
      const methods = Object.getOwnPropertyNames(
        Object.getPrototypeOf(host)
      ).filter((name) => name !== 'constructor');
      for (const name of methods) {
        const thrown = await failure(() => host[name]());
        expect(thrown).not.toBe('returned');
        kinds.add(
          thrown instanceof Error
            ? 'error'
            : thrown === null
              ? 'null'
              : typeof thrown
        );
      }
    }
    expect([...kinds].sort()).toEqual(['error', 'null', 'string', 'undefined']);
  });
});

describe('example launch config', () => {
  test('test_launch_config_reads_autorun', () => {
    expect(parseLaunchConfig({})).toEqual({ autorun: false });
    expect(parseLaunchConfig({ paykitAutorun: 'true' })).toEqual({
      autorun: true,
    });
    expect(parseLaunchConfig({ paykitAutorun: '1' }).autorun).toBe(true);
    expect(parseLaunchConfig({ paykitAutorun: 'yes' }).autorun).toBe(false);
  });
});

describe('example smoke steps', () => {
  test('test_smoke_steps_keep_names_and_order', () => {
    const { STEPS } = require('../smoke');
    // The README refers to the steps by these names.
    expect(STEPS.map((step: { name: string }) => step.name)).toEqual([
      'checkout',
      'approve_app',
      'callbacks',
      'method_answers',
      'outside_text',
      'redaction',
      'conversions',
    ]);
  });
});
