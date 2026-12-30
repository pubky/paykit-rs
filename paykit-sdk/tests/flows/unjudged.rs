//! While a message of the payee waits to be judged, no automatic payment goes to them: it may
//! be their cancellation or `allowance_end` (Paykit spec 8.1, "Messages not judged yet").

use std::sync::Arc;

use paykit_lib::records::AllowanceRecord;
use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AllowanceStatus, AppScopes, HeldForUserReason, NotNowReason, PayOptions, PayOutcome, Paykit,
    PaykitError, Refusal, RequestRef, RequestStatus, WaitingCalls,
};
use pubky_dispatch_client::app::{AppError, AppEvent, ParkReason, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{client_namespace, StateStore, WriteBatch};
use pubky_dispatch_client::testing::Fault;
use serde_json::{json, Value};

use crate::allowance_executor::{first_grant_on, repeat_without_method_history, terms};
use crate::blocked::renew_with_keys;
use crate::common::{
    day_window, draft, look_up, refuse_writes, request_from, FailingRecordReads, World,
};
use crate::outcome_record::payer_record;
use crate::period_payments::{by_policy, by_user, january, monthly, request_record};

/// Alice's wallet with an Allowance bob's shop accepted, and the wallet's store.
pub(crate) struct Setup {
    pub(crate) w: World,
    pub(crate) store: Arc<FailingRecordReads>,
    pub(crate) wallet: Paykit,
    pub(crate) shop: Paykit,
    pub(crate) allowance: [u8; 32],
}

impl Setup {
    pub(crate) async fn new() -> Self {
        let store = Arc::new(FailingRecordReads::default());
        let (w, wallet, shop, allowance) =
            Box::pin(first_grant_on(store.clone(), day_window())).await;
        w.rail.set_history_payer(wallet.identity());
        Self {
            w,
            store,
            wallet,
            shop,
            allowance,
        }
    }

    /// Alice's wallet and bob's shop, each buying and selling, with no Allowance.
    async fn both_ways() -> Self {
        let store = Arc::new(FailingRecordReads::default());
        let w = World::new();
        let scopes = || AppScopes::new().pay().request().build().unwrap();
        let config = day_window();
        let join = w.join_with(&w.alice, "wallet", scopes(), config, store.clone());
        let mut wallet = Box::pin(join).await;
        let mut shop = Box::pin(w.join(&w.bob, "shop", scopes())).await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        Self {
            w,
            store,
            wallet,
            shop,
            allowance: [0; 32],
        }
    }

    /// The wallet reads its feed while no Homeserver answers, past the 10 minutes its copy of
    /// a sender's `identity.json` serves: what came waits. The Homeservers then answer again.
    async fn receive_unjudged(&mut self) {
        self.w.clock.advance_ms(11 * 60_000);
        self.w.homeserver.set_down(true);
        Box::pin(self.wallet.receive(None)).await.unwrap();
        self.w.homeserver.set_down(false);
    }

    /// The wallet of a host that sends apart reads its feed to the end past those 10 minutes,
    /// and bob isn't looked up yet: the report counts him as awaited, and says neither `more`
    /// nor `stopped`.
    async fn receive_awaiting_bob(&mut self) {
        self.wallet.send_apart(true);
        self.w.clock.advance_ms(11 * 60_000);
        let summary = Box::pin(self.wallet.receive(None)).await.unwrap();
        let report = summary.report;
        assert_eq!(report.senders_awaited, 1);
        assert!(!report.more && !report.stopped);
    }

    /// The same past the client's bounded wait: what came is stored and the feed goes on
    /// (Dispatch spec 8.2).
    async fn store_unjudged(&mut self) {
        self.receive_unjudged().await;
        self.w
            .clock
            .advance_ms(pubky_dispatch_client::app::DEFAULT_PARK_AFTER_MS + 1);
        self.receive_unjudged().await;
        assert_eq!(self.stored().await, [ParkReason::Unverifiable]);
    }

    /// The wallet's client reads its feed while its store can't read the record at `record`:
    /// the message for that record is stored, its sender checked.
    async fn store_failing(&mut self, record: &[u8; 32]) {
        self.store.cap_record(Some(record));
        self.wallet.app_mut().receive(None).await.unwrap();
        self.store.cap_record(None);
        assert_eq!(self.stored().await, [ParkReason::StoreRejected]);
        assert!(!self.waits().await);
    }

    /// Why each message the wallet's client stores is stored.
    async fn stored(&mut self) -> Vec<ParkReason> {
        let stored = self.wallet.app_mut().parked_entries().await.unwrap();
        stored.iter().map(|entry| entry.reason).collect()
    }

    /// The wallet's record of bob's request.
    fn record_of(&self, request: &RequestRef) -> [u8; 32] {
        let target = payer_record(request);
        self.wallet.app().record_key(&target).unwrap()
    }

    /// Whether a message of `kind` is among those bob's shop reads next.
    async fn shop_receives(&mut self, kind: &str) -> bool {
        let summary = Box::pin(self.shop.receive(None)).await.unwrap();
        summary
            .report
            .events
            .iter()
            .any(|event| matches!(event, AppEvent::MessageReceived { kind: of, .. } if of == kind))
    }

    /// Whether a message of bob's waits at the wallet's client.
    async fn waits(&mut self) -> bool {
        let bob = self.w.bob_id();
        self.wallet
            .app_mut()
            .has_undecided_from(&bob)
            .await
            .unwrap()
    }

    pub(crate) async fn receive(&mut self) {
        Box::pin(self.wallet.receive(None)).await.unwrap();
    }

    /// Load the wallet again from its store.
    async fn reload(self) -> Self {
        self.reload_storing(None).await
    }

    /// The one entry the wallet's client stores: its key and its value.
    fn stored_entry(&self) -> (Vec<u8>, Value) {
        let ns = client_namespace(&self.wallet.app_id());
        let mut entries = self.store.scan(&ns, b"parked/", None, 2).unwrap();
        assert_eq!(entries.len(), 1);
        let (key, value) = entries.pop().unwrap();
        (key, serde_json::from_slice(&value).unwrap())
    }

    /// Load the wallet again with its one stored entry changed by `change`.
    async fn reload_changed(self, change: impl FnOnce(&mut Value)) -> Self {
        let (key, mut entry) = self.stored_entry();
        change(&mut entry["d"]);
        self.reload_storing(Some((key, entry))).await
    }

    /// [`Setup::reload_changed`], the entry stored only once the wallet has read its feed to the
    /// end since the load, so that nothing but the entry holds its automatic payments.
    async fn reload_read_changed(self, change: impl FnOnce(&mut Value)) -> Self {
        let (key, mut entry) = self.stored_entry();
        change(&mut entry["d"]);
        let mut batch = WriteBatch::new();
        let ns = client_namespace(&self.wallet.app_id());
        batch.delete(&ns, key.clone()).unwrap();
        self.store.commit(batch).unwrap();
        let mut s = self.reload().await;
        s.receive().await;
        s.load_storing(key, &entry).await;
        s
    }

    /// Store `value` at `key`, and have the open wallet's client load its state from the store
    /// again, as it does after a read of its own that failed. The wallet's own reads stand.
    async fn load_storing(&mut self, key: Vec<u8>, value: &Value) {
        self.store_entry(key, value);
        self.w.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/feed".into(),
            after: 0,
        });
        Box::pin(self.wallet.app_mut().receive(None))
            .await
            .unwrap_err();
    }

    /// Store `value` at `key` for the wallet's client.
    fn store_entry(&self, key: Vec<u8>, value: &Value) {
        let mut batch = WriteBatch::new();
        let ns = client_namespace(&self.wallet.app_id());
        let value = serde_json::to_vec(value).unwrap();
        batch.put(&ns, key, value).unwrap();
        self.store.commit(batch).unwrap();
    }

    /// Load the wallet again from its store, `entry` stored in it.
    async fn reload_storing(self, entry: Option<(Vec<u8>, Value)>) -> Self {
        if let Some((key, value)) = entry {
            self.store_entry(key, &value);
        }
        let app_id = self.wallet.app_id();
        drop(self.wallet);
        let clock = Arc::clone(&self.w.clock);
        let store = self.store.clone();
        let signer = &self.w.alice;
        let wallet = Box::pin(self.w.load_with(signer, store, app_id, clock, day_window())).await;
        Self { wallet, ..self }
    }

    /// Load the wallet again with its one stored entry stored for good, for `reason`, and its
    /// client telling of it as after a restore that brought it back (Dispatch spec 12.4).
    async fn stored_for_good(self, reason: &str) -> Self {
        let s = self
            .reload_changed(|entry| entry["reason"] = json!(reason))
            .await;
        let (_, mut tells) = s.stored_entry();
        tells["d"] = json!({ "next": 0, "until": u64::from(u32::MAX) });
        s.reload_storing(Some((b"retell".to_vec(), tells))).await
    }

    /// Bob's shop sends `kind`, of what alice's wallet holds no record of.
    fn send_of_none_held(&self, kind: &str, refs: usize, body: Value) {
        self.w.inject(
            &self.w.bob,
            "shop",
            &self.w.alice,
            &[self.wallet.app_id()],
            kind,
            vec![[7; 32], [8; 32]][..refs].to_vec(),
            body.as_object().cloned().unwrap(),
        );
    }

    /// How many stops the wallet keeps beside its records.
    async fn kept_stops(&self) -> usize {
        let mut kept = 0;
        for prefix in [&b"kc/"[..], &b"ae/"[..]] {
            let app = self.wallet.app();
            kept += app.protocol_scan("paykit", prefix).await.unwrap().len();
        }
        kept
    }

    /// Bob's request of `draft`, received by the wallet, and the shop's record of it.
    async fn requested(&mut self, draft: paykit_sdk::RequestDraft) -> (RequestRef, [u8; 32]) {
        let request = Box::pin(request_from(&mut self.shop, self.w.alice_id(), draft)).await;
        self.receive().await;
        let sales = self.shop.payee_activity().await.unwrap();
        let sale = sales
            .iter()
            .find(|sale| sale.request_hash == Some(request.request_hash))
            .unwrap();
        (request, sale.record)
    }

    /// A one-time request of bob's that never expires.
    pub(crate) async fn one_time(&mut self, amount: &str) -> (RequestRef, [u8; 32]) {
        let mut draft = draft(amount, self.w.clock.now_ms());
        draft.proposal_expires_at_ms = None;
        self.requested(draft).await
    }

    pub(crate) async fn cancel(&mut self, sale: &[u8; 32]) {
        Box::pin(self.shop.cancel_sent_request(sale, None))
            .await
            .unwrap();
    }

    /// Bob's shop ends [`Setup::allowance`].
    async fn end_allowance(&mut self) {
        let ended = self.wallet.allowance(&self.allowance).await.unwrap();
        let entries = self.shop.allowances().await.unwrap().entries;
        let accepted = entries
            .iter()
            .find(|entry| entry.allowance_id == ended.allowance_id)
            .unwrap();
        Box::pin(self.shop.end_allowance(&accepted.record))
            .await
            .unwrap();
    }

    /// Bob sends another request, which the wallet hasn't read.
    async fn sends_another(&mut self) -> RequestRef {
        let other = draft("9", self.w.clock.now_ms());
        Box::pin(request_from(&mut self.shop, self.w.alice_id(), other)).await
    }

    /// The wallet reads one message while a call waits, and leaves what came after it.
    async fn receive_one(&mut self) {
        let calls = WaitingCalls::default();
        let _call = calls.add();
        let read = Box::pin(self.wallet.receive_until_called(&calls)).await;
        let read = read.unwrap();
        assert_eq!(read.applied.len(), 1);
        assert!(read.report.more && !read.report.stopped);
        assert!(self.wallet.reads_on());
    }

    /// The wallet reads on once no call waits any more.
    async fn read_on(&mut self) {
        let calls = WaitingCalls::default();
        drop(calls.add());
        let read = Box::pin(self.wallet.receive_until_called(&calls)).await;
        let report = read.unwrap().report;
        assert!(!report.more && !report.stopped);
        assert!(!self.wallet.reads_on());
    }

    /// Another Allowance bob's shop accepted, granted to the wallet as the first is: the
    /// wallet's record of it.
    async fn second_allowance(&mut self) -> [u8; 32] {
        let bob = self.w.bob_id();
        let proposed = Box::pin(self.wallet.propose_executable_allowance(
            bob,
            terms(),
            UserConfirmed::new(),
        ))
        .await
        .unwrap();
        Box::pin(self.shop.receive(None)).await.unwrap();
        let entries = self.shop.allowances().await.unwrap().entries;
        let offer = entries
            .iter()
            .find(|entry| entry.allowance_id == proposed.allowance_id)
            .unwrap();
        Box::pin(self.shop.accept_allowance(&offer.record))
            .await
            .unwrap();
        self.receive().await;
        Box::pin(self.wallet.resume_allowance_executor(&proposed.record))
            .await
            .unwrap();
        self.receive().await;
        let granted = self.wallet.allowance(&proposed.record).await.unwrap();
        assert!(granted.consented);
        assert_ne!(proposed.record, self.allowance);
        proposed.record
    }

    /// Bob's shop sends a rejection of [`Setup::allowance`], which it had accepted.
    async fn reject_allowance_late(&self) {
        let app = self.wallet.app();
        let held = app.shared_record(&self.allowance).await.unwrap().unwrap();
        let value = held.content.value().unwrap();
        let record = AllowanceRecord::read(value, &app.identity()).unwrap();
        let body = json!({ "allowance_id": record.allowance_id.as_str() });
        self.w.inject(
            &self.w.bob,
            "shop",
            &self.w.alice,
            &[self.wallet.app_id()],
            "paykit.allowance_rejection",
            vec![record.proposal.hash()],
            body.as_object().cloned().unwrap(),
        );
    }

    /// Carol's request to alice, which the wallet hasn't read; her identity.
    async fn requested_by_carol(&mut self) -> [u8; 32] {
        let scopes = AppScopes::new().request().build().unwrap();
        let mut carol = Box::pin(self.w.join(&self.w.carol, "carol", scopes)).await;
        let carol_id = self.w.carol_id();
        self.wallet.app_mut().invite(&carol_id).await.unwrap();
        let theirs = draft("1", self.w.clock.now_ms());
        Box::pin(request_from(&mut carol, self.w.alice_id(), theirs)).await;
        carol_id
    }

    async fn accept_under_allowance(&mut self, request: &RequestRef) -> paykit_sdk::Result<()> {
        Box::pin(
            self.wallet
                .accept_subscription_under_allowance(request, &self.allowance),
        )
        .await
        .map(|_| ())
    }

    async fn under_allowance(&mut self, request: &RequestRef) -> paykit_sdk::Result<PayOutcome> {
        let allowance = self.allowance;
        self.under(&allowance, request).await
    }

    async fn under(
        &mut self,
        allowance: &[u8; 32],
        request: &RequestRef,
    ) -> paykit_sdk::Result<PayOutcome> {
        Box::pin(self.wallet.pay_under_allowance(request, allowance))
            .await
            .outcome
    }

    /// Whether nothing was ever asked of the payment method and no payment was opened.
    /// A payment of `request` left in flight at an idempotent method without history, which a
    /// resume repeats.
    async fn in_flight(&mut self, pays: Pays, request: &RequestRef) -> AttemptId {
        self.w.rail.next(Behaviour::Hang);
        let first = pays.pay(self, request).await.unwrap();
        assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
        let attempt = first.attempt_id();
        self.w.rail.forget_history(&attempt);
        repeat_without_method_history(&self.w);
        attempt
    }

    /// A resume reports `attempt` as it stands and doesn't repeat it.
    async fn repeat_withheld(&mut self, attempt: &AttemptId) {
        let resumed = Box::pin(self.wallet.resume_payments()).await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id, .. }]
                if attempt_id == attempt),
            "{resumed:?}"
        );
        assert_eq!(self.w.rail.pay_calls(attempt), 1);
    }

    async fn nothing_paid(&self) -> bool {
        self.w.rail.all_pay_calls().is_empty() && self.wallet.payments().await.unwrap().is_empty()
    }
}

