import type { Amount, BillingPeriod, RequestId, WholeNumber } from "./values.js";

/**
 * The case of an error, which says what the page does about it.
 *
 * - `NeedsUser`: the user must see it and decide;
 * - `RetryLater`: a later call can succeed, after `retryAfterMs` if it isn't `null`;
 * - `OutcomeUnknown`: the call may have taken effect. Find out before you make it again;
 * - `NotSent`: no payment was made and no message went out;
 * - `Permanent`: the answer is final;
 * - `Recovery`: the wallet as a whole stopped for a recovery.
 *
 * The others say all by their name, and `Storage` has a `code` too.
 */
export type WalletErrorKind =
  | "InvalidInput"
  | "NotJoined"
  | "EnrollmentUnavailable"
  | "EnrollmentConflict"
  | "ApprovalRefused"
  | "RandomUnavailable"
  | "Storage"
  | "Closed"
  | "Reentrant"
  | "PaymentMethodWithoutLookup"
  | "NeedsUser"
  | "RetryLater"
  | "OutcomeUnknown"
  | "NotSent"
  | "Permanent"
  | "Recovery";

/** The budget that a full quota of the Dispatch names. */
export type QuotaLimit =
  | "inbox"
  | "sender_share"
  | "storage"
  | "record_keys"
  | "claims"
  | "claim_share"
  | "attempts"
  | "open_attempts"
  | "kept_peers"
  | "reply_peers"
  | "deny"
  | "invite_codes"
  | "connect_requests";

/** What became of a settlement bucket's warning: it wasn't saved, or it may have been. */
export type SettlementWarningOutcome = "Failed" | "OutcomeUnknown";

/**
 * Why a call failed. Branch on `kind` and `code`. The promise of a call rejects with this plain object,
 * which isn't an `Error`.
 *
 * **Never log the whole object**: its `refusal` can name who is paid, for what and how much. Log only
 * `kind`, `code`, `context`, `field`, `serviceCode`, `retryAfterMs`, `quotaLimit`, `settlementBucket`,
 * `settlementWarning` and the `code` of `refusal`.
 */
export interface WalletError {
  /** The case. */
  readonly kind: WalletErrorKind;
  /**
   * What failed, as a stable snake_case name. `null` where the case says all there is. A later
   * version can have codes that this one doesn't.
   */
  readonly code: string | null;
  /** A fixed explanation for logs and support, with no content. */
  readonly context: string;
  /** For `InvalidInput`, the name of the argument or of its member. */
  readonly field: string | null;
  /** The Dispatch service's error code, when it answered with one: for logs and support. */
  readonly serviceCode: string | null;
  /** When to try again, in milliseconds, when the service said. */
  readonly retryAfterMs: WholeNumber | null;
  /** The budget a full quota names. */
  readonly quotaLimit: QuotaLimit | null;
  /** For `settlement_warning_unsaved`, the settlement bucket to warn of. */
  readonly settlementBucket: number | null;
  /** For `settlement_warning_unsaved`, what became of the warning. */
  readonly settlementWarning: SettlementWarningOutcome | null;
  /** The ID of a batch kept for this call, which the wallet sends again by itself. */
  readonly keptBatch: string | null;
  /** The payment refusal behind the failure. Keep all of it but its `code` out of logs. */
  readonly refusal: PaymentRefusal | null;
}

/**
 * What was refused. Only a refusal whose `ref` isn't `null` can be confirmed, whatever its `code` or
 * `evidence`, with three exceptions. They always have the `ref` `null`, and the user confirms them by
 * an option of the call:
 *
 * - `identity_unconfirmed` by `unconfirmedIdentity` of a preview and of a payment;
 * - `maybe_credited` by `maybeCreditedConfirmed` of a credit, and `settlement_bucket_full` by its
 *   `unmarkedCreditConfirmed`.
 *
 * Never confirm a refusal that the user didn't see.
 *
 * Log only its `code`. The `evidence` names people, requests and amounts, and the `ref` confirms it.
 */
export interface PaymentRefusal {
  /**
   * What to pass back once the user confirmed exactly this refusal. `null` for every refusal that
   * can't be confirmed, and for the three that an option confirms. It may also be `null` for one that
   * usually has it: the user then can't confirm this one.
   */
  readonly ref: string | null;
  /** What was refused, as a stable snake_case name. */
  readonly code: string;
  /** The code and what its case means, in fixed words. */
  readonly reason: string;
  /**
   * Whether an attempt was written and then failed, with nothing paid. The rest of this object is
   * then the refusal that failed it, which is also the one to confirm.
   */
  readonly attemptFailed: boolean;
  /**
   * What to show the user about it, `null` if there is nothing. It only describes: it may come for
   * any refusal, also one that can't be confirmed.
   */
  readonly evidence: RefusalEvidence | null;
}

