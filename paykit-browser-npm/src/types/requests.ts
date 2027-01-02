import type { PaymentRefusal } from "./errors.js";
import type { Receipt } from "./payments.js";
import type { Amount, RequestId, WholeNumber } from "./values.js";

/**
 * What the user sees of a request. Only `Paid` says that it is paid. `MayBePaid` and `BeingPaidHere`
 * never mean that it isn't. `Other` is a status this version doesn't know.
 */
export type OneTimeRequestStatus =
  | "Open"
  | "BeingPaidHere"
  | "BeingHandledByOtherWallet"
  | "MayBePaid"
  | "Paid"
  | "Rejected"
  | "Cancelled"
  | "Expired"
  | "Held"
  | "Unrecorded"
  | "Blocked"
  | "Divergent"
  | "Other";

/** Who rejected or cancelled a request. */
export type StoppedBy = "Payer" | "Payee";

/**
 * A one-time Payment Request the user received. Its texts are the payee's: show them as such, and keep
 * the request out of logs.
 */
export interface OneTimeRequest {
  /** The request. */
  readonly id: RequestId;
  /** The key of its activity record. */
  readonly record: string;
  /** The amount requested. */
  readonly amount: Amount;
  /** The Payment Reference. */
  readonly paymentReference: string;
  /** The label of the selling scope it was sent under. */
  readonly label: string | null;
  /** Until when it can be paid, in Unix milliseconds: no attempt starts later. */
  readonly proposalExpiresAtMs: WholeNumber | null;
  /** When the payee's app made it, by that app's clock. */
  readonly createdAtMs: WholeNumber;
  /**
   * The payment deadline in Unix milliseconds: no attempt starts later, and the payee credits no
   * payment dated later.
   */
  readonly paymentDeadlineMs: WholeNumber | null;
  /** The only Payment Endpoint Identifiers it may be paid by, `null` for no limit. */
  readonly acceptedEndpointIdentifiers: readonly string[] | null;
  /** How it prices endpoints in other assets. */
  readonly conversion: RequestConversion | null;
  /** The payee's metadata, as the text of a JSON object. Anything may be in it. */
  readonly metadataJson: string | null;
  /** What the user sees. */
  readonly status: OneTimeRequestStatus;
  /** Why the payee cancelled it, in the payee's words. It proves no payment. */
  readonly stopReason: string | null;
  /** Who rejected or cancelled it. */
  readonly stoppedBy: StoppedBy | null;
  /**
   * Set while the payee may have cancelled it unseen. Show the user that. Once they want it paid
   * anyway, where the `ref` in here goes depends on the payment:
   *
   * - a new one takes it in `confirmed`, of `requestDestinationPreview` and of `payRequest`;
   * - one that was started before, as the `status` `BeingPaidHere` says, goes on only after
   *   `confirmPossiblyCancelled` with it, and then `resumePayments`.
   */
  readonly held: PaymentRefusal | null;
  /** Whether it is paid only by hand. */
  readonly manualOnly: boolean;
  /** Whether its record diverges, whatever the status. */
  readonly divergent: boolean;
  /** The payee's receipt. */
  readonly receipt: Receipt | null;
  /** The key of the Allowance it was paid under, `null` for a payment by hand. */
  readonly allowance: string | null;
  /**
   * The payment method's proof of the payment, as the text of a JSON object, which only the method
   * can read. Keep it out of logs.
   */
  readonly proofJson: string | null;
}

/** How a request prices endpoints in other assets. */
export type RequestConversion =
  /** At fixed rates. */
  | {
      readonly kind: "Fixed";
      /**
       * How much of each asset one unit of the requested asset costs. An asset may name a rail too.
       */
      readonly rates: readonly Amount[];
    }
  /** At rates that come with each Billing Period. */
  | { readonly kind: "PerPeriod" };