/// Whether `error` is the temporary refusal while a message of the payee waits.
fn refused_unjudged(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::NotNow(NotNowReason::ReadAgain(reason)))
            if reason.contains("waits to be judged")
    )
}

/// Whether `error` is the temporary refusal until a read got to the end of the feed.
fn refused_unread(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::NotNow(NotNowReason::ReadAgain(reason)))
            if reason.contains("isn't read to its end")
    )
}

/// Whether `error` is the refusal while an answer to the Allowance waits.
fn refused_for_a_reply(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::HeldForUser(HeldForUserReason::AllowanceExecutionHeld(reason)))
            if reason.contains("a reply to the Allowance waits")
    )
}

/// What a payment pays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Pays {
    /// A one-time request under the Allowance.
    RequestUnderAllowance,
    /// A one-time request the user pays.
    RequestByHand,
    /// January of a subscription by the app's own policy.
    PeriodByPolicy,
    /// January of a subscription under the Allowance.
    PeriodUnderAllowance,
    /// January of a subscription the user pays.
    PeriodByHand,
}

impl Pays {
    const AUTOMATIC: [Self; 3] = [
        Self::RequestUnderAllowance,
        Self::PeriodByPolicy,
        Self::PeriodUnderAllowance,
    ];

    /// Bob's request for this payment, accepted when it is a subscription, and the shop's
    /// record of it.
    pub(crate) async fn request(self, s: &mut Setup) -> (RequestRef, [u8; 32]) {
        if matches!(self, Self::RequestUnderAllowance | Self::RequestByHand) {
            return s.one_time("5").await;
        }
        let (request, sale) = s.requested(monthly()).await;
        if self == Self::PeriodUnderAllowance {
            s.accept_under_allowance(&request).await.unwrap();
        } else {
            Box::pin(s.wallet.accept_subscription(&request))
                .await
                .unwrap();
        }
        Box::pin(s.shop.receive(None)).await.unwrap();
        (request, sale)
    }

