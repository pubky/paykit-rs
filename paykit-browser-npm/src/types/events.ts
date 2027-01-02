import type { WalletError } from "./errors.js";
import type { WholeNumber } from "./values.js";

/** The members that every event has. */
interface EventOf<Family extends string, Kind extends string> {
  /**
   * The ID to acknowledge it by. `null` only for an event the wallet doesn't keep, which needs no
   * acknowledgement.
   */
  readonly id: string | null;
  /** What it is about. */
  readonly family: Family;
  /** What happened. */
  readonly kind: Kind;
}

/**
 * What happened in the wallet, for the page to show or act on. The `kind` says which members it has
 * besides `id` and `family`.
 *
 * Store what an event says, then acknowledge it by its `id`. Take a `kind` you don't know like
 * `Other`, an event this version doesn't know: store its `id`, and acknowledge it as usual.
 */
export type WalletEvent =
  | PlainEvent
  | MessageReceivedEvent
  | ProtocolDeferredEvent
  | StoreFailingEvent
  | StoredEntryDroppedEvent
  | MessageUndeliveredEvent
  | DeliveryUnknownEvent
  | KeptBatchesWaitingEvent
  | KeptBatchDroppedEvent
  | BatchRefusedEvent
  | WriteFlaggedEvent
  | SeenMarksIncompleteEvent
  | AlarmEvent
  | AlarmEndedEvent
  | RegisteredElsewhereEvent
  | CertificateRefusedEvent
  | RecordEditsHeldEvent
  | RecordBaseUnreadEvent
  | ListsUnverifiedEvent
  | ListsDifferEvent
  | RecoveryRequiredEvent
  | RecoveryNoticeClearedEvent
  | RestoreLeftBehindEvent
  | MessagesHeldAtRestoreEvent;

/** An event that comes with its `kind` alone. */
export type PlainEvent =
  | EventOf<
      "Inbox",
      | "MessageDropped"
      | "Duplicate"
      | "Held"
      | "Parked"
      | "EffectRefused"
      | "EffectUncertain"
      | "ReleasedDuplicate"
      | "Unparked"
      | "Unopenable"
      | "Unreadable"
      | "OwedCallHeld"
      | "HeldCursorAhead"
      | "Missed"
      | "ContinuityUnverified"
    >
  | EventOf<
      "Delivery",
      | "MessageAccepted"
      | "UnreachableApp"
      | "ResendAfterLoss"
      | "KeptBatchApplied"
      | "KeptBatchSignedAgain"
      | "LocalWritesRefused"
      | "PushRegistered"
      | "PushRemoved"
    >
  | EventOf<
      "Record",
      | "RecordChanged"
      | "WriteNotTaken"
      | "RecordShownOlder"
      | "RecordUncheckable"
      | "RecordDivergent"
      | "PutBackWaits"
      | "PutBackRefused"
      | "ClaimChanged"
      | "ClaimPinDiffers"
      | "AttemptDropped"
      | "AttemptNotHeld"
    >
  | EventOf<
      "Key",
      | "Rotated"
      | "RotationLost"
      | "KeysDeleted"
      | "AwaitingDeviceSync"
      | "AwaitingKeys"
      | "ReopeningOwed"
      | "KeysThrough"
      | "BundlePartSkipped"
      | "FullBundleRequested"
      | "ListingWaitsForKey"
      | "ReceiveKeyRolledBack"
      | "KeysDestroyed"
    >
  | EventOf<
      "Account",
      | "IdentityUpdated"
      | "RenewalSeen"
      | "CertificateTaken"
      | "MemberDropped"
      | "MemberChanged"
      | "RecordPublishFailed"
      | "OwnRecordConflict"
      | "Removed"
      | "Left"
      | "AccountGone"
      | "AccountBack"
      | "ClockSkew"
      | "PeerEquivocation"
      | "DenyListChangeRefused"
    >
  | EventOf<
      "Recovery",
      | "BackupRefused"
      | "ProviderChanged"
      | "ProviderFollowed"
      | "ProviderChangeSuperseded"
      | "Moved"
      | "MoveCancelled"
      | "ProviderLost"
      | "ProviderRecovered"
      | "RecoveryDenyListFull"
      | "EvidenceUploaded"
      | "EvidenceRefused"
    >
  | EventOf<"Other", "Other">;

