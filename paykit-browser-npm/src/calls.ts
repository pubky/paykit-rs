import type {
  ActivityList,
  AllowList,
  EnrollmentInfo,
  EnrollmentRequest,
  FeedEnd,
  FeedRead,
  KeptPeer,
  MessageDelivery,
  OneTimeRequest,
  PayeeActivityList,
  PaymentEntry,
  PaymentOutcome,
  PaymentResult,
  PeerAnswer,
  Receipt,
  RequestId,
  RetainedReceipt,
  SentRequest,
  ShownDestination,
  WalletEvent,
  WalletNotice,
  WalletReceiveReport,
  WholeNumber,
} from "./types/answers.js";
import type { StoreHost, WalletHost } from "./types/host.js";
import type {
  AuthRequest,
  KnownPaymentOutcome,
  PaymentOptions,
  PreviewOptions,
  PrivateListEndpoint,
  ReceiptOptions,
  RequestDraft,
  WalletScopes,
} from "./types/inputs.js";

/**
 * The functions that give a wallet. An enrollment goes through the first four, in their order and under
 * one `reference`: the base64url of 16 random bytes, which you store before the first call. After a
 * failure or a restart, go on with the same one.
 *
 * Each opens the store for itself, so call them one after the other, and with no wallet of that store
 * open. While the store is open elsewhere, each rejects with the `kind` `Storage` and the code `in_use`
 * after about ten seconds.
 *
 * Every promise rejects with a `WalletError`. No argument and no answer holds a secret of the identity.
 */
export interface PaykitCalls {
  /**
   * Make the app's keys, or find those of an enrollment already begun. The sign-in link carries the
   * `capabilities`, with any further path the app needs after them, joined by `,`.
   */
  beginEnrollment(
    host: StoreHost,
    reference: string,
    scopes: WalletScopes,
  ): Promise<EnrollmentInfo>;
  /**
   * Sign the app's request for `scopes`, bound to the user's sign-in. The same arguments give the same
   * request.
   */
  prepareEnrollment(
    host: StoreHost,
    reference: string,
    authRequest: AuthRequest,
    scopes: WalletScopes,
  ): Promise<EnrollmentRequest>;
  /**
   * Verify the signer's approval and keep it. `identity` is the Pubky ID that you verified at the
   * sign-in, and `claim` the base64url of the claim's decrypted bytes, as the signer sent them. The same
   * two again are fine.
   */
  acceptApproval(
    host: StoreHost,
    reference: string,
    identity: string,
    claim: string,
  ): Promise<void>;
  /** Open the approved app, which joins if it hasn't yet. Repeat it after a failure or a restart. */
  completeEnrollment(host: WalletHost, reference: string): Promise<WalletCalls>;
  /** Open the wallet of an app that joined, by its App ID. */
  openWallet(host: WalletHost, appId: string): Promise<WalletCalls>;
}

/**
 * The calls of an open wallet. They run one after the other, in the order they were made.
 *
 * Each time you opened the wallet, call `receive` or `followFeed`, and from then on `flush` as its docs
 * say. Otherwise what an earlier page left isn't sent.
 *
 * Every promise rejects with a `WalletError`, and that of `payRequest` with a `PaymentError`. After
 * `close`, each call rejects with the `kind` `Closed`. Once the identity's signer removed the app, one
 * rejects with the code `app_removed`, unless it only reads or acknowledges what the wallet holds.
 *
 * # Events
 *
 * The wallet keeps an event with an `id` until you acknowledged it, and acknowledges none itself. An
 * acknowledgement covers every event up to its `id`, so first store what the events say, in their order.
 * Then:
 *
 * - after a read that succeeded, by `receive` or `followFeed`, acknowledge up to the last event with an
 *   `id` among those in that read's report and those you had listed before the read, and no further. A
 *   report doesn't repeat the listed ones, and may bring none itself;
 * - after a read that failed or that you missed, and each time you opened the wallet, store what
 *   `unacknowledgedEvents` lists, and wait for the next read that succeeds before you acknowledge as
 *   above. An event first listed after that read began waits for the one after it.
 *
 * Take a `kind` you don't know like `Other`: store the event's `id`, and acknowledge it as usual.
 *
 * While `unacknowledgedEvents` still lists a `StoredEntryDropped` of a message that waited for admission
 * after the read, acknowledge only up to the event before it.
 *
 * # Refusals
 *
 * A refusal the user may confirm has a `ref`, whichever call gave it. It counts for the wallet that gave
 * it, until that closes. The wallet keeps the latest 256, and apart from them every `ref` of the latest
 * `requests`. Show the user the refusal, and never confirm one for them.
 */
