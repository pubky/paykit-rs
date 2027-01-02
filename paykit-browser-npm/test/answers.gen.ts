// Written by the tests of paykit-browser-js. Never edit it by hand.
import type {
  ActivityList,
  AllowList,
  AllowedPeer,
  Amount,
  BillingPeriod,
  CertificateRefusal,
  CursorStatus,
  DispatchAlarm,
  Divergence,
  DropReason,
  EndpointCandidate,
  EnrollmentInfo,
  EnrollmentRequest,
  EntryReceipt,
  EventStoreFailure,
  FeedEnd,
  FeedRead,
  FlaggedSender,
  InviteCodeStatus,
  KeptPeer,
  MessageDelivery,
  MethodPayment,
  MethodProof,
  NoticeSubject,
  OneTimeRequest,
  PayeeActivityList,
  PayeeRequest,
  PaymentEntry,
  PaymentError,
  PaymentOutcome,
  PaymentRefusal,
  PaymentResult,
  PeerAnswer,
  PriorPaymentDoubt,
  ProviderLossBoundary,
  PublicEndpointFailure,
  Receipt,
  RefusalEvidence,
  ReplyGrant,
  ReplyOrigin,
  RequestConversion,
  RequestDestination,
  RequestEndpoint,
  RequestId,
  RetainedReceipt,
  SentRequest,
  SettlementMark,
  ShownDestination,
  SignedReceipt,
  StopSubject,
  StoredMessageIdentity,
  Version,
  WaitingReason,
  WalletError,
  WalletEvent,
  WalletHeldMessages,
  WalletNotice,
  WalletReceiveReport,
  WalletRecoveryNotice,
  WholeNumber,
} from "../src/index.js";

export const wholeNumbers = [
  5,
  "9007199254740992",
] as const satisfies readonly WholeNumber[];

export const amounts = [
  {"asset":"text","value":"text"},
] as const satisfies readonly Amount[];

export const requestIds = [
  {"payee":"text","requestHash":"text"},
] as const satisfies readonly RequestId[];

export const billingPeriods = [
  {"startsAt":5,"endsAt":5},
  {"startsAt":"9007199254740992","endsAt":"9007199254740992"},
] as const satisfies readonly BillingPeriod[];

export const messageDeliveries = [
  {"kind":"Kept","batchId":"text"},
  {"kind":"Queued","tries":5,"lastError":"text"},
  {"kind":"Queued","tries":"9007199254740992","lastError":null},
  {"kind":"WaitingForAdmission","sinceMs":5,"tries":5},
  {"kind":"WaitingForAdmission","sinceMs":"9007199254740992","tries":"9007199254740992"},
  {"kind":"CertificateNotCurrent","sinceMs":5,"tries":5},
  {"kind":"CertificateNotCurrent","sinceMs":"9007199254740992","tries":"9007199254740992"},
  {"kind":"Accepted","acceptedAtMs":5},
  {"kind":"Accepted","acceptedAtMs":"9007199254740992"},
  {"kind":"Failed","reason":"text","failedAtMs":5},
  {"kind":"Failed","reason":"text","failedAtMs":"9007199254740992"},
  {"kind":"Other"},
] as const satisfies readonly MessageDelivery[];

export const enrollmentInfos = [
  {"appId":"text","capabilities":"text"},
] as const satisfies readonly EnrollmentInfo[];

export const enrollmentRequests = [
  {"appId":"text","requestHash":"text","signedRequest":"text"},
] as const satisfies readonly EnrollmentRequest[];

