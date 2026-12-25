//! A restored wallet has a message on its feed whose sender has to be looked up first (Paykit
//! spec 7.2, 7.3, 8.1; Dispatch spec 8.2, 12.4). It may be the receipt or the stop of a payment
//! left open, so the wallet waits for that one look-up. A sender who can't be reached holds the
//! restore up no longer, and settles nothing by their silence.

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, NotNowReason, PayOptions, PayOutcome, Paykit, PaykitError, PeerWork,
    ReconcileFinish, Refusal, RequestRef, RequestStatus, StepAsk,
};
use pubky_dispatch_client::app::{AppError, Refusal as ClientRefusal, Woken, DOC_CACHE_MS};
use pubky_dispatch_client::clock::Clock;

use crate::common::{draft, receive_message, request_from, store, World};
use crate::finish_reconcile::{done, pending, reported, restore_on, LeftOpen};
use crate::period_payments::{by_policy, january, monthly};
use crate::sends::{asking, due, finish};

/// What waits for bob to be looked up.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Waits {
    /// The receipt of alice's payment, which her restored wallet finds settled.
    Receipt,
    /// The cancellation of the request she paid.
    Cancellation,
}

/// Alice's wallet restored from a backup in which a payment to bob was left open, his message
/// about it on her feed, and his copy too old to judge it by.
struct Restored {
    w: World,
    wallet: Paykit,
    request: RequestRef,
    attempt: AttemptId,
    /// Subscriptions of bob's and carol's that the wallet accepted.
    plans: [RequestRef; 2],
}

impl Restored {
    async fn new(waits: Waits) -> Self {
        let w = LeftOpen::ALL[2].world();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let sale = shop.payee_activity().await.unwrap()[0].record;
        wallet.app_mut().invite(&w.carol_id()).await.unwrap();
        let selling = AppScopes::new().request().build().unwrap();
        let mut other = w.join(&w.carol, "shop", selling).await;
        let mut plans = Vec::new();
        for seller in [&mut shop, &mut other] {
            plans.push(request_from(seller, w.alice_id(), monthly()).await);
        }
        wallet.receive(None).await.unwrap();
        for plan in &plans {
            Box::pin(wallet.accept_subscription(plan)).await.unwrap();
        }
        w.rail.next(Behaviour::Hang);
        let paid = Box::pin(wallet.pay_request(&request, PayOptions::default())).await;
        let attempt = pending(paid.outcome);
        let backup = wallet.backup().await.unwrap();
        match waits {
            Waits::Receipt => {
                w.rail.settle(&attempt, true);
                Box::pin(wallet.resume_payments()).await.unwrap();
                wallet.flush().await.unwrap();
                shop.receive(None).await.unwrap();
                shop.confirm_payment(&sale).await.unwrap().unwrap();
            }
            Waits::Cancellation => {
                Box::pin(shop.cancel_sent_request(&sale, None))
                    .await
                    .unwrap();
            }
        }
        shop.flush().await.unwrap();
        drop(wallet);
        LeftOpen::ALL[2].lose(&w, &[attempt]);
        w.clock.advance_ms(DOC_CACHE_MS);
        let mut wallet = Box::pin(restore_on(&w, &backup, store())).await;
        wallet.send_apart(true);
        Self {
            w,
            wallet,
            request,
            attempt,
            plans: plans.try_into().unwrap(),
        }
    }

    /// Read the feed to its end.
    async fn receive(&mut self) {
        while Box::pin(self.wallet.receive(None))
            .await
            .unwrap()
            .report
            .more
        {}
    }

    /// Bob's look-up, which his message waits for.
    async fn ask(&mut self) -> (PeerWork, StepAsk) {
        let bob = self.w.bob_id();
        let mut bobs = None;
        for work in self.wallet.work_due() {
            if work.contact() == bob && work.looks_up() {
                let ask = self.wallet.peer_step(&work, None).await.unwrap();
                bobs = ask.map(|ask| (work, ask));
            } else {
                finish(&mut self.wallet, &work, None).await;
            }
        }
        bobs.expect("bob is awaited")
    }

    /// Bob's Homeserver doesn't answer `ask`.
    async fn fails(&mut self, (work, ask): (PeerWork, StepAsk)) {
        self.w.homeserver.set_down(true);
        finish(&mut self.wallet, &work, Some(ask.ask().await)).await;
        self.w.homeserver.set_down(false);
    }