/** A message was received and is recorded. */
export interface MessageReceivedEvent extends EventOf<"Inbox", "MessageReceived"> {
  /** Its entry in the inbox. */
  readonly receipt: EntryReceipt;
  /** The entry's position in the feed. */
  readonly seq: WholeNumber;
  /** The kind of the message, such as `paykit.private_payment_list`. */
  readonly messageKind: string;
  /** The message's ID. */
  readonly msgId: string;
  /** The sender's Pubky ID. */
  readonly sender: string;
}

/**
 * A message waits for something missing, such as a record that can't be read yet. Until no read
 * reports it, what the wallet shows isn't complete.
 */
export interface ProtocolDeferredEvent extends EventOf<"Inbox", "ProtocolDeferred"> {
  /** The entry's position in the feed. */
  readonly seq: WholeNumber;
  /** The entry's local ID, once it is stored. */
  readonly storedId: WholeNumber | null;
  /** The protocol the message is for. */
  readonly protocol: string;
  /** Why it waits, with no content. */
  readonly reason: string;
}

/** The store keeps failing for a message: repair it or free space, then receive again. */
export interface StoreFailingEvent extends EventOf<"Inbox", "StoreFailing"> {
  /** The entry's position in the feed. */
  readonly seq: WholeNumber;
  /** The entry's local ID, once it is stored. */
  readonly storedId: WholeNumber | null;
  /** How many reads in a row failed. */
  readonly reads: number;
  /** When the first of them did, in Unix milliseconds of the device. */
  readonly sinceMs: WholeNumber;
  /** How the store failed. */
  readonly failure: EventStoreFailure;
}

/** A message that waited in the store was dropped and never processed. */
export interface StoredEntryDroppedEvent extends EventOf<"Inbox", "StoredEntryDropped"> {
  /** The entry's local ID. */
  readonly storedId: WholeNumber;
  /** The entry's position in the feed of `generation`. */
  readonly seq: WholeNumber;
  /** The generation it was read at. */
  readonly generation: WholeNumber;
  /** The sender's Pubky ID. */
  readonly sender: string;
  /** When the inbox accepted it, in Unix milliseconds. */
  readonly acceptedAtMs: WholeNumber;
  /** Why it was dropped. */
  readonly reason: DropReason;
  /** What it waited for. */
  readonly waiting: WaitingReason;
  /** The message. */
  readonly message: StoredMessageIdentity;
  /** Whether the sender was checked before it was stored. */
  readonly senderVerified: boolean;
  /** Its entry in the inbox. */
  readonly receipt: EntryReceipt;
  /** The ID of this loss, which stays the same when a restore gives the event another `id`. */
  readonly noticeId: string;
}

/** A message was given up before it was delivered. */
export interface MessageUndeliveredEvent extends EventOf<"Delivery", "MessageUndelivered"> {
  /** The message's ID. */
  readonly msgId: string;
  /** Whether the recipient had it already, and only sending it again was given up. */
  readonly resend: boolean;
}

/** A message was given up, and may have been delivered. */
export interface DeliveryUnknownEvent extends EventOf<"Delivery", "DeliveryUnknown"> {
  /** The message's ID. */
  readonly msgId: string;
}

/** Changes kept for the Dispatch couldn't be sent yet. */
export interface KeptBatchesWaitingEvent extends EventOf<"Delivery", "KeptBatchesWaiting"> {
  /** How many. */
  readonly kept: WholeNumber;
  /** The Dispatch's error code, if it answered with one. */
  readonly code: string | null;
}

/** A kept change was dropped, and may have been applied. */
export interface KeptBatchDroppedEvent extends EventOf<"Delivery", "KeptBatchDropped"> {
  /** The batch's ID, as the failed call named it in `keptBatch`. */
  readonly batchId: string;
}

/** The Dispatch refused a kept change. */
export interface BatchRefusedEvent extends EventOf<"Delivery", "BatchRefused"> {
  /** The batch's ID, as the failed call named it in `keptBatch`. */
  readonly batchId: string;
  /** The Dispatch's error code. */
  readonly code: string;
}

/** An app of the user wrote a record that breaks a rule. */
export interface WriteFlaggedEvent extends EventOf<"Record", "WriteFlagged"> {
  /** The record's key. */
  readonly key: string;
  /** The App ID of the app that wrote it. */
  readonly writer: string;
  /** The rule, with no content. */
  readonly reason: string;
}

