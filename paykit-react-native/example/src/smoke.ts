// The smoke steps. Each step logs one line,
//   SMOKE_STEP <name> pass|fail <short reason>
// and the run ends with `SMOKE_RESULT pass|fail`, which the smoke scripts
// grep for. A run passes when no step failed.
//
// Everything runs in this process, on the test-wallet build of the package:
// `enrolledTestCheckout` starts a scripted Dispatch service, a signer and a
// shop inside the native library. Nothing goes over the network. The steps
// mirror the Kotlin on-device test (paykit-ffi/tests/android) and the Kotlin
// and Swift consumers (paykit-ffi/tests/hosts).
//
// Reasons are written here, or are error types, cases and failure codes.
// They never contain secrets, payloads, proofs or store bytes.
import {
  AppApprovalOutcome,
  GrantError,
  LeaveOutcome,
  MethodError,
  PathAccessKind,
  PaymentDecision_Tags,
  PaymentOutcome_Tags,
  WalletEnrollment,
  WalletError,
  WalletScopes,
  enrolledTestCheckout,
  testCallbackAnswers,
  testMethodAnswers,
  testOutsideTextError,
  type GrantApprover,
  type NativeWalletInterface,
  type PaymentMethod,
  type WalletStore,
} from '@synonymdev/react-native-paykit';

import {
  check,
  checkEnrollmentRefusals,
  checkPlainValues,
  checkRecoveryEvents,
  checkStoreAndHandles,
  checkWalletValues,
  failureOf,
  filled,
  payAsShown,
} from './conversions';
import {
  CheckoutMethod,
  ascii,
  sameBytes,
  testDeclaration,
  testEndpoints,
} from './mocks/checkoutMethod';
import {
  ThrowingGrants,
  ThrowingHomeserver,
  ThrowingMethod,
  ThrowingStore,
} from './mocks/throwingHost';
import { InMemoryWalletStore, UnreadableStore } from './mocks/walletStore';

export type StepStatus = 'pending' | 'running' | 'pass' | 'fail';

const STEP_TIMEOUT_MS = 30_000;

/** A proof the settling method names `a1`. */
const PROOF = ascii('{"settlement":"a1"}');

/** Reject after `ms`, so a deadlocked callback fails the step, not the run. */
function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(
      () => reject(new Error(`timed out after ${ms / 1000} s`)),
      ms
    );
  });
  return Promise.race([promise, timeout]).finally(() => {
    if (timer !== undefined) {
      clearTimeout(timer);
    }
  });
}

/** A short, secret-free description of a failure. */
function describeError(error: unknown): string {
  if (WalletError.instanceOf(error)) {
    const code = failureOf(error)?.code();
    return `WalletError.${error.tag}${code ? ` ${code}` : ''}`;
  }
  if (error instanceof Error) {
    return error.message.slice(0, 160);
  }
  return 'unknown error';
}

/**
 * Read until the feed is done and every record is listed (Paykit spec 6). A
 * message whose sender is still looked up comes with the receive after that: a
 * flush ends once the look-ups did. One that failed holds this up no longer.
 */
async function finishReceive(wallet: NativeWalletInterface): Promise<void> {
  let lookedUp = false;
  for (let round = 0; round < 8; round++) {
    const report = await wallet.receive();
    if (!report.more && report.recordsUnlisted === undefined) {
      if (report.sendersAwaited === 0 || lookedUp) {
        return;
      }
      await wallet.flush();
      lookedUp = true;
    }
  }
  throw new Error('wallet did not complete its feed');
}

/**
 * Enroll a payer through the test checkout, ready to be completed under
 * `reference`. Returns its App ID.
 */
async function approveEnrollment(
  fixture: Awaited<ReturnType<typeof enrolledTestCheckout>>,
  store: WalletStore,
  reference: ArrayBuffer
): Promise<ArrayBuffer> {
  const secret = filled(32, 9);
  const owner = new WalletEnrollment(store);
  const scopes = WalletScopes.create({ pay: true });
  const info = await owner.beginEnrollment(reference, scopes);
  const request = await owner.prepareEnrollment(
    reference,
    'wallet.example',
    filled(32, 8),
    info.capabilities,
    secret,
    scopes
  );
  await owner.acceptApproval(
    reference,
    fixture.identity(),
    await fixture.approve(request.signedRequest, secret)
  );
  return info.appId;
}

/**
 * The Kotlin on-device test: enroll through the test checkout, install the
 * wallet, receive, pay the shop's request, read its receipt and shut down.
 */
