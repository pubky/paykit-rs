import type { WalletError } from "./errors.js";
import type { WholeNumber } from "./values.js";

/** Whether the user keeps a contact. `Unknown` until the lists are read again. */
export type KeptPeer = "Kept" | "Blocked" | "NotKept" | "Unknown";

/** What a call for several contacts came to for one of them. */
export interface PeerAnswer {
  /** The contact, as the call named it. */
  readonly peer: string;
  /** `null` once it is done for this contact, else why it isn't known to be. */
  readonly error: WalletError | null;
}

/** The lists of the user's Dispatch. */
export interface AllowList {
  /** Who may write to the user. */
  readonly peers: readonly AllowedPeer[];
  /** The Pubky IDs the user blocks. */
  readonly deny: readonly string[];
  /** Senders that often went over their rate limits. */
  readonly flagged: readonly FlaggedSender[];
  /** The invite codes that can still be used. */
  readonly inviteCodes: readonly InviteCodeStatus[];
}

/** Someone who may write to the user. */
export interface AllowedPeer {
  /** The Pubky ID. */
  readonly pubky: string;
  /** Whether the user keeps them as a contact. */
  readonly kept: boolean;
  /** The grant to reply to the user, if there is one. */
  readonly reply: ReplyGrant | null;
}

/** A grant to reply. */
export interface ReplyGrant {
  /** What gave it. */
  readonly origin: ReplyOrigin;
  /** When it was given, in Unix milliseconds. */
  readonly atMs: WholeNumber;
  /** When a message last used it, if one did. */
  readonly lastUsedMs: WholeNumber | null;
}

/** What gave a grant to reply. */
export type ReplyOrigin =
  /** An app of the user. */
  | {
      readonly kind: "App";
      /** Its App ID. */
      readonly appId: string;
    }
  /** An invite code the sender used. */
  | {
      readonly kind: "Invite";
      /** The code's hash. */
      readonly codeHash: string;
    };

/** A sender that often went over its rate limits. */
export interface FlaggedSender {
  /** The Pubky ID. */
  readonly pubky: string;
  /** How often. */
  readonly hits: WholeNumber;
}

/** An invite code that can still be used. */
export interface InviteCodeStatus {
  /** The code's hash. */
  readonly codeHash: string;
  /** When it expires, in Unix milliseconds. */
  readonly expiresAtMs: WholeNumber;
  /** How often it can be used in all. */
  readonly maxUses: WholeNumber;
  /** How often it was used. */
  readonly uses: WholeNumber;
  /** The App ID of the user's app that made it. */
  readonly writtenBy: string;
}
