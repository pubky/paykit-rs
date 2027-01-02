/**
 * A time in Unix milliseconds, a count or another whole number. Up to `Number.MAX_SAFE_INTEGER` it is
 * a number. Above that a number could stand for another one, so it is the decimal text, such as
 * `"9007199254740993"`, which `BigInt` reads.
 */
export type WholeNumber = number | string;

/** An amount of an asset. */
export interface Amount {
  /** The asset, such as `btc`. */
  readonly asset: string;
  /** The amount in whole units of the asset, as decimal text such as `0.001`. Never round it. */
  readonly value: string;
}

/** A Payment Request, by its payee and its request hash. Pass it back as it is to name the request. */
export interface RequestId {
  /** The payee's Pubky ID. */
  readonly payee: string;
  /** The request hash. */
  readonly requestHash: string;
}

/** A Billing Period, by its two times in Unix milliseconds. */
export interface BillingPeriod {
  /** When it starts. */
  readonly startsAt: WholeNumber;
  /** When it ends. */
  readonly endsAt: WholeNumber;
}

/** What one read of the user's activity records found. */
export interface ActivityList<Entry> {
  /** The entries. */
  readonly entries: readonly Entry[];
  /** How many records the wallet can't open, whatever they hold. */
  readonly leftOut: WholeNumber;
  /**
   * How many payments have their records at the user's Homeserver and not here, whatever was asked
   * for. This package can't load them.
   */
  readonly notLoaded: WholeNumber;
  /**
   * Whether the wallet has listed all the records. While `false`, entries may be missing or old:
   * nothing here says then that something isn't paid or doesn't exist. Reading the feed ends it.
   */
  readonly complete: boolean;
}

/** Where a sent message stands. Times are in Unix milliseconds. */
export type MessageDelivery =
  /** The signed batch that queues it waits for the Dispatch. */
  | {
      readonly kind: "Kept";
      /** The batch's ID. */
      readonly batchId: string;
    }
  /** It is queued, and is tried again. */
  | {
      readonly kind: "Queued";
      /** How often it was tried. */
      readonly tries: WholeNumber;
      /** The code of the last failure, `unknown` for one this version doesn't know. */
      readonly lastError: string | null;
    }
  /** It waits for the recipient to let the user write to them. */
  | {
      readonly kind: "WaitingForAdmission";
      /** When the recipient's Dispatch first refused it. */
      readonly sinceMs: WholeNumber;
      /** How often it was tried. */
      readonly tries: WholeNumber;
    }
  /** It waits for this app's certificate to be renewed. */
  | {
      readonly kind: "CertificateNotCurrent";
      /** When a Dispatch first refused the certificate. */
      readonly sinceMs: WholeNumber;
      /** How often it was tried. */
      readonly tries: WholeNumber;
    }
  /** The recipient's inbox accepted it. */
  | {
      readonly kind: "Accepted";
      /** When. */
      readonly acceptedAtMs: WholeNumber;
    }
  /**
   * It was refused, given up or never queued. An accepted message can come as this when the answer
   * was lost, so look at the request or the record before sending another.
   */
  | {
      readonly kind: "Failed";
      /** The code of the failure, `unknown` for one this version doesn't know. */
      readonly reason: string;
      /** When. */
      readonly failedAtMs: WholeNumber;
    }
  /** A state this version doesn't know. */
  | { readonly kind: "Other" };