    pub(crate) async fn pay(
        self,
        s: &mut Setup,
        request: &RequestRef,
    ) -> paykit_sdk::Result<PayOutcome> {
        let options = PayOptions::default();
        match self {
            Self::RequestUnderAllowance => s.under_allowance(request).await,
            Self::RequestByHand => {
                Box::pin(s.wallet.pay_request(request, options))
                    .await
                    .outcome
            }
            Self::PeriodByPolicy => by_policy(&mut s.wallet, request, january()).await,
            Self::PeriodUnderAllowance => {
                Box::pin(s.wallet.pay_period_under_allowance(request, &january()))
                    .await
                    .outcome
            }
            Self::PeriodByHand => by_user(&mut s.wallet, request, january(), options).await,
        }
    }
}

#[tokio::test]
async fn test_unjudged_cancellation_holds_an_automatic_payment_until_it_is_recorded() {
    for pays in Pays::AUTOMATIC {
        for reload in [false, true] {
            let mut s = Setup::new().await;
            let (request, sale) = pays.request(&mut s).await;
            s.cancel(&sale).await;
            s.receive_unjudged().await;
            if reload {
                s = s.reload().await;
            }
            assert!(s.waits().await);
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert!(refused_unjudged(&error), "{pays:?}: {error:?}");
            assert!(s.nothing_paid().await);

            s.receive().await;
            assert!(!s.waits().await);
            let view = s.wallet.request(&request).await.unwrap();
            assert_eq!(view.status, RequestStatus::Cancelled, "{pays:?}");
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{pays:?}");
            assert!(s.nothing_paid().await);
        }
    }
}

#[tokio::test]
async fn test_unjudged_cancellation_holds_while_its_sender_is_still_to_be_looked_up() {
    // Every Homeserver answers. The read came to the end of the feed, and bob's cancellation
    // waits for his `identity.json`, which is asked for beside the wallet.
    for pays in Pays::AUTOMATIC {
        let mut s = Setup::new().await;
        let (request, sale) = pays.request(&mut s).await;
        s.cancel(&sale).await;
        s.receive_awaiting_bob().await;
        let error = pays.pay(&mut s, &request).await.unwrap_err();
        assert!(refused_unjudged(&error), "{pays:?}: {error:?}");
        assert!(s.nothing_paid().await);

        look_up(&mut s.wallet, s.w.bob_id()).await;
        s.receive().await;
        let error = pays.pay(&mut s, &request).await.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{pays:?}");
        assert!(s.nothing_paid().await);
    }
}

#[tokio::test]
async fn test_unjudged_allowance_end_holds_an_automatic_payment_until_it_is_recorded() {
    for pays in [Pays::RequestUnderAllowance, Pays::PeriodUnderAllowance] {
        for reload in [false, true] {
            let mut s = Setup::new().await;
            let (request, _) = pays.request(&mut s).await;
            s.end_allowance().await;
            s.receive_unjudged().await;
            if reload {
                s = s.reload().await;
            }
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert!(refused_unjudged(&error), "{pays:?}: {error:?}");
            assert!(s.nothing_paid().await);

            s.receive().await;
            let ended = s.wallet.allowance(&s.allowance).await.unwrap();
            assert_eq!(ended.status, AllowanceStatus::Ended);
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert!(error.refusal().is_some(), "{pays:?}: {error:?}");
            assert!(!refused_unjudged(&error), "{pays:?}: {error:?}");
            assert!(s.nothing_paid().await);
        }
    }
}

#[tokio::test]
async fn test_unjudged_cancellation_stored_locally_holds_until_the_next_receive_judges_it() {
    // Past the bounded wait the cancellation is stored and the feed goes on (Dispatch spec
    // 8.2). The receive after bob's Homeserver answers again judges the stored one.
    let mut s = Setup::new().await;
    let (request, sale) = s.one_time("5").await;
    s.cancel(&sale).await;
    s.store_unjudged().await;
    let mut s = s.reload().await;
    let error = s.under_allowance(&request).await.unwrap_err();
    assert!(refused_unjudged(&error), "{error:?}");

    s.receive().await;
    assert!(!s.waits().await);
    assert!(s.stored().await.is_empty());
    let view = s.wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Cancelled);
    let error = s.under_allowance(&request).await.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::Cancelled));
    assert!(s.nothing_paid().await);
}

#[tokio::test]
async fn test_unjudged_message_leaves_payments_by_hand_and_ends_when_harmless() {
    // Bob cancels one request: the wallet can't tell which while the message waits. The user
    // still pays another by hand, and a third is paid automatically once it is judged.
    let mut s = Setup::new().await;
    let (_, cancelled) = s.one_time("1").await;
    let (by_hand, _) = s.one_time("2").await;
    let (automatic, _) = s.one_time("3").await;
    s.cancel(&cancelled).await;
    s.receive_unjudged().await;
    let error = s.under_allowance(&automatic).await.unwrap_err();
    assert!(refused_unjudged(&error), "{error:?}");
    assert!(s.nothing_paid().await);
    let paid = Pays::RequestByHand.pay(&mut s, &by_hand).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    // The payment by hand looked bob up, and judged what waited first.
    assert!(!s.waits().await);
    // What came after it on the feed isn't read yet.
    let error = s.under_allowance(&automatic).await.unwrap_err();
    assert!(refused_unread(&error), "{error:?}");
    s.receive().await;
    let paid = s.under_allowance(&automatic).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(s.w.rail.all_executions().len(), 2);
}

/// Where bob's cancellation waits when the user pays.
#[derive(Clone, Copy, Debug)]
enum Waits {
    /// On the feed, for a check of its sender.
    OnTheFeed,
    /// In local storage, for a check of its sender.
    Unverified,
    /// In local storage, its sender checked, since the store failed.
    StoreFailed,
}

#[tokio::test]
async fn test_unjudged_cancellation_refuses_a_payment_by_hand_that_can_judge_it() {
    for pays in [Pays::RequestByHand, Pays::PeriodByHand] {
        for waits in [Waits::OnTheFeed, Waits::Unverified, Waits::StoreFailed] {
            let case = format!("{pays:?}, {waits:?}");
            let mut s = Setup::new().await;
            let (request, sale) = pays.request(&mut s).await;
            s.receive().await;
            s.cancel(&sale).await;
            match waits {
                Waits::OnTheFeed => s.receive_unjudged().await,
                Waits::Unverified => s.store_unjudged().await,
                Waits::StoreFailed => {
                    let record = s.record_of(&request);
                    s.store_failing(&record).await;
                }
            }
            let mut s = s.reload().await;
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{case}");
            assert!(s.nothing_paid().await, "{case}");
            let view = s.wallet.request(&request).await.unwrap();
            assert_eq!(view.status, RequestStatus::Cancelled, "{case}");
        }
    }
}

/// The next batch at alice's Dispatch doesn't reach it. Her client sends it again with the
/// next one.
fn next_write_fails(s: &Setup) {
    s.w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "/ops".into(),
        after: 0,
    });
}

#[tokio::test]
async fn test_unjudged_cancellation_whose_write_failed_refuses_every_payment() {
    // Bob's cancellation is kept, and its write into the request's record doesn't reach the
    // Dispatch: in a receive before the payment, or in the read the user's payment makes. The
    // payment sends that write again, and goes by the record it leaves.
    let in_a_receive = [
        Pays::RequestUnderAllowance,
        Pays::RequestByHand,
        Pays::PeriodByPolicy,
        Pays::PeriodUnderAllowance,
        Pays::PeriodByHand,
    ]
    .map(|pays| (pays, false));
    let in_the_payment = [Pays::RequestByHand, Pays::PeriodByHand].map(|pays| (pays, true));
    let mut not_refused = Vec::new();
    for (pays, in_the_payment) in in_a_receive.into_iter().chain(in_the_payment) {
        let case = format!("{pays:?}, in the payment: {in_the_payment}");
        let mut s = Setup::new().await;
        let (request, sale) = pays.request(&mut s).await;
        s.receive().await;
        s.cancel(&sale).await;
        let unreached = s.w.alice.dispatch().unreached_bodies().len();
        if in_the_payment {
            s.receive_unjudged().await;
            next_write_fails(&s);
        } else {
            next_write_fails(&s);
            s.receive().await;
            assert_eq!(s.kept_stops().await, 1, "{case}");
        }
        let paid = pays.pay(&mut s, &request).await;
        let failed = s.w.alice.dispatch().unreached_bodies().len() - unreached;
        assert_eq!(failed, 1, "{case}");
        let refused = matches!(&paid, Err(error) if error.refusal() == Some(&Refusal::Cancelled));
        if !refused || !s.nothing_paid().await {
            not_refused.push((case, paid));
        }
    }
    assert!(not_refused.is_empty(), "{not_refused:#?}");
}

#[tokio::test]
async fn test_unjudged_cancellation_whose_write_failed_refuses_an_acceptance() {
    let mut s = Setup::new().await;
    let (request, sale) = s.requested(monthly()).await;
    s.receive().await;
    s.cancel(&sale).await;
    next_write_fails(&s);
    s.receive().await;
    assert_eq!(s.kept_stops().await, 1);
    let accepted = Box::pin(s.wallet.accept_subscription(&request)).await;
    let error = accepted.map(drop).unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{error:?}");
}