    async fn finish(&mut self) -> ReconcileFinish {
        Box::pin(self.wallet.finish_reconcile()).await.unwrap()
    }

    /// The wait for the feed ends at once.
    async fn is_woken(&mut self) -> bool {
        self.wallet.app().feed_wait(1).wait().await == Woken::Ready
    }

    async fn status(&self) -> RequestStatus {
        self.wallet.request(&self.request).await.unwrap().status
    }

    async fn has_receipt(&self) -> bool {
        let request = self.wallet.request(&self.request).await.unwrap();
        request.receipt.is_some()
    }

    /// The payment left open stays as it is: nothing repeats it, and none goes by hand.
    async fn assert_not_paid_again(&mut self, calls: usize) {
        self.assert_not_repeated(calls).await;
        let again = self
            .wallet
            .pay_request(&self.request, PayOptions::default());
        let again = Box::pin(again).await.outcome;
        assert!(!matches!(again, Ok(PayOutcome::Paid { .. })), "{again:?}");
        assert_eq!(self.w.rail.all_pay_calls().len(), calls);
    }

    /// A resume hands nothing to the method again.
    async fn assert_not_repeated(&mut self, calls: usize) {
        Box::pin(self.wallet.resume_payments()).await.unwrap();
        assert_eq!(self.w.rail.pay_calls(&self.attempt), 1);
        assert_eq!(self.w.rail.all_pay_calls().len(), calls);
    }

    /// Bob's message counted: the request holds the receipt, or shows as cancelled.
    async fn assert_judged(&mut self, waits: Waits) {
        let bob = self.w.bob_id();
        assert!(!self
            .wallet
            .app_mut()
            .has_undecided_from(&bob)
            .await
            .unwrap());
        match waits {
            Waits::Receipt => assert!(self.has_receipt().await),
            Waits::Cancellation => assert_eq!(self.status().await, RequestStatus::Cancelled),
        }
    }
}

/// While bob is still to be looked up, the finish answers `Later`, however often it is called.
/// The read after his answer judges the message, and the finish ends with what it says.
#[tokio::test]
async fn test_restore_unjudged_message_is_judged_before_the_reconciliation_ends() {
    for waits in [Waits::Receipt, Waits::Cancellation] {
        let mut r = Box::pin(Restored::new(waits)).await;
        r.receive().await;
        assert_eq!(r.finish().await, ReconcileFinish::Later, "{waits:?}");
        let (work, ask) = r.ask().await;
        assert_eq!(r.finish().await, ReconcileFinish::Later, "{waits:?}");
        finish(&mut r.wallet, &work, Some(ask.ask().await)).await;
        assert_eq!(r.finish().await, ReconcileFinish::Later, "{waits:?}");
        assert!(r.is_woken().await);
        assert!(!r.has_receipt().await);
        r.receive().await;
        done(r.finish().await);
        assert!(!r.wallet.app().reconcile_mode());
        r.assert_not_paid_again(1).await;
        r.assert_judged(waits).await;
    }
}

/// Before the restore's first read nobody is looked up, nor is an answer taken that was asked
/// for before the restore (Dispatch spec 12.4). That read notes bob again, whose message then
/// counts.
#[tokio::test]
async fn test_restore_unjudged_sender_is_not_looked_up_before_the_first_read() {
    for asked in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        wallet.receive(None).await.unwrap();
        wallet.send_apart(true);
        let backup = wallet.backup().await.unwrap();
        w.clock.advance_ms(DOC_CACHE_MS);
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let mut work = due(&wallet);
        let mut answer = None;
        if asked {
            let (asking, ask) = asking(&mut wallet).await;
            (work, answer) = (asking, Some(ask.ask().await));
        }
        drop(wallet);

        let mut wallet = Box::pin(restore_on(&w, &backup, store())).await;
        wallet.send_apart(true);
        let reads = w.homeserver.identity_reads(&w.bob_id());
        let refused = wallet.peer_step(&work, answer).await.unwrap_err();
        assert!(matches!(
            refused,
            PaykitError::Client(AppError::Refused(ClientRefusal::NotNow(_)))
        ));
        assert_eq!(w.homeserver.identity_reads(&w.bob_id()), reads);
        while Box::pin(wallet.receive(None)).await.unwrap().report.more {}
        let bobs = due(&wallet);
        finish(&mut wallet, &bobs, None).await;
        while Box::pin(wallet.receive(None)).await.unwrap().report.more {}
        let status = wallet.request(&request).await.unwrap().status;
        assert_eq!(status, RequestStatus::Open);
    }
}