export interface WalletCalls {
  /**
   * Close the wallet. Resolves once its store is released, so wait for it before you open the store
   * again. Every call that waits rejects with `Closed`, and the one under way ends first. Nothing is
   * acknowledged, and a message that wasn't delivered stays queued.
   */
  close(): Promise<void>;

  /** Who may write to the user, as the Dispatch says now. */
  allowList(): Promise<AllowList>;
  /** Whether the user keeps `peer` as a contact, as this device knows it. It asks no service. */
  keptPeer(peer: string): Promise<KeptPeer>;
  /** Add `peer` as a contact. For several contacts, call `keepPeers` once. */
  keepPeer(peer: string): Promise<void>;
  /**
   * Add each of `peers` as a contact. Resolves with an answer for each, in their order. One that can't
   * be added keeps no other from it.
   *
   * It rejects when it fails before any contact has its answer, and then wrote nothing. Otherwise an
   * `error` of the `kind` `OutcomeUnknown`, `Storage` or `Recovery` can mean that the contact was added:
   * see `keptPeer` after the next whole read of the feed. With any other `kind` it wasn't.
   */
  keepPeers(peers: readonly string[]): Promise<readonly PeerAnswer[]>;
  /**
   * Remove each of `peers`, as a contact and with the grant to reply. It answers as `keepPeers` does,
   * and an `error` of the same three kinds can mean that the contact was removed. A blocked one stays
   * blocked.
   */
  removePeers(peers: readonly string[]): Promise<readonly PeerAnswer[]>;
  /** Remove `peer` as a contact. A grant to reply stays, until `removeReply`. */
  removeKeptPeer(peer: string): Promise<void>;
  /** Remove the grant of `peer` to reply. A contact stays one, until `removeKeptPeer`. */
  removeReply(peer: string): Promise<void>;
  /** Block `peer`, which also holds every automatic payment to them. */
  block(peer: string): Promise<void>;
  /** Unblock `peer`. */
  unblock(peer: string): Promise<void>;
  /** The Pubky IDs the user blocks, sorted, as this device last read them. It asks no service. */
  blockedCounterparties(): Promise<readonly string[]>;

  /**
   * Read the feed once, without a wait. While another call waits it ends early, and with `more` the
   * next read goes on from there.
   *
   * Store what the events of the report say, then acknowledge them as "Events" above says. If it fails,
   * acknowledge nothing until a later read succeeds. Call it again later also when the user's Dispatch
   * doesn't answer: if the account was started again at another Dispatch, or the app was removed, a later
   * call finds that out.
   */
  receive(): Promise<WalletReceiveReport>;
  /**
   * Read the feed now and each time it shows something, and give each read to `onRead`. That stores and
   * acknowledges the events, as "Events" above says, and answers `true` for the next read. Any other
   * answer and every error end the loop. It may call the wallet and wait for that.
   *
   * After a failed read, `onRead` gets its `error`. Answer `true` all the same: the read is tried again
   * after a pause.
   *
   * `signal` stops the loop. A read under way is still given to `onRead` then. Resolves with how the
   * loop ended. Rejects with the `kind` `Closed` once the wallet closes, and with the code `app_removed`
   * once the signer removed the app.
   */
  followFeed(
    onRead: (read: FeedRead) => boolean | Promise<boolean>,
    signal?: AbortSignal | null,
  ): Promise<FeedEnd>;
  /**
   * The events that wait for an acknowledgement, in their order, also those of earlier openings. Store
   * what they say, but don't acknowledge them before the next read of the feed has succeeded.
   */
  unacknowledgedEvents(): Promise<readonly WalletEvent[]>;
  /**
   * Acknowledge the event with the ID `through` and **every event before it**. They don't come again.
   * Before this, store what all of them say. "Events" above says which one `through` may be.
   */
  acknowledgeEvents(through: string): Promise<void>;
  /** What the wallet tells the user until each is acknowledged by itself. */
  notices(): Promise<readonly WalletNotice[]>;
  /** Acknowledge the notice `id`, once the user has seen it. No other notice is. */
  acknowledgeNotice(id: string): Promise<void>;
  /**
   * Have every queued message tried once, and wait for that. A message that couldn't be delivered is no
   * error, and stays queued. Call it:
   *
   * - after a read of the feed whose report shows another `generation` or `sequence` than the report
   *   before it. The first report after the wallet was opened counts as one;
   * - when the network is back;
   * - before the page goes away.
   *
   * Only this sends what a read queued by itself. Don't call it after a read that brought nothing.
   */
  flush(): Promise<void>;
  /** Where the message `messageId` stands now, or `null` when the wallet keeps nothing of it. */
  messageDelivery(messageId: string): Promise<MessageDelivery | null>;
  /**
   * As `messageDelivery`, once the try of the message has ended, or at once if none is due or under way.
   * It has no time limit of its own.
   */
  messageDeliveryAfterTry(messageId: string): Promise<MessageDelivery | null>;