/** What a refusal is about. Of one the user may confirm, it is what they must see to do so. */
export type RefusalEvidence =
  /** The payee may have cancelled the request while messages could be missed. */
  | {
      readonly kind: "HeldAfterRestore";
      /** The key of the held activity record. */
      readonly record: string;
    }
  /** The user blocks the payee. */
  | {
      readonly kind: "Blocked";
      /** The payee's Pubky ID. */
      readonly payee: string;
      /** The request paid, `null` for a payment without one. */
      readonly request: RequestId | null;
      /** The Billing Period paid, for a recurring request. */
      readonly period: BillingPeriod | null;
      /** The amount to be paid. */
      readonly amount: Amount;
    }
  /** An earlier attempt may have paid already. */
  | {
      readonly kind: "MayBePaid";
      /** What the user may pay over. */
      readonly doubt: PriorPaymentDoubt;
    }
  /** The payment method would transfer another amount than the one requested, or can't tell. */
  | {
      readonly kind: "Transfer";
      /** The payee's Pubky ID. */
      readonly payee: string;
      /** The App ID of the payee's app whose endpoint it is. */
      readonly appId: string;
      /** The Payment Endpoint Identifier. */
      readonly endpoint: string;
      /** The hash of the endpoint's payload. */
      readonly payloadHash: string;
      /** The amount requested, or chosen for a payment without a request. */
      readonly requested: Amount;
      /** What the method would transfer, if known. */
      readonly amount: Amount | null;
    }
  /** The amount was computed with a rate the payee gave. */
  | {
      readonly kind: "PricedByRate";
      /** The request paid. */
      readonly request: RequestId;
      /** The Billing Period paid, for a recurring request. */
      readonly period: BillingPeriod | null;
      /** The hash of the signed message that gives the rate. */
      readonly sourceHash: string;
      /** The App ID of the payee's app whose endpoint it is. */
      readonly appId: string;
      /** The Payment Endpoint Identifier. */
      readonly endpoint: string;
      /** The hash of the endpoint's payload. */
      readonly payloadHash: string;
      /** The amount requested, in its own asset. */
      readonly requested: Amount;
      /** The message ID of the period details that gave the rate, `null` if the request did. */
      readonly detailMessageId: string | null;
      /** The rate: how much of the asset paid one unit of the requested asset costs. */
      readonly rate: Amount;
      /** The amount to be paid. */
      readonly amount: Amount;
    }
  /** The wallet has two versions of a record it needs. */
  | {
      readonly kind: "Divergent";
      /** The records. */
      readonly records: readonly Divergence[];
    }
  /** The signer didn't give the app a scope that the call needs. */
  | {
      readonly kind: "ScopeMissing";
      /** The scope. */
      readonly scope: string;
    }
  /** The user's credits that fall in one bucket have filled it, so this one can't be marked. */
  | {
      readonly kind: "SettlementBucketFull";
      /** The bucket's number. */
      readonly bucket: number;
    }
  /** A list offers a payload twice, or one that a list held offers, where either is single-use. */
  | {
      readonly kind: "EndpointReused";
      /** The Payment Endpoint Identifier that needs a new payload. */
      readonly identifier: string;
    };

/** Why an earlier attempt may have paid an obligation already. */
export interface PriorPaymentDoubt {
  /** The obligation whose attempts are in doubt. */
  readonly obligation: string;
  /** The claim step that was checked, if there was one. */
  readonly step: WholeNumber | null;
  /** Restored attempts whose outcome still matters. */
  readonly restored: readonly string[];
  /** Attempts with an unknown outcome. */
  readonly unknown: readonly string[];
  /** Attempts whose claim or journal entry is incomplete. */
  readonly orphaned: readonly string[];
  /** Whether the next payment could be a duplicate. */
  readonly nextPossiblyDuplicate: boolean;
  /**
   * Attempts recorded as failed that the payment method still reports pending: their money may still
   * move.
   */
  readonly pendingAtMethod: readonly string[];
  /**
   * Attempts recorded as failed that another of the user's apps made. Only that app's payment method
   * can say whether their money moved.
   */
  readonly otherAppFailed: readonly string[];
  /** Whether the activity record or its history diverges. */
  readonly divergent: boolean;
  /** Whether the evidence is from after the time an app is no longer trusted from. */
  readonly afterDistrust: boolean;
  /** Whether the claim's pin needs the user's look first. */
  readonly earlyPin: boolean;
  /** The provider loss the attempts are from before, if any. */
  readonly beforeLoss: ProviderLossBoundary | null;
  /** Whether the history may have a gap. */
  readonly unverifiedHistory: boolean;
  /** Whether the record may have moved to the user's Homeserver with a payment in it. */
  readonly mayBeMoved: boolean;
  /** Whether the Dispatch may have deleted an earlier claim for its age. */
  readonly claimDeletedByAge: boolean;
}

/** The provider loss that decides a doubt. */
export interface ProviderLossBoundary {
  /** The generation the account recovered at. */
  readonly generation: WholeNumber;
  /** When the loss was declared, in Unix milliseconds of the service; 0 if not known yet. */
  readonly declaredAtMs: WholeNumber;
  /** Until when the old service could have authorized an attempt. */
  readonly uncertainUntilMs: WholeNumber;
}

/** The name of one of Paykit's collections. */
export type CollectionName =
  | "paykit.payer_activity"
  | "paykit.payee_activity"
  | "paykit.payment_lists"
  | "paykit.allowance_proposals"
  | "paykit.allowances"
  | "paykit.allowance_ledgers"
  | "paykit.block_floor"
  | "paykit.settlements"
  | "paykit.recovery_uploads"
  | "paykit.payer_history"
  | "paykit.payee_history";

/** A record the wallet has two versions of. */
export interface Divergence {
  /** The record's key. */
  readonly record: string;
  /** Its collection. */
  readonly collection: CollectionName;
  /** Whether nothing is paid, accepted or credited on it until the user confirms it. */
  readonly paused: boolean;
  /** Whether it still diverges. */
  readonly divergent: boolean;
  /** The version of the write shown, `null` for a record the wallet no longer holds. */
  readonly version: Version | null;
  /** Whether the other version may hold a credit this one lacks. */
  readonly mayHoldCredit: boolean;
  /** Whether it is confirmed, and messages for it are written at the next read. */
  readonly writesWaiting: boolean;
}

/** The version of a record's write. */
export interface Version {
  /** The generation of the write. */
  readonly generation: WholeNumber;
  /** Its position in that generation. */
  readonly version: WholeNumber;
}
