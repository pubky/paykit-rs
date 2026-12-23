// The payment method of the test checkout: the port of the Kotlin consumers'
// CheckoutMethod and ReceiptReader (paykit-ffi/tests/hosts/CheckoutConsumer.kt
// and WalletConsumer.kt), with the declaration and endpoints they give the
// wallet.
//
// TEST ONLY. No funds move: `pay` records the attempt in memory and reports
// it paid, with a fake proof that only `verify` here accepts. It pays only
// the test checkout's one request, and fails anything else.
import {
  EndpointSupport,
  MethodDeclaration,
  MethodError,
  MethodOutcome,
  MethodTransfer,
  SelectedEndpoints,
  UndecidedEndpoint,
  type Amount,
  type EndpointCandidate,
  type MethodHandoff,
  type MethodPayment,
  type MethodProof,
  type MethodTransferInterface,
  type PaymentMethod,
} from '@synonymdev/react-native-paykit';
import { compareBytes } from './walletStore';

/** What the test method declares to the wallet, once. */
export const testDeclaration = MethodDeclaration.create({
  idempotent: true,
  idempotencyRetentionMs: undefined,
  history: true,
  historyRetentionMs: undefined,
  historySurvivesRestore: true,
  longestCompletionMs: 3_600_000n,
  paymentTimeToleranceMs: 0n,
});

// The test checkout's one request (paykit-ffi/tests/hosts/checkout.rs).
const ENDPOINT = 'btc-lightning-bolt11';
const PAYLOAD = 'lnbc1checkout';
const REFERENCE = 'checkout-7';

export const testEndpoints = [
  EndpointSupport.create({
    identifier: ENDPOINT,
    fractionDigits: 8,
    statesPayer: false,
  }),
];

/** The bytes of ASCII `text`, such as an attempt ID or a JSON proof. */
export function ascii(text: string): ArrayBuffer {
  return Uint8Array.from(text, (char) => char.charCodeAt(0)).buffer;
}

export function sameBytes(a: ArrayBuffer, b: ArrayBuffer): boolean {
  return compareBytes(new Uint8Array(a), new Uint8Array(b)) === 0;
}

function isCheckoutAmount(amount: Amount): boolean {
  return amount.asset === 'btc' && amount.value === '7';
}

/** The method's proof of `attempt`: the evidence it hands the payee. */
function originalProof(attempt: string): ArrayBuffer {
  return ascii(`{"settlement":"${attempt}"}`);
}

export class CheckoutMethod implements PaymentMethod {
  /** How many times the wallet handed a payment off to `pay`. */
  calls = 0;
  /** The test services' clock, which dates a payment as real evidence would. */
  clock: (() => bigint) | undefined;
  private attempt: string | undefined;
  private paidAt: bigint | undefined;

  private outcome(attempt: string) {
    return new MethodOutcome.Paid({
      proofJson: originalProof(attempt),
      paidAtMs: undefined,
    });
  }

  /** Every usable candidate, last first; a BOLT 12 route is unavailable. */
  selectEndpoints(candidates: Array<EndpointCandidate>): SelectedEndpoints {
    const unavailable = candidates.filter(
      (candidate) => candidate.identifier === 'btc-lightning-bolt12'
    );
    return SelectedEndpoints.create({
      payable: candidates
        .filter((candidate) => !unavailable.includes(candidate))
        .map((candidate) => candidate.id)
        .reverse(),
      undecided: unavailable.map(({ id }) =>
        UndecidedEndpoint.create({
          id,
          error: new MethodError.Unknown({ reason: 'route unavailable' }),
        })
      ),
    });
  }

  /** The amount this endpoint transfers: an object Rust owns. */
  transfer(
    _endpoint: string,
    _payload: string,
    amount: Amount
  ): MethodTransferInterface {
    return new MethodTransfer(amount);
  }

  async pay(payment: MethodPayment): Promise<MethodOutcome> {
    this.calls += 1;
    if (
      !isCheckoutAmount(payment.amount) ||
      payment.endpoint !== ENDPOINT ||
      payment.payload !== PAYLOAD ||
      payment.paymentReference !== REFERENCE
    ) {
      throw new Error('not the test checkout payment');
    }
    if (this.attempt === undefined) {
      if (this.clock === undefined) {
        throw new Error('the checkout clock is not set');
      }
      this.attempt = payment.attemptId;
      this.paidAt = this.clock();
    } else if (this.attempt !== payment.attemptId) {
      throw new Error('a second attempt for the paid checkout');
    }
    return this.outcome(payment.attemptId);
  }

  async payment(attemptId: string): Promise<MethodOutcome | undefined> {
    return this.attempt === attemptId ? this.outcome(attemptId) : undefined;
  }

  async allowanceHistory(): Promise<Array<MethodHandoff> | undefined> {
    return undefined;
  }

  async verify(proof: MethodProof): Promise<bigint | undefined> {
    const valid =
      proof.attemptId === this.attempt &&
      sameBytes(proof.proofJson, originalProof(proof.attemptId)) &&
      isCheckoutAmount(proof.amount) &&
      proof.endpoint === ENDPOINT &&
      (proof.payload === undefined || proof.payload === PAYLOAD);
    return valid ? this.paidAt : undefined;
  }

  // Never asked: the checkout's endpoint can't state who paid.
  async paidBy(): Promise<boolean> {
    return false;
  }

  settlementId(
    _endpoint: string,
    proofJson: ArrayBuffer
  ): ArrayBuffer | undefined {
    const attempt = this.attempt;
    return attempt !== undefined && sameBytes(proofJson, originalProof(attempt))
      ? ascii(attempt)
      : undefined;
  }
}
