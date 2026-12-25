// What could be lost or changed between JavaScript and Rust: errors and their
// fields, a declared error thrown by the store, optional values, bytes, times
// past 32 bits, events, and objects handed back or used after a shutdown.
// What Paykit decides is left to the Rust, Kotlin and Swift tests.
//
// Only the package's ordinary exports are used here, so `npm run typecheck`
// checks this file against the generated bindings. The smoke steps give it
// the wallet and the test checkout's switches.
import {
  Amount,
  PaymentDecision_Tags,
  PaymentOptions,
  RecoveryEvent_Tags,
  Recurrence,
  RecurrenceUnit,
  RefusalKind_Tags,
  RequestId,
  WalletEnrollment,
  WalletError,
  WalletError_Tags,
  WalletEventData_Tags,
  WalletScopes,
  billingPeriodAt,
  readAppRequest,
  type NativeWalletInterface,
  type PaymentResult,
  type WalletFailureInterface,
  type WalletHostInterface,
} from '@synonymdev/react-native-paykit';

import { sameBytes } from './mocks/checkoutMethod';
import type { UnreadableStore } from './mocks/walletStore';

export function check(condition: boolean, failure: string): asserts condition {
  if (!condition) {
    throw new Error(failure);
  }
}

export function filled(length: number, byte: number): ArrayBuffer {
  return new Uint8Array(length).fill(byte).buffer;
}

/** The failure behind a categorized wallet error, as Kotlin's `categorized`. */
export function failureOf(
  error: WalletError
): WalletFailureInterface | undefined {
  switch (error.tag) {
    case WalletError_Tags.NeedsUser:
    case WalletError_Tags.RetryLater:
    case WalletError_Tags.OutcomeUnknown:
    case WalletError_Tags.NotSent:
    case WalletError_Tags.Permanent:
    case WalletError_Tags.Recovery:
      return error.inner.failure;
    default:
      return undefined;
  }
}

/** Fail unless `call` is refused as `expected`: the case and what it names. */
async function refused(call: () => unknown, expected: string): Promise<void> {
  let answer = 'accepted';
  try {
    await call();
  } catch (error) {
    check(WalletError.instanceOf(error), `${expected}: not a wallet error`);
    if (error.tag === WalletError_Tags.InvalidInput) {
      answer = `invalid ${error.inner.field}`;
    } else if (error.tag === WalletError_Tags.Storage) {
      answer = `storage ${error.inner.failure.tag}`;
    } else {
      answer = error.tag;
    }
  }
  check(answer === expected, `expected ${expected}, got ${answer}`);
}

/** The failure code of a payment refused before it started. */
function refusalCode({ decision }: PaymentResult): string | undefined {
  return decision.tag === PaymentDecision_Tags.Error
    ? failureOf(decision.inner.error)?.code()
    : undefined;
}

export function payOptions(
  chosen: Partial<PaymentOptions> = {}
): PaymentOptions {
  return PaymentOptions.create({
    endpoint: undefined,
    listApp: undefined,
    publicEndpointsConfirmed: false,
    unconfirmedIdentityConfirmed: false,
    confirmedRefusals: [],
    ...chosen,
  });
}

/** The calls that need no wallet. */
export async function checkPlainValues(): Promise<void> {
  // These times don't fit in 32 bits.
  const start = 253_000_000_000_000n;
  const day = 86_400_000n;
  const daily = (endsAt: bigint | undefined) =>
    Recurrence.create({
      every: 1n,
      unit: RecurrenceUnit.Day,
      anchor: start,
      startsAt: start,
      endsAt,
    });
  const period = billingPeriodAt(daily(undefined), start + 1n);
  check(
    period?.startsAt === start && period.endsAt === start + day,
    'the first period did not come back exactly'
  );
  check(
    billingPeriodAt(daily(undefined), start - 1n) === undefined,
    'a time before the first period has one'
  );
  await refused(
    () => billingPeriodAt(daily(undefined), 0xffff_ffff_ffff_ffffn),
    'invalid at_ms'
  );
  await refused(
    () => billingPeriodAt(daily(start), start),
    'invalid recurrence'
  );
  await refused(
    () => readAppRequest('pubkyauth://signin_grant'),
    'invalid sign-in link'
  );
}

/** An enrollment that is only prepared, under its own reference. */
export async function checkEnrollmentRefusals(
  owner: WalletEnrollment
): Promise<void> {
  const reference = filled(16, 43);
  const scopes = WalletScopes.create({ pay: true });
  const info = await owner.beginEnrollment(reference, scopes);
  const prepare = (capabilities: string, secret: number) =>
    owner.prepareEnrollment(
      reference,
      'wallet.example',
      filled(32, 8),
      capabilities,
      filled(32, secret),
      scopes
    );
  await refused(
    () => prepare('/pub/another.json:rw', 9),
    'invalid capabilities'
  );
  const { capabilities } = info;
  const first = await prepare(capabilities, 9);
  const again = await prepare(capabilities, 9);
  check(
    sameBytes(again.signedRequest, first.signedRequest),
    'the prepared request did not come back as it was'
  );
  await refused(() => prepare(capabilities, 10), 'EnrollmentConflict');
}

/**
 * Pay the test checkout's `request` as its approval screen shows it, after a
 * try with another payload's hash, which must pay nothing.
 */