async function stepCheckout(): Promise<string> {
  const store = new InMemoryWalletStore();
  const method = new CheckoutMethod();
  const fixture = await enrolledTestCheckout(
    store,
    method,
    testDeclaration,
    testEndpoints
  );
  method.clock = () => fixture.nowMs();
  const reference = filled(16, 23);
  await approveEnrollment(fixture, store, reference);

  const wallet = await fixture.host().completeEnrollment(reference);
  await finishReceive(wallet);
  await wallet.allowConnect(fixture.payee());
  const sent = await fixture.sendCheckout();
  await finishReceive(wallet);
  const { decision } = await payAsShown(wallet, sent);
  check(
    decision.tag === PaymentDecision_Tags.Outcome &&
      decision.inner.outcome.tag === PaymentOutcome_Tags.Paid,
    'the request was not paid'
  );
  const { attemptId } = decision.inner.outcome.inner;
  // The payment answers before its proof is sent.
  await wallet.flush();
  const receipt = await fixture.confirmPayment(sent);
  await finishReceive(wallet);
  const { entries, complete } = await wallet.requestReceipts(sent);
  check(
    complete &&
      entries.length === 1 &&
      entries[0]!.messageId === receipt &&
      entries[0]!.attemptId === attemptId,
    'the receipt does not match the payment'
  );
  check(method.calls === 1, `the method was paid ${method.calls} times`);
  await wallet.shutdown();
  await fixture.finish();
  return 'enrolled, paid the checkout and read its receipt';
}

/** The host's Homeserver grants: nothing of the first one leaves the device. */
class Grants implements GrantApprover {
  readonly asked: string[] = [];
  async approveGrant(
    link: string,
    clientId: string,
    capabilities: string
  ): Promise<void> {
    this.asked.push([link, clientId, capabilities].join(' '));
    if (this.asked.length === 1) {
      throw new GrantError.NotSent();
    }
  }
}

/**
 * The Kotlin and Swift approval consumers: a wallet that holds its identity's
 * key enrolls itself, approves another app from its sign-in link,
 * finishes the approval at the next start, and leaves. Both apps ask for
 * further paths on the Homeserver.
 */
async function stepApproveApp(): Promise<string> {
  const fixture = await enrolledTestCheckout(
    new InMemoryWalletStore(),
    new CheckoutMethod(),
    testDeclaration,
    testEndpoints
  );
  const store = new InMemoryWalletStore();
  const owned = await fixture.appApproval(store);
  const host = owned.host();
  const identity = owned.identitySecret();
  const reference = filled(16, 33);
  const clientKey = filled(32, 8);
  const signIn = filled(32, 9);
  const owner = new WalletEnrollment(store);
  const scopes = WalletScopes.create({ pay: true });
  const info = await owner.beginEnrollment(reference, scopes);
  const capabilities = [
    info.capabilities,
    '/pub/pubky.app/files/:rw',
    '/priv/social/v1/_migrated.json:r',
  ].join(',');
  const request = await owner.prepareEnrollment(
    reference,
    'wallet.example',
    clientKey,
    capabilities,
    signIn,
    scopes
  );
  const own = await host.approveOwnEnrollment(
    identity,
    owned.dispatchOrigin(),
    request.signedRequest,
    'wallet.example',
    clientKey,
    capabilities,
    signIn
  );
  check(own.caps === capabilities, 'the further paths were not granted');
  await owner.acceptApproval(reference, own.identity, own.claim);
  const wallet = await host.completeEnrollment(reference);

  const link = owned.link();
  const grants = new Grants();
  const app = await host.reviewApp(identity, link);
  const shown = app.summary();
  check(
    shown.grantPaths.length === 1 &&
      shown.grantPaths[0]!.path === '/pub/pubky.app/profile.json' &&
      shown.grantPaths[0]!.access === PathAccessKind.ReadWrite &&
      shown.grantPaths[0]!.purpose === undefined,
    'the review does not show the path the app asks for'
  );
  const first = await app.approve(identity, grants);
  check(first === AppApprovalOutcome.Pending, 'the approval did not wait');
  const resumed = await host.resumeAppApprovals(identity, grants);
  check(
    resumed.approvals.length === 1 &&
      sameBytes(resumed.approvals[0]!.appId, shown.appId) &&
      resumed.approvals[0]!.outcome === AppApprovalOutcome.Completed &&
      resumed.periodicWorkError === undefined,
    'the approval was not finished'
  );
  const asked = [link, shown.clientId, shown.capabilities].join(' ');
  check(
    grants.asked.length === 2 && grants.asked.every((of) => of === asked),
    'the grant was not asked for as reviewed'
  );
  await owned.appJoins();
  // This device signs already, so the restore changes nothing.
  const restored = await host.restoreOwnSigner(identity, own.signerId);
  check(
    sameBytes(restored.signerId, own.signerId) &&
      restored.cutOff.length === 0 &&
      !restored.recordsReplaced,
    'the restore changed a signer that signs already'
  );
  check(
    (await wallet.accountLoss()) === undefined,
    'a served account was answered as lost'
  );
  // The Dispatch serves the account and this device signs already, so nothing starts again.
  const kept = await host.startAccountAgain(
    identity,
    undefined,
    owned.dispatchOrigin(),
    undefined
  );
  check(
    sameBytes(kept.signerId, own.signerId) && kept.cutOff.length === 0,
    'a served account was started again'
  );
  const left = await wallet.leaveDispatch(5_000n);
  check(left === LeaveOutcome.Left, 'the wallet did not leave');
  await wallet.shutdown();
  await fixture.finish();
  return 'approved another app and finished it at the next start';
}