  /**
   * The one-time Payment Requests the user received. While `complete` is `false`, don't show a request
   * as unpaid: read the feed first. Each `ref` in a `held` counts until the next call of this.
   */
  requests(): Promise<ActivityList<OneTimeRequest>>;
  /**
   * One one-time request, by the `id` of a listed one. Rejects with the code `not_found` for a request
   * the wallet doesn't hold, and for a recurring one.
   */
  request(id: RequestId): Promise<OneTimeRequest>;
  /**
   * Dismiss the request `id`, which the user doesn't want to pay. Resolves with the ID of the message
   * that tells the payee, and `reason` with it.
   *
   * A request accepted already rejects with `already_accepted`: `cancelRequest` ends it. Other codes say
   * how the request stands, such as `already_paid`, or `payment_in_progress` while a payment of it is
   * being made. A recurring request is `not_found`, and nothing is sent.
   *
   * # When it rejects
   *
   * - If the error names a batch in `keptBatch`, the wallet kept the answer and sends it by itself: don't
   *   make the call again;
   * - with the `serviceCode` `quota_exceeded`, the Dispatch has no room for it. The wallet records and
   *   sends it with a later `receive` or `resumePayments`. Show it as not recorded yet;
   * - with the `kind` `Storage`, it may have been recorded. Look at the `status` of the request after a
   *   `receive`;
   * - after any other error this call recorded nothing.
   */
  rejectRequest(id: RequestId, reason?: string | null): Promise<string>;
  /**
   * Cancel the request `id`, also one that is accepted already. It resolves as `rejectRequest` does, and
   * what an error leaves is the same. It takes back no payment: while one is being made or may have been,
   * it rejects with `payment_in_progress` or `may_be_paid_reconcile`. A recurring request is `not_found`,
   * and its subscription goes on.
   */
  cancelRequest(id: RequestId, reason?: string | null): Promise<string>;
  /**
   * Let a payment of the request `id` that was started before go on, though the payee may have cancelled
   * the request. `ref` is that of a `held_after_restore` refusal: of the request's `held`, or of the
   * error a call rejected with. Then call `resumePayments`, which goes on with the payment.
   *
   * First ask the user whether they want it paid anyway, and never answer for them. A payment that wasn't
   * started yet doesn't need this call: it takes the `ref` in `confirmed`. It rejects with
   * `held_after_restore` and another `ref` when more was missed since. Then ask the user again.
   */
  confirmPossiblyCancelled(id: RequestId, ref: string): Promise<void>;
  /**
   * Where the request `id` can be paid to now, for the user to approve: never an empty list, in the
   * payment method's order. It pays nothing.
   *
   * Show the user the destination, its `amount` and each of its `confirmations`, which is a refusal to
   * confirm. Then pass the destination to `payRequest`, unchanged.
   *
   * A payment made long ago by another of the user's apps may be in a record at the user's Homeserver,
   * which this package can't read. Then this call and `payRequest` reject with `may_be_paid`, and the
   * `doubt` of the refusal has `mayBeMoved`. The user may know of that payment: ask, and never confirm it
   * for them.
   *
   * # When it rejects
   *
   * Show the error. With these, you or the user can also do something, and then you preview again:
   *
   * - a refusal whose `ref` isn't `null`, and `identity_unconfirmed`, can be confirmed in the options;
   * - `payment_in_progress`, `being_handled_by_other_wallet` and `may_be_paid_reconcile` say that an
   *   earlier attempt is paying the request or may have paid it. Call `resumePayments`;
   * - `waiting_for_list` and `no_private_lists` say that the payee gave the wallet no endpoint in private
   *   that it can pay now. After the first, a later `receive` may bring one. The user may choose a public
   *   endpoint instead, by `publicEndpoints: true`. Never choose that for them;
   * - `waiting_for_list_clock_behind` says that the device's clock is behind. Ask the user to correct it;
   * - `divergent` says that the user first has to confirm a record the payment depends on. This package
   *   has no call for that, so the user confirms it, or pays the request, in another of their apps;
   * - `counterparty_blocked` says that the user blocks the payee. Call `unblock` if they want that;
   * - `scope_missing` and `app_removed` need the user's signer: to approve the scope that the `evidence`
   *   names, or to connect the app again;
   * - with the `kind` `RetryLater` and any other `code`, the wallet waits for something. Wait for
   *   `retryAfterMs` if it isn't `null`, and call `receive` until a read has no `more`.
   */
  requestDestinationPreview(
    id: RequestId,
    options: PreviewOptions,
  ): Promise<readonly ShownDestination[]>;
  /**
   * Pay the request `id` to the destination the user approved. Call it once for each approval.
   *
   * # When it resolves
   *
   * It resolves **also when nothing was paid**. **Offer to pay again only when the `paid` of `outcome` is
   * `"No"`, with a new preview that the user approves.** The `kind` of `outcome` says what to show:
   *
   * - `Paid`: it is paid;
   * - `PaidUnreported`, `PaidOutcomeUnwritten`, `RecordHeld`, `RecordDivergent`: it is paid too, and only
   *   the wallet's record of it is late. Show it as paid. After `RecordDivergent` the payee gets no proof
   *   from this wallet until the user confirmed the record, for which this package has no call;
   * - `Pending`: it isn't known yet, and may still be paid. Show it as under way. `resumePayments` brings
   *   it up to date;
   * - `Uncertain`, `Resolved`, `Other`, and every kind you don't know: it may be paid. Say so, and show
   *   how the request and its receipts stand;
   * - `Failed`: nothing was paid.
   *
   * Store the outcome, then pass it to `acknowledgePaymentOutcome`.
   *
   * # When it rejects
   *
   * It rejects with a `PaymentError` when the wallet refused or stopped before it gave the payment method
   * anything. So this call paid nothing. But don't show the request as unpaid for that:
   *
   * - `already_paid` says that it is paid, and `payment_in_progress`, `being_handled_by_other_wallet`,
   *   `may_be_paid` and `may_be_paid_reconcile` that an earlier attempt is paying it or may have paid it;
   * - with the `kind` `OutcomeUnknown`, `Storage` or `Recovery`, an attempt may be recorded and still
   *   open. Call `resumePayments`, and look at the request's `status`, before the user decides again;
   * - `destination_changed`, and for a public endpoint also `public_endpoint_changed` and
   *   `no_destination`, say that the user approved something that isn't so any more. Preview again;
   * - `attempt_failed` says that the payment ended just before the payment method was given it. The
   *   `code` in its `refusal` says why: do what this list says for that one;
   * - a refusal whose `ref` isn't `null` can be confirmed: show it, and pay with its `ref` if the user
   *   says so. Of those without one, only `identity_unconfirmed` can be, by `unconfirmedIdentity`. Never
   *   confirm one the user didn't see;
   * - with any other `code`, show the error. Some ask for a step of their own first, which the docs of
   *   `requestDestinationPreview` tell. Then preview again, before the user decides again.
   *
   * # When the page goes away
   *
   * What the payment method was given may go on without the page. Once the wallet is opened again,
   * `resumePayments` has what became of it. A page that got no answer doesn't know whether the request is
   * paid, so **never call this again by yourself**.
   */
  payRequest(id: RequestId, options: PaymentOptions): Promise<PaymentResult>;
  /**
   * The payments in the wallet's journal. Don't take a `paidByMethod` of `false` as leave to pay again:
   * only the `paid` of an outcome is.
   */
  payments(): Promise<readonly PaymentEntry[]>;
  /**
   * The payment of the attempt `attemptId`, or `null` when the journal doesn't hold it. That says nothing
   * of whether it was paid.
   */
  payment(attemptId: string): Promise<PaymentEntry | null>;
  /**
   * Bring every open payment up to date with the payment method, and resolve with the outcomes as
   * `paymentOutcomes` does. It starts no new payment. An open one whose method's history has nothing of
   * it, it may give the method again, under the same attempt ID.
   *
   * Call it each time you opened the wallet, once a read of the feed has no `more`, after a `payRequest`
   * with no definite outcome, and when the payment method learns how a payment ended.
   */
  resumePayments(): Promise<readonly PaymentOutcome[]>;
  /**
   * What became of the payments, as far as you haven't acknowledged it, also of a call whose end you
   * didn't see. It asks no service.
   */
  paymentOutcomes(): Promise<readonly PaymentOutcome[]>;
  /**
   * Acknowledge `outcome` once you have stored it. It doesn't come again. A later outcome of the same
   * attempt does, such as `Paid` after `Pending`.
   *
   * Pass back only what the wallet gave, with every member as it was, and never build one: a made-up one
   * can hide how the payment really ended.
   */
  acknowledgePaymentOutcome(outcome: KnownPaymentOutcome): Promise<void>;
  /** The payees' receipts for the user's payments. A payment without a receipt is no less paid. */
  receipts(): Promise<ActivityList<Receipt>>;
  /** The receipts for the request `id`, as `receipts` lists them. */
  requestReceipts(id: RequestId): Promise<ActivityList<Receipt>>;