export const walletErrors = [
  {"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},
  {"kind":"NotJoined","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":"9007199254740992","quotaLimit":"sender_share","settlementBucket":null,"settlementWarning":"OutcomeUnknown","keptBatch":null,"refusal":null},
  {"kind":"EnrollmentUnavailable","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":null,"quotaLimit":"storage","settlementBucket":23,"settlementWarning":null,"keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},
  {"kind":"EnrollmentConflict","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":5,"quotaLimit":"record_keys","settlementBucket":null,"settlementWarning":"Failed","keptBatch":null,"refusal":null},
  {"kind":"ApprovalRefused","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":"9007199254740992","quotaLimit":"claims","settlementBucket":23,"settlementWarning":"OutcomeUnknown","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},
  {"kind":"RandomUnavailable","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":null,"quotaLimit":"claim_share","settlementBucket":null,"settlementWarning":null,"keptBatch":null,"refusal":null},
  {"kind":"Storage","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"attempts","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},
  {"kind":"Closed","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":"9007199254740992","quotaLimit":"open_attempts","settlementBucket":null,"settlementWarning":"OutcomeUnknown","keptBatch":null,"refusal":null},
  {"kind":"Reentrant","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":null,"quotaLimit":"kept_peers","settlementBucket":23,"settlementWarning":null,"keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},
  {"kind":"PaymentMethodWithoutLookup","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":5,"quotaLimit":"reply_peers","settlementBucket":null,"settlementWarning":"Failed","keptBatch":null,"refusal":null},
  {"kind":"NeedsUser","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":"9007199254740992","quotaLimit":"deny","settlementBucket":23,"settlementWarning":"OutcomeUnknown","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},
  {"kind":"RetryLater","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":null,"quotaLimit":"invite_codes","settlementBucket":null,"settlementWarning":null,"keptBatch":null,"refusal":null},
  {"kind":"OutcomeUnknown","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"connect_requests","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},
  {"kind":"NotSent","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":"9007199254740992","quotaLimit":null,"settlementBucket":null,"settlementWarning":"OutcomeUnknown","keptBatch":null,"refusal":null},
  {"kind":"Permanent","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":null,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":null,"keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},
  {"kind":"Recovery","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":5,"quotaLimit":"sender_share","settlementBucket":null,"settlementWarning":"Failed","keptBatch":null,"refusal":null},
] as const satisfies readonly WalletError[];

export const paymentRefusals = [
  {"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},
  {"ref":null,"code":"text","reason":"text","attemptFailed":false,"evidence":{"kind":"Blocked","payee":"text","request":{"payee":"text","requestHash":"text"},"period":{"startsAt":5,"endsAt":5},"amount":{"asset":"text","value":"text"}}},
  {"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"MayBePaid","doubt":{"obligation":"text","step":5,"restored":["text"],"unknown":["text"],"orphaned":["text"],"nextPossiblyDuplicate":true,"pendingAtMethod":["text"],"otherAppFailed":["text"],"divergent":true,"afterDistrust":true,"earlyPin":true,"beforeLoss":{"generation":5,"declaredAtMs":5,"uncertainUntilMs":5},"unverifiedHistory":true,"mayBeMoved":true,"claimDeletedByAge":true}}},
  {"ref":null,"code":"text","reason":"text","attemptFailed":false,"evidence":{"kind":"Transfer","payee":"text","appId":"text","endpoint":"text","payloadHash":"text","requested":{"asset":"text","value":"text"},"amount":{"asset":"text","value":"text"}}},
  {"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"PricedByRate","request":{"payee":"text","requestHash":"text"},"period":{"startsAt":5,"endsAt":5},"sourceHash":"text","appId":"text","endpoint":"text","payloadHash":"text","requested":{"asset":"text","value":"text"},"detailMessageId":"text","rate":{"asset":"text","value":"text"},"amount":{"asset":"text","value":"text"}}},
  {"ref":null,"code":"text","reason":"text","attemptFailed":false,"evidence":{"kind":"Divergent","records":[{"record":"text","collection":"paykit.payer_activity","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true}]}},
  {"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"ScopeMissing","scope":"text"}},
  {"ref":null,"code":"text","reason":"text","attemptFailed":false,"evidence":{"kind":"SettlementBucketFull","bucket":23}},
  {"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"EndpointReused","identifier":"text"}},
  {"ref":null,"code":"text","reason":"text","attemptFailed":false,"evidence":null},
] as const satisfies readonly PaymentRefusal[];

export const refusalEvidence = [
  {"kind":"HeldAfterRestore","record":"text"},
  {"kind":"Blocked","payee":"text","request":{"payee":"text","requestHash":"text"},"period":{"startsAt":5,"endsAt":5},"amount":{"asset":"text","value":"text"}},
  {"kind":"Blocked","payee":"text","request":null,"period":null,"amount":{"asset":"text","value":"text"}},
  {"kind":"MayBePaid","doubt":{"obligation":"text","step":5,"restored":["text"],"unknown":["text"],"orphaned":["text"],"nextPossiblyDuplicate":true,"pendingAtMethod":["text"],"otherAppFailed":["text"],"divergent":true,"afterDistrust":true,"earlyPin":true,"beforeLoss":{"generation":5,"declaredAtMs":5,"uncertainUntilMs":5},"unverifiedHistory":true,"mayBeMoved":true,"claimDeletedByAge":true}},
  {"kind":"Transfer","payee":"text","appId":"text","endpoint":"text","payloadHash":"text","requested":{"asset":"text","value":"text"},"amount":{"asset":"text","value":"text"}},
  {"kind":"Transfer","payee":"text","appId":"text","endpoint":"text","payloadHash":"text","requested":{"asset":"text","value":"text"},"amount":null},
  {"kind":"PricedByRate","request":{"payee":"text","requestHash":"text"},"period":{"startsAt":5,"endsAt":5},"sourceHash":"text","appId":"text","endpoint":"text","payloadHash":"text","requested":{"asset":"text","value":"text"},"detailMessageId":"text","rate":{"asset":"text","value":"text"},"amount":{"asset":"text","value":"text"}},
  {"kind":"PricedByRate","request":{"payee":"text","requestHash":"text"},"period":null,"sourceHash":"text","appId":"text","endpoint":"text","payloadHash":"text","requested":{"asset":"text","value":"text"},"detailMessageId":null,"rate":{"asset":"text","value":"text"},"amount":{"asset":"text","value":"text"}},
  {"kind":"Divergent","records":[{"record":"text","collection":"paykit.payer_activity","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true}]},
  {"kind":"Divergent","records":[]},
  {"kind":"ScopeMissing","scope":"text"},
  {"kind":"SettlementBucketFull","bucket":23},
  {"kind":"EndpointReused","identifier":"text"},
] as const satisfies readonly RefusalEvidence[];

export const priorPaymentDoubts = [
  {"obligation":"text","step":5,"restored":["text"],"unknown":["text"],"orphaned":["text"],"nextPossiblyDuplicate":true,"pendingAtMethod":["text"],"otherAppFailed":["text"],"divergent":true,"afterDistrust":true,"earlyPin":true,"beforeLoss":{"generation":5,"declaredAtMs":5,"uncertainUntilMs":5},"unverifiedHistory":true,"mayBeMoved":true,"claimDeletedByAge":true},
  {"obligation":"text","step":"9007199254740992","restored":[],"unknown":[],"orphaned":[],"nextPossiblyDuplicate":false,"pendingAtMethod":[],"otherAppFailed":[],"divergent":false,"afterDistrust":false,"earlyPin":false,"beforeLoss":null,"unverifiedHistory":false,"mayBeMoved":false,"claimDeletedByAge":false},
  {"obligation":"text","step":null,"restored":["text"],"unknown":["text"],"orphaned":["text"],"nextPossiblyDuplicate":true,"pendingAtMethod":["text"],"otherAppFailed":["text"],"divergent":true,"afterDistrust":true,"earlyPin":true,"beforeLoss":{"generation":5,"declaredAtMs":5,"uncertainUntilMs":5},"unverifiedHistory":true,"mayBeMoved":true,"claimDeletedByAge":true},
] as const satisfies readonly PriorPaymentDoubt[];

export const providerLossBoundaries = [
  {"generation":5,"declaredAtMs":5,"uncertainUntilMs":5},
  {"generation":"9007199254740992","declaredAtMs":"9007199254740992","uncertainUntilMs":"9007199254740992"},
] as const satisfies readonly ProviderLossBoundary[];

export const divergences = [
  {"record":"text","collection":"paykit.payer_activity","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true},
  {"record":"text","collection":"paykit.payee_activity","paused":false,"divergent":false,"version":null,"mayHoldCredit":false,"writesWaiting":false},
  {"record":"text","collection":"paykit.payment_lists","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true},
  {"record":"text","collection":"paykit.allowance_proposals","paused":false,"divergent":false,"version":null,"mayHoldCredit":false,"writesWaiting":false},
  {"record":"text","collection":"paykit.allowances","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true},
  {"record":"text","collection":"paykit.allowance_ledgers","paused":false,"divergent":false,"version":null,"mayHoldCredit":false,"writesWaiting":false},
  {"record":"text","collection":"paykit.block_floor","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true},
  {"record":"text","collection":"paykit.settlements","paused":false,"divergent":false,"version":null,"mayHoldCredit":false,"writesWaiting":false},
  {"record":"text","collection":"paykit.recovery_uploads","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true},
  {"record":"text","collection":"paykit.payer_history","paused":false,"divergent":false,"version":null,"mayHoldCredit":false,"writesWaiting":false},
  {"record":"text","collection":"paykit.payee_history","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true},
] as const satisfies readonly Divergence[];

export const versions = [
  {"generation":5,"version":5},
  {"generation":"9007199254740992","version":"9007199254740992"},
] as const satisfies readonly Version[];

export const walletReceiveReports = [
  {"generation":5,"sequence":5,"stopped":true,"more":true,"heldCursor":{"kind":"Clean"},"sendersAwaited":5,"events":[{"id":"text","family":"Inbox","kind":"MessageReceived","receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"seq":5,"messageKind":"text","msgId":"text","sender":"text"},{"id":"text","family":"Inbox","kind":"MessageDropped"},{"id":"text","family":"Inbox","kind":"Duplicate"},{"id":"text","family":"Inbox","kind":"Held"},{"id":"text","family":"Inbox","kind":"ProtocolDeferred","seq":5,"storedId":5,"protocol":"text","reason":"text"},{"id":"text","family":"Inbox","kind":"StoreFailing","seq":5,"storedId":5,"reads":2,"sinceMs":5,"failure":{"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},"ofEntry":true}},{"id":"text","family":"Inbox","kind":"Parked"},{"id":"text","family":"Inbox","kind":"EffectRefused"},{"id":"text","family":"Inbox","kind":"EffectUncertain"},{"id":"text","family":"Inbox","kind":"ReleasedDuplicate"},{"id":"text","family":"Inbox","kind":"StoredEntryDropped","storedId":5,"seq":5,"generation":5,"sender":"text","acceptedAtMs":5,"reason":{"kind":"Age"},"waiting":{"kind":"Sender"},"message":{"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},"senderVerified":true,"receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"noticeId":"text"},{"id":"text","family":"Inbox","kind":"Unparked"},{"id":"text","family":"Inbox","kind":"Unopenable"},{"id":"text","family":"Inbox","kind":"Unreadable"},{"id":"text","family":"Inbox","kind":"OwedCallHeld"},{"id":"text","family":"Inbox","kind":"HeldCursorAhead"},{"id":"text","family":"Inbox","kind":"Missed"},{"id":"text","family":"Inbox","kind":"ContinuityUnverified"},{"id":"text","family":"Delivery","kind":"MessageAccepted"},{"id":"text","family":"Delivery","kind":"MessageUndelivered","msgId":"text","resend":true},{"id":"text","family":"Delivery","kind":"DeliveryUnknown","msgId":"text"},{"id":"text","family":"Delivery","kind":"UnreachableApp"},{"id":"text","family":"Delivery","kind":"ResendAfterLoss"},{"id":"text","family":"Delivery","kind":"KeptBatchApplied"},{"id":"text","family":"Delivery","kind":"KeptBatchSignedAgain"},{"id":"text","family":"Delivery","kind":"KeptBatchesWaiting","kept":5,"code":"text"},{"id":"text","family":"Delivery","kind":"KeptBatchDropped","batchId":"text"},{"id":"text","family":"Delivery","kind":"BatchRefused","batchId":"text","code":"text"},{"id":"text","family":"Delivery","kind":"LocalWritesRefused"},{"id":"text","family":"Delivery","kind":"PushRegistered"},{"id":"text","family":"Delivery","kind":"PushRemoved"},{"id":"text","family":"Record","kind":"RecordChanged"},{"id":"text","family":"Record","kind":"WriteNotTaken"},{"id":"text","family":"Record","kind":"RecordShownOlder"},{"id":"text","family":"Record","kind":"WriteFlagged","key":"text","writer":"text","reason":"text"},{"id":"text","family":"Record","kind":"RecordUncheckable"},{"id":"text","family":"Record","kind":"SeenMarksIncomplete","protocol":"text"},{"id":"text","family":"Record","kind":"RecordDivergent"},{"id":"text","family":"Record","kind":"PutBackWaits"},{"id":"text","family":"Record","kind":"PutBackRefused"},{"id":"text","family":"Record","kind":"ClaimChanged"},{"id":"text","family":"Record","kind":"ClaimPinDiffers"},{"id":"text","family":"Record","kind":"AttemptDropped"},{"id":"text","family":"Record","kind":"AttemptNotHeld"},{"id":"text","family":"Key","kind":"Rotated"},{"id":"text","family":"Key","kind":"RotationLost"},{"id":"text","family":"Key","kind":"KeysDeleted"},{"id":"text","family":"Key","kind":"AwaitingDeviceSync"},{"id":"text","family":"Key","kind":"AwaitingKeys"},{"id":"text","family":"Key","kind":"ReopeningOwed"},{"id":"text","family":"Key","kind":"KeysThrough"},{"id":"text","family":"Key","kind":"BundlePartSkipped"},{"id":"text","family":"Key","kind":"FullBundleRequested"},{"id":"text","family":"Key","kind":"ListingWaitsForKey"},{"id":"text","family":"Key","kind":"ReceiveKeyRolledBack"},{"id":"text","family":"Key","kind":"KeysDestroyed"},{"id":"text","family":"Account","kind":"Alarm","value":{"kind":"Rollback","reason":"text"}},{"id":"text","family":"Account","kind":"AlarmEnded","alarm":{"kind":"Rollback","reason":"text"},"generation":5},{"id":"text","family":"Account","kind":"RegisteredElsewhere","n":5,"atMs":5},{"id":"text","family":"Account","kind":"IdentityUpdated"},{"id":"text","family":"Account","kind":"RenewalSeen"},{"id":"text","family":"Account","kind":"CertificateTaken"},{"id":"text","family":"Account","kind":"MemberDropped"},{"id":"text","family":"Account","kind":"MemberChanged"},{"id":"text","family":"Account","kind":"CertificateRefused","issuedAt":5,"refusal":{"kind":"UnownedRoot","value":"text"}},{"id":"text","family":"Account","kind":"RecordPublishFailed"},{"id":"text","family":"Account","kind":"RecordEditsHeld","protocols":["text"],"acceptsChanged":true},{"id":"text","family":"Account","kind":"RecordBaseUnread","cause":"EntryUnverified"},{"id":"text","family":"Account","kind":"OwnRecordConflict"},{"id":"text","family":"Account","kind":"Removed"},{"id":"text","family":"Account","kind":"Left"},{"id":"text","family":"Account","kind":"AccountGone"},{"id":"text","family":"Account","kind":"AccountBack"},{"id":"text","family":"Account","kind":"ClockSkew"},{"id":"text","family":"Account","kind":"PeerEquivocation"},{"id":"text","family":"Account","kind":"DenyListChangeRefused"},{"id":"text","family":"Account","kind":"ListsUnverified","kept":5,"replies":5,"contributed":true,"leftOut":"Nothing"},{"id":"text","family":"Account","kind":"ListsDiffer","added":5,"unverifiedKeptPeers":5,"withdrawnCodes":5},{"id":"text","family":"Recovery","kind":"RecoveryRequired","notice":{"generation":5,"reason":"Behind","permanent":true,"firstSeenMs":5,"serviceTimeMs":5}},{"id":"text","family":"Recovery","kind":"RecoveryNoticeCleared","generation":5},{"id":"text","family":"Recovery","kind":"BackupRefused"},{"id":"text","family":"Recovery","kind":"RestoreLeftBehind","dutyEvents":5,"owedCalls":5,"recordEdits":5},{"id":"text","family":"Recovery","kind":"MessagesHeldAtRestore","held":5},{"id":"text","family":"Recovery","kind":"ProviderChanged"},{"id":"text","family":"Recovery","kind":"ProviderFollowed"},{"id":"text","family":"Recovery","kind":"ProviderChangeSuperseded"},{"id":"text","family":"Recovery","kind":"Moved"},{"id":"text","family":"Recovery","kind":"MoveCancelled"},{"id":"text","family":"Recovery","kind":"ProviderLost"},{"id":"text","family":"Recovery","kind":"ProviderRecovered"},{"id":"text","family":"Recovery","kind":"RecoveryDenyListFull"},{"id":"text","family":"Recovery","kind":"EvidenceUploaded"},{"id":"text","family":"Recovery","kind":"EvidenceRefused"},{"id":"text","family":"Other","kind":"Other"}],"applied":["text"],"heldMessages":{"released":2,"withdrawn":2,"stillHeld":2},"resends":5,"resendRefused":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"recordsUnlisted":true,"scopeKeysAwaited":true,"keyEpochsAwaited":[5,"9007199254740992"],"accountGone":true,"divergent":[{"record":"text","collection":"paykit.payer_activity","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true}],"appRecordOwed":"text"},
  {"generation":"9007199254740992","sequence":"9007199254740992","stopped":false,"more":false,"heldCursor":{"kind":"Ahead","held":5,"position":5},"sendersAwaited":"9007199254740992","events":[],"applied":[],"heldMessages":{"released":2,"withdrawn":2,"stillHeld":2},"resends":"9007199254740992","resendRefused":null,"recordsUnlisted":false,"scopeKeysAwaited":false,"keyEpochsAwaited":[],"accountGone":false,"divergent":[],"appRecordOwed":null},
  {"generation":5,"sequence":5,"stopped":true,"more":true,"heldCursor":{"kind":"Unknown"},"sendersAwaited":5,"events":[{"id":"text","family":"Inbox","kind":"MessageReceived","receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"seq":5,"messageKind":"text","msgId":"text","sender":"text"},{"id":"text","family":"Inbox","kind":"MessageDropped"},{"id":"text","family":"Inbox","kind":"Duplicate"},{"id":"text","family":"Inbox","kind":"Held"},{"id":"text","family":"Inbox","kind":"ProtocolDeferred","seq":5,"storedId":5,"protocol":"text","reason":"text"},{"id":"text","family":"Inbox","kind":"StoreFailing","seq":5,"storedId":5,"reads":2,"sinceMs":5,"failure":{"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},"ofEntry":true}},{"id":"text","family":"Inbox","kind":"Parked"},{"id":"text","family":"Inbox","kind":"EffectRefused"},{"id":"text","family":"Inbox","kind":"EffectUncertain"},{"id":"text","family":"Inbox","kind":"ReleasedDuplicate"},{"id":"text","family":"Inbox","kind":"StoredEntryDropped","storedId":5,"seq":5,"generation":5,"sender":"text","acceptedAtMs":5,"reason":{"kind":"Age"},"waiting":{"kind":"Sender"},"message":{"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},"senderVerified":true,"receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"noticeId":"text"},{"id":"text","family":"Inbox","kind":"Unparked"},{"id":"text","family":"Inbox","kind":"Unopenable"},{"id":"text","family":"Inbox","kind":"Unreadable"},{"id":"text","family":"Inbox","kind":"OwedCallHeld"},{"id":"text","family":"Inbox","kind":"HeldCursorAhead"},{"id":"text","family":"Inbox","kind":"Missed"},{"id":"text","family":"Inbox","kind":"ContinuityUnverified"},{"id":"text","family":"Delivery","kind":"MessageAccepted"},{"id":"text","family":"Delivery","kind":"MessageUndelivered","msgId":"text","resend":true},{"id":"text","family":"Delivery","kind":"DeliveryUnknown","msgId":"text"},{"id":"text","family":"Delivery","kind":"UnreachableApp"},{"id":"text","family":"Delivery","kind":"ResendAfterLoss"},{"id":"text","family":"Delivery","kind":"KeptBatchApplied"},{"id":"text","family":"Delivery","kind":"KeptBatchSignedAgain"},{"id":"text","family":"Delivery","kind":"KeptBatchesWaiting","kept":5,"code":"text"},{"id":"text","family":"Delivery","kind":"KeptBatchDropped","batchId":"text"},{"id":"text","family":"Delivery","kind":"BatchRefused","batchId":"text","code":"text"},{"id":"text","family":"Delivery","kind":"LocalWritesRefused"},{"id":"text","family":"Delivery","kind":"PushRegistered"},{"id":"text","family":"Delivery","kind":"PushRemoved"},{"id":"text","family":"Record","kind":"RecordChanged"},{"id":"text","family":"Record","kind":"WriteNotTaken"},{"id":"text","family":"Record","kind":"RecordShownOlder"},{"id":"text","family":"Record","kind":"WriteFlagged","key":"text","writer":"text","reason":"text"},{"id":"text","family":"Record","kind":"RecordUncheckable"},{"id":"text","family":"Record","kind":"SeenMarksIncomplete","protocol":"text"},{"id":"text","family":"Record","kind":"RecordDivergent"},{"id":"text","family":"Record","kind":"PutBackWaits"},{"id":"text","family":"Record","kind":"PutBackRefused"},{"id":"text","family":"Record","kind":"ClaimChanged"},{"id":"text","family":"Record","kind":"ClaimPinDiffers"},{"id":"text","family":"Record","kind":"AttemptDropped"},{"id":"text","family":"Record","kind":"AttemptNotHeld"},{"id":"text","family":"Key","kind":"Rotated"},{"id":"text","family":"Key","kind":"RotationLost"},{"id":"text","family":"Key","kind":"KeysDeleted"},{"id":"text","family":"Key","kind":"AwaitingDeviceSync"},{"id":"text","family":"Key","kind":"AwaitingKeys"},{"id":"text","family":"Key","kind":"ReopeningOwed"},{"id":"text","family":"Key","kind":"KeysThrough"},{"id":"text","family":"Key","kind":"BundlePartSkipped"},{"id":"text","family":"Key","kind":"FullBundleRequested"},{"id":"text","family":"Key","kind":"ListingWaitsForKey"},{"id":"text","family":"Key","kind":"ReceiveKeyRolledBack"},{"id":"text","family":"Key","kind":"KeysDestroyed"},{"id":"text","family":"Account","kind":"Alarm","value":{"kind":"Rollback","reason":"text"}},{"id":"text","family":"Account","kind":"AlarmEnded","alarm":{"kind":"Rollback","reason":"text"},"generation":5},{"id":"text","family":"Account","kind":"RegisteredElsewhere","n":5,"atMs":5},{"id":"text","family":"Account","kind":"IdentityUpdated"},{"id":"text","family":"Account","kind":"RenewalSeen"},{"id":"text","family":"Account","kind":"CertificateTaken"},{"id":"text","family":"Account","kind":"MemberDropped"},{"id":"text","family":"Account","kind":"MemberChanged"},{"id":"text","family":"Account","kind":"CertificateRefused","issuedAt":5,"refusal":{"kind":"UnownedRoot","value":"text"}},{"id":"text","family":"Account","kind":"RecordPublishFailed"},{"id":"text","family":"Account","kind":"RecordEditsHeld","protocols":["text"],"acceptsChanged":true},{"id":"text","family":"Account","kind":"RecordBaseUnread","cause":"EntryUnverified"},{"id":"text","family":"Account","kind":"OwnRecordConflict"},{"id":"text","family":"Account","kind":"Removed"},{"id":"text","family":"Account","kind":"Left"},{"id":"text","family":"Account","kind":"AccountGone"},{"id":"text","family":"Account","kind":"AccountBack"},{"id":"text","family":"Account","kind":"ClockSkew"},{"id":"text","family":"Account","kind":"PeerEquivocation"},{"id":"text","family":"Account","kind":"DenyListChangeRefused"},{"id":"text","family":"Account","kind":"ListsUnverified","kept":5,"replies":5,"contributed":true,"leftOut":"Nothing"},{"id":"text","family":"Account","kind":"ListsDiffer","added":5,"unverifiedKeptPeers":5,"withdrawnCodes":5},{"id":"text","family":"Recovery","kind":"RecoveryRequired","notice":{"generation":5,"reason":"Behind","permanent":true,"firstSeenMs":5,"serviceTimeMs":5}},{"id":"text","family":"Recovery","kind":"RecoveryNoticeCleared","generation":5},{"id":"text","family":"Recovery","kind":"BackupRefused"},{"id":"text","family":"Recovery","kind":"RestoreLeftBehind","dutyEvents":5,"owedCalls":5,"recordEdits":5},{"id":"text","family":"Recovery","kind":"MessagesHeldAtRestore","held":5},{"id":"text","family":"Recovery","kind":"ProviderChanged"},{"id":"text","family":"Recovery","kind":"ProviderFollowed"},{"id":"text","family":"Recovery","kind":"ProviderChangeSuperseded"},{"id":"text","family":"Recovery","kind":"Moved"},{"id":"text","family":"Recovery","kind":"MoveCancelled"},{"id":"text","family":"Recovery","kind":"ProviderLost"},{"id":"text","family":"Recovery","kind":"ProviderRecovered"},{"id":"text","family":"Recovery","kind":"RecoveryDenyListFull"},{"id":"text","family":"Recovery","kind":"EvidenceUploaded"},{"id":"text","family":"Recovery","kind":"EvidenceRefused"},{"id":"text","family":"Other","kind":"Other"}],"applied":["text"],"heldMessages":{"released":2,"withdrawn":2,"stillHeld":2},"resends":5,"resendRefused":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"recordsUnlisted":true,"scopeKeysAwaited":true,"keyEpochsAwaited":[5,"9007199254740992"],"accountGone":true,"divergent":[{"record":"text","collection":"paykit.payer_activity","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true}],"appRecordOwed":"text"},
  {"generation":"9007199254740992","sequence":"9007199254740992","stopped":false,"more":false,"heldCursor":{"kind":"Other"},"sendersAwaited":"9007199254740992","events":[],"applied":[],"heldMessages":{"released":2,"withdrawn":2,"stillHeld":2},"resends":"9007199254740992","resendRefused":null,"recordsUnlisted":false,"scopeKeysAwaited":false,"keyEpochsAwaited":[],"accountGone":false,"divergent":[],"appRecordOwed":null},
  {"generation":5,"sequence":5,"stopped":true,"more":true,"heldCursor":null,"sendersAwaited":5,"events":[{"id":"text","family":"Inbox","kind":"MessageReceived","receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"seq":5,"messageKind":"text","msgId":"text","sender":"text"},{"id":"text","family":"Inbox","kind":"MessageDropped"},{"id":"text","family":"Inbox","kind":"Duplicate"},{"id":"text","family":"Inbox","kind":"Held"},{"id":"text","family":"Inbox","kind":"ProtocolDeferred","seq":5,"storedId":5,"protocol":"text","reason":"text"},{"id":"text","family":"Inbox","kind":"StoreFailing","seq":5,"storedId":5,"reads":2,"sinceMs":5,"failure":{"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},"ofEntry":true}},{"id":"text","family":"Inbox","kind":"Parked"},{"id":"text","family":"Inbox","kind":"EffectRefused"},{"id":"text","family":"Inbox","kind":"EffectUncertain"},{"id":"text","family":"Inbox","kind":"ReleasedDuplicate"},{"id":"text","family":"Inbox","kind":"StoredEntryDropped","storedId":5,"seq":5,"generation":5,"sender":"text","acceptedAtMs":5,"reason":{"kind":"Age"},"waiting":{"kind":"Sender"},"message":{"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},"senderVerified":true,"receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"noticeId":"text"},{"id":"text","family":"Inbox","kind":"Unparked"},{"id":"text","family":"Inbox","kind":"Unopenable"},{"id":"text","family":"Inbox","kind":"Unreadable"},{"id":"text","family":"Inbox","kind":"OwedCallHeld"},{"id":"text","family":"Inbox","kind":"HeldCursorAhead"},{"id":"text","family":"Inbox","kind":"Missed"},{"id":"text","family":"Inbox","kind":"ContinuityUnverified"},{"id":"text","family":"Delivery","kind":"MessageAccepted"},{"id":"text","family":"Delivery","kind":"MessageUndelivered","msgId":"text","resend":true},{"id":"text","family":"Delivery","kind":"DeliveryUnknown","msgId":"text"},{"id":"text","family":"Delivery","kind":"UnreachableApp"},{"id":"text","family":"Delivery","kind":"ResendAfterLoss"},{"id":"text","family":"Delivery","kind":"KeptBatchApplied"},{"id":"text","family":"Delivery","kind":"KeptBatchSignedAgain"},{"id":"text","family":"Delivery","kind":"KeptBatchesWaiting","kept":5,"code":"text"},{"id":"text","family":"Delivery","kind":"KeptBatchDropped","batchId":"text"},{"id":"text","family":"Delivery","kind":"BatchRefused","batchId":"text","code":"text"},{"id":"text","family":"Delivery","kind":"LocalWritesRefused"},{"id":"text","family":"Delivery","kind":"PushRegistered"},{"id":"text","family":"Delivery","kind":"PushRemoved"},{"id":"text","family":"Record","kind":"RecordChanged"},{"id":"text","family":"Record","kind":"WriteNotTaken"},{"id":"text","family":"Record","kind":"RecordShownOlder"},{"id":"text","family":"Record","kind":"WriteFlagged","key":"text","writer":"text","reason":"text"},{"id":"text","family":"Record","kind":"RecordUncheckable"},{"id":"text","family":"Record","kind":"SeenMarksIncomplete","protocol":"text"},{"id":"text","family":"Record","kind":"RecordDivergent"},{"id":"text","family":"Record","kind":"PutBackWaits"},{"id":"text","family":"Record","kind":"PutBackRefused"},{"id":"text","family":"Record","kind":"ClaimChanged"},{"id":"text","family":"Record","kind":"ClaimPinDiffers"},{"id":"text","family":"Record","kind":"AttemptDropped"},{"id":"text","family":"Record","kind":"AttemptNotHeld"},{"id":"text","family":"Key","kind":"Rotated"},{"id":"text","family":"Key","kind":"RotationLost"},{"id":"text","family":"Key","kind":"KeysDeleted"},{"id":"text","family":"Key","kind":"AwaitingDeviceSync"},{"id":"text","family":"Key","kind":"AwaitingKeys"},{"id":"text","family":"Key","kind":"ReopeningOwed"},{"id":"text","family":"Key","kind":"KeysThrough"},{"id":"text","family":"Key","kind":"BundlePartSkipped"},{"id":"text","family":"Key","kind":"FullBundleRequested"},{"id":"text","family":"Key","kind":"ListingWaitsForKey"},{"id":"text","family":"Key","kind":"ReceiveKeyRolledBack"},{"id":"text","family":"Key","kind":"KeysDestroyed"},{"id":"text","family":"Account","kind":"Alarm","value":{"kind":"Rollback","reason":"text"}},{"id":"text","family":"Account","kind":"AlarmEnded","alarm":{"kind":"Rollback","reason":"text"},"generation":5},{"id":"text","family":"Account","kind":"RegisteredElsewhere","n":5,"atMs":5},{"id":"text","family":"Account","kind":"IdentityUpdated"},{"id":"text","family":"Account","kind":"RenewalSeen"},{"id":"text","family":"Account","kind":"CertificateTaken"},{"id":"text","family":"Account","kind":"MemberDropped"},{"id":"text","family":"Account","kind":"MemberChanged"},{"id":"text","family":"Account","kind":"CertificateRefused","issuedAt":5,"refusal":{"kind":"UnownedRoot","value":"text"}},{"id":"text","family":"Account","kind":"RecordPublishFailed"},{"id":"text","family":"Account","kind":"RecordEditsHeld","protocols":["text"],"acceptsChanged":true},{"id":"text","family":"Account","kind":"RecordBaseUnread","cause":"EntryUnverified"},{"id":"text","family":"Account","kind":"OwnRecordConflict"},{"id":"text","family":"Account","kind":"Removed"},{"id":"text","family":"Account","kind":"Left"},{"id":"text","family":"Account","kind":"AccountGone"},{"id":"text","family":"Account","kind":"AccountBack"},{"id":"text","family":"Account","kind":"ClockSkew"},{"id":"text","family":"Account","kind":"PeerEquivocation"},{"id":"text","family":"Account","kind":"DenyListChangeRefused"},{"id":"text","family":"Account","kind":"ListsUnverified","kept":5,"replies":5,"contributed":true,"leftOut":"Nothing"},{"id":"text","family":"Account","kind":"ListsDiffer","added":5,"unverifiedKeptPeers":5,"withdrawnCodes":5},{"id":"text","family":"Recovery","kind":"RecoveryRequired","notice":{"generation":5,"reason":"Behind","permanent":true,"firstSeenMs":5,"serviceTimeMs":5}},{"id":"text","family":"Recovery","kind":"RecoveryNoticeCleared","generation":5},{"id":"text","family":"Recovery","kind":"BackupRefused"},{"id":"text","family":"Recovery","kind":"RestoreLeftBehind","dutyEvents":5,"owedCalls":5,"recordEdits":5},{"id":"text","family":"Recovery","kind":"MessagesHeldAtRestore","held":5},{"id":"text","family":"Recovery","kind":"ProviderChanged"},{"id":"text","family":"Recovery","kind":"ProviderFollowed"},{"id":"text","family":"Recovery","kind":"ProviderChangeSuperseded"},{"id":"text","family":"Recovery","kind":"Moved"},{"id":"text","family":"Recovery","kind":"MoveCancelled"},{"id":"text","family":"Recovery","kind":"ProviderLost"},{"id":"text","family":"Recovery","kind":"ProviderRecovered"},{"id":"text","family":"Recovery","kind":"RecoveryDenyListFull"},{"id":"text","family":"Recovery","kind":"EvidenceUploaded"},{"id":"text","family":"Recovery","kind":"EvidenceRefused"},{"id":"text","family":"Other","kind":"Other"}],"applied":["text"],"heldMessages":{"released":2,"withdrawn":2,"stillHeld":2},"resends":5,"resendRefused":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"recordsUnlisted":true,"scopeKeysAwaited":true,"keyEpochsAwaited":[5,"9007199254740992"],"accountGone":true,"divergent":[{"record":"text","collection":"paykit.payer_activity","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true}],"appRecordOwed":"text"},
] as const satisfies readonly WalletReceiveReport[];

export const cursorStatuses = [
  {"kind":"Clean"},
  {"kind":"Ahead","held":5,"position":5},
  {"kind":"Ahead","held":"9007199254740992","position":"9007199254740992"},
  {"kind":"Unknown"},
  {"kind":"Other"},
] as const satisfies readonly CursorStatus[];

export const walletHeldMessages = [
  {"released":2,"withdrawn":2,"stillHeld":2},
  {"released":2,"withdrawn":2,"stillHeld":null},
] as const satisfies readonly WalletHeldMessages[];

export const entryReceipts = [
  {"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},
  {"entryId":"text","inviteCodeHash":null,"serviceKey":"text","readAtMs":"9007199254740992"},
] as const satisfies readonly EntryReceipt[];

export const eventStoreFailures = [
  {"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},"ofEntry":true},
  {"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},"ofEntry":false},
] as const satisfies readonly EventStoreFailure[];

export const storedMessageIdentities = [
  {"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},
] as const satisfies readonly StoredMessageIdentity[];

export const dropReasons = [
  {"kind":"Age"},
  {"kind":"PerSender"},
  {"kind":"Total"},
  {"kind":"Rules","check":1},
  {"kind":"Other"},
] as const satisfies readonly DropReason[];

export const waitingReasons = [
  {"kind":"Sender"},
  {"kind":"Key","dataEpoch":5},
  {"kind":"Key","dataEpoch":"9007199254740992"},
  {"kind":"Admission"},
] as const satisfies readonly WaitingReason[];

export const dispatchAlarms = [
  {"kind":"Rollback","reason":"text"},
  {"kind":"ProtocolRollback","protocol":"text","reason":"text"},
  {"kind":"Equivocation","version":5},
  {"kind":"Equivocation","version":"9007199254740992"},
  {"kind":"IdentityRollback","reason":"text"},
  {"kind":"ServiceTimeBackwards","highest":5,"signed":5},
  {"kind":"ServiceTimeBackwards","highest":"9007199254740992","signed":"9007199254740992"},
  {"kind":"Other"},
] as const satisfies readonly DispatchAlarm[];

export const certificateRefusals = [
  {"kind":"UnownedRoot","value":"text"},
  {"kind":"Protocol","protocol":"text","reason":"text"},
  {"kind":"Other"},
] as const satisfies readonly CertificateRefusal[];

export const walletRecoveryNotices = [
  {"generation":5,"reason":"Behind","permanent":true,"firstSeenMs":5,"serviceTimeMs":5},
  {"generation":"9007199254740992","reason":"Fork","permanent":false,"firstSeenMs":"9007199254740992","serviceTimeMs":"9007199254740992"},
  {"generation":5,"reason":"MarkLost","permanent":true,"firstSeenMs":5,"serviceTimeMs":5},
  {"generation":"9007199254740992","reason":null,"permanent":false,"firstSeenMs":"9007199254740992","serviceTimeMs":"9007199254740992"},
] as const satisfies readonly WalletRecoveryNotice[];

export const walletNotices = [
  {"id":"text","kind":"PaidAfterFailed","settlement":{"kind":"Bucket","number":23},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":5,"lostUntilMs":5,"endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":{"kind":"Request","id":{"payee":"text","requestHash":"text"}},"requestCount":"Sender","mostCounted":["text"]},
  {"id":"text","kind":"HeldWithoutPay","settlement":{"kind":"Changed","bucket":23,"writer":"text","generation":5,"sequence":5,"itemHash":"text"},"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":"9007199254740992","lostUntilMs":"9007199254740992","endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":{"kind":"SentRequest","record":"text"},"requestCount":"AllSenders","mostCounted":[]},
  {"id":"text","kind":"MessageGivenUp","settlement":{"kind":"Conflicting","bucket":23,"settlement":"text"},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":null,"lostUntilMs":null,"endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":{"kind":"Allowance","record":"text"},"requestCount":"Other","mostCounted":["text"]},
  {"id":"text","kind":"AllowancePlacementExpired","settlement":{"kind":"Tag","tag":"text"},"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":5,"lostUntilMs":5,"endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":{"kind":"Other"},"requestCount":null,"mostCounted":[]},
  {"id":"text","kind":"AllowanceAcceptanceBeforeLoss","settlement":{"kind":"RequestedProof","record":"text","proof":"text"},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":"9007199254740992","lostUntilMs":"9007199254740992","endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":null,"requestCount":"Sender","mostCounted":["text"]},
  {"id":"text","kind":"AllowanceWithdrawalConfirmed","settlement":{"kind":"CreditedElsewhere","record":"text","proof":"text"},"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":null,"lostUntilMs":null,"endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":{"kind":"Request","id":{"payee":"text","requestHash":"text"}},"requestCount":"AllSenders","mostCounted":[]},
  {"id":"text","kind":"PossiblyDelivered","settlement":{"kind":"DuplicateProof","record":"text"},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":5,"lostUntilMs":5,"endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":{"kind":"SentRequest","record":"text"},"requestCount":"Other","mostCounted":["text"]},
  {"id":"text","kind":"ListDeliveryUnknown","settlement":{"kind":"Other"},"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":"9007199254740992","lostUntilMs":"9007199254740992","endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":{"kind":"Allowance","record":"text"},"requestCount":null,"mostCounted":[]},
  {"id":"text","kind":"BlockedMessagesLost","settlement":null,"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":null,"lostUntilMs":null,"endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":{"kind":"Other"},"requestCount":"Sender","mostCounted":["text"]},
  {"id":"text","kind":"SettlementBucketFull","settlement":{"kind":"Bucket","number":23},"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":5,"lostUntilMs":5,"endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":null,"requestCount":"AllSenders","mostCounted":[]},
  {"id":"text","kind":"CreditNeedsUser","settlement":{"kind":"Changed","bucket":23,"writer":"text","generation":5,"sequence":5,"itemHash":"text"},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":"9007199254740992","lostUntilMs":"9007199254740992","endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":{"kind":"Request","id":{"payee":"text","requestHash":"text"}},"requestCount":"Other","mostCounted":["text"]},
  {"id":"text","kind":"SettlementMarksChanged","settlement":{"kind":"Conflicting","bucket":23,"settlement":"text"},"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":null,"lostUntilMs":null,"endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":{"kind":"SentRequest","record":"text"},"requestCount":null,"mostCounted":[]},
  {"id":"text","kind":"SettlementCreditedTwice","settlement":{"kind":"Tag","tag":"text"},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":5,"lostUntilMs":5,"endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":{"kind":"Allowance","record":"text"},"requestCount":"Sender","mostCounted":["text"]},
  {"id":"text","kind":"SettlementCreditedElsewhere","settlement":{"kind":"RequestedProof","record":"text","proof":"text"},"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":"9007199254740992","lostUntilMs":"9007199254740992","endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":{"kind":"Other"},"requestCount":"AllSenders","mostCounted":[]},
  {"id":"text","kind":"DuplicatePaymentProof","settlement":{"kind":"CreditedElsewhere","record":"text","proof":"text"},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":null,"lostUntilMs":null,"endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":null,"requestCount":"Other","mostCounted":["text"]},
  {"id":"text","kind":"DroppedMessagesLost","settlement":{"kind":"DuplicateProof","record":"text"},"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":5,"lostUntilMs":5,"endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":{"kind":"Request","id":{"payee":"text","requestHash":"text"}},"requestCount":null,"mostCounted":[]},
  {"id":"text","kind":"FloorRaiseWaiting","settlement":{"kind":"Other"},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":"9007199254740992","lostUntilMs":"9007199254740992","endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":{"kind":"SentRequest","record":"text"},"requestCount":"Sender","mostCounted":["text"]},
  {"id":"text","kind":"StopNotRecorded","settlement":null,"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":null,"lostUntilMs":null,"endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":{"kind":"Allowance","record":"text"},"requestCount":"AllSenders","mostCounted":[]},
  {"id":"text","kind":"PublicEndpointChangeNotPublished","settlement":{"kind":"Bucket","number":23},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":5,"lostUntilMs":5,"endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":{"kind":"Other"},"requestCount":"Other","mostCounted":["text"]},
  {"id":"text","kind":"RequestsNotRecorded","settlement":{"kind":"Changed","bucket":23,"writer":"text","generation":5,"sequence":5,"itemHash":"text"},"attemptId":null,"messageId":null,"counterparty":null,"settlementMarks":[],"requestHash":null,"messageHash":null,"raisedAtMs":"9007199254740992","lostFromMs":"9007199254740992","lostUntilMs":"9007199254740992","endpointsWithdrawn":[],"endpointsOffered":[],"endpointsChanged":[],"stop":null,"requestCount":null,"mostCounted":[]},
  {"id":"text","kind":"Other","settlement":{"kind":"Conflicting","bucket":23,"settlement":"text"},"attemptId":"text","messageId":"text","counterparty":"text","settlementMarks":[{"settlement":"text","occurrenceKind":1,"occurrence":"text"}],"requestHash":"text","messageHash":"text","raisedAtMs":5,"lostFromMs":null,"lostUntilMs":null,"endpointsWithdrawn":["text"],"endpointsOffered":["text"],"endpointsChanged":["text"],"stop":{"kind":"Request","id":{"payee":"text","requestHash":"text"}},"requestCount":"Sender","mostCounted":["text"]},
] as const satisfies readonly WalletNotice[];

export const noticeSubjects = [
  {"kind":"Bucket","number":23},
  {"kind":"Changed","bucket":23,"writer":"text","generation":5,"sequence":5,"itemHash":"text"},
  {"kind":"Changed","bucket":23,"writer":"text","generation":"9007199254740992","sequence":"9007199254740992","itemHash":"text"},
  {"kind":"Conflicting","bucket":23,"settlement":"text"},
  {"kind":"Tag","tag":"text"},
  {"kind":"RequestedProof","record":"text","proof":"text"},
  {"kind":"CreditedElsewhere","record":"text","proof":"text"},
  {"kind":"DuplicateProof","record":"text"},
  {"kind":"Other"},
] as const satisfies readonly NoticeSubject[];

export const settlementMarks = [
  {"settlement":"text","occurrenceKind":1,"occurrence":"text"},
] as const satisfies readonly SettlementMark[];

export const stopSubjects = [
  {"kind":"Request","id":{"payee":"text","requestHash":"text"}},
  {"kind":"SentRequest","record":"text"},
  {"kind":"Allowance","record":"text"},
  {"kind":"Other"},
] as const satisfies readonly StopSubject[];

export const peerAnswers = [
  {"peer":"text","error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}}},
  {"peer":"text","error":null},
] as const satisfies readonly PeerAnswer[];

export const allowLists = [
  {"peers":[{"pubky":"text","kept":true,"reply":{"origin":{"kind":"App","appId":"text"},"atMs":5,"lastUsedMs":5}}],"deny":["text"],"flagged":[{"pubky":"text","hits":5}],"inviteCodes":[{"codeHash":"text","expiresAtMs":5,"maxUses":5,"uses":5,"writtenBy":"text"}]},
  {"peers":[],"deny":[],"flagged":[],"inviteCodes":[]},
] as const satisfies readonly AllowList[];

export const allowedPeers = [
  {"pubky":"text","kept":true,"reply":{"origin":{"kind":"App","appId":"text"},"atMs":5,"lastUsedMs":5}},
  {"pubky":"text","kept":false,"reply":null},
] as const satisfies readonly AllowedPeer[];

export const replyGrants = [
  {"origin":{"kind":"App","appId":"text"},"atMs":5,"lastUsedMs":5},
  {"origin":{"kind":"Invite","codeHash":"text"},"atMs":"9007199254740992","lastUsedMs":"9007199254740992"},
  {"origin":{"kind":"App","appId":"text"},"atMs":5,"lastUsedMs":null},
] as const satisfies readonly ReplyGrant[];

export const replyOrigins = [
  {"kind":"App","appId":"text"},
  {"kind":"Invite","codeHash":"text"},
] as const satisfies readonly ReplyOrigin[];

export const flaggedSenders = [
  {"pubky":"text","hits":5},
  {"pubky":"text","hits":"9007199254740992"},
] as const satisfies readonly FlaggedSender[];

export const inviteCodeStatuses = [
  {"codeHash":"text","expiresAtMs":5,"maxUses":5,"uses":5,"writtenBy":"text"},
  {"codeHash":"text","expiresAtMs":"9007199254740992","maxUses":"9007199254740992","uses":"9007199254740992","writtenBy":"text"},
] as const satisfies readonly InviteCodeStatus[];

export const oneTimeRequestLists = [
  {"entries":[{"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":"text","proposalExpiresAtMs":5,"createdAtMs":5,"paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":"text","status":"Open","stopReason":"text","stoppedBy":"Payer","held":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"manualOnly":true,"divergent":true,"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"},"allowance":"text","proofJson":"text"}],"leftOut":5,"notLoaded":5,"complete":true},
  {"entries":[],"leftOut":"9007199254740992","notLoaded":"9007199254740992","complete":false},
] as const satisfies readonly ActivityList<OneTimeRequest>[];

export const oneTimeRequests = [
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":"text","proposalExpiresAtMs":5,"createdAtMs":5,"paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":"text","status":"Open","stopReason":"text","stoppedBy":"Payer","held":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"manualOnly":true,"divergent":true,"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"},"allowance":"text","proofJson":"text"},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":null,"proposalExpiresAtMs":"9007199254740992","createdAtMs":"9007199254740992","paymentDeadlineMs":"9007199254740992","acceptedEndpointIdentifiers":[],"conversion":{"kind":"PerPeriod"},"metadataJson":null,"status":"BeingPaidHere","stopReason":null,"stoppedBy":"Payee","held":null,"manualOnly":false,"divergent":false,"receipt":null,"allowance":null,"proofJson":null},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":"text","proposalExpiresAtMs":null,"createdAtMs":5,"paymentDeadlineMs":null,"acceptedEndpointIdentifiers":null,"conversion":null,"metadataJson":"text","status":"BeingHandledByOtherWallet","stopReason":"text","stoppedBy":null,"held":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"manualOnly":true,"divergent":true,"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"},"allowance":"text","proofJson":"text"},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":null,"proposalExpiresAtMs":5,"createdAtMs":"9007199254740992","paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":null,"status":"MayBePaid","stopReason":null,"stoppedBy":"Payer","held":null,"manualOnly":false,"divergent":false,"receipt":null,"allowance":null,"proofJson":null},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":"text","proposalExpiresAtMs":"9007199254740992","createdAtMs":5,"paymentDeadlineMs":"9007199254740992","acceptedEndpointIdentifiers":[],"conversion":{"kind":"PerPeriod"},"metadataJson":"text","status":"Paid","stopReason":"text","stoppedBy":"Payee","held":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"manualOnly":true,"divergent":true,"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"},"allowance":"text","proofJson":"text"},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":null,"proposalExpiresAtMs":null,"createdAtMs":"9007199254740992","paymentDeadlineMs":null,"acceptedEndpointIdentifiers":null,"conversion":null,"metadataJson":null,"status":"Rejected","stopReason":null,"stoppedBy":null,"held":null,"manualOnly":false,"divergent":false,"receipt":null,"allowance":null,"proofJson":null},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":"text","proposalExpiresAtMs":5,"createdAtMs":5,"paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":"text","status":"Cancelled","stopReason":"text","stoppedBy":"Payer","held":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"manualOnly":true,"divergent":true,"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"},"allowance":"text","proofJson":"text"},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":null,"proposalExpiresAtMs":"9007199254740992","createdAtMs":"9007199254740992","paymentDeadlineMs":"9007199254740992","acceptedEndpointIdentifiers":[],"conversion":{"kind":"PerPeriod"},"metadataJson":null,"status":"Expired","stopReason":null,"stoppedBy":"Payee","held":null,"manualOnly":false,"divergent":false,"receipt":null,"allowance":null,"proofJson":null},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":"text","proposalExpiresAtMs":null,"createdAtMs":5,"paymentDeadlineMs":null,"acceptedEndpointIdentifiers":null,"conversion":null,"metadataJson":"text","status":"Held","stopReason":"text","stoppedBy":null,"held":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"manualOnly":true,"divergent":true,"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"},"allowance":"text","proofJson":"text"},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":null,"proposalExpiresAtMs":5,"createdAtMs":"9007199254740992","paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":null,"status":"Unrecorded","stopReason":null,"stoppedBy":"Payer","held":null,"manualOnly":false,"divergent":false,"receipt":null,"allowance":null,"proofJson":null},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":"text","proposalExpiresAtMs":"9007199254740992","createdAtMs":5,"paymentDeadlineMs":"9007199254740992","acceptedEndpointIdentifiers":[],"conversion":{"kind":"PerPeriod"},"metadataJson":"text","status":"Blocked","stopReason":"text","stoppedBy":"Payee","held":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"manualOnly":true,"divergent":true,"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"},"allowance":"text","proofJson":"text"},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":null,"proposalExpiresAtMs":null,"createdAtMs":"9007199254740992","paymentDeadlineMs":null,"acceptedEndpointIdentifiers":null,"conversion":null,"metadataJson":null,"status":"Divergent","stopReason":null,"stoppedBy":null,"held":null,"manualOnly":false,"divergent":false,"receipt":null,"allowance":null,"proofJson":null},
  {"id":{"payee":"text","requestHash":"text"},"record":"text","amount":{"asset":"text","value":"text"},"paymentReference":"text","label":"text","proposalExpiresAtMs":5,"createdAtMs":5,"paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":"text","status":"Other","stopReason":"text","stoppedBy":"Payer","held":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"manualOnly":true,"divergent":true,"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"},"allowance":"text","proofJson":"text"},
] as const satisfies readonly OneTimeRequest[];

export const requestConversions = [
  {"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},
  {"kind":"Fixed","rates":[]},
  {"kind":"PerPeriod"},
] as const satisfies readonly RequestConversion[];

export const shownDestinations = [
  {"appId":"text","identifier":"text","payload":"text","payloadHash":"text","amount":{"asset":"text","value":"text"},"publicEndpoints":true,"confirmations":[{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}]},
  {"appId":"text","identifier":"text","payload":"text","payloadHash":"text","amount":{"asset":"text","value":"text"},"publicEndpoints":false,"confirmations":[]},
] as const satisfies readonly ShownDestination[];

export const paymentResults = [
  {"outcome":{"kind":"Paid","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","proofMessageId":"text","paid":"Yes"},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"outcome":{"kind":"Paid","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","proofMessageId":null,"paid":"Yes"},"publicFailures":[]},
  {"outcome":{"kind":"PaidUnreported","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Yes"},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"outcome":{"kind":"PaidOutcomeUnwritten","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Yes"},"publicFailures":[]},
  {"outcome":{"kind":"RecordHeld","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Yes"},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"outcome":{"kind":"RecordDivergent","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","record":"AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI","paid":"Yes"},"publicFailures":[]},
  {"outcome":{"kind":"Pending","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Maybe"},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"outcome":{"kind":"Uncertain","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Maybe"},"publicFailures":[]},
  {"outcome":{"kind":"Resolved","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Maybe"},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"outcome":{"kind":"Other","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Maybe"},"publicFailures":[]},
  {"outcome":{"kind":"Failed","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","reason":"text","paid":"No"},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
] as const satisfies readonly PaymentResult[];

export const paymentErrors = [
  {"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"kind":"NotJoined","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":"9007199254740992","quotaLimit":"sender_share","settlementBucket":null,"settlementWarning":"OutcomeUnknown","keptBatch":null,"refusal":null,"publicFailures":[]},
  {"kind":"EnrollmentUnavailable","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":null,"quotaLimit":"storage","settlementBucket":23,"settlementWarning":null,"keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"kind":"EnrollmentConflict","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":5,"quotaLimit":"record_keys","settlementBucket":null,"settlementWarning":"Failed","keptBatch":null,"refusal":null,"publicFailures":[]},
  {"kind":"ApprovalRefused","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":"9007199254740992","quotaLimit":"claims","settlementBucket":23,"settlementWarning":"OutcomeUnknown","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"kind":"RandomUnavailable","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":null,"quotaLimit":"claim_share","settlementBucket":null,"settlementWarning":null,"keptBatch":null,"refusal":null,"publicFailures":[]},
  {"kind":"Storage","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"attempts","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"kind":"Closed","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":"9007199254740992","quotaLimit":"open_attempts","settlementBucket":null,"settlementWarning":"OutcomeUnknown","keptBatch":null,"refusal":null,"publicFailures":[]},
  {"kind":"Reentrant","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":null,"quotaLimit":"kept_peers","settlementBucket":23,"settlementWarning":null,"keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"kind":"PaymentMethodWithoutLookup","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":5,"quotaLimit":"reply_peers","settlementBucket":null,"settlementWarning":"Failed","keptBatch":null,"refusal":null,"publicFailures":[]},
  {"kind":"NeedsUser","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":"9007199254740992","quotaLimit":"deny","settlementBucket":23,"settlementWarning":"OutcomeUnknown","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"kind":"RetryLater","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":null,"quotaLimit":"invite_codes","settlementBucket":null,"settlementWarning":null,"keptBatch":null,"refusal":null,"publicFailures":[]},
  {"kind":"OutcomeUnknown","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"connect_requests","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"kind":"NotSent","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":"9007199254740992","quotaLimit":null,"settlementBucket":null,"settlementWarning":"OutcomeUnknown","keptBatch":null,"refusal":null,"publicFailures":[]},
  {"kind":"Permanent","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":null,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":null,"keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"publicFailures":[{"appId":"text","kind":"Homeserver"}]},
  {"kind":"Recovery","code":null,"context":"text","field":null,"serviceCode":null,"retryAfterMs":5,"quotaLimit":"sender_share","settlementBucket":null,"settlementWarning":"Failed","keptBatch":null,"refusal":null,"publicFailures":[]},
] as const satisfies readonly PaymentError[];

export const publicEndpointFailures = [
  {"appId":"text","kind":"Homeserver"},
  {"appId":"text","kind":"Refused"},
  {"appId":"text","kind":"Expired"},
  {"appId":"text","kind":"OverBound"},
  {"appId":"text","kind":"Other"},
] as const satisfies readonly PublicEndpointFailure[];

export const paymentEntries = [
  {"attemptId":"text","obligation":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"allowance":"text","amount":{"asset":"text","value":"text"},"endpoint":"text","stage":"Recorded","commitPending":true,"restored":true,"paidByMethod":true,"proofJson":"text","recordHeld":true,"paid":{"asset":"text","value":"text"},"rate":{"asset":"text","value":"text"},"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"}},
  {"attemptId":"text","obligation":"text","payee":"text","requestHash":null,"period":null,"allowance":null,"amount":{"asset":"text","value":"text"},"endpoint":"text","stage":"Attempted","commitPending":false,"restored":false,"paidByMethod":false,"proofJson":null,"recordHeld":false,"paid":null,"rate":null,"receipt":null},
  {"attemptId":"text","obligation":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"allowance":"text","amount":{"asset":"text","value":"text"},"endpoint":"text","stage":"Paying","commitPending":true,"restored":true,"paidByMethod":true,"proofJson":"text","recordHeld":true,"paid":{"asset":"text","value":"text"},"rate":{"asset":"text","value":"text"},"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"}},
  {"attemptId":"text","obligation":"text","payee":"text","requestHash":null,"period":null,"allowance":null,"amount":{"asset":"text","value":"text"},"endpoint":"text","stage":"RailPaid","commitPending":false,"restored":false,"paidByMethod":false,"proofJson":null,"recordHeld":false,"paid":null,"rate":null,"receipt":null},
  {"attemptId":"text","obligation":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"allowance":"text","amount":{"asset":"text","value":"text"},"endpoint":"text","stage":"RailFailed","commitPending":true,"restored":true,"paidByMethod":true,"proofJson":"text","recordHeld":true,"paid":{"asset":"text","value":"text"},"rate":{"asset":"text","value":"text"},"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"}},
  {"attemptId":"text","obligation":"text","payee":"text","requestHash":null,"period":null,"allowance":null,"amount":{"asset":"text","value":"text"},"endpoint":"text","stage":"AcceptanceOwed","commitPending":false,"restored":false,"paidByMethod":false,"proofJson":null,"recordHeld":false,"paid":null,"rate":null,"receipt":null},
  {"attemptId":"text","obligation":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"allowance":"text","amount":{"asset":"text","value":"text"},"endpoint":"text","stage":"Finished","commitPending":true,"restored":true,"paidByMethod":true,"proofJson":"text","recordHeld":true,"paid":{"asset":"text","value":"text"},"rate":{"asset":"text","value":"text"},"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"}},
  {"attemptId":"text","obligation":"text","payee":"text","requestHash":null,"period":null,"allowance":null,"amount":{"asset":"text","value":"text"},"endpoint":"text","stage":"Abandoned","commitPending":false,"restored":false,"paidByMethod":false,"proofJson":null,"recordHeld":false,"paid":null,"rate":null,"receipt":null},
  {"attemptId":"text","obligation":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"allowance":"text","amount":{"asset":"text","value":"text"},"endpoint":"text","stage":"Other","commitPending":true,"restored":true,"paidByMethod":true,"proofJson":"text","recordHeld":true,"paid":{"asset":"text","value":"text"},"rate":{"asset":"text","value":"text"},"receipt":{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"}},
] as const satisfies readonly PaymentEntry[];

export const receiptLists = [
  {"entries":[{"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"}],"leftOut":5,"notLoaded":5,"complete":true},
  {"entries":[],"leftOut":"9007199254740992","notLoaded":"9007199254740992","complete":false},
] as const satisfies readonly ActivityList<Receipt>[];

export const receipts = [
  {"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":5,"paymentReference":"text","metadataJson":"text"},
  {"record":"text","payee":"text","requestHash":null,"period":null,"attemptId":"text","messageId":"text","acceptedAtMs":"9007199254740992","paymentReference":null,"metadataJson":null},
  {"record":"text","payee":"text","requestHash":"text","period":{"startsAt":5,"endsAt":5},"attemptId":"text","messageId":"text","acceptedAtMs":null,"paymentReference":"text","metadataJson":"text"},
] as const satisfies readonly Receipt[];

export const endpointCandidates = [
  {"id":2,"identifier":"text","payload":"text","source":"Request","paidFor":"Request"},
  {"id":2,"identifier":"text","payload":"text","source":"PeriodDetails","paidFor":"BillingPeriod"},
  {"id":2,"identifier":"text","payload":"text","source":"PrivatePaymentList","paidFor":"Unrequested"},
  {"id":2,"identifier":"text","payload":"text","source":"Public","paidFor":"Request"},
] as const satisfies readonly EndpointCandidate[];

export const methodPayments = [
  {"payer":"text","payee":"text","identifier":"text","payload":"text","amount":{"asset":"text","value":"text"},"attemptId":"text","paymentReference":"text","userStarted":true,"allowanceRecordKey":"text"},
  {"payer":"text","payee":"text","identifier":"text","payload":"text","amount":{"asset":"text","value":"text"},"attemptId":"text","paymentReference":null,"userStarted":false,"allowanceRecordKey":null},
] as const satisfies readonly MethodPayment[];

export const methodProofs = [
  {"payer":"text","payee":"text","identifier":"text","payload":"text","amount":{"asset":"text","value":"text"},"paidFor":"Request","attemptId":"text","proofJson":"text"},
  {"payer":"text","payee":"text","identifier":"text","payload":null,"amount":{"asset":"text","value":"text"},"paidFor":"BillingPeriod","attemptId":"text","proofJson":"text"},
  {"payer":"text","payee":"text","identifier":"text","payload":"text","amount":{"asset":"text","value":"text"},"paidFor":"Unrequested","attemptId":"text","proofJson":"text"},
] as const satisfies readonly MethodProof[];

export const sentRequests = [
  {"messageId":"text","delivery":{"kind":"Kept","batchId":"text"},"request":{"payee":"text","requestHash":"text"}},
  {"messageId":"text","delivery":{"kind":"Queued","tries":5,"lastError":"text"},"request":null},
  {"messageId":"text","delivery":{"kind":"WaitingForAdmission","sinceMs":5,"tries":5},"request":{"payee":"text","requestHash":"text"}},
  {"messageId":"text","delivery":{"kind":"CertificateNotCurrent","sinceMs":5,"tries":5},"request":null},
  {"messageId":"text","delivery":{"kind":"Accepted","acceptedAtMs":5},"request":{"payee":"text","requestHash":"text"}},
  {"messageId":"text","delivery":{"kind":"Failed","reason":"text","failedAtMs":5},"request":null},
  {"messageId":"text","delivery":{"kind":"Other"},"request":{"payee":"text","requestHash":"text"}},
] as const satisfies readonly SentRequest[];

export const payeeActivityLists = [
  {"entries":[{"record":"text","payer":"text","requestHash":"text","paymentReference":"text","destination":{"kind":"Endpoints","endpoints":[{"identifier":"text","payload":"text"}]},"amount":{"asset":"text","value":"text"},"label":"text","attemptId":"text","status":"Requested","stopReason":"text","stoppedBy":"Payer","divergent":true,"createdAtMs":5,"acceptanceCreatedAtMs":5,"proposalExpiresAtMs":5,"paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":"text"}],"leftOut":5,"notLoaded":5,"complete":true,"recurringLeftOut":5},
  {"entries":[],"leftOut":"9007199254740992","notLoaded":"9007199254740992","complete":false,"recurringLeftOut":"9007199254740992"},
] as const satisfies readonly PayeeActivityList[];

export const payeeRequests = [
  {"record":"text","payer":"text","requestHash":"text","paymentReference":"text","destination":{"kind":"Endpoints","endpoints":[{"identifier":"text","payload":"text"}]},"amount":{"asset":"text","value":"text"},"label":"text","attemptId":"text","status":"Requested","stopReason":"text","stoppedBy":"Payer","divergent":true,"createdAtMs":5,"acceptanceCreatedAtMs":5,"proposalExpiresAtMs":5,"paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":"text"},
  {"record":"text","payer":"text","requestHash":null,"paymentReference":null,"destination":{"kind":"RequiredApp","appId":"text"},"amount":null,"label":null,"attemptId":null,"status":"Accepted","stopReason":null,"stoppedBy":"Payee","divergent":false,"createdAtMs":"9007199254740992","acceptanceCreatedAtMs":"9007199254740992","proposalExpiresAtMs":"9007199254740992","paymentDeadlineMs":"9007199254740992","acceptedEndpointIdentifiers":[],"conversion":{"kind":"PerPeriod"},"metadataJson":null},
  {"record":"text","payer":"text","requestHash":"text","paymentReference":"text","destination":{"kind":"Any"},"amount":{"asset":"text","value":"text"},"label":"text","attemptId":"text","status":"Rejected","stopReason":"text","stoppedBy":null,"divergent":true,"createdAtMs":null,"acceptanceCreatedAtMs":null,"proposalExpiresAtMs":null,"paymentDeadlineMs":null,"acceptedEndpointIdentifiers":null,"conversion":null,"metadataJson":"text"},
  {"record":"text","payer":"text","requestHash":null,"paymentReference":null,"destination":null,"amount":null,"label":null,"attemptId":null,"status":"Cancelled","stopReason":null,"stoppedBy":"Payer","divergent":false,"createdAtMs":5,"acceptanceCreatedAtMs":5,"proposalExpiresAtMs":5,"paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":null},
  {"record":"text","payer":"text","requestHash":"text","paymentReference":"text","destination":{"kind":"Endpoints","endpoints":[{"identifier":"text","payload":"text"}]},"amount":{"asset":"text","value":"text"},"label":"text","attemptId":"text","status":"ProofReceived","stopReason":"text","stoppedBy":"Payee","divergent":true,"createdAtMs":"9007199254740992","acceptanceCreatedAtMs":"9007199254740992","proposalExpiresAtMs":"9007199254740992","paymentDeadlineMs":"9007199254740992","acceptedEndpointIdentifiers":[],"conversion":{"kind":"PerPeriod"},"metadataJson":"text"},
  {"record":"text","payer":"text","requestHash":null,"paymentReference":null,"destination":{"kind":"RequiredApp","appId":"text"},"amount":null,"label":null,"attemptId":null,"status":"Receipted","stopReason":null,"stoppedBy":null,"divergent":false,"createdAtMs":null,"acceptanceCreatedAtMs":null,"proposalExpiresAtMs":null,"paymentDeadlineMs":null,"acceptedEndpointIdentifiers":null,"conversion":null,"metadataJson":null},
  {"record":"text","payer":"text","requestHash":"text","paymentReference":"text","destination":{"kind":"Any"},"amount":{"asset":"text","value":"text"},"label":"text","attemptId":"text","status":"Other","stopReason":"text","stoppedBy":"Payer","divergent":true,"createdAtMs":5,"acceptanceCreatedAtMs":5,"proposalExpiresAtMs":5,"paymentDeadlineMs":5,"acceptedEndpointIdentifiers":["text"],"conversion":{"kind":"Fixed","rates":[{"asset":"text","value":"text"}]},"metadataJson":"text"},
] as const satisfies readonly PayeeRequest[];

export const requestDestinations = [
  {"kind":"Endpoints","endpoints":[{"identifier":"text","payload":"text"}]},
  {"kind":"Endpoints","endpoints":[]},
  {"kind":"RequiredApp","appId":"text"},
  {"kind":"Any"},
] as const satisfies readonly RequestDestination[];

export const requestEndpoints = [
  {"identifier":"text","payload":"text"},
] as const satisfies readonly RequestEndpoint[];

export const retainedReceipts = [
  {"record":"text","receipt":{"messageId":"text","sender":"text","certificateBody":"text","certificateSignature":"text","plaintext":"text","acceptedAtMs":5}},
] as const satisfies readonly RetainedReceipt[];

export const signedReceipts = [
  {"messageId":"text","sender":"text","certificateBody":"text","certificateSignature":"text","plaintext":"text","acceptedAtMs":5},
  {"messageId":"text","sender":"text","certificateBody":"text","certificateSignature":"text","plaintext":"text","acceptedAtMs":"9007199254740992"},
  {"messageId":"text","sender":"text","certificateBody":"text","certificateSignature":"text","plaintext":"text","acceptedAtMs":null},
] as const satisfies readonly SignedReceipt[];

export const walletEvents = [
  {"id":"text","family":"Inbox","kind":"MessageReceived","receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"seq":5,"messageKind":"text","msgId":"text","sender":"text"},
  {"id":null,"family":"Inbox","kind":"MessageReceived","receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"seq":"9007199254740992","messageKind":"text","msgId":"text","sender":"text"},
  {"id":"text","family":"Inbox","kind":"MessageDropped"},
  {"id":null,"family":"Inbox","kind":"MessageDropped"},
  {"id":"text","family":"Inbox","kind":"Duplicate"},
  {"id":null,"family":"Inbox","kind":"Duplicate"},
  {"id":"text","family":"Inbox","kind":"Held"},
  {"id":null,"family":"Inbox","kind":"Held"},
  {"id":"text","family":"Inbox","kind":"ProtocolDeferred","seq":5,"storedId":5,"protocol":"text","reason":"text"},
  {"id":null,"family":"Inbox","kind":"ProtocolDeferred","seq":"9007199254740992","storedId":"9007199254740992","protocol":"text","reason":"text"},
  {"id":"text","family":"Inbox","kind":"ProtocolDeferred","seq":5,"storedId":null,"protocol":"text","reason":"text"},
  {"id":"text","family":"Inbox","kind":"StoreFailing","seq":5,"storedId":5,"reads":2,"sinceMs":5,"failure":{"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},"ofEntry":true}},
  {"id":null,"family":"Inbox","kind":"StoreFailing","seq":"9007199254740992","storedId":"9007199254740992","reads":2,"sinceMs":"9007199254740992","failure":{"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},"ofEntry":true}},
  {"id":"text","family":"Inbox","kind":"StoreFailing","seq":5,"storedId":null,"reads":2,"sinceMs":5,"failure":{"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},"ofEntry":true}},
  {"id":"text","family":"Inbox","kind":"Parked"},
  {"id":null,"family":"Inbox","kind":"Parked"},
  {"id":"text","family":"Inbox","kind":"EffectRefused"},
  {"id":null,"family":"Inbox","kind":"EffectRefused"},
  {"id":"text","family":"Inbox","kind":"EffectUncertain"},
  {"id":null,"family":"Inbox","kind":"EffectUncertain"},
  {"id":"text","family":"Inbox","kind":"ReleasedDuplicate"},
  {"id":null,"family":"Inbox","kind":"ReleasedDuplicate"},
  {"id":"text","family":"Inbox","kind":"StoredEntryDropped","storedId":5,"seq":5,"generation":5,"sender":"text","acceptedAtMs":5,"reason":{"kind":"Age"},"waiting":{"kind":"Sender"},"message":{"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},"senderVerified":true,"receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"noticeId":"text"},
  {"id":null,"family":"Inbox","kind":"StoredEntryDropped","storedId":"9007199254740992","seq":"9007199254740992","generation":"9007199254740992","sender":"text","acceptedAtMs":"9007199254740992","reason":{"kind":"PerSender"},"waiting":{"kind":"Key","dataEpoch":5},"message":{"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},"senderVerified":false,"receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"noticeId":"text"},
  {"id":"text","family":"Inbox","kind":"StoredEntryDropped","storedId":5,"seq":5,"generation":5,"sender":"text","acceptedAtMs":5,"reason":{"kind":"Total"},"waiting":{"kind":"Admission"},"message":{"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},"senderVerified":true,"receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"noticeId":"text"},
  {"id":null,"family":"Inbox","kind":"StoredEntryDropped","storedId":"9007199254740992","seq":"9007199254740992","generation":"9007199254740992","sender":"text","acceptedAtMs":"9007199254740992","reason":{"kind":"Rules","check":1},"waiting":{"kind":"Sender"},"message":{"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},"senderVerified":false,"receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"noticeId":"text"},
  {"id":"text","family":"Inbox","kind":"StoredEntryDropped","storedId":5,"seq":5,"generation":5,"sender":"text","acceptedAtMs":5,"reason":{"kind":"Other"},"waiting":{"kind":"Key","dataEpoch":5},"message":{"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},"senderVerified":true,"receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"noticeId":"text"},
  {"id":"text","family":"Inbox","kind":"Unparked"},
  {"id":null,"family":"Inbox","kind":"Unparked"},
  {"id":"text","family":"Inbox","kind":"Unopenable"},
  {"id":null,"family":"Inbox","kind":"Unopenable"},
  {"id":"text","family":"Inbox","kind":"Unreadable"},
  {"id":null,"family":"Inbox","kind":"Unreadable"},
  {"id":"text","family":"Inbox","kind":"OwedCallHeld"},
  {"id":null,"family":"Inbox","kind":"OwedCallHeld"},
  {"id":"text","family":"Inbox","kind":"HeldCursorAhead"},
  {"id":null,"family":"Inbox","kind":"HeldCursorAhead"},
  {"id":"text","family":"Inbox","kind":"Missed"},
  {"id":null,"family":"Inbox","kind":"Missed"},
  {"id":"text","family":"Inbox","kind":"ContinuityUnverified"},
  {"id":null,"family":"Inbox","kind":"ContinuityUnverified"},
  {"id":"text","family":"Delivery","kind":"MessageAccepted"},
  {"id":null,"family":"Delivery","kind":"MessageAccepted"},
  {"id":"text","family":"Delivery","kind":"MessageUndelivered","msgId":"text","resend":true},
  {"id":null,"family":"Delivery","kind":"MessageUndelivered","msgId":"text","resend":false},
  {"id":"text","family":"Delivery","kind":"DeliveryUnknown","msgId":"text"},
  {"id":null,"family":"Delivery","kind":"DeliveryUnknown","msgId":"text"},
  {"id":"text","family":"Delivery","kind":"UnreachableApp"},
  {"id":null,"family":"Delivery","kind":"UnreachableApp"},
  {"id":"text","family":"Delivery","kind":"ResendAfterLoss"},
  {"id":null,"family":"Delivery","kind":"ResendAfterLoss"},
  {"id":"text","family":"Delivery","kind":"KeptBatchApplied"},
  {"id":null,"family":"Delivery","kind":"KeptBatchApplied"},
  {"id":"text","family":"Delivery","kind":"KeptBatchSignedAgain"},
  {"id":null,"family":"Delivery","kind":"KeptBatchSignedAgain"},
  {"id":"text","family":"Delivery","kind":"KeptBatchesWaiting","kept":5,"code":"text"},
  {"id":null,"family":"Delivery","kind":"KeptBatchesWaiting","kept":"9007199254740992","code":null},
  {"id":"text","family":"Delivery","kind":"KeptBatchDropped","batchId":"text"},
  {"id":null,"family":"Delivery","kind":"KeptBatchDropped","batchId":"text"},
  {"id":"text","family":"Delivery","kind":"BatchRefused","batchId":"text","code":"text"},
  {"id":null,"family":"Delivery","kind":"BatchRefused","batchId":"text","code":"text"},
  {"id":"text","family":"Delivery","kind":"LocalWritesRefused"},
  {"id":null,"family":"Delivery","kind":"LocalWritesRefused"},
  {"id":"text","family":"Delivery","kind":"PushRegistered"},
  {"id":null,"family":"Delivery","kind":"PushRegistered"},
  {"id":"text","family":"Delivery","kind":"PushRemoved"},
  {"id":null,"family":"Delivery","kind":"PushRemoved"},
  {"id":"text","family":"Record","kind":"RecordChanged"},
  {"id":null,"family":"Record","kind":"RecordChanged"},
  {"id":"text","family":"Record","kind":"WriteNotTaken"},
  {"id":null,"family":"Record","kind":"WriteNotTaken"},
  {"id":"text","family":"Record","kind":"RecordShownOlder"},
  {"id":null,"family":"Record","kind":"RecordShownOlder"},
  {"id":"text","family":"Record","kind":"WriteFlagged","key":"text","writer":"text","reason":"text"},
  {"id":null,"family":"Record","kind":"WriteFlagged","key":"text","writer":"text","reason":"text"},
  {"id":"text","family":"Record","kind":"RecordUncheckable"},
  {"id":null,"family":"Record","kind":"RecordUncheckable"},
  {"id":"text","family":"Record","kind":"SeenMarksIncomplete","protocol":"text"},
  {"id":null,"family":"Record","kind":"SeenMarksIncomplete","protocol":"text"},
  {"id":"text","family":"Record","kind":"RecordDivergent"},
  {"id":null,"family":"Record","kind":"RecordDivergent"},
  {"id":"text","family":"Record","kind":"PutBackWaits"},
  {"id":null,"family":"Record","kind":"PutBackWaits"},
  {"id":"text","family":"Record","kind":"PutBackRefused"},
  {"id":null,"family":"Record","kind":"PutBackRefused"},
  {"id":"text","family":"Record","kind":"ClaimChanged"},
  {"id":null,"family":"Record","kind":"ClaimChanged"},
  {"id":"text","family":"Record","kind":"ClaimPinDiffers"},
  {"id":null,"family":"Record","kind":"ClaimPinDiffers"},
  {"id":"text","family":"Record","kind":"AttemptDropped"},
  {"id":null,"family":"Record","kind":"AttemptDropped"},
  {"id":"text","family":"Record","kind":"AttemptNotHeld"},
  {"id":null,"family":"Record","kind":"AttemptNotHeld"},
  {"id":"text","family":"Key","kind":"Rotated"},
  {"id":null,"family":"Key","kind":"Rotated"},
  {"id":"text","family":"Key","kind":"RotationLost"},
  {"id":null,"family":"Key","kind":"RotationLost"},
  {"id":"text","family":"Key","kind":"KeysDeleted"},
  {"id":null,"family":"Key","kind":"KeysDeleted"},
  {"id":"text","family":"Key","kind":"AwaitingDeviceSync"},
  {"id":null,"family":"Key","kind":"AwaitingDeviceSync"},
  {"id":"text","family":"Key","kind":"AwaitingKeys"},
  {"id":null,"family":"Key","kind":"AwaitingKeys"},
  {"id":"text","family":"Key","kind":"ReopeningOwed"},
  {"id":null,"family":"Key","kind":"ReopeningOwed"},
  {"id":"text","family":"Key","kind":"KeysThrough"},
  {"id":null,"family":"Key","kind":"KeysThrough"},
  {"id":"text","family":"Key","kind":"BundlePartSkipped"},
  {"id":null,"family":"Key","kind":"BundlePartSkipped"},
  {"id":"text","family":"Key","kind":"FullBundleRequested"},
  {"id":null,"family":"Key","kind":"FullBundleRequested"},
  {"id":"text","family":"Key","kind":"ListingWaitsForKey"},
  {"id":null,"family":"Key","kind":"ListingWaitsForKey"},
  {"id":"text","family":"Key","kind":"ReceiveKeyRolledBack"},
  {"id":null,"family":"Key","kind":"ReceiveKeyRolledBack"},
  {"id":"text","family":"Key","kind":"KeysDestroyed"},
  {"id":null,"family":"Key","kind":"KeysDestroyed"},
  {"id":"text","family":"Account","kind":"Alarm","value":{"kind":"Rollback","reason":"text"}},
  {"id":null,"family":"Account","kind":"Alarm","value":{"kind":"ProtocolRollback","protocol":"text","reason":"text"}},
  {"id":"text","family":"Account","kind":"Alarm","value":{"kind":"Equivocation","version":5}},
  {"id":null,"family":"Account","kind":"Alarm","value":{"kind":"IdentityRollback","reason":"text"}},
  {"id":"text","family":"Account","kind":"Alarm","value":{"kind":"ServiceTimeBackwards","highest":5,"signed":5}},
  {"id":null,"family":"Account","kind":"Alarm","value":{"kind":"Other"}},
  {"id":"text","family":"Account","kind":"AlarmEnded","alarm":{"kind":"Rollback","reason":"text"},"generation":5},
  {"id":null,"family":"Account","kind":"AlarmEnded","alarm":{"kind":"ProtocolRollback","protocol":"text","reason":"text"},"generation":"9007199254740992"},
  {"id":"text","family":"Account","kind":"AlarmEnded","alarm":{"kind":"Equivocation","version":5},"generation":5},
  {"id":null,"family":"Account","kind":"AlarmEnded","alarm":{"kind":"IdentityRollback","reason":"text"},"generation":"9007199254740992"},
  {"id":"text","family":"Account","kind":"AlarmEnded","alarm":{"kind":"ServiceTimeBackwards","highest":5,"signed":5},"generation":5},
  {"id":null,"family":"Account","kind":"AlarmEnded","alarm":{"kind":"Other"},"generation":"9007199254740992"},
  {"id":"text","family":"Account","kind":"RegisteredElsewhere","n":5,"atMs":5},
  {"id":null,"family":"Account","kind":"RegisteredElsewhere","n":"9007199254740992","atMs":"9007199254740992"},
  {"id":"text","family":"Account","kind":"RegisteredElsewhere","n":5,"atMs":null},
  {"id":"text","family":"Account","kind":"IdentityUpdated"},
  {"id":null,"family":"Account","kind":"IdentityUpdated"},
  {"id":"text","family":"Account","kind":"RenewalSeen"},
  {"id":null,"family":"Account","kind":"RenewalSeen"},
  {"id":"text","family":"Account","kind":"CertificateTaken"},
  {"id":null,"family":"Account","kind":"CertificateTaken"},
  {"id":"text","family":"Account","kind":"MemberDropped"},
  {"id":null,"family":"Account","kind":"MemberDropped"},
  {"id":"text","family":"Account","kind":"MemberChanged"},
  {"id":null,"family":"Account","kind":"MemberChanged"},
  {"id":"text","family":"Account","kind":"CertificateRefused","issuedAt":5,"refusal":{"kind":"UnownedRoot","value":"text"}},
  {"id":null,"family":"Account","kind":"CertificateRefused","issuedAt":"9007199254740992","refusal":{"kind":"Protocol","protocol":"text","reason":"text"}},
  {"id":"text","family":"Account","kind":"CertificateRefused","issuedAt":5,"refusal":{"kind":"Other"}},
  {"id":"text","family":"Account","kind":"RecordPublishFailed"},
  {"id":null,"family":"Account","kind":"RecordPublishFailed"},
  {"id":"text","family":"Account","kind":"RecordEditsHeld","protocols":["text"],"acceptsChanged":true},
  {"id":null,"family":"Account","kind":"RecordEditsHeld","protocols":[],"acceptsChanged":false},
  {"id":"text","family":"Account","kind":"RecordBaseUnread","cause":"EntryUnverified"},
  {"id":null,"family":"Account","kind":"RecordBaseUnread","cause":"CertificateRefused"},
  {"id":"text","family":"Account","kind":"RecordBaseUnread","cause":"OtherCertificate"},
  {"id":null,"family":"Account","kind":"RecordBaseUnread","cause":"Other"},
  {"id":"text","family":"Account","kind":"OwnRecordConflict"},
  {"id":null,"family":"Account","kind":"OwnRecordConflict"},
  {"id":"text","family":"Account","kind":"Removed"},
  {"id":null,"family":"Account","kind":"Removed"},
  {"id":"text","family":"Account","kind":"Left"},
  {"id":null,"family":"Account","kind":"Left"},
  {"id":"text","family":"Account","kind":"AccountGone"},
  {"id":null,"family":"Account","kind":"AccountGone"},
  {"id":"text","family":"Account","kind":"AccountBack"},
  {"id":null,"family":"Account","kind":"AccountBack"},
  {"id":"text","family":"Account","kind":"ClockSkew"},
  {"id":null,"family":"Account","kind":"ClockSkew"},
  {"id":"text","family":"Account","kind":"PeerEquivocation"},
  {"id":null,"family":"Account","kind":"PeerEquivocation"},
  {"id":"text","family":"Account","kind":"DenyListChangeRefused"},
  {"id":null,"family":"Account","kind":"DenyListChangeRefused"},
  {"id":"text","family":"Account","kind":"ListsUnverified","kept":5,"replies":5,"contributed":true,"leftOut":"Nothing"},
  {"id":null,"family":"Account","kind":"ListsUnverified","kept":"9007199254740992","replies":"9007199254740992","contributed":false,"leftOut":"KeptAndReplies"},
  {"id":"text","family":"Account","kind":"ListsUnverified","kept":5,"replies":5,"contributed":true,"leftOut":"Everything"},
  {"id":"text","family":"Account","kind":"ListsDiffer","added":5,"unverifiedKeptPeers":5,"withdrawnCodes":5},
  {"id":null,"family":"Account","kind":"ListsDiffer","added":"9007199254740992","unverifiedKeptPeers":"9007199254740992","withdrawnCodes":"9007199254740992"},
  {"id":"text","family":"Recovery","kind":"RecoveryRequired","notice":{"generation":5,"reason":"Behind","permanent":true,"firstSeenMs":5,"serviceTimeMs":5}},
  {"id":null,"family":"Recovery","kind":"RecoveryRequired","notice":{"generation":5,"reason":"Behind","permanent":true,"firstSeenMs":5,"serviceTimeMs":5}},
  {"id":"text","family":"Recovery","kind":"RecoveryNoticeCleared","generation":5},
  {"id":null,"family":"Recovery","kind":"RecoveryNoticeCleared","generation":"9007199254740992"},
  {"id":"text","family":"Recovery","kind":"BackupRefused"},
  {"id":null,"family":"Recovery","kind":"BackupRefused"},
  {"id":"text","family":"Recovery","kind":"RestoreLeftBehind","dutyEvents":5,"owedCalls":5,"recordEdits":5},
  {"id":null,"family":"Recovery","kind":"RestoreLeftBehind","dutyEvents":"9007199254740992","owedCalls":"9007199254740992","recordEdits":"9007199254740992"},
  {"id":"text","family":"Recovery","kind":"MessagesHeldAtRestore","held":5},
  {"id":null,"family":"Recovery","kind":"MessagesHeldAtRestore","held":"9007199254740992"},
  {"id":"text","family":"Recovery","kind":"ProviderChanged"},
  {"id":null,"family":"Recovery","kind":"ProviderChanged"},
  {"id":"text","family":"Recovery","kind":"ProviderFollowed"},
  {"id":null,"family":"Recovery","kind":"ProviderFollowed"},
  {"id":"text","family":"Recovery","kind":"ProviderChangeSuperseded"},
  {"id":null,"family":"Recovery","kind":"ProviderChangeSuperseded"},
  {"id":"text","family":"Recovery","kind":"Moved"},
  {"id":null,"family":"Recovery","kind":"Moved"},
  {"id":"text","family":"Recovery","kind":"MoveCancelled"},
  {"id":null,"family":"Recovery","kind":"MoveCancelled"},
  {"id":"text","family":"Recovery","kind":"ProviderLost"},
  {"id":null,"family":"Recovery","kind":"ProviderLost"},
  {"id":"text","family":"Recovery","kind":"ProviderRecovered"},
  {"id":null,"family":"Recovery","kind":"ProviderRecovered"},
  {"id":"text","family":"Recovery","kind":"RecoveryDenyListFull"},
  {"id":null,"family":"Recovery","kind":"RecoveryDenyListFull"},
  {"id":"text","family":"Recovery","kind":"EvidenceUploaded"},
  {"id":null,"family":"Recovery","kind":"EvidenceUploaded"},
  {"id":"text","family":"Recovery","kind":"EvidenceRefused"},
  {"id":null,"family":"Recovery","kind":"EvidenceRefused"},
  {"id":"text","family":"Other","kind":"Other"},
  {"id":null,"family":"Other","kind":"Other"},
] as const satisfies readonly WalletEvent[];

export const feedReads = [
  {"report":{"generation":5,"sequence":5,"stopped":true,"more":true,"heldCursor":{"kind":"Clean"},"sendersAwaited":5,"events":[{"id":"text","family":"Inbox","kind":"MessageReceived","receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"seq":5,"messageKind":"text","msgId":"text","sender":"text"},{"id":"text","family":"Inbox","kind":"MessageDropped"},{"id":"text","family":"Inbox","kind":"Duplicate"},{"id":"text","family":"Inbox","kind":"Held"},{"id":"text","family":"Inbox","kind":"ProtocolDeferred","seq":5,"storedId":5,"protocol":"text","reason":"text"},{"id":"text","family":"Inbox","kind":"StoreFailing","seq":5,"storedId":5,"reads":2,"sinceMs":5,"failure":{"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}},"ofEntry":true}},{"id":"text","family":"Inbox","kind":"Parked"},{"id":"text","family":"Inbox","kind":"EffectRefused"},{"id":"text","family":"Inbox","kind":"EffectUncertain"},{"id":"text","family":"Inbox","kind":"ReleasedDuplicate"},{"id":"text","family":"Inbox","kind":"StoredEntryDropped","storedId":5,"seq":5,"generation":5,"sender":"text","acceptedAtMs":5,"reason":{"kind":"Age"},"waiting":{"kind":"Sender"},"message":{"appId":"text","msgId":"text","kind":"text","hash":"text","certificateHash":"text"},"senderVerified":true,"receipt":{"entryId":"text","inviteCodeHash":"text","serviceKey":"text","readAtMs":5},"noticeId":"text"},{"id":"text","family":"Inbox","kind":"Unparked"},{"id":"text","family":"Inbox","kind":"Unopenable"},{"id":"text","family":"Inbox","kind":"Unreadable"},{"id":"text","family":"Inbox","kind":"OwedCallHeld"},{"id":"text","family":"Inbox","kind":"HeldCursorAhead"},{"id":"text","family":"Inbox","kind":"Missed"},{"id":"text","family":"Inbox","kind":"ContinuityUnverified"},{"id":"text","family":"Delivery","kind":"MessageAccepted"},{"id":"text","family":"Delivery","kind":"MessageUndelivered","msgId":"text","resend":true},{"id":"text","family":"Delivery","kind":"DeliveryUnknown","msgId":"text"},{"id":"text","family":"Delivery","kind":"UnreachableApp"},{"id":"text","family":"Delivery","kind":"ResendAfterLoss"},{"id":"text","family":"Delivery","kind":"KeptBatchApplied"},{"id":"text","family":"Delivery","kind":"KeptBatchSignedAgain"},{"id":"text","family":"Delivery","kind":"KeptBatchesWaiting","kept":5,"code":"text"},{"id":"text","family":"Delivery","kind":"KeptBatchDropped","batchId":"text"},{"id":"text","family":"Delivery","kind":"BatchRefused","batchId":"text","code":"text"},{"id":"text","family":"Delivery","kind":"LocalWritesRefused"},{"id":"text","family":"Delivery","kind":"PushRegistered"},{"id":"text","family":"Delivery","kind":"PushRemoved"},{"id":"text","family":"Record","kind":"RecordChanged"},{"id":"text","family":"Record","kind":"WriteNotTaken"},{"id":"text","family":"Record","kind":"RecordShownOlder"},{"id":"text","family":"Record","kind":"WriteFlagged","key":"text","writer":"text","reason":"text"},{"id":"text","family":"Record","kind":"RecordUncheckable"},{"id":"text","family":"Record","kind":"SeenMarksIncomplete","protocol":"text"},{"id":"text","family":"Record","kind":"RecordDivergent"},{"id":"text","family":"Record","kind":"PutBackWaits"},{"id":"text","family":"Record","kind":"PutBackRefused"},{"id":"text","family":"Record","kind":"ClaimChanged"},{"id":"text","family":"Record","kind":"ClaimPinDiffers"},{"id":"text","family":"Record","kind":"AttemptDropped"},{"id":"text","family":"Record","kind":"AttemptNotHeld"},{"id":"text","family":"Key","kind":"Rotated"},{"id":"text","family":"Key","kind":"RotationLost"},{"id":"text","family":"Key","kind":"KeysDeleted"},{"id":"text","family":"Key","kind":"AwaitingDeviceSync"},{"id":"text","family":"Key","kind":"AwaitingKeys"},{"id":"text","family":"Key","kind":"ReopeningOwed"},{"id":"text","family":"Key","kind":"KeysThrough"},{"id":"text","family":"Key","kind":"BundlePartSkipped"},{"id":"text","family":"Key","kind":"FullBundleRequested"},{"id":"text","family":"Key","kind":"ListingWaitsForKey"},{"id":"text","family":"Key","kind":"ReceiveKeyRolledBack"},{"id":"text","family":"Key","kind":"KeysDestroyed"},{"id":"text","family":"Account","kind":"Alarm","value":{"kind":"Rollback","reason":"text"}},{"id":"text","family":"Account","kind":"AlarmEnded","alarm":{"kind":"Rollback","reason":"text"},"generation":5},{"id":"text","family":"Account","kind":"RegisteredElsewhere","n":5,"atMs":5},{"id":"text","family":"Account","kind":"IdentityUpdated"},{"id":"text","family":"Account","kind":"RenewalSeen"},{"id":"text","family":"Account","kind":"CertificateTaken"},{"id":"text","family":"Account","kind":"MemberDropped"},{"id":"text","family":"Account","kind":"MemberChanged"},{"id":"text","family":"Account","kind":"CertificateRefused","issuedAt":5,"refusal":{"kind":"UnownedRoot","value":"text"}},{"id":"text","family":"Account","kind":"RecordPublishFailed"},{"id":"text","family":"Account","kind":"RecordEditsHeld","protocols":["text"],"acceptsChanged":true},{"id":"text","family":"Account","kind":"RecordBaseUnread","cause":"EntryUnverified"},{"id":"text","family":"Account","kind":"OwnRecordConflict"},{"id":"text","family":"Account","kind":"Removed"},{"id":"text","family":"Account","kind":"Left"},{"id":"text","family":"Account","kind":"AccountGone"},{"id":"text","family":"Account","kind":"AccountBack"},{"id":"text","family":"Account","kind":"ClockSkew"},{"id":"text","family":"Account","kind":"PeerEquivocation"},{"id":"text","family":"Account","kind":"DenyListChangeRefused"},{"id":"text","family":"Account","kind":"ListsUnverified","kept":5,"replies":5,"contributed":true,"leftOut":"Nothing"},{"id":"text","family":"Account","kind":"ListsDiffer","added":5,"unverifiedKeptPeers":5,"withdrawnCodes":5},{"id":"text","family":"Recovery","kind":"RecoveryRequired","notice":{"generation":5,"reason":"Behind","permanent":true,"firstSeenMs":5,"serviceTimeMs":5}},{"id":"text","family":"Recovery","kind":"RecoveryNoticeCleared","generation":5},{"id":"text","family":"Recovery","kind":"BackupRefused"},{"id":"text","family":"Recovery","kind":"RestoreLeftBehind","dutyEvents":5,"owedCalls":5,"recordEdits":5},{"id":"text","family":"Recovery","kind":"MessagesHeldAtRestore","held":5},{"id":"text","family":"Recovery","kind":"ProviderChanged"},{"id":"text","family":"Recovery","kind":"ProviderFollowed"},{"id":"text","family":"Recovery","kind":"ProviderChangeSuperseded"},{"id":"text","family":"Recovery","kind":"Moved"},{"id":"text","family":"Recovery","kind":"MoveCancelled"},{"id":"text","family":"Recovery","kind":"ProviderLost"},{"id":"text","family":"Recovery","kind":"ProviderRecovered"},{"id":"text","family":"Recovery","kind":"RecoveryDenyListFull"},{"id":"text","family":"Recovery","kind":"EvidenceUploaded"},{"id":"text","family":"Recovery","kind":"EvidenceRefused"},{"id":"text","family":"Other","kind":"Other"}],"applied":["text"],"heldMessages":{"released":2,"withdrawn":2,"stillHeld":2},"resends":5,"resendRefused":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}},"recordsUnlisted":true,"scopeKeysAwaited":true,"keyEpochsAwaited":[5,"9007199254740992"],"accountGone":true,"divergent":[{"record":"text","collection":"paykit.payer_activity","paused":true,"divergent":true,"version":{"generation":5,"version":5},"mayHoldCredit":true,"writesWaiting":true}],"appRecordOwed":"text"},"error":null},
  {"report":null,"error":{"kind":"InvalidInput","code":"text","context":"text","field":"text","serviceCode":"text","retryAfterMs":5,"quotaLimit":"inbox","settlementBucket":23,"settlementWarning":"Failed","keptBatch":"text","refusal":{"ref":"text","code":"text","reason":"text","attemptFailed":true,"evidence":{"kind":"HeldAfterRestore","record":"text"}}}},
] as const satisfies readonly FeedRead[];

export const feedEnds = [
  "Stopped",
  "NotTaken",
  "AlreadyFollowed",
] as const satisfies readonly FeedEnd[];

export const keptPeers = [
  "Kept",
  "Blocked",
  "NotKept",
  "Unknown",
] as const satisfies readonly KeptPeer[];

export const paymentOutcomes = [
  {"kind":"Paid","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","proofMessageId":"text","paid":"Yes"},
  {"kind":"Paid","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","proofMessageId":null,"paid":"Yes"},
  {"kind":"PaidUnreported","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Yes"},
  {"kind":"PaidOutcomeUnwritten","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Yes"},
  {"kind":"RecordHeld","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Yes"},
  {"kind":"RecordDivergent","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","record":"AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI","paid":"Yes"},
  {"kind":"Pending","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Maybe"},
  {"kind":"Uncertain","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Maybe"},
  {"kind":"Resolved","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Maybe"},
  {"kind":"Other","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","paid":"Maybe"},
  {"kind":"Failed","attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","reason":"text","paid":"No"},
] as const satisfies readonly PaymentOutcome[];

/** The type of the entries of each list. */
export interface SampleTypes {
  wholeNumbers: WholeNumber;
  amounts: Amount;
  requestIds: RequestId;
  billingPeriods: BillingPeriod;
  messageDeliveries: MessageDelivery;
  enrollmentInfos: EnrollmentInfo;
  enrollmentRequests: EnrollmentRequest;
  walletErrors: WalletError;
  paymentRefusals: PaymentRefusal;
  refusalEvidence: RefusalEvidence;
  priorPaymentDoubts: PriorPaymentDoubt;
  providerLossBoundaries: ProviderLossBoundary;
  divergences: Divergence;
  versions: Version;
  walletReceiveReports: WalletReceiveReport;
  cursorStatuses: CursorStatus;
  walletHeldMessages: WalletHeldMessages;
  entryReceipts: EntryReceipt;
  eventStoreFailures: EventStoreFailure;
  storedMessageIdentities: StoredMessageIdentity;
  dropReasons: DropReason;
  waitingReasons: WaitingReason;
  dispatchAlarms: DispatchAlarm;
  certificateRefusals: CertificateRefusal;
  walletRecoveryNotices: WalletRecoveryNotice;
  walletNotices: WalletNotice;
  noticeSubjects: NoticeSubject;
  settlementMarks: SettlementMark;
  stopSubjects: StopSubject;
  peerAnswers: PeerAnswer;
  allowLists: AllowList;
  allowedPeers: AllowedPeer;
  replyGrants: ReplyGrant;
  replyOrigins: ReplyOrigin;
  flaggedSenders: FlaggedSender;
  inviteCodeStatuses: InviteCodeStatus;
  oneTimeRequestLists: ActivityList<OneTimeRequest>;
  oneTimeRequests: OneTimeRequest;
  requestConversions: RequestConversion;
  shownDestinations: ShownDestination;
  paymentResults: PaymentResult;
  paymentErrors: PaymentError;
  publicEndpointFailures: PublicEndpointFailure;
  paymentEntries: PaymentEntry;
  receiptLists: ActivityList<Receipt>;
  receipts: Receipt;
  endpointCandidates: EndpointCandidate;
  methodPayments: MethodPayment;
  methodProofs: MethodProof;
  sentRequests: SentRequest;
  payeeActivityLists: PayeeActivityList;
  payeeRequests: PayeeRequest;
  requestDestinations: RequestDestination;
  requestEndpoints: RequestEndpoint;
  retainedReceipts: RetainedReceipt;
  signedReceipts: SignedReceipt;
  walletEvents: WalletEvent;
  feedReads: FeedRead;
  feedEnds: FeedEnd;
  keptPeers: KeptPeer;
  paymentOutcomes: PaymentOutcome;
}