#[tokio::test]
async fn test_unjudged_messages_a_payment_read_are_told_after_a_later_step_failed() {
    // Before the user's payment the wallet reads bob's messages, and its store then fails a
    // step after the read. The payment ends with that, and the next receive tells of the
    // messages once.
    let mut s = Setup::new().await;
    let (request, sale) = s.one_time("1").await;
    s.receive().await;
    s.cancel(&sale).await;
    s.receive_unjudged().await;
    s.store.fail_next_scan(b"se/");
    let error = Pays::RequestByHand.pay(&mut s, &request).await.unwrap_err();
    assert!(
        matches!(
            error,
            PaykitError::Client(AppError::Store(StoreError::Unavailable))
        ),
        "{error:?}"
    );
    assert!(!s.waits().await);
    let mut told = 0;
    for _ in 0..2 {
        let events = s.wallet.receive(None).await.unwrap().report.events;
        let cancellation = |event: &&AppEvent| {
            matches!(event, AppEvent::MessageReceived { kind, .. }
                if kind == "paykit.payment_request_cancellation")
        };
        told += events.iter().filter(cancellation).count();
    }
    assert_eq!(told, 1);
    assert!(s.nothing_paid().await);
}

#[tokio::test]
async fn test_unjudged_messages_a_payment_read_are_told_after_the_store_went_down() {
    // As above, with a store that answers nothing more from the step that fails until the
    // payment ended. `accepted`: the read also tells of a rejection bob's Dispatch took, and
    // the store goes down as the wallet looks whether the host is told of it.
    for accepted in [false, true] {
        let mut s = Setup::new().await;
        let (request, sale) = s.one_time("1").await;
        let (other, _) = s.one_time("2").await;
        s.receive().await;
        s.cancel(&sale).await;
        s.receive_unjudged().await;
        if accepted {
            let rejection = s.wallet.reject_request(&other, None).await.unwrap();
            let kept = format!("p/paykit/qs/{rejection}");
            s.store.fail_get_after(kept.as_bytes(), 0);
        } else {
            s.store.fail_next_scan(b"se/");
        }
        s.store.stay_down();
        assert!(s.waits().await, "{accepted}");
        let error = Pays::RequestByHand.pay(&mut s, &request).await.unwrap_err();
        assert!(
            matches!(
                error,
                PaykitError::Client(AppError::Store(StoreError::Unavailable))
            ),
            "{accepted}: {error:?}"
        );
        s.store.heal();
        let mut told = 0;
        for _ in 0..2 {
            let events = s.wallet.receive(None).await.unwrap().report.events;
            let cancellation = |event: &&AppEvent| {
                matches!(event, AppEvent::MessageReceived { kind, .. }
                    if kind == "paykit.payment_request_cancellation")
            };
            told += events.iter().filter(cancellation).count();
        }
        assert_eq!(told, 1, "{accepted}");
        assert!(s.nothing_paid().await, "{accepted}");
    }
}

#[tokio::test]
async fn test_unjudged_message_shows_to_the_host_of_its_sender_only() {
    // The host asks before it starts an Allowance: no request goes for the answer.
    let mut s = Setup::new().await;
    let (_, sale) = s.one_time("5").await;
    let (bob, carol) = (s.w.bob_id(), s.w.carol_id());
    assert!(!s.wallet.has_unjudged_message_from(&bob).await.unwrap());
    s.cancel(&sale).await;
    s.receive_unjudged().await;
    let from = s.w.router.log().len();
    assert!(s.wallet.has_unjudged_message_from(&bob).await.unwrap());
    assert!(!s.wallet.has_unjudged_message_from(&carol).await.unwrap());
    assert_eq!(s.w.router.log().len(), from);
    s.receive().await;
    assert!(!s.wallet.has_unjudged_message_from(&bob).await.unwrap());
}

#[tokio::test]
async fn test_unjudged_message_of_another_contact_holds_nothing() {
    for pays in Pays::AUTOMATIC {
        let mut s = Setup::new().await;
        let (request, _) = pays.request(&mut s).await;
        let carol_id = s.requested_by_carol().await;
        s.receive_unjudged().await;
        let app = s.wallet.app_mut();
        assert!(app.has_undecided_from(&carol_id).await.unwrap());
        assert!(!s.waits().await);
        let paid = pays.pay(&mut s, &request).await.unwrap();
        assert!(
            matches!(paid, PayOutcome::Paid { .. }),
            "{pays:?}: {paid:?}"
        );
    }
}

#[tokio::test]
async fn test_unjudged_cancellation_between_the_plan_and_the_last_check_holds_the_handoff() {
    // The payment waits for its funding when bob's cancellation comes: the last check before
    // the handoff keeps it waiting, and the cancellation, once recorded, ends it.
    let mut s = Setup::new().await;
    let (request, sale) = s.one_time("5").await;
    let staged = Box::pin(s.wallet.pay_under_allowance_staged(
        &request,
        &s.allowance,
        |_ctx| async {
            paykit_sdk::ExecutorDecision::Allow(paykit_sdk::ExecutorPayOptions::default())
        },
        |_staged| async { paykit_sdk::CommitOutcome::Pending },
    ))
    .await
    .outcome
    .unwrap();
    let attempt = staged.attempt_id();
    s.cancel(&sale).await;
    s.receive_unjudged().await;
    let from = s.w.router.log().len();
    let held = Box::pin(s.wallet.fund_staged_attempt(attempt))
        .await
        .unwrap();
    assert!(matches!(held, PayOutcome::Pending { .. }), "{held:?}");
    // Held before the reads for the handoff, the deny list's among them.
    let log = s.w.router.log();
    assert!(!log[from..].iter().any(|line| line.contains("/allow")));
    let payments = s.wallet.payments().await.unwrap();
    assert_eq!(payments.len(), 1);
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Attempted);
    assert!(s.w.rail.all_pay_calls().is_empty());

    s.receive().await;
    let ended = Box::pin(s.wallet.fund_staged_attempt(attempt))
        .await
        .unwrap_err();
    assert!(
        matches!(ended.refusal(), Some(Refusal::AttemptFailed(inner))
            if **inner == Refusal::Cancelled),
        "{ended:?}"
    );
    assert!(s.w.rail.all_pay_calls().is_empty());
}

/// What the message that waits turns out to be.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Waiting {
    Cancellation,
    /// Another request of bob's.
    Harmless,
}

#[tokio::test]
async fn test_unjudged_message_withholds_every_repeat_until_it_is_judged() {
    // A handoff left in flight at an idempotent method without history, which a resume would
    // repeat, whoever started it. While bob's message waits the attempt stays as it is.
    for pays in [
        Pays::RequestUnderAllowance,
        Pays::RequestByHand,
        Pays::PeriodByPolicy,
        Pays::PeriodUnderAllowance,
        Pays::PeriodByHand,
    ] {
        for waiting in [Waiting::Cancellation, Waiting::Harmless] {
            let case = format!("{pays:?} {waiting:?}");
            let mut s = Setup::new().await;
            let (request, sale) = pays.request(&mut s).await;
            let attempt = s.in_flight(pays, &request).await;
            match waiting {
                Waiting::Cancellation => s.cancel(&sale).await,
                Waiting::Harmless => {
                    let other = draft("9", s.w.clock.now_ms());
                    Box::pin(request_from(&mut s.shop, s.w.alice_id(), other)).await;
                }
            }
            s.receive_unjudged().await;
            let before = s.wallet.payments().await.unwrap();
            let resumed = Box::pin(s.wallet.resume_payments()).await.unwrap();
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id, .. }]
                    if *attempt_id == attempt),
                "{case}: {resumed:?}"
            );
            assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{case}");
            assert_eq!(s.wallet.payments().await.unwrap(), before, "{case}");

            s.receive().await;
            assert!(!s.waits().await);
            let resumed = Box::pin(s.wallet.resume_payments()).await.unwrap();
            let record = request_record(&s.w, &s.wallet, &request).await;
            if waiting == Waiting::Cancellation {
                assert!(record.cancellation.is_some(), "{case}");
                assert!(
                    matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
                    "{case}: {resumed:?}"
                );
                assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{case}");
            } else {
                assert!(record.cancellation.is_none(), "{case}");
                assert_eq!(s.w.rail.pay_calls(&attempt), 2, "{case}");
            }
            assert_eq!(s.w.rail.executions(&attempt), 1, "{case}");
        }
    }
}

/// A message of the payee's that stops something.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stop {
    /// The cancellation of another request than the one paid.
    Cancellation,
    AllowanceEnd,
}

impl Stop {
    /// Bob sends it, once the wallet's feed has shown its own writes of the record. Returns
    /// the wallet's record it stops, and the request it cancels.
    async fn send(self, s: &mut Setup) -> ([u8; 32], Option<RequestRef>) {
        match self {
            Self::Cancellation => {
                let (cancelled, sale) = s.one_time("1").await;
                s.receive().await;
                s.cancel(&sale).await;
                (s.record_of(&cancelled), Some(cancelled))
            }
            Self::AllowanceEnd => {
                s.receive().await;
                s.end_allowance().await;
                (s.allowance, None)
            }
        }
    }
}

