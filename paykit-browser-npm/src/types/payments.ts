import type { PaymentRefusal, WalletError } from "./errors.js";
import type { Amount, BillingPeriod, WholeNumber } from "./values.js";

/**
 * A destination a payment can be made to now. To pay it, pass it back as it is, in the `destination`
 * of `payRequest`.
 */
export interface ShownDestination {
  /** The App ID of the payee's app whose endpoint it is. */
  readonly appId: string;
  /** The Payment Endpoint Identifier. */
  readonly identifier: string;
  /**
   * The Payment Endpoint Payload, such as an address. Only the payment method can read it. Keep it out
   * of logs.
   */
  readonly payload: string;
  /** The hash of the payload, which the payment is held to. */
  readonly payloadHash: string;
  /** What the payment moves, without the method's fee. */
  readonly amount: Amount;
  /**
   * Whether the preview was made with the option `publicEndpoints`. The payment is made the same way.
   */
  readonly publicEndpoints: boolean;
  /**
   * What the user must confirm before this destination is paid. Show each, then pass the `ref` of each
   * that the user confirmed in `confirmed`: passing them back in here confirms none. One whose `ref`
   * is `null` can't be confirmed, so this destination can't be paid now.
   */
  readonly confirmations: readonly PaymentRefusal[];
}

/** An outcome that says no more than its attempt. */
interface OutcomeOf<Kind extends string, Paid extends "Yes" | "Maybe" | "No"> {
  /** What to show. */
  readonly kind: Kind;
  /** The attempt. */
  readonly attemptId: string;
  /** Whether the payment was made. */
  readonly paid: Paid;
}

/**
 * What a payment came to. **Offer to pay again only when `paid` is `"No"`.** Take a `kind` you don't
 * know like `Other`.
 *
 * Pass it back as it is to `acknowledgePaymentOutcome` once you stored it.
 */
export type PaymentOutcome =
  | PaidOutcome
  /**
   * Paid, but the wallet stopped before it recorded that. Show it as paid. The wallet records it
   * later.
   */
  | OutcomeOf<"PaidUnreported", "Yes">
  /** Paid, but the Dispatch didn't take the record of it. The wallet records it later. */
  | OutcomeOf<"PaidOutcomeUnwritten", "Yes">
  /** Paid, but not recorded while the payment's activity record can't be read. */
  | OutcomeOf<"RecordHeld", "Yes">
  | RecordDivergentOutcome
  /** Not known yet: the payment method hasn't said. It may still be paid. */
  | OutcomeOf<"Pending", "Maybe">
  /** The payment method can't tell. It may be paid: only a receipt or the user can say. */
  | OutcomeOf<"Uncertain", "Maybe">
  /**
   * Over, settled by the user or by another of the user's apps. It may be paid: the request's status
   * and receipts say more.
   */
  | OutcomeOf<"Resolved", "Maybe">
  /** An outcome this version doesn't know. It may be paid. It can't be passed back. */
  | OutcomeOf<"Other", "Maybe">
  | FailedOutcome;

/** Paid and recorded, and the payee is told. */
export interface PaidOutcome extends OutcomeOf<"Paid", "Yes"> {
  /** The message ID of the payment's proof, if its delivery is recorded. */
  readonly proofMessageId: string | null;
}

/** Paid, but not recorded while the payment's activity record diverges. */
export interface RecordDivergentOutcome extends OutcomeOf<"RecordDivergent", "Yes"> {
  /** The key of the record. */
  readonly record: string;
}

/** Not paid, for good. Another payment is a new attempt. */
export interface FailedOutcome extends OutcomeOf<"Failed", "No"> {
  /** Why, without content. */
  readonly reason: string;
}

/** What the promise of a payment resolves with. */
export interface PaymentResult {
  /** What the payment came to. It isn't always paid. */
  readonly outcome: PaymentOutcome;
  /** The payee's apps whose public endpoints couldn't be used. */
  readonly publicFailures: readonly PublicEndpointFailure[];
}