  /**
   * Ask `to`, a Pubky ID, for one payment. Keep the `requestHash` of the answer's `request` with the
   * order.
   *
   * Before the call, save the order with a `paymentReference` of its own, which no other order has: it is
   * how you find the request again. Give the request endpoints of its own too. If two payers can pay one
   * address, one of them can claim the other's payment.
   *
   * **Once it resolved, the request is made. Never send a second one for it, whatever `delivery` says**:
   * the payer could pay both. The wallet delivers it with no further call while it is open, and `flush`
   * tries it once more. One whose `delivery` is `Kept` waits for the Dispatch, and goes by itself once a
   * `receive` succeeds. A payer whom the user blocks gets nothing.
   *
   * # When it rejects
   *
   * No request was made, and none goes out later: you can make the call again once the cause is gone.
   * There is one exception, the code `maybe_sent`: the request may be made, and may still go out. A page
   * that ended during the call doesn't know either. Then:
   *
   * 1. open the wallet again if it isn't open, and call `receive` until a report has neither `more` nor
   *    `stopped` and no event `KeptBatchesWaiting`;
   * 2. look for the `paymentReference` in the `entries` of `payeeActivity`. If one has it, the request
   *    was made: store its `requestHash`, and send no other;
   * 3. if none has it, show the order as not sent only when `leftOut` is 0 and `complete` is `true`.
   *    Otherwise it isn't known yet: go on with the first step later;
   * 4. let a person decide whether to ask again, with a new `paymentReference` that is saved first.
   *
   * **The package never sends a request again by itself, and you must not either.**
   */
  sendRequest(to: string, draft: RequestDraft): Promise<SentRequest>;
  /**
   * Cancel the one-time request in `record`, the `record` of an entry of `payeeActivity`. Resolves with
   * the ID of the message that tells the payer, and `reason` with it.
   *
   * It doesn't stop a payment the payer has already started: its proof can still come, and then it
   * counts. So go on looking at the entry. Before you ask for the same order again, wait, and use a new
   * `paymentReference`: the payer could pay both.
   *
   * It rejects with `cancelled` for a request cancelled already, by either side. A recurring request is
   * `not_found`, and nothing is sent. If an error names a batch in `keptBatch`, the wallet kept the
   * cancellation and sends it by itself: don't make the call again. After one of the `kind` `Storage` it
   * may have been made, and calling again tells. After any other error this call cancelled nothing.
   */
  cancelSentRequest(record: string, reason?: string | null): Promise<string>;
  /**
   * The one-time requests the user sent and the payments they received without a request. It asks no
   * service, so call `receive` first.
   *
   * An entry with the `status` `ProofReceived` is only the payer's word that they paid. Look at it with
   * `verifyPayment` or `confirmPayment`. Only `Receipted` says that it is credited.
   */
  payeeActivity(): Promise<PayeeActivityList>;
  /**
   * Check the payment that the proof in `record` is of, and credit nothing. Resolves with when it was
   * made, in Unix milliseconds by the payment method, or with `null`.
   *
   * A time doesn't promise that `confirmPayment` credits the payment. The docs of `confirmPayment` say
   * which `record` this takes, what `null` means, and when it rejects.
   */
  verifyPayment(record: string): Promise<WholeNumber | null>;
  /**
   * Credit the payment that the proof in `record` is of, and send the payer a receipt. Resolves with the
   * message ID of the receipt, or with `null`. Call it when a `receive` brought a proof, and again when
   * the payment method has news of that payment.
   *
   * A payment is credited once. To call this again is safe, also after a call that got no answer.
   * `record` is that of an entry of `payeeActivity`, or one that a notice names.
   *
   * # When it resolves with `null`
   *
   * Nothing was credited by this call. **It doesn't say that nothing was paid**, so never show the user
   * that. It can mean that:
   *
   * - the payment method doesn't confirm the payment yet. Call again when it has news;
   * - the proof isn't what the request asks for, such as one of an endpoint it excludes;
   * - a receipt the wallet kept credits this payment already: look in `retainedPayeeReceipts`;
   * - the payment is credited to another request or payment already. Only this case has a notice,
   *   `SettlementCreditedElsewhere`, whose `settlement` names the `record`. Show that, and don't call
   *   again;
   * - it is a payment without a request that can't be credited now, such as one of a payer with a
   *   divergent record.
   *
   * # When it rejects
   *
   * Nothing was credited, except where the `kind` is `OutcomeUnknown`, `Storage` or `Recovery`: then it
   * may have been, or the wallet may still credit it by itself. Calling again tells, so don't settle it
   * with the payer in another way before that. With these codes, do more than show the error:
   *
   * - `maybe_credited`: the wallet can't tell whether this payment is credited already. To credit it can
   *   be to credit one payment twice;
   * - `settlement_bucket_full`: the credit can't be marked, so the same payment could be credited again
   *   later;
   * - `divergent`: a record of this payer may hold a credit that the wallet can't see, until the user
   *   confirms the record in another of their apps. Show the payment as received and not confirmed;
   * - `payment_time_outside`: the payment was made when the request didn't allow it. It isn't credited.
   *   The user settles that with the payer;
   * - with the `kind` `RetryLater`, call again later. It says nothing of whether the payment is credited.
   *
   * After the first two, show the payment as received and not confirmed, and don't call again by yourself,
   * except when the wallet is opened again or the entry changes. The one who runs the shop may credit it
   * by hand. Show them the risk of that one code. If they take it, call again for the same `record` with
   * `maybeCreditedConfirmed: true` after `maybe_credited`, or with `unmarkedCreditConfirmed: true` after
   * `settlement_bucket_full`. Each lifts only its own refusal. If the other comes then, show that one too,
   * and pass both once both were confirmed. **Never pass one the user wasn't asked about, for this
   * record.** A payment without a request is never credited by hand, and these change nothing for it.
   */
  confirmPayment(record: string, options: ReceiptOptions): Promise<string | null>;
  /**
   * The receipts the user issued, as far as this wallet keeps them. What the payer and the user wrote is
   * in them: keep them out of logs. It asks no service.
   */
  retainedPayeeReceipts(): Promise<readonly RetainedReceipt[]>;