/**
 * What Paykit makes of each host callback that throws or rejects with
 * anything but its declared error: unknown, never success, and a `pay`
 * possibly sent, as the Kotlin consumers assert for callbacks that die.
 */
const EXPECTED_CALLBACK_ANSWERS = [
  'store.get=unknown',
  'store.scan=unknown',
  'store.acquire=unknown',
  'store.commit_if=unknown',
  'store.release=unknown',
  'home.get=unknown',
  'home.put=unknown',
  'home.delete=unknown',
  'home.list=unknown',
  'home.session_is_current=unknown',
  'method.pay=possibly_sent',
  'method.payment=unknown',
  'method.allowance_history=unknown',
  'method.verify=unknown',
  'method.paid_by=unknown',
  'grants.approve_grant=unknown',
];

async function stepCallbacks(): Promise<string> {
  const answers = await testCallbackAnswers(
    new ThrowingStore(),
    new ThrowingHomeserver(),
    new ThrowingMethod(),
    new ThrowingGrants()
  );
  const wrong = EXPECTED_CALLBACK_ANSWERS.filter(
    (expected, index) => answers[index] !== expected
  );
  check(
    wrong.length === 0 && answers.length === EXPECTED_CALLBACK_ANSWERS.length,
    `unexpected answers for ${wrong.map((line) => line.split('=')[0]).join(', ')}`
  );
  return `${answers.length} failed callbacks answered as unknown`;
}

/** A method that names the settlement of every proof. */
class SettlingMethod extends CheckoutMethod {
  settlementId(): ArrayBuffer {
    return ascii('a1');
  }
}

/** A method whose synchronous callbacks throw their declared error. */
class DeclaredFailureMethod extends CheckoutMethod {
  private fail(): never {
    throw new MethodError.Unknown({ reason: 'callback failed' });
  }
  selectEndpoints(): never {
    return this.fail();
  }
  transfer(): never {
    return this.fail();
  }
  settlementId(): never {
    return this.fail();
  }
}

function methodAnswers(method: PaymentMethod) {
  return testMethodAnswers(method, testDeclaration, testEndpoints, PROOF);
}

/**
 * The synchronous method callbacks as Paykit reads them: the answers, with
 * the transfer as a native object, and no answer from a callback that
 * throws, whether its declared error or anything else.
 */
async function stepMethodAnswers(): Promise<string> {
  const answered = methodAnswers(new SettlingMethod());
  check(
    answered.selected?.length === 1 &&
      answered.selected[0] === 1 &&
      answered.selectionFailure === undefined,
    'the endpoint was not selected'
  );
  check(
    answered.transferAmount?.value === '7' &&
      answered.settlementId !== undefined &&
      sameBytes(answered.settlementId, ascii('a1')),
    'the transfer or the settlement was not read'
  );
  for (const method of [new DeclaredFailureMethod(), new ThrowingMethod()]) {
    const thrown = methodAnswers(method);
    check(
      thrown.selected === undefined &&
        thrown.selectionFailure === 'method_unknown' &&
        thrown.transferAmount === undefined &&
        thrown.settlementId === undefined,
      'a throwing callback was read as an answer'
    );
  }
  return 'answers read, throwing callbacks read as none';
}

/** Text the Dispatch gave never leaves the bindings. */
async function stepOutsideText(): Promise<string> {
  const sentinel = 'SENTINEL-outside-text';
  let thrown: unknown;
  try {
    testOutsideTextError(sentinel);
  } catch (error) {
    thrown = error;
  }
  check(WalletError.instanceOf(thrown), 'no wallet error');
  const failure = failureOf(thrown);
  const refusal = failure?.refusal();
  check(
    failure !== undefined && refusal !== undefined,
    'no failure or refusal'
  );
  const shown = [
    thrown.message,
    String(thrown),
    thrown.toString(),
    JSON.stringify(thrown),
    failure.code(),
    failure.context(),
    refusal.reason(),
  ];
  check(
    shown.every((text) => !text.includes(sentinel)),
    'outside text left the bindings'
  );
  check(
    failure.context() === 'dispatch_unavailable: a later call can succeed',
    'unexpected failure context'
  );
  return `${describeError(thrown)} holds none of the outside text`;
}