/** After a restore, a record seen before can be checked as new. */
export interface SeenMarksIncompleteEvent extends EventOf<"Record", "SeenMarksIncomplete"> {
  /** The protocol it concerns. */
  readonly protocol: string;
}

/** The wallet stopped on an alarm. */
export interface AlarmEvent extends EventOf<"Account", "Alarm"> {
  /** The alarm. */
  readonly value: DispatchAlarm;
}

/** The alarm is over: stop showing it. */
export interface AlarmEndedEvent extends EventOf<"Account", "AlarmEnded"> {
  /** The alarm that ended. */
  readonly alarm: DispatchAlarm;
  /** The generation the wallet follows now. */
  readonly generation: WholeNumber;
}

/** Another device uses this app. The user can remove the app in their signer if it isn't theirs. */
export interface RegisteredElsewhereEvent extends EventOf<"Account", "RegisteredElsewhere"> {
  /** The number of the key that device registered. */
  readonly n: WholeNumber;
  /** When, in Unix milliseconds of the service, if known. */
  readonly atMs: WholeNumber | null;
}

/** The app can't run with the certificate its signer renewed: it needs an updated approval. */
export interface CertificateRefusedEvent extends EventOf<"Account", "CertificateRefused"> {
  /** When that certificate was issued, in Unix milliseconds. */
  readonly issuedAt: WholeNumber;
  /** Why it was refused. */
  readonly refusal: CertificateRefusal;
}

/** Changes of the app's record are held for the protocols named. The wallet takes its own. */
export interface RecordEditsHeldEvent extends EventOf<"Account", "RecordEditsHeld"> {
  /** The protocols. */
  readonly protocols: readonly string[];
  /** Whether the message kinds the app accepts are among the changes. */
  readonly acceptsChanged: boolean;
}

/** The app's record at the Dispatch couldn't be read after a restore. The user has nothing to do. */
export interface RecordBaseUnreadEvent extends EventOf<"Account", "RecordBaseUnread"> {
  /** Why. */
  readonly cause: RecordBaseCause;
}

/** Some of the contacts or reply grants aren't confirmed yet. Only for a log. */
export interface ListsUnverifiedEvent extends EventOf<"Account", "ListsUnverified"> {
  /** How many contacts. */
  readonly kept: WholeNumber;
  /** How many reply grants. */
  readonly replies: WholeNumber;
  /** Whether the contacts came from the upload after a provider loss. */
  readonly contributed: boolean;
  /** What a restored backup left out. */
  readonly leftOut: ListsLeftOut;
}

/** The lists at the Dispatch differ from those the app knew. Only for a log. */
export interface ListsDifferEvent extends EventOf<"Account", "ListsDiffer"> {
  /** How many contacts and blocks were added back. */
  readonly added: WholeNumber;
  /** How many contacts the Dispatch has that the app never saw added. */
  readonly unverifiedKeptPeers: WholeNumber;
  /** How many invite codes were withdrawn. */
  readonly withdrawnCodes: WholeNumber;
}

/** The Dispatch says that the account needs a recovery. */
export interface RecoveryRequiredEvent extends EventOf<"Recovery", "RecoveryRequired"> {
  /** Its notice. */
  readonly notice: WalletRecoveryNotice;
}

/** The recovery notice no longer holds. */
export interface RecoveryNoticeClearedEvent extends EventOf<"Recovery", "RecoveryNoticeCleared"> {
  /** The generation the notice was for. */
  readonly generation: WholeNumber;
}

/** A restore couldn't keep everything. */
export interface RestoreLeftBehindEvent extends EventOf<"Recovery", "RestoreLeftBehind"> {
  /** How many events it left behind. */
  readonly dutyEvents: WholeNumber;
  /** How many calls to a protocol. */
  readonly owedCalls: WholeNumber;
  /** How many changes of the app's record. Show the record, so the user can make them again. */
  readonly recordEdits: WholeNumber;
}

/**
 * A restore holds messages until the wallet decides on each. Act on the `heldMessages` of the report
 * instead.
 */
export interface MessagesHeldAtRestoreEvent extends EventOf<"Recovery", "MessagesHeldAtRestore"> {
  /** How many. */
  readonly held: WholeNumber;
}