  /**
   * Share a Private Payment List with `recipient`, a Pubky ID, in place of an earlier one. `endpoints` is
   * the whole list, with at least one. Resolves once it is queued, and it is sent right after that. If
   * the contact can't be reached then, `flush` tries it once more.
   *
   * Each list that changes needs a new payload for every endpoint of single use. `endpoint_reused`
   * refuses one that is in a list shared now. The wallet can't know the payloads of earlier lists.
   *
   * # When it rejects
   *
   * With the `kind` `InvalidInput` or the code `endpoint_reused`, the wallet kept nothing of the call.
   * **After any other error it can have kept the list. Then a later `receive` queues it, and the next
   * `flush` sends it, with no further call of this.** So never tell the user that nothing will be shared,
   * and use none of the endpoints for anyone else. Then call again with the list the user wants last,
   * which is safe and is needed if nothing was kept, or call `withdrawListFrom`.
   */
  publishListTo(recipient: string, endpoints: readonly PrivateListEndpoint[]): Promise<void>;
  /**
   * Share no Private Payment List with `recipient` any more. Resolves once that is queued, and it is sent
   * as a list is.
   *
   * After any error but one of the `kind` `InvalidInput`, the wallet can have kept the withdrawal, which
   * a later `receive` queues and the next `flush` sends. It can also have kept nothing. So don't show the
   * sharing as ended, and call again, which is safe.
   *
   * The contact can pay the list until they read this. So go on watching its endpoints, and use none of
   * them for anyone else.
   */
  withdrawListFrom(recipient: string): Promise<void>;
}

