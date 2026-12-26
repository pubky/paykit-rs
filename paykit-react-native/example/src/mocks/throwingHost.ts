// A host whose every callback fails with something other than its declared
// error: an Error, null, a string or undefined, thrown by the synchronous
// callbacks and rejected by the async ones. It is the counterpart of the
// Kotlin consumers' DyingCallbacks (paykit-ffi/tests/hosts/CheckoutConsumer.kt).
//
// The generated bindings hand Paykit only the fixed `host callback failed`
// for each, never what was thrown (src/hostCallbacks.ts in the package), so
// Paykit reads every one as an undeclared failure: unknown, never success.
//
// Each method leaves out the parameters it ignores. The store and the
// Homeserver are separate objects because both have a `get`.
import type {
  GrantApprover,
  MethodHandoff,
  MethodOutcome,
  MethodTransferInterface,
  PaymentMethod,
  SelectedEndpoints,
  StoreEntry,
  WalletHomeserver,
  WalletStore,
} from '@synonymdev/react-native-paykit';

/** Text the callbacks throw, which must never reach Paykit. */
const THROWN_TEXT = 'SENTINEL-throwing-host';

export class ThrowingStore implements WalletStore {
  get(): ArrayBuffer | undefined {
    throw new Error(THROWN_TEXT);
  }
  scan(): Array<StoreEntry> {
    throw null;
  }
  acquire(): boolean {
    throw THROWN_TEXT;
  }
  release(): void {
    throw undefined;
  }
  commitIf(): boolean {
    throw new Error(THROWN_TEXT);
  }
}

export class ThrowingHomeserver implements WalletHomeserver {
  get(): Promise<ArrayBuffer | undefined> {
    return Promise.reject(undefined);
  }
  async put(): Promise<void> {
    throw null;
  }
  async delete_(): Promise<void> {
    throw THROWN_TEXT;
  }
  async list(): Promise<Array<string>> {
    throw new Error(THROWN_TEXT);
  }
  async sessionIsCurrent(): Promise<boolean> {
    throw null;
  }
}

export class ThrowingMethod implements PaymentMethod {
  selectEndpoints(): SelectedEndpoints {
    throw null;
  }
  transfer(): MethodTransferInterface {
    throw THROWN_TEXT;
  }
  settlementId(): ArrayBuffer | undefined {
    throw new Error(THROWN_TEXT);
  }
  pay(): Promise<MethodOutcome> {
    return Promise.reject(undefined);
  }
  async payment(): Promise<MethodOutcome | undefined> {
    throw new Error(THROWN_TEXT);
  }
  async allowanceHistory(): Promise<Array<MethodHandoff> | undefined> {
    throw THROWN_TEXT;
  }
  async verify(): Promise<bigint | undefined> {
    throw null;
  }
  async paidBy(): Promise<boolean> {
    throw THROWN_TEXT;
  }
}

export class ThrowingGrants implements GrantApprover {
  async approveGrant(): Promise<void> {
    throw null;
  }
}