export async function payAsShown(
  wallet: NativeWalletInterface,
  request: RequestId
): Promise<PaymentResult> {
  const [shown] = await wallet.requestDestinationPreview(request, payOptions());
  check(
    shown?.payload === 'lnbc1checkout' && shown.confirmations.length === 0,
    'unexpected destination'
  );
  const approved = (expectedPayloadHash: ArrayBuffer) =>
    payOptions({
      endpoint: shown.identifier,
      listApp: shown.appId,
      expectedPayloadHash,
      expectedAmount: shown.amount,
    });
  const changed = await wallet.payRequest(request, approved(filled(32, 0)));
  check(
    refusalCode(changed) === 'destination_changed',
    'another payload hash was not refused'
  );
  return wallet.payRequest(request, approved(shown.payloadHash));
}

/** Errors with their fields, optional values and a Rust object handed back. */
export async function checkWalletValues(
  wallet: NativeWalletInterface,
  payee: ArrayBuffer
): Promise<void> {
  const missing = RequestId.create({ payee, requestHash: filled(32, 0) });
  const { decision } = await wallet.payRequest(missing, payOptions());
  check(
    decision.tag === PaymentDecision_Tags.Error,
    'a missing request was not refused'
  );
  const failure = failureOf(decision.inner.error);
  check(failure?.code() === 'not_found', 'unexpected failure code');
  const refusal = failure.refusal();
  check(
    refusal?.kind().tag === RefusalKind_Tags.NotFound,
    'unexpected refusal'
  );
  // Rust reads the kind of the refusal it is handed back: this one confirms
  // nothing.
  await refused(
    () =>
      wallet.payRequest(missing, payOptions({ confirmedRefusals: [refusal] })),
    'invalid payment confirmation'
  );

  const amount = Amount.create({ asset: 'btc', value: '0.001' });
  await refused(
    () => wallet.payWithoutRequest(filled(31, 0), amount, payOptions()),
    'invalid payee identity'
  );
  await refused(
    () =>
      wallet.payWithoutRequest(
        payee,
        amount,
        payOptions({ listApp: filled(15, 0) })
      ),
    'invalid list app'
  );

  const signed = await wallet.signStatement('example/v1/link', [filled(32, 1)]);
  check(signed.signature.byteLength === 64, 'unexpected signature');
  await refused(
    () => wallet.signStatement('paykit/v1/link', []),
    'invalid label'
  );
  const delivery = await wallet.messageDelivery(
    '00000000-0000-4000-8000-000000000000'
  );
  check(delivery === undefined, 'an unknown message has a delivery');
}

/** A notice and its events: nested cases, 64-bit fields and an ID sent back. */
export async function checkRecoveryEvents(
  wallet: NativeWalletInterface,
  setAccountMissing: (missing: boolean) => Promise<void>
): Promise<void> {
  check(
    (await wallet.recoveryRequired()) === undefined,
    'a served account has a notice'
  );
  await setAccountMissing(true);
  const stopped = await wallet.receive();
  const notice = await wallet.recoveryRequired();
  check(
    stopped.stopped && notice !== undefined,
    'a missing account raised no notice'
  );
  let id: ArrayBuffer | undefined;
  for (const event of stopped.events) {
    const { data } = event;
    if (data.tag !== WalletEventData_Tags.Recovery) {
      continue;
    }
    const recovery = data.inner.event;
    if (
      recovery.tag === RecoveryEvent_Tags.RecoveryRequired &&
      recovery.inner.notice.generation === notice.generation &&
      recovery.inner.notice.firstSeenMs === notice.firstSeenMs
    ) {
      id = event.id;
    }
  }
  check(id !== undefined, 'the notice came with no event');
  const acknowledged = id;
  await wallet.acknowledgeEvents(acknowledged);
  const left = await wallet.unacknowledgedEvents();
  check(
    left.every(
      (event) => event.id === undefined || !sameBytes(event.id, acknowledged)
    ),
    'the acknowledged event is still listed'
  );
  await setAccountMissing(false);
  const served = await wallet.receive();
  check(
    served.events.some(
      ({ data }) =>
        data.tag === WalletEventData_Tags.Recovery &&
        data.inner.event.tag === RecoveryEvent_Tags.RecoveryNoticeCleared &&
        data.inner.event.inner.generation === notice.generation
    ),
    'the notice was not cleared'
  );
}

/**
 * The store's answers as wallet errors, and a handle after its shutdown.
 * Shuts `wallet` down.
 */
export async function checkStoreAndHandles(
  host: WalletHostInterface,
  store: UnreadableStore,
  appId: ArrayBuffer,
  wallet: NativeWalletInterface,
  payee: ArrayBuffer
): Promise<void> {
  // The store's `acquire` answers false while the wallet holds it.
  await refused(() => host.load(appId), 'storage InUse');
  await wallet.shutdown();
  await refused(() => wallet.spamCount(payee), 'Closed');
  store.unreadable = true;
  await refused(() => host.load(appId), 'storage Unavailable');
  store.unreadable = false;
  const reopened = await host.load(appId);
  check(
    sameBytes(await reopened.appId(), appId),
    'the reopened wallet has another App ID'
  );
  await reopened.shutdown();
}
