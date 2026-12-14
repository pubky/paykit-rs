// The TurboModule and the JSI bindings need a native runtime. Jest has none,
// so stub the installer and the checksum check, and test the TS facade only.
jest.mock('../NativeReactNativePaykit', () => ({
  __esModule: true,
  default: {
    installRustCrate: jest.fn(() => true),
    cleanupRustCrate: jest.fn(() => true),
  },
}));
jest.mock('../generated/paykit', () => ({
  ...jest.requireActual('../generated/paykit'),
  __esModule: true,
  default: { initialize: jest.fn() },
}));

describe('package entrypoint', () => {
  test('test_entrypoint_installs_and_initializes_bindings_once', () => {
    const native = require('../NativeReactNativePaykit').default;
    const bindings = require('../generated/paykit').default;
    require('../index');
    require('../index');
    expect(native.installRustCrate).toHaveBeenCalledTimes(1);
    expect(bindings.initialize).toHaveBeenCalledTimes(1);
  });

  test('test_entrypoint_exports_wallet_surface', () => {
    const paykit = require('../index');
    for (const name of [
      'WalletEnrollment',
      'WalletHost',
      'NativeWallet',
      'uniffiInitAsync',
    ]) {
      expect(typeof paykit[name]).toBe('function');
    }
    expect(paykit.default.paykit).toBeDefined();
  });

  test('test_entrypoint_exports_typed_errors', () => {
    const {
      StorageError,
      WalletError,
      WalletError_Tags,
      WalletException,
    } = require('../index');
    const error = new WalletError.Closed();
    expect(error).toBeInstanceOf(Error);
    expect(WalletError.instanceOf(error)).toBe(true);
    expect(error.tag).toBe(WalletError_Tags.Closed);
    expect(WalletError.instanceOf(new Error('plain'))).toBe(false);
    // TypeScript keeps the Rust `Error` suffix; Kotlin renames the error
    // types to `...Exception`.
    expect(WalletError.instanceOf(new StorageError.Unknown())).toBe(false);
    expect(WalletException).toBeUndefined();
  });
});
