import type { Divergence, PaymentRefusal, WalletError } from "./errors.js";
import type { WalletEvent } from "./events.js";
import type { WholeNumber } from "./values.js";

/** The report of one read of the feed. */
export interface WalletReceiveReport {
  /** The generation of the feed. */
  readonly generation: WholeNumber;
  /** The position reached in it. */
  readonly sequence: WholeNumber;
  /**
   * Whether the read stopped at something that needs attention. Reading again does nothing until that
   * is dealt with.
   */
  readonly stopped: boolean;
  /** Whether there is more to read now. */
  readonly more: boolean;
  /** Where the service's cursor stands beside the wallet's, if the read showed it. */
  readonly heldCursor: CursorStatus | null;
  /** How many senders with a waiting message are still looked up. */
  readonly sendersAwaited: WholeNumber;
  /** What happened, in order. */
  readonly events: readonly WalletEvent[];
  /** The IDs of the messages received. */
  readonly applied: readonly string[];
  /** The messages a restore held. */
  readonly heldMessages: WalletHeldMessages;
  /** How many requests to send a message again were answered or made. */
  readonly resends: WholeNumber;
  /** Why the wallet can't ask contacts to send again what it lost, if it can't. */
  readonly resendRefused: PaymentRefusal | null;
  /** Whether the wallet's records aren't all listed yet. The next read goes on with them. */
  readonly recordsUnlisted: boolean;
  /** Whether the wallet waits for keys its signer stores when it is next online. */
  readonly scopeKeysAwaited: boolean;
  /** The data epochs of the keys that stored messages wait for. */
  readonly keyEpochsAwaited: readonly WholeNumber[];
  /** Whether the account is gone at this Dispatch. */
  readonly accountGone: boolean;
  /** The records this read paused until the user confirms them. */
  readonly divergent: readonly Divergence[];
  /** Why the app's record couldn't be brought up to date, in fixed words to show. */
  readonly appRecordOwed: string | null;
}

/** Where the service's cursor stands beside the wallet's. */
export type CursorStatus =
  /** At the wallet's or behind it. */
  | { readonly kind: "Clean" }
  /** Ahead: another copy of the app read entries this one doesn't have. */
  | {
      readonly kind: "Ahead";
      /** The position the service holds. */
      readonly held: WholeNumber;
      /** The wallet's. */
      readonly position: WholeNumber;
    }
  /** It can't be told. */
  | { readonly kind: "Unknown" }
  /** A status this version doesn't know. */
  | { readonly kind: "Other" };

/** How many messages a restore held, and what this read did with them. */
export interface WalletHeldMessages {
  /** How many it released. */
  readonly released: number;
  /** How many it withdrew. */
  readonly withdrawn: number;
  /** How many are still held, `null` if that couldn't be read. */
  readonly stillHeld: number | null;
}

/** What `followFeed` gives for one read of the feed: its report, or why it failed. */
export type FeedRead =
  /** A read that succeeded. */
  | { readonly report: WalletReceiveReport; readonly error: null }
  /** A read that failed. Acknowledge nothing until a later one succeeds. */
  | { readonly report: null; readonly error: WalletError };

/**
 * How `followFeed` ended: the signal stopped it, `onRead` didn't take a read, or another loop follows
 * the feed already and this one read nothing.
 */
export type FeedEnd = "Stopped" | "NotTaken" | "AlreadyFollowed";