/** A name for each argument of each call in `Calls`, also for one that may be left out. */
export type CallTable<Calls> = {
  readonly [Name in keyof Calls]: Calls[Name] extends (...args: infer Arguments) => unknown
    ? { readonly [Index in keyof Arguments]-?: string }
    : never;
};

// A test of paykit-browser-js compares the two tables with what the crate exports, and reads them line
// by line: each call has a line of its own. An `InvalidInput` names an argument as it is here.

/** The functions that give a wallet, with the names of their arguments. */
export const paykitCalls = {
  beginEnrollment: ["host", "reference", "scopes"],
  prepareEnrollment: ["host", "reference", "authRequest", "scopes"],
  acceptApproval: ["host", "reference", "identity", "claim"],
  completeEnrollment: ["host", "reference"],
  openWallet: ["host", "appId"],
} as const satisfies CallTable<PaykitCalls>;

/** The calls of a wallet, with the names of their arguments. */
export const walletCalls = {
  close: [],
  allowList: [],
  keptPeer: ["peer"],
  keepPeer: ["peer"],
  keepPeers: ["peers"],
  removePeers: ["peers"],
  removeKeptPeer: ["peer"],
  removeReply: ["peer"],
  block: ["peer"],
  unblock: ["peer"],
  blockedCounterparties: [],
  receive: [],
  followFeed: ["onRead", "signal"],
  unacknowledgedEvents: [],
  acknowledgeEvents: ["through"],
  notices: [],
  acknowledgeNotice: ["id"],
  flush: [],
  messageDelivery: ["messageId"],
  messageDeliveryAfterTry: ["messageId"],
  requests: [],
  request: ["id"],
  rejectRequest: ["id", "reason"],
  cancelRequest: ["id", "reason"],
  confirmPossiblyCancelled: ["id", "ref"],
  requestDestinationPreview: ["id", "options"],
  payRequest: ["id", "options"],
  payments: [],
  payment: ["attemptId"],
  resumePayments: [],
  paymentOutcomes: [],
  acknowledgePaymentOutcome: ["outcome"],
  receipts: [],
  requestReceipts: ["id"],
  sendRequest: ["to", "draft"],
  cancelSentRequest: ["record", "reason"],
  payeeActivity: [],
  verifyPayment: ["record"],
  confirmPayment: ["record", "options"],
  retainedPayeeReceipts: [],
  publishListTo: ["recipient", "endpoints"],
  withdrawListFrom: ["recipient"],
} as const satisfies CallTable<WalletCalls>;
