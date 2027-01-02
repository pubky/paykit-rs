import type { RequestConversion, StoppedBy } from "./requests.js";
import type { ActivityList, Amount, MessageDelivery, RequestId, WholeNumber } from "./values.js";

/** A Payment Request that was sent. Never send a second one for it, whatever its `delivery`. */
export interface SentRequest {
  /** The ID of its message. */
  readonly messageId: string;
  /** Where the message stands: `Queued`, or `Kept` while the Dispatch hasn't answered. */
  readonly delivery: MessageDelivery;
  /** The request. Keep its `requestHash`: the entries of `payeeActivity` have it too. */
  readonly request: RequestId | null;
}

/**
 * The one-time requests the user sent and the payments they received without a request.
 *
 * A request or a payment that isn't among the `entries` may exist all the same:
 *
 * - while `complete` is `false`, decide nothing by the list. Read the feed, and list again;
 * - while `leftOut` isn't 0, don't conclude that a request was never sent, or that nothing was
 *   received. The wallet has a record it can't open, which may be that one;
 * - while `recurringLeftOut` isn't 0, don't show the entries as all the user received;
 * - while `notLoaded` isn't 0, don't show them as the user's whole history. No open request is among
 *   those.
 */
export interface PayeeActivityList extends ActivityList<PayeeRequest> {
  /**
   * How many recurring requests are left out, which only another app of the user can have sent. This
   * package can't show them, nor the payments received for their Billing Periods. That app shows both.
   */
  readonly recurringLeftOut: WholeNumber;
}

/**
 * Where a request stands for its payee. Only `Receipted` says that the user has credited the payment.
 * `ProofReceived` is only the payer's word that they paid. `Other` is a status this version doesn't
 * know.
 */
export type PayeeStatus =
  | "Requested"
  | "Accepted"
  | "Rejected"
  | "Cancelled"
  | "ProofReceived"
  | "Receipted"
  | "Other";

/**
 * A one-time request the user sent, or a payment they received without a request. Of such a payment
 * the members that say what was requested are `null`. What the payer wrote is their text: show it as
 * text, never as markup, and keep it out of logs.
 */
export interface PayeeRequest {
  /** The key of its activity record, which names it in the payee's calls. */
  readonly record: string;
  /** The payer's Pubky ID. */
  readonly payer: string;
  /** The request hash, `null` for a payment without a request. */
  readonly requestHash: string | null;
  /** The request's Payment Reference. */
  readonly paymentReference: string | null;
  /** Where the request is paid. */
  readonly destination: RequestDestination | null;
  /** The amount requested. For a payment without a request, what the payer says they paid. */
  readonly amount: Amount | null;
  /** The label of the selling scope. */
  readonly label: string | null;
  /** The attempt that the payer's proof reports. */
  readonly attemptId: string | null;
  /** Where it stands. */
  readonly status: PayeeStatus;
  /** Why the payer rejected or cancelled the request, in the payer's words. It proves no payment. */
  readonly stopReason: string | null;
  /** Who rejected or cancelled the request. */
  readonly stoppedBy: StoppedBy | null;
  /** Whether the wallet has seen two versions of its record. */
  readonly divergent: boolean;
  /** When the app that sent the request made it, by that app's clock. */
  readonly createdAtMs: WholeNumber | null;
  /** When the payer's app accepted the request, by that app's clock. */
  readonly acceptanceCreatedAtMs: WholeNumber | null;
  /**
   * Until when the payer may start to pay, in Unix milliseconds. A payment can still be credited after
   * it.
   */
  readonly proposalExpiresAtMs: WholeNumber | null;
  /** The payment deadline in Unix milliseconds. A payment dated later isn't credited. */
  readonly paymentDeadlineMs: WholeNumber | null;
  /** The only Payment Endpoint Identifiers the payer may use, `null` for no limit. */
  readonly acceptedEndpointIdentifiers: readonly string[] | null;
  /** How the request prices endpoints in other assets. */
  readonly conversion: RequestConversion | null;
  /** The request's metadata, as the text of a JSON object. Anything may be in it. */
  readonly metadataJson: string | null;
}

/** Where a request is paid. A draft takes it back as it is. */
export type RequestDestination =
  /** To endpoints that the request names. */
  | {
      readonly kind: "Endpoints";
      /** The endpoints. */
      readonly endpoints: readonly RequestEndpoint[];
    }
  /** To the endpoints of one app of the payee. */
  | {
      readonly kind: "RequiredApp";
      /** Its App ID. */
      readonly appId: string;
    }
  /** To the endpoints of any app of the payee. */
  | { readonly kind: "Any" };

/** A Payment Endpoint of a request. */
export interface RequestEndpoint {
  /** The Payment Endpoint Identifier. */
  readonly identifier: string;
  /** The Payment Endpoint Payload. Keep it out of logs. */
  readonly payload: string;
}

/** A receipt the user issued, as the wallet keeps it. */
export interface RetainedReceipt {
  /** The key of the activity record it was credited in. */
  readonly record: string;
  /** The receipt. */
  readonly receipt: SignedReceipt;
}

/** A Payment Receipt with all it takes to check its signature. */
export interface SignedReceipt {
  /** Its message ID. */
  readonly messageId: string;
  /** The Pubky ID of the payee, who certified the app that signed it. */
  readonly sender: string;
  /** The body of that app's certificate. */
  readonly certificateBody: string;
  /** The signature of the certificate. */
  readonly certificateSignature: string;
  /**
   * The signed message, with the receipt in it. What the payer and the payee wrote is in there, so
   * keep it out of logs.
   */
  readonly plaintext: string;
  /**
   * When an inbox of the user accepted it, in Unix milliseconds of the service; `null` when the record
   * doesn't say.
   */
  readonly acceptedAtMs: WholeNumber | null;
}