#[tokio::test]
async fn test_unjudged_stop_stored_as_the_store_failed_holds_until_it_is_judged() {
    // Bob's stop is stored because the wallet's store failed, its sender checked. It holds
    // back every automatic payment to him, and once judged only what it stops.
    for stop in [Stop::Cancellation, Stop::AllowanceEnd] {
        for pays in Pays::AUTOMATIC {
            let case = format!("{stop:?} {pays:?}");
            let mut s = Setup::new().await;
            let (request, _) = pays.request(&mut s).await;
            let (by_hand, _) = s.one_time("2").await;
            let (stopped, _) = stop.send(&mut s).await;
            s.store_failing(&stopped).await;
            for _ in 0..2 {
                let error = pays.pay(&mut s, &request).await.unwrap_err();
                assert!(refused_unjudged(&error), "{case}: {error:?}");
                assert!(s.nothing_paid().await, "{case}");
                s = s.reload().await;
            }
            let paid = Pays::RequestByHand.pay(&mut s, &by_hand).await.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");

            s.receive().await;
            assert!(s.stored().await.is_empty(), "{case}");
            let outcome = pays.pay(&mut s, &request).await;
            if stop == Stop::Cancellation || pays == Pays::PeriodByPolicy {
                let paid = outcome.unwrap();
                assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
            } else {
                let error = outcome.unwrap_err();
                assert!(!refused_unjudged(&error), "{case}: {error:?}");
                assert_eq!(s.w.rail.all_executions().len(), 1, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn test_unjudged_stop_kept_while_stored_holds_only_what_it_stops() {
    // The wallet keeps bob's stop, beside its record or in it, while its client still stores
    // the message: what it names is stopped, and his other payments go on.
    for stop in [Stop::Cancellation, Stop::AllowanceEnd] {
        for recorded in [false, true] {
            let case = format!("{stop:?} recorded: {recorded}");
            let mut s = Setup::new().await;
            let pays = match stop {
                Stop::Cancellation => Pays::RequestUnderAllowance,
                Stop::AllowanceEnd => Pays::PeriodByPolicy,
            };
            let (request, _) = pays.request(&mut s).await;
            let (under_allowance, _) = s.one_time("2").await;
            let (stopped, cancelled) = stop.send(&mut s).await;
            s.store_failing(&stopped).await;
            let (key, mut entry) = s.stored_entry();
            if !recorded {
                refuse_writes(&s.w.alice, 1);
            }
            s.receive().await;
            assert!(s.stored().await.is_empty(), "{case}");
            let prefix = match stop {
                Stop::Cancellation => &b"kc/"[..],
                Stop::AllowanceEnd => &b"ae/"[..],
            };
            let kept = s.wallet.app().protocol_scan("paykit", prefix).await;
            assert_eq!(kept.unwrap().len(), usize::from(!recorded), "{case}");
            // Stored for a reason no read tries it again for, so it is there after the read
            // every automatic payment waits for.
            entry["d"]["reason"] = json!("Refused");
            let mut s = s.reload_storing(Some((key, entry))).await;
            s.receive().await;
            assert_eq!(s.stored().await, [ParkReason::Refused], "{case}");

            let named = cancelled.unwrap_or(under_allowance);
            let error = s.under_allowance(&named).await.unwrap_err();
            assert!(!refused_unjudged(&error), "{case}: {error:?}");
            assert!(!refused_unread(&error), "{case}: {error:?}");
            assert!(s.nothing_paid().await, "{case}");
            let paid = pays.pay(&mut s, &request).await.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
        }
    }
}

#[tokio::test]
async fn test_unjudged_stored_message_holds_by_its_kind_not_by_what_it_is_stored_for() {
    // With its sender checked, bob's stored cancellation holds back his payments whatever it
    // is stored for, and his stored request, such as one that waits for room, holds nothing.
    // The host's question before a new Allowance also counts the request while the client
    // tries its entry again: once recorded, it would be paid under the Allowance.
    let reasons = [
        json!("AwaitingAdmission"),
        json!("Quota"),
        json!("Refused"),
        json!("StoreUnavailable"),
        json!("ProtocolDeferred"),
        json!("Uncertain"),
        json!("Released"),
        json!({ "AwaitingKey": { "data_epoch": 9 } }),
    ];
    for cancels in [true, false] {
        let mut s = Setup::new().await;
        let mut payable = Vec::new();
        for _ in &reasons {
            payable.push(s.one_time("1").await.0);
        }
        if cancels {
            let (_, sale) = s.one_time("2").await;
            s.cancel(&sale).await;
        } else {
            let new = draft("2", s.w.clock.now_ms());
            Box::pin(request_from(&mut s.shop, s.w.alice_id(), new)).await;
        }
        s.store_unjudged().await;
        let error = s.under_allowance(&payable[0]).await.unwrap_err();
        assert!(refused_unjudged(&error), "{error:?}");
        for (reason, request) in reasons.iter().zip(&payable) {
            s = s
                .reload_changed(|entry| entry["reason"] = reason.clone())
                .await;
            // Kept by neither the client nor a note of the wallet's, a request stored for good
            // is never recorded.
            let for_good = reason == "Refused" || reason == "Uncertain";
            for (contact, waits) in [
                (s.w.bob_id(), cancels || !for_good),
                (s.w.carol_id(), false),
            ] {
                let counted = s.wallet.has_unjudged_message_from(&contact).await.unwrap();
                assert_eq!(counted, waits, "{reason}");
            }
            // The refusal names a waiting message before a feed not read since the load, so
            // the second one shows that the message holds nothing. A read would judge it.
            let error = s.under_allowance(request).await.unwrap_err();
            assert_eq!(refused_unjudged(&error), cancels, "{reason}: {error:?}");
            assert_eq!(refused_unread(&error), !cancels, "{reason}: {error:?}");
            if !cancels {
                s.wallet.take_feed_as_read();
                let paid = s.under_allowance(request).await.unwrap();
                assert!(
                    matches!(paid, PayOutcome::Paid { .. }),
                    "{reason}: {paid:?}"
                );
            }
        }
        assert_eq!(s.nothing_paid().await, cancels);
    }
}

#[tokio::test]
async fn test_unjudged_stored_message_that_doesnt_read_holds() {
    let mut s = Setup::new().await;
    let (automatic, _) = s.one_time("1").await;
    let (by_hand, _) = s.one_time("2").await;
    let new = draft("3", s.w.clock.now_ms());
    Box::pin(request_from(&mut s.shop, s.w.alice_id(), new)).await;
    s.store_unjudged().await;
    let mut s = s
        .reload_changed(|entry| {
            entry["reason"] = json!("Refused");
            entry["plaintext"] = json!(pubky_dispatch_core::enc::b64(b"no message"));
        })
        .await;
    let error = s.under_allowance(&automatic).await.unwrap_err();
    assert!(refused_unjudged(&error), "{error:?}");
    assert!(s.nothing_paid().await);
    let paid = Pays::RequestByHand.pay(&mut s, &by_hand).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_unjudged_stored_message_that_doesnt_read_holds_only_its_sender() {
    // One of carol's holds no payment to bob under his Allowance; one of bob's holds each.
    for pays in [Pays::RequestUnderAllowance, Pays::PeriodUnderAllowance] {
        for of_bob in [false, true] {
            let case = format!("{pays:?}, of bob: {of_bob}");
            let mut s = Setup::new().await;
            let (request, _) = pays.request(&mut s).await;
            if of_bob {
                let new = draft("3", s.w.clock.now_ms());
                Box::pin(request_from(&mut s.shop, s.w.alice_id(), new)).await;
            } else {
                s.requested_by_carol().await;
            }
            s.store_unjudged().await;
            let mut s = s
                .reload_read_changed(|entry| {
                    entry["reason"] = json!("Refused");
                    entry["plaintext"] = json!(pubky_dispatch_core::enc::b64(b"no message"));
                })
                .await;
            let stored = s.wallet.app_mut().parked_entries().await.unwrap();
            assert!(!stored[0].readable, "{case}");
            let outcome = pays.pay(&mut s, &request).await;
            if of_bob {
                let error = outcome.unwrap_err();
                assert!(refused_unjudged(&error), "{case}: {error:?}");
                assert!(s.nothing_paid().await, "{case}");
            } else {
                let paid = outcome.unwrap();
                assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
            }
        }
    }
}

#[tokio::test]
async fn test_stored_allowance_answer_holds_only_the_allowance_it_names() {
    let mut s = Setup::new().await;
    let other = s.second_allowance().await;
    let (first, _) = s.one_time("1").await;
    let (second, _) = s.one_time("2").await;
    s.receive().await;
    s.reject_allowance_late().await;
    let named = s.allowance;
    s.store_failing(&named).await;

    let error = s.under(&named, &first).await.unwrap_err();
    assert!(refused_for_a_reply(&error), "{error:?}");
    assert!(s.nothing_paid().await);
    let paid = s.under(&other, &first).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");

    // One that fails its own checks doesn't tell which Allowance it names: it holds both.
    let past_expiry = s.w.clock.now_ms() + 100 * 365 * 86_400_000;
    let mut s = s
        .reload_read_changed(|entry| entry["accepted_at_ms"] = json!(past_expiry))
        .await;
    for allowance in [named, other] {
        let error = s.under(&allowance, &second).await.unwrap_err();
        assert!(refused_for_a_reply(&error), "{error:?}");
    }
    assert_eq!(s.w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_stored_allowance_end_holds_only_the_allowance_it_names() {
    // The end is in the Allowance's record while the wallet's client still stores the message.
    let mut s = Setup::new().await;
    let other = s.second_allowance().await;
    let (request, _) = s.one_time("1").await;
    let (ended, _) = Stop::AllowanceEnd.send(&mut s).await;
    s.store_failing(&ended).await;
    let error = s.under(&other, &request).await.unwrap_err();
    assert!(refused_unjudged(&error), "{error:?}");
    let entry = s.stored_entry();
    s.receive().await;
    assert!(s.stored().await.is_empty());
    s.load_storing(entry.0, &entry.1).await;
    assert_eq!(s.stored().await, [ParkReason::StoreRejected]);

    let error = s.under(&ended, &request).await.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::AllowanceEnded));
    assert!(s.nothing_paid().await);
    let paid = s.under(&other, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_unjudged_stop_holds_an_acceptance_under_the_allowance_and_none_by_hand() {
    const ACCEPTANCE: &str = "paykit.payment_request_acceptance";
    // Bob cancels the subscription, or ends the Allowance, before the wallet accepts under
    // it: nothing is written or sent while his message waits, and the user can accept.
    for ends in [false, true] {
        for stored in [false, true] {
            let case = format!("ends: {ends}, stored: {stored}");
            let mut s = Setup::new().await;
            let (request, sale) = s.requested(monthly()).await;
            s.receive().await;
            let stopped = if ends {
                s.end_allowance().await;
                s.allowance
            } else {
                s.cancel(&sale).await;
                s.record_of(&request)
            };
            if stored {
                s.store_failing(&stopped).await;
            } else {
                s.receive_unjudged().await;
            }
            let error = s.accept_under_allowance(&request).await.unwrap_err();
            assert!(refused_unjudged(&error), "{case}: {error:?}");
            let record = request_record(&s.w, &s.wallet, &request).await;
            assert!(record.response.is_none(), "{case}");
            assert!(!s.shop_receives(ACCEPTANCE).await, "{case}");

            Box::pin(s.wallet.accept_subscription(&request))
                .await
                .unwrap();
            let record = request_record(&s.w, &s.wallet, &request).await;
            assert!(record.response.is_some(), "{case}");
            assert!(s.shop_receives(ACCEPTANCE).await, "{case}");
        }
    }
    // A message that stops nothing delays the acceptance until it is judged.
    let mut s = Setup::new().await;
    let (request, _) = s.requested(monthly()).await;
    let new = draft("1", s.w.clock.now_ms());
    Box::pin(request_from(&mut s.shop, s.w.alice_id(), new)).await;
    s.receive_unjudged().await;
    let error = s.accept_under_allowance(&request).await.unwrap_err();
    assert!(refused_unjudged(&error), "{error:?}");
    s.receive().await;
    s.accept_under_allowance(&request).await.unwrap();
    assert!(s.shop_receives(ACCEPTANCE).await);
}

#[tokio::test]
async fn test_unjudged_stored_stop_that_fails_its_checks_holds_nothing() {
    // A stored cancellation whose certificate had expired when it was accepted is dropped by
    // the checks, whenever they run: it can't stop anything, so it holds nothing back.
    let mut s = Setup::new().await;
    let (request, _) = s.one_time("1").await;
    let (_, sale) = s.one_time("2").await;
    s.cancel(&sale).await;
    s.store_unjudged().await;
    let mut s = s
        .reload_changed(|entry| entry["reason"] = json!("Refused"))
        .await;
    let error = s.under_allowance(&request).await.unwrap_err();
    assert!(refused_unjudged(&error), "{error:?}");
    let past_expiry = s.w.clock.now_ms() + 100 * 365 * 86_400_000;
    let mut s = s
        .reload_changed(|entry| entry["accepted_at_ms"] = json!(past_expiry))
        .await;
    s.receive().await;
    assert_eq!(s.stored().await, [ParkReason::Refused]);
    let paid = s.under_allowance(&request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_unjudged_stored_cancellation_of_the_wallets_own_sale_holds_nothing() {
    // Bob cancels a subscription he bought from alice. Stored for good, his message says
    // nothing of what alice pays him.
    let mut s = Setup::both_ways().await;
    let (request, _) = Pays::PeriodByPolicy.request(&mut s).await;
    let bought = Box::pin(request_from(&mut s.wallet, s.w.bob_id(), monthly())).await;
    Box::pin(s.shop.receive(None)).await.unwrap();
    Box::pin(s.shop.accept_subscription(&bought)).await.unwrap();
    s.receive().await;
    Box::pin(s.shop.cancel_request(&bought, None))
        .await
        .unwrap();
    s.store_unjudged().await;
    let error = Pays::PeriodByPolicy
        .pay(&mut s, &request)
        .await
        .unwrap_err();
    assert!(refused_unjudged(&error), "{error:?}");
    let mut s = s
        .reload_changed(|entry| entry["reason"] = json!("Refused"))
        .await;
    s.receive().await;
    assert_eq!(s.stored().await, [ParkReason::Refused]);
    let paid = Pays::PeriodByPolicy.pay(&mut s, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_unjudged_stored_cancellation_that_can_stop_nothing_holds_nothing() {
    // Bob's app that only pays cancels what he bought from another own app of alice's, with
    // and without a label, which the wallet holds no record of; and his app selling as
    // `books` names a request of his shop's, which it can't cancel (Paykit spec 3.4).
    for (app, label, held) in [
        ("buyer", None, false),
        ("buyer", Some("books"), false),
        ("books", None, true),
    ] {
        let case = format!("{app} {label:?}");
        let mut s = Setup::new().await;
        let (request, _) = s.one_time("1").await;
        let (other, _) = s.one_time("2").await;
        if app == "books" {
            Box::pin(s.w.labelled_shop(app, app)).await;
        } else {
            let scopes = AppScopes::new().pay().build().unwrap();
            Box::pin(s.w.join(&s.w.bob, app, scopes)).await;
        }
        let body = paykit_lib::bodies::RequestReply {
            reason: None,
            label: label.map(|label| paykit_lib::Label::parse(label).unwrap()),
        };
        s.w.inject(
            &s.w.bob,
            app,
            &s.w.alice,
            &[s.wallet.app_id()],
            "paykit.payment_request_cancellation",
            vec![if held { other.request_hash } else { [7; 32] }],
            body.to_body().unwrap(),
        );
        s.store_unjudged().await;
        let error = s.under_allowance(&request).await.unwrap_err();
        assert!(refused_unjudged(&error), "{case}: {error:?}");
        let mut s = s
            .reload_changed(|entry| entry["reason"] = json!("Refused"))
            .await;
        s.receive().await;
        assert_eq!(s.stored().await, [ParkReason::Refused], "{case}");
        let paid = s.under_allowance(&request).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
    }
}

#[tokio::test]
async fn test_unread_cancellation_holds_an_automatic_payment_until_the_feed_is_read() {
    // The read ended for a call that waited, before it came to bob's cancellation.
    for pays in Pays::AUTOMATIC {
        let mut s = Setup::new().await;
        let (request, sale) = pays.request(&mut s).await;
        s.receive().await;
        s.sends_another().await;
        s.cancel(&sale).await;
        s.receive_one().await;
        assert!(!s.waits().await);
        let error = pays.pay(&mut s, &request).await.unwrap_err();
        assert!(refused_unread(&error), "{pays:?}: {error:?}");
        assert!(s.nothing_paid().await);

        s.read_on().await;
        let error = pays.pay(&mut s, &request).await.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{pays:?}");
        assert!(s.nothing_paid().await);
    }
}

/// What ends a payment under the Allowance before it is made.
#[derive(Clone, Copy, Debug)]
enum Ends {
    /// Bob's shop cancels the request.
    Cancellation,
    /// Bob's shop ends the Allowance.
    AllowanceEnd,
    /// The user blocks bob on another app.
    Block,
}

#[tokio::test]
async fn test_unread_stop_that_comes_between_two_reads_cut_short_is_seen_before_a_payment() {
    // The page the wallet is handling when a call ends its read was shown before the stop came.
    // Whatever the wallet still reads of that page, no automatic payment goes until the feed was
    // read to its end, stop included (Paykit spec 8.1).
    for stop in [Ends::Cancellation, Ends::AllowanceEnd, Ends::Block] {
        let mut s = Setup::new().await;
        let scopes = AppScopes::new().manage_contacts().build().unwrap();
        let mut contacts = Box::pin(s.w.join(&s.w.alice, "contacts", scopes)).await;
        let (request, sale) = s.one_time("5").await;
        s.receive().await;
        for _ in 0..3 {
            s.sends_another().await;
        }
        s.receive_one().await;
        match stop {
            Ends::Cancellation => s.cancel(&sale).await,
            Ends::AllowanceEnd => s.end_allowance().await,
            Ends::Block => {
                let bob = s.w.bob_id();
                contacts.app_mut().deny(&bob).await.unwrap();
            }
        }
        // The two messages left on the page, each read for a call that waits.
        let calls = WaitingCalls::default();
        let call = calls.add();
        for left in [2, 1, 0] {
            let error = s.under_allowance(&request).await.unwrap_err();
            assert!(refused_unread(&error), "{stop:?}, {left} left: {error:?}");
            if left > 0 {
                let read = Box::pin(s.wallet.receive_until_called(&calls)).await;
                assert_eq!(read.unwrap().applied.len(), 1);
            }
        }
        drop(call);

        s.read_on().await;
        let error = s.under_allowance(&request).await.unwrap_err();
        let refusal = error.refusal().expect("a refusal");
        match stop {
            Ends::Cancellation => assert_eq!(refusal, &Refusal::Cancelled),
            Ends::AllowanceEnd => {
                let ended = s.wallet.allowance(&s.allowance).await.unwrap();
                assert_eq!(ended.status, AllowanceStatus::Ended);
                assert!(!refused_unread(&error), "{error:?}");
            }
            Ends::Block => assert!(
                matches!(
                    refusal,
                    Refusal::HeldForUser(HeldForUserReason::CounterpartyBlocked(_))
                ),
                "{error:?}"
            ),
        }
        assert!(s.nothing_paid().await, "{stop:?}");
    }
}

#[tokio::test]
async fn test_unread_feed_holds_no_payment_by_hand_and_ends_with_the_read() {
    for (pays, by_hand) in [
        (Pays::RequestUnderAllowance, Pays::RequestByHand),
        (Pays::PeriodByPolicy, Pays::PeriodByHand),
    ] {
        let mut s = Setup::new().await;
        let (request, _) = pays.request(&mut s).await;
        let (shown, _) = by_hand.request(&mut s).await;
        s.receive().await;
        s.sends_another().await;
        s.sends_another().await;
        s.receive_one().await;
        let error = pays.pay(&mut s, &request).await.unwrap_err();
        assert!(refused_unread(&error), "{pays:?}: {error:?}");
        let paid = by_hand.pay(&mut s, &shown).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");

        s.read_on().await;
        let paid = pays.pay(&mut s, &request).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        assert_eq!(s.w.rail.all_executions().len(), 2);
    }
}

#[tokio::test]
async fn test_unread_feed_holds_an_acceptance_under_the_allowance_and_none_by_hand() {
    let mut s = Setup::new().await;
    let (request, _) = s.requested(monthly()).await;
    let (by_hand, _) = s.requested(monthly()).await;
    s.receive().await;
    s.sends_another().await;
    s.sends_another().await;
    s.receive_one().await;
    let error = s.accept_under_allowance(&request).await.unwrap_err();
    assert!(refused_unread(&error), "{error:?}");
    let record = request_record(&s.w, &s.wallet, &request).await;
    assert!(record.response.is_none());
    Box::pin(s.wallet.accept_subscription(&by_hand))
        .await
        .unwrap();

    s.read_on().await;
    s.accept_under_allowance(&request).await.unwrap();
}

#[tokio::test]
async fn test_unread_feed_holds_after_a_load_and_after_a_read_that_failed() {
    let mut s = Setup::new().await;
    let (request, _) = s.one_time("5").await;
    let mut s = s.reload().await;
    let error = s.under_allowance(&request).await.unwrap_err();
    assert!(refused_unread(&error), "{error:?}");
    s.receive().await;

    s.w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "/feed".into(),
        after: 0,
    });
    Box::pin(s.wallet.receive(None)).await.unwrap_err();
    let error = s.under_allowance(&request).await.unwrap_err();
    assert!(refused_unread(&error), "{error:?}");
    assert!(s.nothing_paid().await);

    s.receive().await;
    let paid = s.under_allowance(&request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

/// After a read that fails, no wait for the feed ends at once for what the read before it left:
/// the host pauses first.
#[tokio::test]
async fn test_reads_on_only_after_a_read_that_ended_well() {
    let mut s = Setup::new().await;
    s.receive().await;
    for _ in 0..3 {
        s.sends_another().await;
    }
    s.receive_one().await;
    s.w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "/feed".into(),
        after: 0,
    });
    Box::pin(s.wallet.receive(None)).await.unwrap_err();
    assert!(!s.wallet.reads_on());

    // One that reads a message for a call that waits, leaves the last one, and then fails at
    // the wallet's own store.
    for _ in 0..2 {
        s.sends_another().await;
    }
    s.store.fail_next_scan(b"p/paykit/ob/");
    let calls = WaitingCalls::default();
    let call = calls.add();
    let read = Box::pin(s.wallet.receive_until_called(&calls)).await;
    let error = read.unwrap_err();
    assert!(
        matches!(
            error,
            PaykitError::Client(AppError::Store(StoreError::Unavailable))
        ),
        "{error}"
    );
    assert!(!s.wallet.reads_on());
    drop(call);
    let read = Box::pin(s.wallet.receive(None)).await.unwrap();
    assert!(!read.applied.is_empty(), "the last message was left");
}

#[tokio::test]
async fn test_unread_feed_withholds_every_repeat_until_it_is_read() {
    // A handoff left in flight at an idempotent method without history, as an app that ended
    // leaves it. A repeat is automatic whoever started the payment, so none goes before the
    // first read of the load gets to the end of the feed.
    for pays in [
        Pays::RequestUnderAllowance,
        Pays::RequestByHand,
        Pays::PeriodByPolicy,
        Pays::PeriodUnderAllowance,
        Pays::PeriodByHand,
    ] {
        let mut s = Setup::new().await;
        let (request, _) = pays.request(&mut s).await;
        let attempt = s.in_flight(pays, &request).await;
        let mut s = s.reload().await;
        s.repeat_withheld(&attempt).await;
        s.receive().await;
        Box::pin(s.wallet.resume_payments()).await.unwrap();
        assert_eq!(s.w.rail.pay_calls(&attempt), 2, "{pays:?}");
        assert_eq!(s.w.rail.executions(&attempt), 1, "{pays:?}");
    }
}

#[tokio::test]
async fn test_unread_cancellation_withholds_the_repeat_of_a_payment_by_hand() {
    // The read ended for a call that waited, before it came to bob's cancellation. Once read,
    // the cancellation itself withholds the repeat (Paykit spec 8.1).
    for pays in [Pays::RequestByHand, Pays::PeriodByHand] {
        let mut s = Setup::new().await;
        let (request, sale) = pays.request(&mut s).await;
        let attempt = s.in_flight(pays, &request).await;
        s.receive().await;
        s.sends_another().await;
        s.cancel(&sale).await;
        s.receive_one().await;
        assert!(!s.waits().await);
        s.repeat_withheld(&attempt).await;
        let record = request_record(&s.w, &s.wallet, &request).await;
        assert!(record.cancellation.is_none(), "{pays:?}");

        s.read_on().await;
        let record = request_record(&s.w, &s.wallet, &request).await;
        assert!(record.cancellation.is_some(), "{pays:?}");
        s.repeat_withheld(&attempt).await;
    }
}

#[tokio::test]
async fn test_receive_until_called_handles_each_message_once_in_order() {
    let mut s = Setup::new().await;
    s.receive().await;
    let mut sent = Vec::new();
    for _ in 0..3 {
        sent.push(s.sends_another().await.request_hash);
    }
    // A call waits at every read, and each still brings one message.
    let mut read = Vec::new();
    for _ in 0..2 {
        s.receive_one().await;
        let shown = s.wallet.requests().await.unwrap();
        read.push(shown.entries.len());
    }
    s.read_on().await;
    let shown = s.wallet.requests().await.unwrap();
    read.push(shown.entries.len());
    assert_eq!(read, [1, 2, 3]);
    for request_hash in sent {
        let of = |view: &&paykit_sdk::RequestView| view.request.request_hash == request_hash;
        assert_eq!(shown.entries.iter().filter(of).count(), 1);
    }
}

/// Why the client stores an entry for good, with no later try of its own.
const FOR_GOOD: [&str; 3] = ["Refused", "EffectTooLarge", "Uncertain"];

#[tokio::test]
async fn test_unjudged_stop_stored_for_good_is_kept_at_the_next_receive() {
    // The client never tries bob's stop again. It holds back every automatic payment to him
    // until the next receive keeps it; from then on it holds what it names alone.
    for stop in [Stop::Cancellation, Stop::AllowanceEnd] {
        for reason in FOR_GOOD {
            let case = format!("{stop:?} {reason}");
            let mut s = Setup::new().await;
            let pays = match stop {
                Stop::Cancellation => Pays::RequestUnderAllowance,
                Stop::AllowanceEnd => Pays::PeriodByPolicy,
            };
            let (request, _) = pays.request(&mut s).await;
            let (under_allowance, _) = s.one_time("2").await;
            let (stopped, cancelled) = stop.send(&mut s).await;
            s.store_failing(&stopped).await;
            let mut s = s.stored_for_good(reason).await;
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert!(refused_unjudged(&error), "{case}: {error:?}");

            s.receive().await;
            assert!(s.stored().await.is_empty(), "{case}");
            let named = cancelled.unwrap_or(under_allowance);
            let error = s.under_allowance(&named).await.unwrap_err();
            assert!(!refused_unjudged(&error), "{case}: {error:?}");
            assert!(s.nothing_paid().await, "{case}");
            let paid = pays.pay(&mut s, &request).await.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
        }
    }
}

#[tokio::test]
async fn test_unjudged_stop_of_none_held_stored_for_good_is_kept_for_its_30_days() {
    // Bob's stop names a request, or an Allowance, the wallet holds no record of: kept as one
    // received is, it holds back none of his payments, and goes with its 30 days.
    let id = paykit_lib::AllowanceId::generate().unwrap();
    for (kind, refs, body) in [
        ("paykit.payment_request_cancellation", 1, json!({})),
        (
            "paykit.allowance_end",
            2,
            json!({ "allowance_id": id.as_str() }),
        ),
    ] {
        for reason in FOR_GOOD {
            let case = format!("{kind} {reason}");
            let mut s = Setup::new().await;
            let (request, _) = s.one_time("1").await;
            s.send_of_none_held(kind, refs, body.clone());
            s.store_unjudged().await;
            let mut s = s.stored_for_good(reason).await;
            let error = s.under_allowance(&request).await.unwrap_err();
            assert!(refused_unjudged(&error), "{case}: {error:?}");

            s.receive().await;
            assert!(s.stored().await.is_empty(), "{case}");
            assert_eq!(s.kept_stops().await, 1, "{case}");
            let paid = s.under_allowance(&request).await.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");

            s.w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS + 1);
            s.receive().await;
            assert_eq!(s.kept_stops().await, 0, "{case}");
        }
    }
}

#[tokio::test]
async fn test_unjudged_cancellation_stored_for_good_at_an_app_that_also_sells() {
    // The wallet buys from bob and sells to him, so his app's cancellation, which names no
    // label, may be of either. Kept as the stop of the request the wallet holds, or of one it
    // doesn't, it holds back none of his other payments.
    for held in [true, false] {
        let case = format!("held: {held}");
        let mut s = Setup::both_ways().await;
        let (request, _) = Pays::PeriodByPolicy.request(&mut s).await;
        if held {
            let (stopped, _) = Stop::Cancellation.send(&mut s).await;
            s.store_failing(&stopped).await;
        } else {
            s.send_of_none_held("paykit.payment_request_cancellation", 1, json!({}));
            s.store_unjudged().await;
        }
        let mut s = s.stored_for_good("Refused").await;
        for _ in 0..2 {
            s.receive().await;
        }
        assert_eq!(s.stored().await.is_empty(), held, "{case}");
        assert_eq!(s.kept_stops().await, usize::from(!held), "{case}");
        let paid = Pays::PeriodByPolicy.pay(&mut s, &request).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");

        // Past its 30 days nothing waits for it, whatever the client still stores.
        s.w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS + 1);
        s.receive().await;
        assert_eq!(s.kept_stops().await, 0, "{case}");
        let next = s.one_time("1").await.0;
        let paid = Box::pin(
            s.wallet
                .pay_request_automatically(&next, PayOptions::default()),
        )
        .await
        .outcome;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "{case}: {paid:?}"
        );
    }
}

#[tokio::test]
async fn test_unjudged_cancellation_stored_before_the_app_may_pay_is_kept_once_it_may() {
    // The wallet only sells when bob's cancellation is stored for good, so it is no stop of
    // its own then. Renewed to pay as well, it holds the request the cancellation names, which
    // the phone took: the stop is kept before the stored entry goes.
    let store = Arc::new(FailingRecordReads::default());
    let w = World::new();
    let selling = AppScopes::new().request().build().unwrap();
    let join = w.join_with(&w.alice, "wallet", selling, day_window(), store.clone());
    let mut wallet = Box::pin(join).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut phone = Box::pin(w.wallet("phone")).await;
    let both = || AppScopes::new().pay().request().build().unwrap();
    let mut shop = Box::pin(w.join(&w.bob, "shop", both())).await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut asked = draft("1", w.clock.now_ms());
    asked.proposal_expires_at_ms = None;
    let request = Box::pin(request_from(&mut shop, w.alice_id(), asked)).await;
    Box::pin(phone.receive(None)).await.unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_request_cancellation",
        vec![request.request_hash],
        serde_json::Map::new(),
    );
    let mut s = Setup {
        w,
        store,
        wallet,
        shop,
        allowance: [0; 32],
    };
    s.store_unjudged().await;
    let mut s = s.stored_for_good("Refused").await;
    s.receive().await;
    assert_eq!(s.stored().await.len(), 1);
    assert_eq!(s.kept_stops().await, 0);

    let alice = &s.w.alice;
    renew_with_keys(&s.w, alice, "wallet", &mut s.wallet, both(), 1_000).await;
    s.receive().await;
    let paid = s
        .wallet
        .pay_request_automatically(&request, PayOptions::default());
    let error = Box::pin(paid).await.outcome.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{error:?}");
    let view = s.wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Cancelled);
    assert!(s.nothing_paid().await);
}

#[tokio::test]
async fn test_unjudged_allowance_end_that_stops_nothing_holds_no_payment() {
    // At an app that pays under no Allowance, and at one whose Allowance is of another
    // proposal than the end names: bob's payments go before the entry is even placed.
    for executes in [false, true] {
        let case = format!("executes: {executes}");
        let mut s = if executes {
            Setup::new().await
        } else {
            Setup::both_ways().await
        };
        let (request, _) = Pays::PeriodByPolicy.request(&mut s).await;
        let id = if executes {
            let held = s.wallet.allowance(&s.allowance).await.unwrap();
            held.allowance_id.as_str().to_owned()
        } else {
            let id = paykit_lib::AllowanceId::generate().unwrap();
            id.as_str().to_owned()
        };
        s.send_of_none_held("paykit.allowance_end", 2, json!({ "allowance_id": id }));
        s.store_unjudged().await;
        let mut s = s
            .reload_read_changed(|entry| entry["reason"] = json!("Refused"))
            .await;
        assert_eq!(s.stored().await, [ParkReason::Refused], "{case}");
        let paid = Pays::PeriodByPolicy.pay(&mut s, &request).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
    }
}

#[tokio::test]
async fn test_unjudged_request_stored_for_good_waits_until_the_wallet_has_taken_its_event() {
    // The client stores bob's request for good, and the app stops before Paykit takes the
    // event of it. The next receive still records the request, so it counts until then,
    // although the client never tries its entry again.
    for reason in FOR_GOOD {
        let mut s = Box::pin(Setup::both_ways()).await;
        let bob = s.w.bob_id();
        let mut asked = draft("1", s.w.clock.now_ms());
        asked.proposal_expires_at_ms = None;
        let request = Box::pin(request_from(&mut s.shop, s.w.alice_id(), asked)).await;
        s.store_unjudged().await;
        let mut s = s.stored_for_good(reason).await;
        // The client's read alone tells the event.
        s.wallet.app_mut().receive(None).await.unwrap();
        let waits = s.wallet.has_unjudged_message_from(&bob).await.unwrap();
        assert!(waits, "{reason}");
        s.receive().await;
        let recorded = s.wallet.requests().await.unwrap();
        let recorded = recorded.iter().any(|view| view.request == request);
        assert!(recorded, "{reason}");
        let waits = s.wallet.has_unjudged_message_from(&bob).await.unwrap();
        assert!(!waits, "{reason}");
    }
}

#[tokio::test]
async fn test_unjudged_request_stored_before_the_app_may_pay_waits_only_if_it_is_recorded() {
    // The wallet only sells when bob's request is stored for good, so it keeps nothing of it.
    // Renewed to pay as well, it records the request if the client's word of it is still to be
    // taken. Once the host has acknowledged that word, nothing records it, and the host's
    // question before a new Allowance must not hold bob's for good.
    for acknowledged in [false, true] {
        let store = Arc::new(FailingRecordReads::default());
        let w = World::new();
        let selling = AppScopes::new().request().build().unwrap();
        let join = w.join_with(&w.alice, "wallet", selling, day_window(), store.clone());
        let mut wallet = Box::pin(join).await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        let _phone = Box::pin(w.wallet("phone")).await;
        let both = || AppScopes::new().pay().request().build().unwrap();
        let mut shop = Box::pin(w.join(&w.bob, "shop", both())).await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let mut asked = draft("1", w.clock.now_ms());
        asked.proposal_expires_at_ms = None;
        let request = Box::pin(request_from(&mut shop, w.alice_id(), asked)).await;
        let sent = shop.app().sent_to(&w.alice_id(), 0, u64::MAX).await;
        let sent = sent.unwrap().pop().unwrap();
        assert_eq!(sent.kind, "paykit.payment_request");
        w.deliver(
            &w.bob,
            "shop",
            &w.alice,
            &[wallet.app_id()],
            &sent.plaintext,
        );
        let bob = w.bob_id();
        let mut s = Setup {
            w,
            store,
            wallet,
            shop,
            allowance: [0; 32],
        };
        s.store_unjudged().await;
        let mut s = s.stored_for_good("Refused").await;
        let read = Box::pin(s.wallet.receive(None)).await.unwrap();
        assert!(!s.wallet.has_unjudged_message_from(&bob).await.unwrap());
        if acknowledged {
            let told = |event: &AppEvent| matches!(event, AppEvent::Parked { .. });
            let told = read.report.events.iter().find(|event| told(event)).unwrap();
            let id = told.id().unwrap();
            let acked = s.wallet.app_mut().ack_events_for("paykit", id).await;
            acked.unwrap();
        }

        let alice = &s.w.alice;
        renew_with_keys(&s.w, alice, "wallet", &mut s.wallet, both(), 1_000).await;
        s.receive().await;
        let recorded = s.wallet.requests().await.unwrap();
        let recorded = recorded.iter().any(|view| view.request == request);
        assert_eq!(recorded, !acknowledged);
        assert_eq!(s.stored().await.len(), usize::from(acknowledged));
        assert!(!s.wallet.has_unjudged_message_from(&bob).await.unwrap());
    }
}