/** An inbox entry as the Dispatch showed it. */
export interface EntryReceipt {
  /** The entry's ID. */
  readonly entryId: string;
  /** The hash of the invite code the message used, if it used one. */
  readonly inviteCodeHash: string | null;
  /** The key of the service that signed the answer. */
  readonly serviceKey: string;
  /** The time of the answer, in Unix milliseconds. */
  readonly readAtMs: WholeNumber;
}

/** How the store failed for a message. */
export interface EventStoreFailure {
  /** The failure, a `Storage` error. */
  readonly error: WalletError;
  /** Whether the store fails for this message every time. */
  readonly ofEntry: boolean;
}

/** A message that was dropped, without its content. */
export interface StoredMessageIdentity {
  /** The App ID of the app that signed it. */
  readonly appId: string;
  /** Its ID. */
  readonly msgId: string;
  /** Its kind. */
  readonly kind: string;
  /** The hash of what was signed. */
  readonly hash: string;
  /** The hash of the sender's certificate. */
  readonly certificateHash: string;
}

/** Why a message that waited was dropped. */
export type DropReason =
  /** It waited too long. */
  | { readonly kind: "Age" }
  /** Too many messages of its sender waited. */
  | { readonly kind: "PerSender" }
  /** Too many messages waited. */
  | { readonly kind: "Total" }
  /** It broke a rule when it was tried again. */
  | {
      readonly kind: "Rules";
      /** The number of the check it failed. */
      readonly check: number;
    }
  /** A reason this version doesn't know. */
  | { readonly kind: "Other" };

/** What a message waited for. */
export type WaitingReason =
  /** Its sender to be looked up. */
  | { readonly kind: "Sender" }
  /** A key. */
  | {
      readonly kind: "Key";
      /** The data epoch of the key. */
      readonly dataEpoch: WholeNumber;
    }
  /** Its protocol to take it. See the host guide before you acknowledge such an event. */
  | { readonly kind: "Admission" };

/** Why the wallet stopped. */
export type DispatchAlarm =
  /** The service went back on what it signed. */
  | {
      readonly kind: "Rollback";
      /** The rule it broke. */
      readonly reason: string;
    }
  /** The service went back on the data of a protocol. */
  | {
      readonly kind: "ProtocolRollback";
      /** The protocol. */
      readonly protocol: string;
      /** The rule the service broke, with no content. */
      readonly reason: string;
    }
  /** The user's identity document exists twice at one version. */
  | {
      readonly kind: "Equivocation";
      /** The version. */
      readonly version: WholeNumber;
    }
  /** The user's identity document went back. */
  | {
      readonly kind: "IdentityRollback";
      /** The rule it broke. */
      readonly reason: string;
    }
  /** The service signed a time earlier than one before. */
  | {
      readonly kind: "ServiceTimeBackwards";
      /** The latest time seen, in Unix milliseconds. */
      readonly highest: WholeNumber;
      /** The earlier time. */
      readonly signed: WholeNumber;
    }
  /** An alarm this version doesn't know. */
  | { readonly kind: "Other" };

/** Why the app can't run with a renewed certificate. */
export type CertificateRefusal =
  /** It has a permission no protocol of the app knows. */
  | {
      readonly kind: "UnownedRoot";
      /** The permission's root. */
      readonly value: string;
    }
  /** A protocol refused it. */
  | {
      readonly kind: "Protocol";
      /** The protocol. */
      readonly protocol: string;
      /** Why, with no content. */
      readonly reason: string;
    }
  /** A reason this version doesn't know. */
  | { readonly kind: "Other" };

/** Why the app's record at the Dispatch couldn't be read. */
export type RecordBaseCause = "EntryUnverified" | "CertificateRefused" | "OtherCertificate" | "Other";

/** What a restored backup left out of the lists. */
export type ListsLeftOut = "Nothing" | "KeptAndReplies" | "Everything";

/** Why the Dispatch says that the account needs a recovery. */
export type RecoveryReason = "Behind" | "Fork" | "MarkLost";

/** The Dispatch's notice that the account needs a recovery. */
export interface WalletRecoveryNotice {
  /** The generation it is for. */
  readonly generation: WholeNumber;
  /** Why, if understood. */
  readonly reason: RecoveryReason | null;
  /** Whether the service gave this generation up for good. */
  readonly permanent: boolean;
  /** When this app first saw it, in Unix milliseconds of the device. */
  readonly firstSeenMs: WholeNumber;
  /** The time of the notice, in Unix milliseconds of the service. */
  readonly serviceTimeMs: WholeNumber;
}