/**
 * What the promise of a payment rejects with. **With the code `worker_ended`, the payment may have been
 * made.** With any other, the call gave the payment method nothing, or nothing new: a payment that may
 * have been made is then always an outcome. But an earlier attempt may have paid, which a `code` such as
 * `may_be_paid` or `already_paid` says.
 *
 * Log of it only what the docs of `WalletError` allow, and never `publicFailures`: they name the payee's
 * apps.
 */
export interface PaymentError extends WalletError {
  /** The payee's apps whose public endpoints couldn't be used. */
  readonly publicFailures: readonly PublicEndpointFailure[];
}

/**
 * Why the public endpoints of an app couldn't be used: `Homeserver` if the payee's Homeserver didn't
 * give the app's record, `Refused` or `Expired` for the record itself, `OverBound` for too many
 * endpoints, or `Other`.
 */
export type PublicFailureKind = "Homeserver" | "Refused" | "Expired" | "OverBound" | "Other";

/** An app of the payee whose public endpoints a call couldn't use. */
export interface PublicEndpointFailure {
  /** The app's ID. */
  readonly appId: string;
  /** Why. */
  readonly kind: PublicFailureKind;
}

/**
 * Where a payment stands. From `Paying` on it may be paid, and a `restored` one also before that.
 * `Other` is a stage this version doesn't know.
 */
export type PaymentStage =
  | "Recorded"
  | "Attempted"
  | "Paying"
  | "RailPaid"
  | "RailFailed"
  | "AcceptanceOwed"
  | "Finished"
  | "Abandoned"
  | "Other";

/** A payment in the wallet's journal. Keep it out of logs. */
export interface PaymentEntry {
  /** The attempt, which is also the payment method's idempotency key. */
  readonly attemptId: string;
  /** The obligation paid. */
  readonly obligation: string;
  /** The payee's Pubky ID. */
  readonly payee: string;
  /** The request paid, `null` for a payment without one. */
  readonly requestHash: string | null;
  /** The Billing Period paid, for a recurring request. */
  readonly period: BillingPeriod | null;
  /** The key of the Allowance it was made under. Show such a payment as automatic. */
  readonly allowance: string | null;
  /** The amount. */
  readonly amount: Amount;
  /** The Payment Endpoint Identifier it goes to. */
  readonly endpoint: string;
  /** Where it stands. */
  readonly stage: PaymentStage;
  /** Whether it waits for another step of its payment method, with nothing handed off. */
  readonly commitPending: boolean;
  /** Whether it came back from a backup. */
  readonly restored: boolean;
  /**
   * `true` means that the payment method reported it paid. `false` only means that the journal has no
   * proof of the method yet, and never that it isn't paid: while the `stage` is `Paying` it says
   * nothing, and a payment that ended without a proof may have been paid too.
   */
  readonly paidByMethod: boolean;
  /**
   * The method's proof of it, as the text of a JSON object, which only the method can read. Keep it
   * out of logs.
   */
  readonly proofJson: string | null;
  /** Whether it is paid, but not recorded while its activity record can't be read. */
  readonly recordHeld: boolean;
  /** What it moves, without the method's fee, if known. */
  readonly paid: Amount | null;
  /** The rate it was priced at: how much of the asset paid one unit of the requested asset costs. */
  readonly rate: Amount | null;
  /** The payee's receipt. */
  readonly receipt: Receipt | null;
}

/** A payee's receipt for a payment of the user. Keep it out of logs. */
export interface Receipt {
  /** The key of the record that holds it. */
  readonly record: string;
  /** The payee's Pubky ID. */
  readonly payee: string;
  /** The request paid, `null` for a payment without one. */
  readonly requestHash: string | null;
  /** The Billing Period paid, for a recurring request. */
  readonly period: BillingPeriod | null;
  /** The attempt it confirms. */
  readonly attemptId: string;
  /** The receipt's message ID. */
  readonly messageId: string;
  /**
   * When the user's inbox accepted it, in Unix milliseconds of the service; `null` when the record
   * doesn't say.
   */
  readonly acceptedAtMs: WholeNumber | null;
  /**
   * The request's Payment Reference or, for a payment without a request, the one the payee gave.
   */
  readonly paymentReference: string | null;
  /** The payee's metadata, as the text of a JSON object. Anything may be in it. */
  readonly metadataJson: string | null;
}
