import type { RequestId, WholeNumber } from "./values.js";

/** What a notice tells. `Other` is one this version doesn't know. */
export type WalletNoticeKind =
  | "PaidAfterFailed"
  | "HeldWithoutPay"
  | "MessageGivenUp"
  | "AllowancePlacementExpired"
  | "AllowanceAcceptanceBeforeLoss"
  | "AllowanceWithdrawalConfirmed"
  | "PossiblyDelivered"
  | "ListDeliveryUnknown"
  | "BlockedMessagesLost"
  | "SettlementBucketFull"
  | "CreditNeedsUser"
  | "SettlementMarksChanged"
  | "SettlementCreditedTwice"
  | "SettlementCreditedElsewhere"
  | "DuplicatePaymentProof"
  | "DroppedMessagesLost"
  | "FloorRaiseWaiting"
  | "StopNotRecorded"
  | "PublicEndpointChangeNotPublished"
  | "RequestsNotRecorded"
  | "Other";

/** The limit a request reached: that of its sender, or that of all. */
export type WalletRequestCount = "Sender" | "AllSenders" | "Other";

/**
 * What the wallet tells the user until each is acknowledged by itself. Which members are set depends
 * on its `kind`: the host guide lists them under "Notices and errors". It can name people and payments:
 * keep it out of logs.
 */
export interface WalletNotice {
  /** The ID to acknowledge it by. */
  readonly id: string;
  /** What it tells. */
  readonly kind: WalletNoticeKind;
  /** The settlement or the bucket it is about. */
  readonly settlement: NoticeSubject | null;
  /** The payment attempt it is about. */
  readonly attemptId: string | null;
  /** The ID of the message it is about. */
  readonly messageId: string | null;
  /** The Pubky ID of the other side. */
  readonly counterparty: string | null;
  /** What one settlement was credited to, when that is more than one. */
  readonly settlementMarks: readonly SettlementMark[];
  /** The hash of the request it is about. */
  readonly requestHash: string | null;
  /** The hash of a sent message that may have been delivered. */
  readonly messageHash: string | null;
  /** When it was raised, in Unix milliseconds of the service; 0 before any time was known. */
  readonly raisedAtMs: WholeNumber;
  /** The time from which messages are lost. */
  readonly lostFromMs: WholeNumber | null;
  /** The time until which messages are lost. */
  readonly lostUntilMs: WholeNumber | null;
  /** The public endpoints to withdraw again. */
  readonly endpointsWithdrawn: readonly string[];
  /** The public endpoints to offer again, if the user wants to. */
  readonly endpointsOffered: readonly string[];
  /** The public endpoints to give their new payload again, if the user wants to. */
  readonly endpointsChanged: readonly string[];
  /** What to stop again. */
  readonly stop: StopSubject | null;
  /** The limit a request reached. */
  readonly requestCount: WalletRequestCount | null;
  /** The Pubky IDs of the senders with the most requests, most first. */
  readonly mostCounted: readonly string[];
}

/** The settlement, the bucket of settlements or the proof a notice is about. */
export type NoticeSubject =
  /** A bucket. */
  | {
      readonly kind: "Bucket";
      /** Its number. */
      readonly number: number;
    }
  /** A write that changed a bucket. */
  | {
      readonly kind: "Changed";
      /** The bucket's number. */
      readonly bucket: number;
      /** The App ID of the app that wrote it. */
      readonly writer: string;
      /** The generation of the write. */
      readonly generation: WholeNumber;
      /** Its position in that generation. */
      readonly sequence: WholeNumber;
      /** The hash of what was written. */
      readonly itemHash: string;
    }
  /** A settlement credited more than once. */
  | {
      readonly kind: "Conflicting";
      /** The bucket's number. */
      readonly bucket: number;
      /** The settlement. */
      readonly settlement: string;
    }
  /** A settlement. */
  | {
      readonly kind: "Tag";
      /** Its tag. */
      readonly tag: string;
    }
  /** The proof of a payment for a request. */
  | {
      readonly kind: "RequestedProof";
      /** The key of the activity record. */
      readonly record: string;
      /** The proof's hash. */
      readonly proof: string;
    }
  /** A proof whose settlement is credited to something else already. */
  | {
      readonly kind: "CreditedElsewhere";
      /** The key of the activity record that isn't credited. */
      readonly record: string;
      /** The proof's hash. */
      readonly proof: string;
    }
  /** A second payment for one request. */
  | {
      readonly kind: "DuplicateProof";
      /** The key of the activity record. */
      readonly record: string;
    }
  /** A subject this version doesn't know. */
  | { readonly kind: "Other" };

/** One credit of a settlement. */
export interface SettlementMark {
  /** The settlement. */
  readonly settlement: string;
  /**
   * What it was credited to: 1 for a one-time request, 2 for a Billing Period, 3 for a payment
   * without a request.
   */
  readonly occurrenceKind: number;
  /** The tag of that request, period or payment. */
  readonly occurrence: string;
}

/** What the user may have to stop again. */
export type StopSubject =
  /** A request made to the user. */
  | {
      readonly kind: "Request";
      /** The request. */
      readonly id: RequestId;
    }
  /** A request the user sent. */
  | {
      readonly kind: "SentRequest";
      /** The key of its activity record. */
      readonly record: string;
    }
  /** An Allowance. */
  | {
      readonly kind: "Allowance";
      /** The key of its record. */
      readonly record: string;
    }
  /** A subject this version doesn't know. */
  | { readonly kind: "Other" };
