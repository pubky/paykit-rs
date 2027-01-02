import type { PaymentOutcome, ShownDestination } from "./payments.js";
import type { RequestDestination } from "./payee.js";
import type { RequestConversion } from "./requests.js";
import type { Amount } from "./values.js";

/*
 * What a page passes to the calls, beside the texts and what the wallet gave it.
 *
 * - The wallet refuses an object with a member it doesn't know, so that no misspelled one is ignored.
 * - A member that may be left out may be `null` too, except the two times of a `RequestDraft`.
 * - A whole number is always a number here, never text: the wallet refuses one above 2^53 - 1.
 */

/**
 * The Paykit scopes to ask the signer for, at least one. Each one comes with the scopes it requires.
 * Ask for the same ones in `beginEnrollment` and in `prepareEnrollment`.
 */
export interface WalletScopes {
  /** Pay requests and make payments without a request. */
  readonly pay?: boolean | null;
  /** Ask for payments as payee, for every label. */
  readonly request?: boolean | null;
  /** Ask for payments as payee under these labels only, at most 8. Never together with `request`. */
  readonly requestLabels?: readonly string[] | null;
  /** Manage Allowances. */
  readonly allowance?: boolean | null;
  /** Execute payments under Allowances. */
  readonly allowanceExecute?: boolean | null;
  /** Read the contacts. */
  readonly contacts?: boolean | null;
  /** Change the contacts and the blocks. */
  readonly manageContacts?: boolean | null;
  /** Read and publish recovery reports. */
  readonly recovery?: boolean | null;
  /** The extension prefixes whose message kinds the app may use, at most 8. */
  readonly extensions?: readonly string[] | null;
}

/** The user's sign-in that an app request is bound to. */
export interface AuthRequest {
  /** The sign-in's client ID. */
  readonly clientId: string;
  /** The sign-in's client key, the base64url of 32 bytes. */
  readonly clientKey: string;
  /** The capabilities the sign-in asks for. They hold those that `beginEnrollment` gave. */
  readonly capabilities: string;
  /** The sign-in's secret, the base64url of 32 bytes. Keep it out of logs. */
  readonly secret: string;
}

/** The choices of a preview. Pass `{}` at first. */
export interface PreviewOptions {
  /** `true` if the user chose to pay one of the payee's public endpoints. Never choose it for them. */
  readonly publicEndpoints?: boolean | null;
  /**
   * `true` if the user saw that the payee's Dispatch couldn't confirm the payee's apps
   * (`identity_unconfirmed`), and goes on anyway.
   */
  readonly unconfirmedIdentity?: boolean | null;
  /**
   * The `ref` of each refusal that the preview rejected with and the user confirmed. Only
   * `held_after_restore` and `may_be_paid` can be confirmed here.
   */
  readonly confirmed?: readonly string[] | null;
}

/** What the user approved of a payment. */
export interface PaymentOptions {
  /**
   * The destination the user approved, exactly as `requestDestinationPreview` gave it. Only it is
   * paid, and only its `amount`. Its `confirmations` confirm nothing here.
   */
  readonly destination: ShownDestination;
  /** `true` if the user saw `identity_unconfirmed` and goes on anyway, as in the preview. */
  readonly unconfirmedIdentity?: boolean | null;
  /**
   * The `ref` of each refusal the user confirmed: those of the destination's `confirmations`, and
   * those the preview was made with. Each lifts that one refusal. Never pass one that the user didn't
   * see.
   */
  readonly confirmed?: readonly string[] | null;
}

/**
 * An outcome that the wallet can acknowledge: every one but `Other`, which doesn't say what to
 * acknowledge.
 */
export type KnownPaymentOutcome = Exclude<PaymentOutcome, { readonly kind: "Other" }>;

/** The rates of a one-time request. */
export type FixedConversion = Extract<RequestConversion, { readonly kind: "Fixed" }>;

/** A one-time request to send. Keep it out of logs. */
export interface RequestDraft {
  /** What the payer is asked for. */
  readonly amount: Amount;
  /**
   * Where it is paid. For Bitcoin, a payload is the bare address, BOLT11 invoice or LNURL, never a
   * payment URI. Nothing checks it here, so a wrong one shows only at the payer.
   */
  readonly destination: RequestDestination;
  /** Your own text for the order, which no other order has. The request is found again by it. */
  readonly paymentReference: string;
  /**
   * Until when the payer may start to pay, in Unix milliseconds. Left out for no limit, and never
   * `null`: a time that couldn't be computed, such as `NaN`, is refused and never taken for no limit.
   */
  readonly proposalExpiresAtMs?: number;
  /**
   * The payment deadline in Unix milliseconds. A payment dated later isn't credited. Left out for no
   * deadline, and never `null`, as `proposalExpiresAtMs`.
   */
  readonly paymentDeadlineMs?: number;
  /** The only Payment Endpoint Identifiers to pay by. */
  readonly acceptedEndpointIdentifiers?: readonly string[] | null;
  /** How much of each other asset one unit of the amount's asset costs. */
  readonly conversion?: FixedConversion | null;
  /**
   * The text of a JSON object that the payer gets with the request. One with a number that can't be
   * signed with the same digits, such as an integer above 2^64, is refused: write it as a string.
   */
  readonly metadataJson?: string | null;
  /** An invite code of the payer. */
  readonly inviteCode?: string | null;
}

/** An endpoint of a Private Payment List. */
export interface PrivateListEndpoint {
  /** The Payment Endpoint Identifier. A list has each once. */
  readonly identifier: string;
  /**
   * The Payment Endpoint Payload. For Bitcoin, the bare address, BOLT11 invoice or LNURL, never a
   * payment URI. Nothing checks it here. Keep it out of logs.
   */
  readonly payload: string;
  /**
   * `true` for a payload made for one payment of this contact, such as an address or an invoice, and
   * `false` for one that can be paid again. Never give a payload of single use out twice, also not to
   * another contact.
   */
  readonly singleUse: boolean;
}

/** The choices of a credit. Pass `{}` at first. */
export interface ReceiptOptions {
  /** `true` keeps the receipt without sending it to the payer. */
  readonly storeOnly?: boolean | null;
  /** The text of a JSON object that the payer gets with the receipt, as that of a request. */
  readonly metadataJson?: string | null;
  /**
   * The user's reference for a payment without a request. A receipt of a request has the request's,
   * and refuses one here.
   */
  readonly paymentReference?: string | null;
  /**
   * `true` once the user confirmed, for this `record`, a credit refused as `settlement_bucket_full`:
   * the same payment could be credited again later.
   */
  readonly unmarkedCreditConfirmed?: boolean | null;
  /**
   * `true` once the user confirmed, for this `record`, a credit refused as `maybe_credited`: the
   * payment may be credited already.
   */
  readonly maybeCreditedConfirmed?: boolean | null;
}