const INSPECT = Symbol.for('nodejs.util.inspect.custom');

/**
 * Whether `value` describes itself as a redacted `typeName` to String(),
 * JSON and util.inspect, and shows no field to enumeration.
 */
function redactedAs(value: object, typeName: string): boolean {
  const description = `<${typeName} redacted>`;
  const inspect = (value as Record<symbol, unknown>)[INSPECT];
  return (
    String(value) === description &&
    JSON.stringify(value) === JSON.stringify(description) &&
    typeof inspect === 'function' &&
    inspect.call(value) === description &&
    Object.keys(value).length === 0
  );
}

/** A lifted record shows no field, yet every field reads by name. */
async function stepRedaction(): Promise<string> {
  const answers = methodAnswers(new SettlingMethod());
  const amount = answers.transferAmount;
  check(amount !== undefined, 'no transfer amount');
  check(
    redactedAs(answers, 'MethodAnswers') && redactedAs(amount, 'Amount'),
    'a lifted record showed its fields'
  );
  check(
    amount.asset === 'btc' && amount.value === '7',
    'a field did not read by name'
  );
  return 'records describe themselves redacted, fields read by name';
}

/**
 * The values conversions.ts checks, on the plain calls, a store and one
 * enrolled wallet.
 */
async function stepConversions(): Promise<string> {
  await checkPlainValues();
  const store = new UnreadableStore();
  await checkEnrollmentRefusals(new WalletEnrollment(store));
  const fixture = await enrolledTestCheckout(
    store,
    new CheckoutMethod(),
    testDeclaration,
    testEndpoints
  );
  const reference = filled(16, 53);
  const appId = await approveEnrollment(fixture, store, reference);
  const host = fixture.host();
  const wallet = await host.completeEnrollment(reference);
  await finishReceive(wallet);
  await checkWalletValues(wallet, fixture.payee());
  await checkRecoveryEvents(wallet, (missing) =>
    fixture.setAccountMissing(missing)
  );
  await checkStoreAndHandles(host, store, appId, wallet, fixture.payee());
  await fixture.finish();
  return 'errors, optional values, bytes, times and objects crossed intact';
}

type Step = {
  name: string;
  title: string;
  run: () => Promise<string>;
  timeoutMs?: number;
};

export const STEPS = [
  {
    name: 'checkout',
    title: 'Enroll, pay a checkout and read its receipt',
    run: stepCheckout,
    timeoutMs: 180_000,
  },
  {
    name: 'approve_app',
    title: 'Approve another app of the identity',
    run: stepApproveApp,
    timeoutMs: 180_000,
  },
  {
    name: 'callbacks',
    title: 'Throwing host callbacks answer as unknown',
    run: stepCallbacks,
  },
  {
    name: 'method_answers',
    title: 'Payment method answers',
    run: stepMethodAnswers,
  },
  {
    name: 'outside_text',
    title: 'Outside text stays out of errors',
    run: stepOutsideText,
  },
  {
    name: 'redaction',
    title: 'Wallet data is redacted',
    run: stepRedaction,
  },
  {
    name: 'conversions',
    title: 'Values cross between JavaScript and Rust',
    run: stepConversions,
    timeoutMs: 180_000,
  },
] as const satisfies ReadonlyArray<Step>;

export type StepName = (typeof STEPS)[number]['name'];

export type StepResult = {
  name: StepName;
  title: string;
  status: StepStatus;
  reason: string;
};

function logStep(result: StepResult): void {
  console.log(`SMOKE_STEP ${result.name} ${result.status} ${result.reason}`);
}

/**
 * Run every step in order. A failed step does not stop the run. The run
 * passes when no step failed.
 */
export async function runSmoke(
  onUpdate: (result: StepResult) => void
): Promise<boolean> {
  let passed = true;
  for (const step of STEPS) {
    const { name, title } = step;
    onUpdate({ name, title, status: 'running', reason: '' });
    const timeout = 'timeoutMs' in step ? step.timeoutMs : STEP_TIMEOUT_MS;
    let result: StepResult;
    try {
      const reason = await withTimeout(step.run(), timeout);
      result = { name, title, status: 'pass', reason };
    } catch (error) {
      passed = false;
      result = { name, title, status: 'fail', reason: describeError(error) };
    }
    logStep(result);
    onUpdate(result);
  }
  console.log(`SMOKE_RESULT ${passed ? 'pass' : 'fail'}`);
  return passed;
}