/// Bob's Homeserver doesn't answer. The end of that one look-up has the wallet read again at
/// once, and the restore goes on, whether the look-up failed before the host asked for the end
/// or after. A payment left open stays in doubt, and no receipt shows. Nothing automatic goes to
/// him, and carol is paid. Once he answers, his message counts.
#[tokio::test]
async fn test_restore_unjudged_sender_who_does_not_answer_holds_and_settles_nothing() {
    for waits in [Waits::Receipt, Waits::Cancellation] {
        for asked_first in [true, false] {
            let case = format!("{waits:?}, asked first: {asked_first}");
            let mut r = Box::pin(Restored::new(waits)).await;
            r.receive().await;
            let ask = r.ask().await;
            if !asked_first {
                assert_eq!(r.finish().await, ReconcileFinish::Later, "{case}");
            }
            assert!(!r.is_woken().await, "{case}");
            r.fails(ask).await;
            assert!(r.is_woken().await, "{case}");
            r.receive().await;
            let report = done(r.finish().await).expect("the report");
            assert!(!r.wallet.app().reconcile_mode(), "{case}");
            if waits == Waits::Cancellation {
                assert!(reported(&report, r.attempt), "{case}: {report:?}");
            }
            let status = r.status().await;
            assert!(
                matches!(status, RequestStatus::MayBePaid | RequestStatus::Paid),
                "{case}: {status:?}"
            );
            assert!(!r.has_receipt().await, "{case}");
            r.assert_not_repeated(1).await;

            let [bobs, carols] = r.plans;
            let held = by_policy(&mut r.wallet, &bobs, january()).await;
            let held = held.expect_err("bob's message waits");
            assert!(
                matches!(
                    held.refusal(),
                    Some(Refusal::NotNow(NotNowReason::ReadAgain(reason)))
                        if reason.contains("waits to be judged")
                ),
                "{case}: {held:?}"
            );
            let paid = by_policy(&mut r.wallet, &carols, january()).await;
            assert!(
                matches!(paid, Ok(PayOutcome::Paid { .. })),
                "{case}: {paid:?}"
            );

            r.receive().await;
            let (work, ask) = r.ask().await;
            finish(&mut r.wallet, &work, Some(ask.ask().await)).await;
            r.receive().await;
            r.assert_not_paid_again(2).await;
            r.assert_judged(waits).await;
        }
    }
}

/// The backup carries the proof of a payment that bob has receipted since. The proof is held
/// while he is still to be looked up, and withdrawn once his receipt is judged.
#[tokio::test]
async fn test_restore_unjudged_receipt_keeps_a_carried_proof_held() {
    let w = World::new();
    let (mut wallet, mut shop, _, (_, proof), backup) =
        Box::pin(crate::restore_held::carried_proof(&w)).await;
    wallet.flush().await.unwrap();
    receive_message(&mut shop, &proof).await;
    let sale = shop.payee_activity().await.unwrap()[0].record;
    shop.confirm_payment(&sale).await.unwrap().unwrap();
    drop(wallet);
    w.clock.advance_ms(DOC_CACHE_MS);
    let mut wallet = Box::pin(restore_on(&w, &backup, store())).await;
    wallet.send_apart(true);
    let mut released = 0;
    loop {
        let read = Box::pin(wallet.receive(None)).await.unwrap();
        released += read.held_messages.released;
        if !read.report.more {
            break;
        }
    }
    let held = wallet.app().restore_held_messages("paykit").await.unwrap();
    assert!(held.contains(&proof) && released == 0);
    wallet.send_now().await.unwrap();
    loop {
        let read = Box::pin(wallet.receive(None)).await.unwrap();
        released += read.held_messages.released;
        if !read.report.more {
            break;
        }
    }
    let held = wallet.app().restore_held_messages("paykit").await.unwrap();
    assert!(held.is_empty() && released == 0, "{held:?}, {released}");
}
