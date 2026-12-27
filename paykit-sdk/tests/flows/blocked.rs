//! A blocked payee's requests are paused at a payer app holding `paykit_contacts`, and paid only
//! once the user confirms what it was shown (Paykit spec 8.1, "Blocked counterparties").

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, KeptPeer, MessageDelivery, PayOptions, PayOutcome, Paykit, PaykitConfig,
    RailDeclaration, Refusal, RequestRef, RequestStatus, UnrequestedPayment,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::http::ErrorCode;

use crate::common::{
    btc, day_window, draft, endpoint, list_version, request_from, store, FinishRestore, World,
    HOUR_MS,
};

/// Alice's wallet holding `paykit_pay` and `paykit_manage_contacts`, with bob's request received,
/// then bob blocked. Returns the wallet and the request.
async fn blocked(w: &World) -> (Paykit, RequestRef) {
    let (mut wallet, _, request) = received(w, PaykitConfig::default()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    (wallet, request)
}

/// Alice's wallet holding `paykit_pay` and `paykit_manage_contacts`, with `config`, and bob's
/// request received. Returns the wallet, bob's shop and the request.
async fn received(w: &World, config: PaykitConfig) -> (Paykit, Paykit, RequestRef) {
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            config,
            store(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    (wallet, shop, request)
}

/// The deny list's next read fails.
fn fail_list_read(w: &World) {
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/allow".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
}

/// A wallet on an idempotent rail without history pays bob's request, the handoff left
/// in flight; then `between` runs, and the wallet resumes a minute later. Returns how many
/// times the rail was called.
async fn resumed_repeat(w: &World, between: impl AsyncFnOnce(&mut Paykit)) -> u64 {
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    let (mut wallet, _, request) = received(w, day_window()).await;
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    between(&mut wallet).await;
    w.clock.advance_ms(60_000);
    wallet.resume_payments().await.unwrap();
    w.rail.pay_calls(&attempt_id)
}

/// The payment the refusal shows.
fn shown(error: paykit_sdk::PaykitError) -> paykit_sdk::BlockedPayment {
    match error.refusal() {
        Some(Refusal::Blocked { payment }) => (**payment).clone(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn test_blocked_request_paid_only_once_the_user_confirms_it() {
    let w = World::new();
    let (mut wallet, request) = blocked(&w).await;
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let payment = shown(error);
    assert_eq!(payment.payee, w.bob_id());
    assert_eq!(payment.request, Some(request));
    assert_eq!(payment.amount, btc("1"));
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Blocked
    );
    // A confirmation of something else passes nothing.
    let mut other = payment.clone();
    other.amount = btc("2");
    let again = wallet
        .pay_request(
            &request,
            PayOptions::default().with_blocked_confirmed(other),
        )
        .await
        .outcome
        .unwrap_err();
    assert_eq!(shown(again), payment);
    let outcome = wallet
        .pay_request(
            &request,
            PayOptions::default().with_blocked_confirmed(payment),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_blocked_pause_ends_when_the_payee_is_unblocked() {
    let w = World::new();
    let (mut wallet, request) = blocked(&w).await;
    wallet.unblock(&w.bob_id()).await.unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_blocked_resume_repeats_a_handoff_to_a_payee_not_blocked() {
    let w = World::new();
    assert_eq!(resumed_repeat(&w, async |_| {}).await, 2);
}

#[tokio::test]
async fn test_blocked_resume_makes_no_repeat_to_a_blocked_payee() {
    // Blocked through the client directly, which the copy doesn't see: the repeat reads the
    // list fresh.
    let w = World::new();
    let calls = resumed_repeat(&w, async |wallet| {
        wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    })
    .await;
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn test_blocked_resume_makes_no_repeat_while_the_deny_list_fails() {
    let w = World::new();
    let calls = resumed_repeat(&w, async |_| fail_list_read(&w)).await;
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn test_blocked_payment_without_a_request_made_only_once_confirmed() {
    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let payment = || {
        UnrequestedPayment::new(w.bob_id(), btc("0.001"))
            .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")))
    };
    let shown = shown(
        wallet
            .pay_without_request(payment())
            .await
            .outcome
            .unwrap_err(),
    );
    assert_eq!(shown.request, None);
    assert_eq!(shown.amount, btc("0.001"));
    let confirmed = UnrequestedPayment::new(w.bob_id(), btc("0.001")).with_options(
        PayOptions::default()
            .with_endpoint(endpoint("btc-lightning-bolt12"))
            .with_blocked_confirmed(shown),
    );
    let outcome = wallet.pay_without_request(confirmed).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

/// Bob's request received at a wallet whose copy of the lists is read now; bob is then
/// blocked through the client directly, which the copy doesn't see, and the clock moves
/// `ms` on.
async fn blocked_unseen(w: &World, ms: u64) -> (Paykit, RequestRef) {
    let (mut wallet, _, request) = received(w, PaykitConfig::default()).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(ms);
    (wallet, request)
}

#[tokio::test]
async fn test_blocked_copy_read_within_10_minutes_makes_no_call() {
    let w = World::new();
    let (mut wallet, request) = blocked_unseen(&w, 9 * 60_000).await;
    // A read now would fail: none is made, and the copy shows bob not blocked.
    fail_list_read(&w);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_blocked_copy_older_than_10_minutes_read_first() {
    let w = World::new();
    let (mut wallet, request) = blocked_unseen(&w, 11 * 60_000).await;
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(shown(error).payee, w.bob_id());
}

#[tokio::test]
async fn test_blocked_copy_older_than_10_minutes_fails_closed_on_a_failed_read() {
    let w = World::new();
    let (mut wallet, _, request) = received(&w, PaykitConfig::default()).await;
    w.clock.advance_ms(11 * 60_000);
    fail_list_read(&w);
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    assert!(wallet.payments().await.unwrap().is_empty());
}

/// The answer for a pass over several counterparties: from the copy alone, and none once a read
/// that was due failed.
#[tokio::test]
async fn test_blocked_as_read_answers_from_the_copy_with_no_read() {
    let w = World::new();
    let (mut wallet, _shop, _) = received(&w, PaykitConfig::default()).await;
    let other = [7; 32];
    wallet.block(&other).await.unwrap();
    let bob = w.bob_id();
    assert_eq!(
        wallet.counterparty_blocked_now(&bob).await.unwrap(),
        Some(false)
    );
    let before = w.router.log().len();
    let as_read = async |wallet: &Paykit, of: &[u8; 32]| {
        wallet.counterparty_blocked_as_read(of).await.unwrap()
    };
    assert_eq!(as_read(&wallet, &bob).await, Some(false));
    assert_eq!(as_read(&wallet, &other).await, Some(true));
    // The copy ages past its 10 minutes and its read fails: it can't tell that bob isn't blocked.
    w.clock.advance_ms(11 * 60_000);
    fail_list_read(&w);
    assert_eq!(list_reads(&w.router.log(), before), 0);
    assert_eq!(wallet.counterparty_blocked_now(&bob).await.unwrap(), None);
    let before = w.router.log().len();
    assert_eq!(as_read(&wallet, &bob).await, None);
    assert_eq!(list_reads(&w.router.log(), before), 0);
}

#[tokio::test]
async fn test_blocked_local_block_seen_with_no_read() {
    let w = World::new();
    let (mut wallet, request) = blocked(&w).await;
    // A read would fail; the block this app wrote is in its copy already.
    fail_list_read(&w);
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(shown(error).payee, w.bob_id());
}

/// The next `n` calls to alice's Dispatch's `/ops` don't connect: the batch is kept unanswered.
fn keep_ops(w: &World, n: usize) {
    for _ in 0..n {
        w.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    }
}

/// Let the required floor raise apply, then keep the unblock and its retries unanswered.
fn keep_unblock_ops(w: &World, n: usize) {
    assert!(n > 0);
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 1,
        });
    keep_ops(w, n - 1);
}

#[tokio::test]
async fn test_blocked_own_block_kept_unanswered_counts_at_once() {
    // The wallet blocks bob while its Dispatch doesn't answer: the `deny.put` is kept, the list
    // at the Dispatch doesn't hold bob yet. The resume's fresh read of the list counts the
    // wallet's own block all the same, and makes no repeat (Paykit spec 8.1).
    let w = World::new();
    let calls = resumed_repeat(&w, async |wallet| {
        keep_ops(&w, 8);
        wallet.block(&w.bob_id()).await.unwrap();
        let lists = wallet.app_mut().allow_list().await.unwrap();
        assert!(!lists.deny.contains(&w.bob_id()));
    })
    .await;
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn test_blocked_own_unblock_kept_unanswered_leaves_the_floor_holding_a_repeat() {
    // The floor is applied before the unanswered unblock. Even though that unblock
    // counts for the local deny copy, the earlier one-time request cannot be repeated
    // automatically under the raised floor (Paykit spec 8.1).
    let w = World::new();
    let calls = resumed_repeat(&w, async |wallet| {
        wallet.block(&w.bob_id()).await.unwrap();
        keep_unblock_ops(&w, 8);
        wallet.unblock(&w.bob_id()).await.unwrap();
        let lists = wallet.app_mut().allow_list().await.unwrap();
        assert!(lists.deny.contains(&w.bob_id()));
    })
    .await;
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn test_blocked_own_block_mark_goes_once_the_list_shows_it() {
    // The kept `deny.put` lands at the next flush; the next read of the list shows bob, and
    // the mark of the block kept goes.
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    keep_ops(&w, 1);
    wallet.block(&w.bob_id()).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"bk/")
            .await
            .unwrap()
            .len(),
        1
    );
    wallet.flush().await.unwrap();
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(lists.deny.contains(&w.bob_id()));
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"bk/")
        .await
        .unwrap()
        .is_empty());
}

/// How many of its own blocks and unblocks `app` still counts beside the list (`bk/`).
async fn own_marks(app: &Paykit) -> usize {
    app.app()
        .protocol_scan("paykit", b"bk/")
        .await
        .unwrap()
        .len()
}

/// Whether the deny list at the Dispatch, as `app`'s client reads it, holds `pubky`.
async fn denied_at_dispatch(app: &mut Paykit, pubky: &[u8; 32]) -> bool {
    app.app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(pubky)
}

/// Alice's phone, which blocks and unblocks as her wallet does.
async fn blocking_phone(w: &World) -> Paykit {
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    w.join(&w.alice, "phone", scopes).await
}

#[tokio::test]
async fn test_blocked_own_block_another_own_app_lifted_is_not_written_again() {
    // The Dispatch applies the wallet's block and its answer is lost. Alice unblocks bob on
    // her phone before the wallet learns that. Once the client reports the block applied, a
    // list without bob shows the later unblock, and the wallet takes it (Paykit spec 8.1).
    let w = World::new();
    let bob = w.bob_id();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    let mut phone = blocking_phone(&w).await;
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    wallet.block(&bob).await.unwrap();
    assert!(denied_at_dispatch(&mut phone, &bob).await);
    phone.unblock(&bob).await.unwrap();
    assert!(!denied_at_dispatch(&mut phone, &bob).await);
    // While the wallet can't tell whether its block was applied, it counts.
    assert!(wallet.allow_list().await.unwrap().deny.contains(&bob));
    assert_eq!(own_marks(&wallet).await, 1);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
        w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    }
    assert_eq!(own_marks(&wallet).await, 0);
    assert!(!wallet.allow_list().await.unwrap().deny.contains(&bob));
    // Nor does it come back past the client's own record of the batch.
    w.clock
        .advance_ms(31 * pubky_dispatch_core::records::DAY_MS);
    wallet.receive(None).await.unwrap();
    assert!(!denied_at_dispatch(&mut phone, &bob).await);
}

#[tokio::test]
async fn test_blocked_own_block_not_applied_yet_counts_and_is_sent_again() {
    // The wallet's block never reached the Dispatch: a list without bob says nothing about
    // it. It counts, goes again, and its mark goes once the list shows it.
    let w = World::new();
    let bob = w.bob_id();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    let mut phone = blocking_phone(&w).await;
    keep_ops(&w, 1);
    wallet.block(&bob).await.unwrap();
    assert!(!denied_at_dispatch(&mut phone, &bob).await);
    assert!(wallet.allow_list().await.unwrap().deny.contains(&bob));
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    wallet.receive(None).await.unwrap();
    assert!(denied_at_dispatch(&mut phone, &bob).await);
    assert!(wallet.allow_list().await.unwrap().deny.contains(&bob));
    assert_eq!(own_marks(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_own_block_applied_after_the_list_was_read_still_counts() {
    // Alice unblocked carol on her phone, so the wallet's read of the lists raises the block
    // floor, and that write first sends the wallet's kept block of bob again. The list read
    // before it doesn't show bob, though his block stands.
    let w = World::new();
    let (bob, carol) = (w.bob_id(), w.carol_id());
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    let mut phone = blocking_phone(&w).await;
    wallet.block(&carol).await.unwrap();
    phone.unblock(&carol).await.unwrap();
    // Later than the floor the phone's unblock wrote, so the wallet's read raises it.
    w.clock.advance_ms(1_000);
    keep_ops(&w, 1);
    wallet.block(&bob).await.unwrap();
    assert!(!denied_at_dispatch(&mut phone, &bob).await);
    let deny = wallet.allow_list().await.unwrap().deny;
    assert!(denied_at_dispatch(&mut phone, &bob).await);
    assert!(deny.contains(&bob) && !deny.contains(&carol), "{deny:?}");
    wallet.receive(None).await.unwrap();
    assert!(wallet.allow_list().await.unwrap().deny.contains(&bob));
}

#[tokio::test]
async fn test_blocked_restore_reads_the_deny_list_again_before_a_payment() {
    // The backup holds the deny list read a moment before it, without bob; bob is blocked
    // after it. A restore within 10 minutes reads the list again before the user's payment,
    // which is refused, not judged by the backup's copy (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _, request) = received(&w, PaykitConfig::default()).await;
    let backup = wallet.backup().await.unwrap();
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Blocked { .. })),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_blocked_own_unblock_kept_unanswered_lets_the_users_payment_go() {
    // The copy the user's payment is judged by drops bob at once while the unblock is kept:
    // the payment goes, with no confirmation.
    let w = World::new();
    let (mut wallet, request) = blocked(&w).await;
    keep_unblock_ops(&w, 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_blocked_own_block_kept_unanswered_stops_the_users_payment_with_no_read() {
    // The wallet's own block is kept unanswered: the list at the Dispatch doesn't hold bob. The
    // copy the user's payment is judged by does, with no read of the list, so the payment needs
    // the confirmation.
    let w = World::new();
    let (mut wallet, _, request) = received(&w, PaykitConfig::default()).await;
    keep_ops(&w, 1);
    wallet.block(&w.bob_id()).await.unwrap();
    let before = w.router.log().len();
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let confirmed = PayOptions::default().with_blocked_confirmed(shown(error));
    let outcome = wallet.pay_request(&request, confirmed).await.outcome;
    assert!(
        matches!(outcome, Ok(PayOutcome::Paid { .. })),
        "{outcome:?}"
    );
    let log = w.router.log();
    assert!(!log[before..]
        .iter()
        .any(|line| line.starts_with("GET") && line.contains("/allow")));
}

/// A `resend_request` from bob's shop for `paykit_request`, kept by the wallet to answer, as a
/// receive that stopped before answering it leaves it.
async fn kept_resend_request(w: &World, wallet: &mut Paykit, shop: &Paykit, request: &RequestRef) {
    let body = paykit_lib::bodies::ResendRequest {
        msg_ids: Vec::new(),
        accepted_from: None,
        accepted_until: None,
        request_hashes: vec![request.request_hash],
        billing_period: None,
    }
    .to_body()
    .unwrap();
    let msg_id = "6f0c2b8e-4a1d-4c3e-9f7a-2b5d8e1c0a93";
    let value = serde_json::json!({
        "v": 11,
        "d": {
            "seq": 1,
            "msg_id": msg_id,
            "requester": pubky_dispatch_core::enc::b64(&w.bob_id()),
            "cert": shop.app().cert().signed(),
            "body": body,
        }
    });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("ans/{:020}/{msg_id}", 1).into_bytes(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_blocked_kept_resend_request_answered_while_its_sender_isnt_blocked() {
    let w = World::new();
    let (mut wallet, shop, request) = received(&w, PaykitConfig::default()).await;
    kept_resend_request(&w, &mut wallet, &shop, &request).await;
    assert_eq!(wallet.receive(None).await.unwrap().resends, 1);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ans/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_blocked_kept_resend_request_from_a_sender_blocked_since_not_answered() {
    // Blocking stops every send to the peer (Paykit spec 8.1): a request to re-send kept
    // before the block is dropped unanswered, a block kept unanswered counting at once.
    let w = World::new();
    let (mut wallet, shop, request) = received(&w, PaykitConfig::default()).await;
    kept_resend_request(&w, &mut wallet, &shop, &request).await;
    keep_ops(&w, 1);
    wallet.block(&w.bob_id()).await.unwrap();
    assert_eq!(wallet.receive(None).await.unwrap().resends, 0);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ans/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_blocked_peer_asked_after_a_missed_item_only_once_unblocked() {
    // Bob's request is open, but he is blocked: a `missed` item asks him nothing, and keeps
    // the ask; once he is unblocked, the next receive asks him, once (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(crate::common::asked(&wallet, &w.bob_id()).await.is_empty());
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"mi/")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ask/")
            .await
            .unwrap()
            .len(),
        1
    );
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(crate::common::asked(&wallet, &w.bob_id()).await.len(), 1);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ask/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_blocked_peer_asked_after_a_missed_item_only_once_the_deny_list_reads() {
    // The reads of the lists at the receive that takes the `missed` item fail: the copy of
    // the deny list isn't known, so bob is asked nothing yet, and the ask is kept; the next
    // receive reads the list, and asks him.
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    // The read at the receive's start, the item's own after the feed and the one before the
    // asks all fail.
    fail_list_read(&w);
    fail_list_read(&w);
    fail_list_read(&w);
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    wallet.receive(None).await.unwrap();
    assert!(crate::common::asked(&wallet, &w.bob_id()).await.is_empty());
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ask/")
            .await
            .unwrap()
            .len(),
        1
    );
    wallet.receive(None).await.unwrap();
    assert_eq!(crate::common::asked(&wallet, &w.bob_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_kept_resend_request_answered_only_once_the_deny_list_reads() {
    // The read of the lists fails before the wallet answers bob's kept request to re-send:
    // the copy of the deny list isn't known, so it is neither answered nor dropped; the
    // next receive reads the list, and answers it.
    let w = World::new();
    let (mut wallet, shop, request) = received(&w, PaykitConfig::default()).await;
    kept_resend_request(&w, &mut wallet, &shop, &request).await;
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    fail_list_read(&w);
    assert_eq!(wallet.receive(None).await.unwrap().resends, 0);
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ans/")
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(wallet.receive(None).await.unwrap().resends, 1);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ans/")
        .await
        .unwrap()
        .is_empty());
}

/// Bob's shop holding `paykit_request` and `paykit_manage_contacts`, with a due mark of alice's
/// replies dropped for the bounds, as the shop keeps one once it holds her request's record, and
/// alice's wallet to ask. Returns the shop.
async fn shop_with_a_due_mark(w: &World) -> Paykit {
    let _wallet = w.wallet("wallet").await;
    let mut shop = w
        .join(
            &w.bob,
            "seller-wallet",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    shop.receive(None).await.unwrap();
    let alice = pubky_dispatch_core::enc::b64(&w.alice_id());
    let at = w.clock.now_ms();
    let value = serde_json::json!({
        "v": 11,
        "d": {
            "sender": alice,
            "earliest_ms": at,
            "latest_ms": at,
            "due": true,
            "asked_at_ms": null,
            "queued": null,
        }
    });
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("pd/{alice}").into_bytes(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
    shop
}

#[tokio::test]
async fn test_blocked_payer_asked_for_dropped_replies_only_once_unblocked() {
    // The payee side keeps what it owes a blocked payer too: alice's mark asks nothing while
    // she is blocked, and asks once she is unblocked (Paykit spec 8.1).
    let w = World::new();
    let mut shop = shop_with_a_due_mark(&w).await;
    shop.block(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(crate::common::asked(&shop, &w.alice_id()).await.is_empty());
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"pd/")
            .await
            .unwrap()
            .len(),
        1
    );
    shop.unblock(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(crate::common::asked(&shop, &w.alice_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_payer_asked_for_dropped_replies_only_once_the_deny_list_reads() {
    // The shop's read of the lists fails: the copy isn't known, so alice's mark asks
    // nothing; the next receive reads the list, and asks her.
    let w = World::new();
    let mut shop = shop_with_a_due_mark(&w).await;
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/allow".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    shop.receive(None).await.unwrap();
    assert!(crate::common::asked(&shop, &w.alice_id()).await.is_empty());
    shop.receive(None).await.unwrap();
    assert_eq!(crate::common::asked(&shop, &w.alice_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_peer_not_blocked_asked_after_a_missed_item() {
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    wallet.receive(None).await.unwrap();
    assert_eq!(crate::common::asked(&wallet, &w.bob_id()).await.len(), 1);
}

/// A store whose next commit writing the copy of the deny list (`p/dl`) fails, once armed.
#[derive(Default)]
struct FailingDenyCopy {
    inner: pubky_dispatch_client::store::MemoryStore,
    armed: std::sync::atomic::AtomicBool,
}

impl pubky_dispatch_client::store::StateStore for FailingDenyCopy {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        self.commit_with(batch, |batch| {
            self.inner
                .commit(batch)
                .map(|()| pubky_dispatch_client::store::CommitOutcome::Applied)
        })
        .map(|_| ())
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
    }
}
impl FailingDenyCopy {
    fn commit_with(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
        apply: impl FnOnce(
            pubky_dispatch_client::store::WriteBatch,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        >,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        let copy = batch.writes().iter().any(|write| {
            matches!(write, pubky_dispatch_client::store::Write::Put { key, .. } if key == b"p/paykit/dl")
        });
        if copy && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        apply(batch)
    }
}

#[tokio::test]
async fn test_blocked_own_block_kept_mark_and_copy_written_together() {
    // The wallet's block is kept unanswered and the store fails the commit of the copy: the
    // mark of the kept block isn't left without the copy, so no payment the user starts
    // within 10 minutes judges a copy that lacks a block the app counts.
    let w = World::new();
    let failing = std::sync::Arc::new(FailingDenyCopy::default());
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            std::sync::Arc::clone(&failing)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    wallet.receive(None).await.unwrap();
    let before = wallet.app().protocol_get("paykit", b"dl").await.unwrap();
    keep_ops(&w, 1);
    failing
        .armed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(wallet.block(&w.bob_id()).await.is_err());
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"bk/")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        wallet.app().protocol_get("paykit", b"dl").await.unwrap(),
        before
    );
}

#[tokio::test]
async fn test_blocked_kept_resend_request_at_another_key_refused_as_corrupt() {
    // A request to re-send kept under a key naming another `seq` than its own is a corrupt
    // store: the receive fails rather than answer or drop it.
    let w = World::new();
    let (mut wallet, shop, request) = received(&w, PaykitConfig::default()).await;
    kept_resend_request(&w, &mut wallet, &shop, &request).await;
    let (key, value) = wallet
        .app()
        .protocol_scan("paykit", b"ans/")
        .await
        .unwrap()
        .remove(0);
    let moved = String::from_utf8(key.clone())
        .unwrap()
        .replace(&format!("ans/{:020}/", 1), &format!("ans/{:020}/", 2));
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[
                pubky_dispatch_client::app::LocalWrite::Delete { key },
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: moved.into_bytes(),
                    value,
                },
            ],
        )
        .await
        .unwrap();
    let failed = wallet.receive(None).await.unwrap_err();
    assert!(crate::common::is_corrupt(&failed), "{failed:?}");
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ans/")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn test_blocked_mark_queued_request_naming_another_message_refused_as_corrupt() {
    // A mark's queued request names the `msg_id` of another message the outbox delivered to
    // alice, the shop's request, with a hash that isn't that message's: it doesn't point to
    // the request it asked with, so the receive fails as corrupt rather than count alice
    // asked (the mark's proof of its pointer).
    let w = World::new();
    let mut shop = shop_with_a_due_mark(&w).await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let sent = shop
        .app()
        .sent_to(&w.alice_id(), 0, u64::MAX)
        .await
        .unwrap();
    let request = sent
        .iter()
        .find(|m| m.kind == "paykit.payment_request")
        .unwrap();
    point_reply_mark_at(&mut shop, &request.msg_id, [0; 32]).await;
    let failed = shop.receive(None).await.unwrap_err();
    assert!(crate::common::is_corrupt(&failed), "{failed:?}");
    assert!(crate::common::asked(&shop, &w.alice_id()).await.is_empty());
}

#[tokio::test]
async fn test_blocked_mark_queued_request_sent_to_another_contact_refused_as_corrupt() {
    // Alice's mark names, by its `msg_id` and hash, the request to re-send the outbox delivered
    // to carol: it doesn't show alice asked, so the receive fails as corrupt.
    let w = World::new();
    let mut shop = shop_with_a_due_mark(&w).await;
    let scopes = AppScopes::new().pay().build().unwrap();
    let mut carol = w.join(&w.carol, "wallet", scopes).await;
    carol.app_mut().invite(&w.bob_id()).await.unwrap();
    let selection = paykit_sdk::ResendSelection::default().with_accepted_from_ms(0);
    let asked = shop.request_resend(w.carol_id(), selection).await.unwrap();
    let sent = shop.app().sent_message(&asked).await.unwrap().unwrap();
    assert_eq!(sent.to, w.carol_id());
    point_reply_mark_at(&mut shop, &asked, sent.plaintext.hash()).await;
    let failed = shop.receive(None).await.unwrap_err();
    assert!(crate::common::is_corrupt(&failed), "{failed:?}");
}

/// A corrupted dropped-reply mark points at another message in the same wallet, as one of
/// `hash`, and so does its sender's row of requests: only the message itself shows it.
async fn point_reply_mark_at(shop: &mut Paykit, msg_id: &str, hash: [u8; 32]) {
    let (key, value) = shop
        .app()
        .protocol_scan("paykit", b"pd/")
        .await
        .unwrap()
        .remove(0);
    let mut mark: serde_json::Value = serde_json::from_slice(&value).unwrap();
    let request = serde_json::json!({
        "msg_id": msg_id,
        "hash": pubky_dispatch_core::enc::b64(&hash),
    });
    let asks = serde_json::json!({"v": 11, "d": {
        "asks": [{
            "request": request,
            "from_ms": mark["d"]["earliest_ms"],
            "latest_ms": mark["d"]["latest_ms"],
            "accepted": null,
        }],
        "retired": [],
    }});
    mark["d"]["queued"] = request;
    let asks_key = [&b"ra/"[..], key.strip_prefix(b"pd/").unwrap()].concat();
    let writes = [(key, mark), (asks_key, asks)].map(|(key, value)| {
        pubky_dispatch_client::app::LocalWrite::Put {
            key,
            value: serde_json::to_vec(&value).unwrap(),
        }
    });
    shop.app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
}

#[tokio::test]
async fn test_blocked_mark_cannot_flush_another_queued_message() {
    let w = World::new();
    let mut shop = shop_with_a_due_mark(&w).await;
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    let request = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    assert!(matches!(
        request.delivery,
        paykit_sdk::MessageDelivery::Queued { .. }
    ));
    point_reply_mark_at(&mut shop, &request.msg_id, [0; 32]).await;
    let before = w.alice.dispatch().entries_from(&w.bob_id());
    let result = shop.receive(None).await;
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
    assert!(crate::common::is_corrupt(&result.unwrap_err()));
}

#[tokio::test]
async fn test_blocked_peer_ask_held_goes_30_days_after_its_time() {
    // Bob is blocked when a `missed` item asks him: the ask is held, and stays a day short of
    // 30 days after the item's time; past them bob keeps nothing it asks for, so it goes
    // unsent, and an unblock then asks him nothing.
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ask/")
            .await
            .unwrap()
            .len(),
        1
    );
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS - pubky_dispatch_core::records::DAY_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ask/")
            .await
            .unwrap()
            .len(),
        1
    );
    w.clock.advance_ms(2 * pubky_dispatch_core::records::DAY_MS);
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ask/")
        .await
        .unwrap()
        .is_empty());
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(crate::common::asked(&wallet, &w.bob_id()).await.is_empty());
}

#[tokio::test]
async fn test_blocked_own_block_kept_unanswered_survives_a_restore_and_is_written_again() {
    // The wallet blocks bob while its Dispatch doesn't answer, and is backed up with the block
    // kept unanswered. The kept batch stays with the device that kept it: the restored app
    // still counts the block, refusing the user's payment, and writes it again, so the list
    // at the Dispatch holds bob (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _, request) = received(&w, PaykitConfig::default()).await;
    keep_ops(&w, 1);
    wallet.block(&w.bob_id()).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    wallet.receive(None).await.unwrap();
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(lists.deny.contains(&w.bob_id()));
    let held = PayOptions::default();
    let refused = wallet
        .pay_request(&request, held)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Blocked { .. })),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_blocked_own_block_restored_written_again_after_a_try_that_could_not_go() {
    // The wallet's block is kept unanswered when the backup is taken. After the restore the
    // first write of it again can't go: a batch the restored app kept meanwhile still can't
    // be sent, so the block is neither written nor kept. The next receive writes it again,
    // and the list at the Dispatch holds bob (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    keep_ops(&w, 1);
    wallet.block(&w.bob_id()).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.app_mut().refresh_identity().await.unwrap();
    wallet.app_mut().receive_and_look_up(None).await.unwrap();
    assert!(wallet.app().identity_confirmed_at().is_some());
    assert!(wallet.app().restore_held_cursor().is_some());
    keep_ops(&w, 2);
    let error = wallet.app_mut().deny(&[7; 32]).await.unwrap_err();
    assert!(error.kept_batch().is_some(), "{error:?}");
    wallet.receive(None).await.unwrap();
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(!lists.deny.contains(&w.bob_id()));
    wallet.receive(None).await.unwrap();
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(lists.deny.contains(&w.bob_id()));
}

/// A store that fails, once only, the first commit of Paykit's own state (`p/`) that
/// follows the client's first commit of a block the Dispatch applied (`lc/deny/<pubky>`).
#[derive(Default)]
struct FailAfterBlock {
    inner: pubky_dispatch_client::store::MemoryStore,
    armed: std::sync::atomic::AtomicBool,
    used: std::sync::atomic::AtomicBool,
}

#[derive(Clone, Copy)]
enum BlockMarkValue {
    Unanswered,
    KeptBlock,
    KeptUnblock,
}

async fn wallet_with_block_mark(
    w: &World,
    value: BlockMarkValue,
) -> (
    Paykit,
    std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
) {
    let storage: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore> = match value {
        BlockMarkValue::Unanswered => std::sync::Arc::new(FailAfterBlock::default()),
        _ => store(),
    };
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            std::sync::Arc::clone(&storage),
        )
        .await;
    match value {
        BlockMarkValue::Unanswered => {
            let error = wallet.block(&w.bob_id()).await.unwrap_err();
            assert!(matches!(
                error,
                paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Store(
                    pubky_dispatch_client::error::StoreError::Unavailable
                ))
            ));
        }
        BlockMarkValue::KeptBlock => {
            keep_ops(w, 1);
            wallet.block(&w.bob_id()).await.unwrap();
        }
        BlockMarkValue::KeptUnblock => {
            wallet.block(&w.bob_id()).await.unwrap();
            keep_unblock_ops(w, 1);
            wallet.unblock(&w.bob_id()).await.unwrap();
        }
    }
    let marks = wallet.app().protocol_scan("paykit", b"bk/").await.unwrap();
    assert_eq!(marks.len(), 1);
    let mark: serde_json::Value = serde_json::from_slice(&marks[0].1).unwrap();
    assert_eq!(mark["v"], 11);
    assert_eq!(
        mark["d"]["blocked"],
        !matches!(value, BlockMarkValue::KeptUnblock)
    );
    assert!(mark["d"].as_object().unwrap().contains_key("batch"));
    match value {
        BlockMarkValue::Unanswered => assert!(mark["d"]["batch"].is_null()),
        _ => assert_eq!(mark["d"]["batch"].as_array().unwrap().len(), 16),
    }
    (wallet, storage)
}

async fn block_mark_refused_after_reload(alter: fn(&mut serde_json::Value)) {
    use pubky_dispatch_client::app::{AppError, LocalWrite};
    use pubky_dispatch_client::error::StoreError;
    use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
    let w = World::new();
    let (mut wallet, storage) = wallet_with_block_mark(&w, BlockMarkValue::KeptBlock).await;
    let (key, bytes) = wallet
        .app()
        .protocol_scan("paykit", b"bk/")
        .await
        .unwrap()
        .remove(0);
    let mut value = serde_json::from_slice(&bytes).unwrap();
    alter(&mut value);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key,
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
    let app_id = wallet.app_id();
    drop(wallet);
    let observed = std::sync::Arc::new(FaultStore::new(storage, StoreFault::None));
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            std::sync::Arc::clone(&observed) as std::sync::Arc<dyn StateStore>,
            app_id,
            std::sync::Arc::clone(&w.clock),
        )
        .await;
    // Load stays lazy; the public block call must reject before rewriting or sending.
    let before = wallet.app().protocol_scan("paykit", b"").await.unwrap();
    let commits = observed.commits();
    let error = wallet.block(&w.bob_id()).await.unwrap_err();
    assert!(matches!(
        error,
        paykit_sdk::PaykitError::Client(AppError::Store(StoreError::Corrupt))
    ));
    assert_eq!(observed.commits(), commits);
    assert_eq!(
        wallet.app().protocol_scan("paykit", b"").await.unwrap(),
        before
    );
    assert!(!wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
}

#[tokio::test]
async fn test_local_state_block_refuses_unknown_envelope_after_reload() {
    block_mark_refused_after_reload(|value| value["extra"] = serde_json::json!({"nested": [7]}))
        .await;
}

#[tokio::test]
async fn test_local_state_block_refuses_unknown_member_after_reload() {
    block_mark_refused_after_reload(|value| value["d"]["extra"] = serde_json::json!(7)).await;
}

#[tokio::test]
async fn test_local_state_block_refuses_missing_batch_after_reload() {
    block_mark_refused_after_reload(|value| {
        value["d"].as_object_mut().unwrap().remove("batch");
    })
    .await;
}

async fn restore_block_mark(alter: fn(&mut serde_json::Value)) {
    use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
    let w = World::new();
    let (mut wallet, _) = wallet_with_block_mark(&w, BlockMarkValue::KeptBlock).await;
    let app_id = wallet.app_id();
    let good = serde_json::from_slice(&wallet.backup().await.unwrap().to_bytes().unwrap()).unwrap();
    let mut layer = crate::restore::layer_of(&good);
    let (_, value) = layer
        .iter_mut()
        .find(|(key, _)| key.starts_with(b"bk/"))
        .unwrap();
    alter(value);
    let bytes = serde_json::to_vec(&crate::restore::with_layer(&good, layer)).unwrap();
    let backup = paykit_sdk::PaykitBackup::from_bytes(&bytes).unwrap();
    let target = std::sync::Arc::new(FaultStore::new(store(), StoreFault::None));
    let result = Paykit::restore(
        w.env(
            &w.alice,
            std::sync::Arc::clone(&target) as std::sync::Arc<dyn StateStore>,
        ),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await;
    let Err(error) = result else {
        panic!("a malformed block mark was restored")
    };
    assert!(matches!(
        error,
        paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::InvalidData(_))
    ));
    assert_eq!(target.commits(), 0);
    let loaded = Paykit::load(
        w.env(&w.alice, target),
        PaykitConfig::default(),
        app_id,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await;
    assert!(loaded.is_err());
}

#[tokio::test]
async fn test_local_state_restore_refuses_unknown_envelope() {
    restore_block_mark(|value| value["extra"] = serde_json::json!({"nested": [7]})).await;
}

#[tokio::test]
async fn test_local_state_restore_refuses_unknown_block_member() {
    restore_block_mark(|value| value["d"]["extra"] = serde_json::json!(7)).await;
}

#[tokio::test]
async fn test_local_state_restore_refuses_missing_block_batch() {
    restore_block_mark(|value| {
        value["d"].as_object_mut().unwrap().remove("batch");
    })
    .await;
}

#[tokio::test]
async fn test_local_state_current_block_values_reload_and_restore() {
    for value in [
        BlockMarkValue::Unanswered,
        BlockMarkValue::KeptBlock,
        BlockMarkValue::KeptUnblock,
    ] {
        let w = World::new();
        let (wallet, storage) = wallet_with_block_mark(&w, value).await;
        let app_id = wallet.app_id();
        let marks = wallet.app().protocol_scan("paykit", b"bk/").await.unwrap();
        drop(wallet);
        let mut wallet = w
            .load_on_clock(&w.alice, storage, app_id, std::sync::Arc::clone(&w.clock))
            .await;
        assert_eq!(
            wallet.app().protocol_scan("paykit", b"bk/").await.unwrap(),
            marks
        );
        let backup = wallet.backup().await.unwrap();
        let restored = Paykit::restore(
            w.env(&w.alice, store()),
            PaykitConfig::default(),
            &backup,
            std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        let kept = restored
            .app()
            .protocol_scan("paykit", b"bk/")
            .await
            .unwrap();
        if matches!(value, BlockMarkValue::KeptUnblock) {
            assert!(kept.is_empty());
        } else {
            assert_eq!(kept, marks);
        }
        wallet.block(&w.bob_id()).await.unwrap();
        assert!(wallet
            .app_mut()
            .allow_list()
            .await
            .unwrap()
            .deny
            .contains(&w.bob_id()));
    }
}

impl pubky_dispatch_client::store::StateStore for FailAfterBlock {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        self.commit_with(batch, |batch| {
            self.inner
                .commit(batch)
                .map(|()| pubky_dispatch_client::store::CommitOutcome::Applied)
        })
        .map(|_| ())
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
    }
}
impl FailAfterBlock {
    fn commit_with(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
        apply: impl FnOnce(
            pubky_dispatch_client::store::WriteBatch,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        >,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        use pubky_dispatch_client::store::Write;
        use std::sync::atomic::Ordering;
        let ours = batch.writes().iter().any(|write| {
            matches!(write, Write::Put { key, .. } | Write::Delete { key, .. } if key.starts_with(b"p/paykit/"))
        });
        if ours && self.armed.swap(false, Ordering::SeqCst) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        let blocked = batch
            .writes()
            .iter()
            .any(|write| matches!(write, Write::Put { key, .. } if key.starts_with(b"lc/deny/")));
        let applied = apply(batch)?;
        if applied != pubky_dispatch_client::store::CommitOutcome::Applied {
            return Ok(applied);
        }
        if blocked && !self.used.swap(true, Ordering::SeqCst) {
            self.armed.store(true, Ordering::SeqCst);
        }
        Ok(pubky_dispatch_client::store::CommitOutcome::Applied)
    }
}

#[tokio::test]
async fn test_blocked_block_the_dispatch_took_counts_though_the_store_then_fails() {
    // The Dispatch applies the wallet's block, and the next commit of Paykit's own state
    // fails. The user's payment to bob, judged by the copy read a moment before, still needs
    // the user's confirmation: the block counted before the Dispatch was asked (Paykit spec
    // 8.1).
    let w = World::new();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            std::sync::Arc::new(FailAfterBlock::default()),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let _ = wallet.block(&w.bob_id()).await;
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(lists.deny.contains(&w.bob_id()));
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(shown(error).payee, w.bob_id());
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_blocked_resend_request_to_a_blocked_counterparty_refused_with_nothing_sent() {
    // The host asks bob to re-send while the wallet's copy of the deny list holds him:
    // refused, nothing queued or sent (Paykit spec 8.1, "Blocked counterparties"). Once he
    // is unblocked the same call goes.
    let w = World::new();
    let (mut wallet, _request) = blocked(&w).await;
    let selection = paykit_sdk::ResendSelection::default().with_accepted_from_ms(0);
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    let refused = wallet
        .request_resend(w.bob_id(), selection.clone())
        .await
        .unwrap_err();
    assert!(blocked_send(&refused), "{refused:?}");
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.request_resend(w.bob_id(), selection).await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before + 1);
}

/// Keep a normally authorized re-send request in the outbox for its next delivery.
async fn queued_resend(w: &World, wallet: &mut Paykit) -> String {
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    wallet
        .request_resend(
            w.bob_id(),
            paykit_sdk::ResendSelection::default().with_accepted_from_ms(0),
        )
        .await
        .unwrap()
}

async fn may_send(wallet: &Paykit, id: &str) -> bool {
    wallet
        .queued_in_delivery()
        .await
        .unwrap()
        .into_iter()
        .find(|message| message.msg_id == id)
        .expect("queued message")
        .may_send
}

#[tokio::test]
async fn test_blocked_direct_delivery_requires_a_current_deny_list() {
    use paykit_lib::scopes::ExtensionPrefix;
    use pubky_dispatch_client::app::OutgoingMessage;

    let w = World::new();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let scopes = AppScopes::new()
        .pay()
        .manage_contacts()
        .extension(&ExtensionPrefix::parse("paykit-cap").unwrap())
        .build()
        .unwrap();
    let mut wallet = w.join(&w.alice, "wallet", scopes.clone()).await;
    let mut phone = w.join(&w.alice, "phone", scopes).await;
    let bob = w.bob_id();
    let ask = Box::pin(queued_resend(&w, &mut wallet)).await;
    let offer = wallet
        .app_mut()
        .queue(OutgoingMessage::new(
            bob,
            "paykit-cap.offer",
            serde_json::Map::new(),
        ))
        .await
        .unwrap();

    let read = w.clock.now_ms();
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    w.clock.set_ms(read - 1);
    wallet.app_mut().flush_outbox().await.unwrap();
    for id in [&ask, &offer] {
        assert!(!may_send(&wallet, id).await);
    }
    w.clock.set_ms(read + paykit_sdk::LISTS_REFRESH_MS - 1);
    for id in [&ask, &offer] {
        assert!(may_send(&wallet, id).await);
    }
    phone.block(&bob).await.unwrap();
    w.clock.advance_ms(1);
    for id in [&ask, &offer] {
        wallet.app_mut().flush_message(id).await.unwrap();
        assert!(!may_send(&wallet, id).await);
    }
    fail_list_read(&w);
    wallet.flush().await.unwrap();
    wallet.app_mut().flush_outbox().await.unwrap();
    for id in [&ask, &offer] {
        wallet.app_mut().resend(id).await.unwrap();
        assert!(!may_send(&wallet, id).await);
    }
    wallet.flush().await.unwrap();
    for id in [&ask, &offer] {
        assert!(!may_send(&wallet, id).await);
    }
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);

    phone.unblock(&bob).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    // Keep the extension available for inspecting its permission after the wallet read.
    wallet
        .app_mut()
        .hold_message("paykit", &offer)
        .await
        .unwrap();
    wallet.flush().await.unwrap();
    assert!(may_send(&wallet, &offer).await);
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before + 1);
}

#[tokio::test]
async fn test_blocked_queued_resend_waits_for_permission_to_deliver() {
    let w = World::new();
    let (mut wallet, _shop, _) = received(&w, PaykitConfig::default()).await;
    let id = Box::pin(queued_resend(&w, &mut wallet)).await;
    assert!(may_send(&wallet, &id).await);
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    wallet.block(&w.bob_id()).await.unwrap();
    assert!(!may_send(&wallet, &id).await);
    wallet.app_mut().flush_outbox().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.flush_outbox_in_delivery().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before + 1);
}

#[tokio::test]
async fn test_blocked_queued_resend_checks_current_contacts_and_the_deny_copy() {
    let w = World::new();
    let (mut wallet, _shop, _) = received(&w, PaykitConfig::default()).await;
    let id = Box::pin(queued_resend(&w, &mut wallet)).await;
    assert!(wallet.app_mut().hold_message("paykit", &id).await.unwrap());
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    fail_list_read(&w);
    wallet.receive(None).await.unwrap();
    assert!(!may_send(&wallet, &id).await);
    wallet.receive(None).await.unwrap();
    assert!(may_send(&wallet, &id).await);

    let app_id = wallet.app_id();
    let old = wallet.app().cert().clone();
    let scopes = AppScopes::new().allowance().build().unwrap();
    let renewed = crate::certificate::renew(&w, app_id, &scopes, 1_000);
    crate::certificate::list(&w, app_id, &old, &renewed);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), renewed.hash());
    assert!(!may_send(&wallet, &id).await);
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    wallet
        .app_mut()
        .release_message(
            "paykit",
            &id,
            pubky_dispatch_client::app::ReplyGrantOnRelease::IfOwed,
        )
        .await
        .unwrap();
    wallet.app_mut().flush_outbox().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
}

#[tokio::test]
async fn test_blocked_resend_request_while_the_deny_list_is_unknown_refused_with_nothing_sent() {
    // The wallet's copy of the lists isn't known: its due read failed, and the read the call
    // tries first fails too. Asking bob to re-send is refused, nothing queued or sent; once
    // the lists read again the same call goes (Paykit spec 8.1, wire 4.1).
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    fail_list_read(&w);
    wallet.receive(None).await.unwrap();
    let selection = paykit_sdk::ResendSelection::default().with_accepted_from_ms(0);
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    fail_list_read(&w);
    let refused = wallet
        .request_resend(w.bob_id(), selection.clone())
        .await
        .unwrap_err();
    assert!(Held::Unknown.refused(&refused), "{refused:?}");
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    wallet.request_resend(w.bob_id(), selection).await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before + 1);
}

/// Bob is blocked; the wallet's unblock is then kept unanswered, and its batch dropped: sent
/// again at the next read, the Dispatch refuses it for good, so the list still holds bob.
/// Then the phone, another own app, blocks bob too.
async fn unblock_dropped_then_blocked_by_the_phone(w: &World, wallet: &mut Paykit) {
    wallet.block(&w.bob_id()).await.unwrap();
    keep_unblock_ops(w, 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::Conflict,
        current: serde_json::Value::Null,
    });
    let _ = wallet.receive(None).await;
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    phone.block(&w.bob_id()).await.unwrap();
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(lists.deny.contains(&w.bob_id()));
}

#[tokio::test]
async fn test_blocked_own_unblock_whose_batch_is_dropped_counts_no_more_for_the_user() {
    // The wallet's unblock never landed and its batch is gone: it counts no more, so the
    // user's payment to bob, whom the list holds, needs the confirmation (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _, request) = received(&w, PaykitConfig::default()).await;
    unblock_dropped_then_blocked_by_the_phone(&w, &mut wallet).await;
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(shown(error).payee, w.bob_id());
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_blocked_own_unblock_whose_batch_is_dropped_counts_no_more_for_a_repeat() {
    // As above, for the resume's repeat of a payment in flight, an automatic payment: none
    // is made to bob.
    let w = World::new();
    let calls = resumed_repeat(&w, async |wallet| {
        unblock_dropped_then_blocked_by_the_phone(&w, wallet).await;
    })
    .await;
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn test_blocked_own_unblock_kept_unanswered_not_restored() {
    // Bob is blocked, and the wallet's unblock is kept unanswered when the backup is taken.
    // The restored app keeps no batch the unblock could count by: it isn't restored, nor
    // written again, so the list still holds bob and the user's payment to him needs the
    // confirmation (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _, request) = received(&w, PaykitConfig::default()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    keep_unblock_ops(&w, 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"bk/")
        .await
        .unwrap()
        .is_empty());
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(lists.deny.contains(&w.bob_id()));
    let held = PayOptions::default();
    let error = wallet
        .pay_request(&request, held)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(shown(error).payee, w.bob_id());
}

/// A store whose commit of the client's applied block (`lc/deny/<pubky>`) lands but answers
/// `Unknown`, once.
#[derive(Default)]
struct UnknownBlockCommit {
    inner: pubky_dispatch_client::store::MemoryStore,
    used: std::sync::atomic::AtomicBool,
}

impl pubky_dispatch_client::store::StateStore for UnknownBlockCommit {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        self.commit_with(batch, |batch| {
            self.inner
                .commit(batch)
                .map(|()| pubky_dispatch_client::store::CommitOutcome::Applied)
        })
        .map(|_| ())
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
    }
}
impl UnknownBlockCommit {
    fn commit_with(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
        apply: impl FnOnce(
            pubky_dispatch_client::store::WriteBatch,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        >,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        use pubky_dispatch_client::store::Write;
        use std::sync::atomic::Ordering;
        let blocked = batch
            .writes()
            .iter()
            .any(|write| matches!(write, Write::Put { key, .. } if key.starts_with(b"lc/deny/")));
        let applied = apply(batch)?;
        if applied != pubky_dispatch_client::store::CommitOutcome::Applied {
            return Ok(applied);
        }
        if blocked && !self.used.swap(true, Ordering::SeqCst) {
            return Err(pubky_dispatch_client::error::StoreError::Unknown);
        }
        Ok(pubky_dispatch_client::store::CommitOutcome::Applied)
    }
}

#[tokio::test]
async fn test_blocked_block_applied_whose_answer_is_of_unknown_fate_still_counts() {
    // The Dispatch applies the wallet's block and the client's commit of it lands but answers
    // `Unknown`: the call fails with the store's error, of unknown fate. The block stays
    // counted, so the user's payment to bob needs the confirmation (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            std::sync::Arc::new(UnknownBlockCommit::default()),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.block(&w.bob_id()).await.is_err());
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(lists.deny.contains(&w.bob_id()));
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(shown(error).payee, w.bob_id());
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_blocked_block_counted_but_never_kept_written_at_the_next_receive() {
    // The client's commit that keeps the wallet's block fails, so the block is neither sent
    // nor kept, though it counts here. The next receive writes it, and the identity's list
    // holds bob, so the other own apps pause for him too (Paykit spec 8.1).
    let w = World::new();
    let target = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            std::sync::Arc::clone(&target)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    target.fail_before_keep();
    assert!(wallet.block(&w.bob_id()).await.is_err());
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(!lists.deny.contains(&w.bob_id()));
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(shown(error).payee, w.bob_id());
    wallet.receive(None).await.unwrap();
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(lists.deny.contains(&w.bob_id()));
}

/// A store that counts the client's writes that queue a message (`out/`) or keep a batch
/// (`opq/`), and those that queue a message alone.
#[derive(Default)]
struct CountsQueued {
    inner: pubky_dispatch_client::store::MemoryStore,
    queued: std::sync::atomic::AtomicUsize,
    outbox: std::sync::atomic::AtomicUsize,
}

impl pubky_dispatch_client::store::StateStore for CountsQueued {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        self.commit_with(batch, |batch| {
            self.inner
                .commit(batch)
                .map(|()| pubky_dispatch_client::store::CommitOutcome::Applied)
        })
        .map(|_| ())
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
    }
}
impl CountsQueued {
    fn commit_with(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
        apply: impl FnOnce(
            pubky_dispatch_client::store::WriteBatch,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        >,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        use pubky_dispatch_client::store::Write;
        let queues = batch
            .writes()
            .iter()
            .filter(|write| {
                matches!(write, Write::Put { key, .. }
                    if key.starts_with(b"out/") || key.starts_with(b"opq/"))
            })
            .count();
        let outbox = batch
            .writes()
            .iter()
            .filter(|write| matches!(write, Write::Put { key, .. } if key.starts_with(b"out/")))
            .count();
        let applied = apply(batch)?;
        if applied != pubky_dispatch_client::store::CommitOutcome::Applied {
            return Ok(applied);
        }
        self.queued
            .fetch_add(queues, std::sync::atomic::Ordering::SeqCst);
        self.outbox
            .fetch_add(outbox, std::sync::atomic::Ordering::SeqCst);
        Ok(pubky_dispatch_client::store::CommitOutcome::Applied)
    }
}

/// Why the wallet's sends to bob are held.
#[derive(Clone, Copy, Debug)]
enum Held {
    /// The wallet blocked him.
    Blocked,
    /// The wallet's copy of the deny list isn't known, and a read of it fails.
    Unknown,
}

impl Held {
    /// Whether `error` is the refusal of a send held this way (Paykit spec 8.1): the user's
    /// to answer while he is blocked, a wait for a read while the copy isn't known.
    fn refused(self, error: &paykit_sdk::PaykitError) -> bool {
        match self {
            Self::Blocked => blocked_send(error),
            Self::Unknown => matches!(
                error.refusal(),
                Some(Refusal::NotNow(paykit_sdk::NotNowReason::ReadAgain(_)))
            ),
        }
    }
}

/// Whether `error` refuses a send because the deny list holds its counterparty.
fn blocked_send(error: &paykit_sdk::PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::HeldForUser(
            paykit_sdk::HeldForUserReason::CounterpartyBlocked(_)
        ))
    )
}

/// The payer's answer to bob's request.
#[derive(Clone, Copy, Debug)]
enum Answer {
    /// A one-time request rejected.
    Reject,
    /// A one-time request cancelled.
    Cancel,
    /// A recurring request rejected before its acceptance.
    RejectRecurring,
}

impl Answer {
    async fn give(
        self,
        wallet: &mut Paykit,
        request: &RequestRef,
    ) -> Result<String, paykit_sdk::PaykitError> {
        match self {
            Self::Reject | Self::RejectRecurring => wallet.reject_request(request, None).await,
            Self::Cancel => wallet.cancel_request(request, None).await,
        }
    }

    fn status(self) -> RequestStatus {
        match self {
            Self::Cancel => RequestStatus::Cancelled,
            Self::Reject | Self::RejectRecurring => RequestStatus::Rejected,
        }
    }

    /// The refusal a second answer, or a payment, of the request gets once it is answered.
    fn refusal(self) -> Refusal {
        match self {
            Self::Cancel => Refusal::Cancelled,
            Self::Reject | Self::RejectRecurring => Refusal::Rejected,
        }
    }

    /// The request record's member that holds the answer.
    fn member(self) -> &'static str {
        match self {
            Self::Cancel => "cancellation",
            Self::Reject | Self::RejectRecurring => "response",
        }
    }
}

/// What happens to alice's wallet between its held answer and the end of the hold.
#[derive(Clone, Copy, Debug)]
enum Between {
    /// Nothing.
    Nothing,
    /// The wallet is loaded again from its store.
    Restart,
    /// The wallet is restored from a backup taken after the answer, onto a new store.
    Restore,
}

/// Hold every due list read during a flush that exercises the unavailable-list case.
async fn flush_held(w: &World, wallet: &mut Paykit, held: Held) {
    if let Held::Unknown = held {
        fail_list_read(w);
    }
    wallet.flush().await.unwrap();
}

async fn receive_held(w: &World, wallet: &mut Paykit, held: Held) {
    if let Held::Unknown = held {
        fail_list_read(w);
    }
    wallet.receive(None).await.unwrap();
    flush_held(w, wallet, held).await;
}

/// Bob's request is held by alice's wallet, and its sends to bob are then `held`. The
/// wallet's `answer` is recorded at once, on the request record (Paykit spec 8.1, "Blocked
/// counterparties"): the wallet and alice's phone show it, the phone refuses to pay the
/// request, and a second answer is refused. Nothing is queued, the outbox never holds the
/// answer and nothing reaches bob, by any receive or flush, while the sends stay held, also
/// after `between`. Once bob is
/// unblocked, or the lists read again, the next receive delivers the answer, once.
async fn answer_held(held: Held, answer: Answer, between: Between) {
    let w = World::new();
    let counts = std::sync::Arc::new(CountsQueued::default());
    let base = std::sync::Arc::clone(&counts)
        as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>;
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            std::sync::Arc::clone(&base),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = if let Answer::RejectRecurring = answer {
        // Entered at alice's Dispatch directly: bob's admits her answer by an invite.
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let expires_at = w.clock.now_ms() + 24 * crate::common::HOUR_MS;
        crate::recurring::monthly(&w, &[wallet.app_id()], expires_at, "plan-1");
        wallet.receive(None).await.unwrap();
        wallet.requests().await.unwrap()[0].request
    } else {
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        request
    };
    match held {
        Held::Blocked => wallet.block(&w.bob_id()).await.unwrap(),
        Held::Unknown => {
            // The receive's due read fails, and so does the read the answer tries first.
            w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
            fail_list_read(&w);
            wallet.receive(None).await.unwrap();
            fail_list_read(&w);
        }
    }
    let record = wallet.request(&request).await.unwrap().record;
    let version = wallet
        .app()
        .shared_record(&record)
        .await
        .unwrap()
        .unwrap()
        .version;
    let queued = counts.outbox.load(std::sync::atomic::Ordering::SeqCst);
    let entries = w.bob.dispatch().entries_from(&w.alice_id());

    let msg_id = answer.give(&mut wallet, &request).await.unwrap();
    flush_held(&w, &mut wallet, held).await;
    assert_eq!(
        counts.outbox.load(std::sync::atomic::Ordering::SeqCst),
        queued,
        "{held:?} {answer:?}"
    );
    assert!(wallet.app().delivery(&msg_id).await.unwrap().is_none());
    let after = wallet.app().shared_record(&record).await.unwrap().unwrap();
    assert!(after.version > version, "{held:?} {answer:?}");
    let value: serde_json::Value = serde_json::from_slice(after.content.value().unwrap()).unwrap();
    assert!(
        !value[answer.member()].is_null(),
        "{held:?} {answer:?}: {value}"
    );
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        answer.status()
    );
    // The second answer tries a read of the lists too, while the copy isn't known.
    if let Held::Unknown = held {
        fail_list_read(&w);
    }
    let again = answer.give(&mut wallet, &request).await.unwrap_err();
    assert_eq!(
        again.refusal(),
        Some(&answer.refusal()),
        "{held:?} {answer:?}"
    );
    phone.receive(None).await.unwrap();
    assert_eq!(
        phone.request(&request).await.unwrap().status,
        answer.status(),
        "{held:?} {answer:?}"
    );
    if let Answer::Reject | Answer::Cancel = answer {
        let refused = phone
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&answer.refusal()),
            "{held:?} {answer:?}"
        );
    }
    for _ in 0..2 {
        receive_held(&w, &mut wallet, held).await;
    }
    assert_eq!(
        counts.outbox.load(std::sync::atomic::Ordering::SeqCst),
        queued,
        "{held:?} {answer:?}"
    );
    assert!(wallet.app().delivery(&msg_id).await.unwrap().is_none());
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);

    let mut wallet = match between {
        Between::Nothing => wallet,
        Between::Restart => {
            let app_id = wallet.app_id();
            drop(wallet);
            w.load_on_clock(&w.alice, base, app_id, std::sync::Arc::clone(&w.clock))
                .await
        }
        Between::Restore => {
            let backup = wallet.backup().await.unwrap();
            drop(wallet);
            Paykit::restore(
                w.env(&w.alice, store()),
                PaykitConfig::default(),
                &backup,
                std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
                w.timer(),
            )
            .await
            .unwrap()
        }
    };
    for _ in 0..2 {
        receive_held(&w, &mut wallet, held).await;
    }
    assert!(wallet.app().delivery(&msg_id).await.unwrap().is_none());
    assert_eq!(
        w.bob.dispatch().entries_from(&w.alice_id()),
        entries,
        "{held:?} {answer:?} {between:?}"
    );
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        answer.status()
    );

    if let Held::Blocked = held {
        wallet.unblock(&w.bob_id()).await.unwrap();
    }
    wallet.receive(None).await.unwrap();
    if matches!(between, Between::Restore) {
        assert!(crate::common::possibly_delivered(&wallet, &msg_id).await);
        wallet.flush().await.unwrap();
        assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
        return;
    }
    // Once bob can receive, the held answer goes once. A clean restore owes no block ask.
    let asks = crate::common::asked(&wallet, &w.bob_id()).await.len();
    assert_eq!(asks, 0);
    assert_eq!(
        w.bob.dispatch().entries_from(&w.alice_id()),
        entries + 1 + asks,
        "{held:?} {answer:?} {between:?}"
    );
    wallet.receive(None).await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(
        w.bob.dispatch().entries_from(&w.alice_id()),
        entries + 1 + asks,
        "{held:?} {answer:?} {between:?}"
    );
    assert!(wallet.notices().await.unwrap().is_empty());
    if let Answer::Reject | Answer::Cancel = answer {
        shop.receive(None).await.unwrap();
        let expected = match answer {
            Answer::Cancel => paykit_sdk::PayeeStatus::Cancelled,
            _ => paykit_sdk::PayeeStatus::Rejected,
        };
        assert_eq!(shop.payee_activity().await.unwrap()[0].status, expected);
    }
}

#[tokio::test]
async fn test_blocked_rejection_to_a_blocked_payee_recorded_and_sent_once_unblocked() {
    answer_held(Held::Blocked, Answer::Reject, Between::Nothing).await;
}

#[tokio::test]
async fn test_blocked_rejection_while_the_deny_list_is_unknown_recorded_and_sent_once_it_reads() {
    answer_held(Held::Unknown, Answer::Reject, Between::Nothing).await;
}

#[tokio::test]
async fn test_blocked_cancellation_to_a_blocked_payee_recorded_and_sent_once_unblocked() {
    answer_held(Held::Blocked, Answer::Cancel, Between::Nothing).await;
}

#[tokio::test]
async fn test_blocked_cancellation_while_the_deny_list_is_unknown_recorded_and_sent_once_it_reads()
{
    answer_held(Held::Unknown, Answer::Cancel, Between::Nothing).await;
}

#[tokio::test]
async fn test_blocked_recurring_rejection_to_a_blocked_payee_recorded_and_sent_once_unblocked() {
    answer_held(Held::Blocked, Answer::RejectRecurring, Between::Nothing).await;
}

#[tokio::test]
async fn test_blocked_recurring_rejection_while_the_deny_list_is_unknown_recorded_and_sent_once_it_reads(
) {
    answer_held(Held::Unknown, Answer::RejectRecurring, Between::Nothing).await;
}

#[tokio::test]
async fn test_blocked_held_rejection_kept_unanswered_resumed_with_nothing_sent() {
    // The held rejection's batch is applied with its answer lost: the client keeps it. The
    // receives that settle it while bob is still blocked send him nothing, as the batch
    // queues nothing; once he is unblocked the rejection goes, once (Paykit spec 8.1,
    // "Blocked counterparties").
    let w = World::new();
    let (mut wallet, mut shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let kept = wallet.reject_request(&request, None).await;
    assert!(kept.is_err(), "{kept:?}");
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
        wallet.flush().await.unwrap();
    }
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Rejected
    );
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries + 1);
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::Rejected
    );
}

#[tokio::test]
async fn test_blocked_held_rejection_kept_while_its_record_doesnt_read() {
    // The rejection is held while bob is blocked. The phone then writes a value that doesn't
    // read over the request record. Once bob is unblocked the record can't show whether it
    // still holds the rejection, so the held answer stays, nothing is sent and nothing is
    // given up. Once the record reads again the rejection goes, once (Paykit spec 8.1,
    // "Blocked counterparties").
    let w = World::new();
    let store = std::sync::Arc::new(crate::outcome_record::NoSeenMarks::default());
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            std::sync::Arc::clone(&store)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    wallet.reject_request(&request, None).await.unwrap();
    phone.receive(None).await.unwrap();
    let target = crate::outcome_record::payer_record(&request);
    let key = phone.app().record_key(&target).unwrap();
    let good = phone
        .app()
        .shared_record(&key)
        .await
        .unwrap()
        .unwrap()
        .content
        .value()
        .unwrap()
        .to_vec();
    store.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    crate::outcome_record::phone_writes(&mut phone, &request, Some(crate::outcome_record::INVALID))
        .await;
    wallet.receive(None).await.unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
        wallet.flush().await.unwrap();
    }
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert_eq!(held.content.value(), Some(crate::outcome_record::INVALID));
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ha/")
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
    assert!(wallet.notices().await.unwrap().is_empty());
    phone.receive(None).await.unwrap();
    crate::outcome_record::phone_writes(&mut phone, &request, Some(&good)).await;
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries + 1);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ha/")
        .await
        .unwrap()
        .is_empty());
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::Rejected
    );
}

#[tokio::test]
async fn test_blocked_held_rejection_past_its_window_given_up_with_a_notice() {
    // Bob stays blocked for more than the rejection's replay window of 30 days: once he is
    // unblocked the client refuses to queue it, so it never goes, and a notice tells the
    // host. The request record still holds it, so no own app pays the request (Paykit spec
    // 8.1, "Blocked counterparties"; Dispatch spec 11).
    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    let mut phone = w.wallet("phone").await;
    wallet.block(&w.bob_id()).await.unwrap();
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    let msg_id = wallet.reject_request(&request, None).await.unwrap();
    w.clock.advance_ms(31 * 24 * crate::common::HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, paykit_sdk::NoticeKind::MessageGivenUp);
    assert_eq!(notices[0].counterparty, Some(w.bob_id()));
    assert_eq!(notices[0].msg_id.as_deref(), Some(msg_id.as_str()));
    assert_eq!(notices[0].request_hash, Some(request.request_hash));
    // Raised once: a later receive neither raises it again nor sends anything.
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.notices().await.unwrap().len(), 1);
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
    let record = wallet.request(&request).await.unwrap().record;
    let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(!value["response"].is_null(), "{value}");
    phone.receive(None).await.unwrap();
    assert!(phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    wallet.acknowledge_notice(&notices[0].id).await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_blocked_held_rejection_sent_once_after_a_restart() {
    answer_held(Held::Blocked, Answer::Reject, Between::Restart).await;
}

#[tokio::test]
async fn test_blocked_held_cancellation_sent_once_after_a_restart_while_the_deny_list_is_unknown() {
    answer_held(Held::Unknown, Answer::Cancel, Between::Restart).await;
}

#[tokio::test]
async fn test_blocked_restore_reports_a_held_rejection() {
    answer_held(Held::Blocked, Answer::Reject, Between::Restore).await;
}

#[tokio::test]
async fn test_blocked_restore_reports_a_cancellation_while_the_deny_list_is_unknown() {
    answer_held(Held::Unknown, Answer::Cancel, Between::Restore).await;
}

/// Bob's recurring request is held by alice's wallet, and bob blocked; with `held` unknown,
/// the wallet's copy of the lists then becomes unknown too, a read of it failing. The
/// acceptance goes to a blocked payee only on the user's confirmation, and never on a copy
/// not known, the confirmation in hand included (Paykit spec 8.1, "Blocked
/// counterparties", 8.2): until then it is refused, the request record unchanged, nothing
/// queued and nothing reaching bob. Once the lists read, the confirmed acceptance is
/// recorded and delivered.
async fn acceptance_held(held: Held) {
    let w = World::new();
    let counts = std::sync::Arc::new(CountsQueued::default());
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            std::sync::Arc::clone(&counts)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    // Entered at alice's Dispatch directly: bob's admits her answer by an invite.
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let expires_at = w.clock.now_ms() + 24 * crate::common::HOUR_MS;
    crate::recurring::monthly(&w, &[wallet.app_id()], expires_at, "plan-1");
    wallet.receive(None).await.unwrap();
    let request = wallet.requests().await.unwrap()[0].request;
    wallet.block(&w.bob_id()).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    let version = wallet
        .app()
        .shared_record(&record)
        .await
        .unwrap()
        .unwrap()
        .version;
    let queued = counts.queued.load(std::sync::atomic::Ordering::SeqCst);
    let entries = w.bob.dispatch().entries_from(&w.alice_id());

    let refused = wallet.accept_subscription(&request).await.unwrap_err();
    let Some(Refusal::Blocked { payment }) = refused.refusal().cloned() else {
        panic!("{refused:?}");
    };
    let confirmed = paykit_sdk::AcceptOptions::default().with_blocked_confirmed(*payment);
    if let Held::Unknown = held {
        // The receive's due read fails, and so does the read the acceptance makes first:
        // the confirmation doesn't stand for a read.
        w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
        fail_list_read(&w);
        wallet.receive(None).await.unwrap();
        fail_list_read(&w);
        let refused = wallet
            .accept_subscription_with(&request, confirmed.clone())
            .await
            .unwrap_err();
        assert!(
            !matches!(refused.refusal(), Some(Refusal::Blocked { .. })),
            "{refused:?}"
        );
    }
    wallet.flush().await.unwrap();
    let after = wallet.app().shared_record(&record).await.unwrap().unwrap();
    assert_eq!(after.version, version, "{held:?}");
    let value: serde_json::Value = serde_json::from_slice(after.content.value().unwrap()).unwrap();
    assert!(value["response"].is_null(), "{held:?}: {value}");
    assert_eq!(
        counts.queued.load(std::sync::atomic::Ordering::SeqCst),
        queued,
        "{held:?}"
    );
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);

    wallet
        .accept_subscription_with(&request, confirmed)
        .await
        .unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Blocked
    );
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries + 1);
    let after = wallet.app().shared_record(&record).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(after.content.value().unwrap()).unwrap();
    assert!(!value["response"].is_null(), "{value}");
}

#[tokio::test]
async fn test_blocked_acceptance_to_a_blocked_payee_sent_only_once_confirmed() {
    acceptance_held(Held::Blocked).await;
}

#[tokio::test]
async fn test_blocked_confirmed_acceptance_while_the_deny_list_is_unknown_refused() {
    acceptance_held(Held::Unknown).await;
}

/// Bob's request received at alice's wallet, and his list, then bob blocked: the user's
/// payment of the request and a payment without a request are each refused as blocked,
/// showing what the user confirms. The wallet's copy of the lists then becomes unknown: the
/// due read at a receive fails. Returns the wallet and the two payments shown.
async fn blocked_then_unknown(
    w: &World,
) -> (
    Paykit,
    RequestRef,
    paykit_sdk::BlockedPayment,
    paykit_sdk::BlockedPayment,
) {
    let (mut wallet, mut shop, request) = received(w, PaykitConfig::default()).await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let paid = shown(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err(),
    );
    let unrequested = shown(
        wallet
            .pay_without_request(unrequested_payment(w, PayOptions::default()))
            .await
            .outcome
            .unwrap_err(),
    );
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    fail_list_read(w);
    wallet.receive(None).await.unwrap();
    (wallet, request, paid, unrequested)
}

/// A payment without a request to bob's list endpoint, with `options`.
fn unrequested_payment(w: &World, options: PayOptions) -> UnrequestedPayment {
    UnrequestedPayment::new(w.bob_id(), btc("0.001"))
        .with_options(options.with_endpoint(endpoint("btc-lightning-bolt12")))
}

#[tokio::test]
async fn test_blocked_confirmed_payment_while_the_deny_list_is_unknown_refused() {
    // The user confirms paying bob's request, blocked, but the wallet's copy of the lists
    // isn't known and the read the payment makes first fails: the confirmation doesn't stand
    // for a read, so nothing is paid and nothing, acceptance or proof, reaches bob (Paykit
    // spec 8.1, "How fresh the deny list is").
    let w = World::new();
    let (mut wallet, request, paid, _) = blocked_then_unknown(&w).await;
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    fail_list_read(&w);
    let refused = wallet
        .pay_request(&request, PayOptions::default().with_blocked_confirmed(paid))
        .await
        .outcome;
    assert!(refused.is_err(), "{refused:?}");
    wallet.flush().await.unwrap();
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
}

#[tokio::test]
async fn test_blocked_confirmed_payment_without_a_request_while_the_deny_list_is_unknown_refused() {
    // As above, for a payment without a request: nothing is paid, and no proof or list
    // request reaches bob.
    let w = World::new();
    let (mut wallet, _, _, unrequested) = blocked_then_unknown(&w).await;
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    fail_list_read(&w);
    let refused = wallet
        .pay_without_request(unrequested_payment(
            &w,
            PayOptions::default().with_blocked_confirmed(unrequested),
        ))
        .await
        .outcome;
    assert!(refused.is_err(), "{refused:?}");
    wallet.flush().await.unwrap();
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
}

/// Alice's wallet holds bob's request but no list of his, and its sends to bob are then
/// `held`: a payment without a request to him is refused before a list is asked for, and
/// nothing reaches bob. Once bob is unblocked, or the lists read, the same payment asks
/// him for his list.
async fn no_list_asked_while_held(held: Held) {
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    match held {
        Held::Blocked => wallet.block(&w.bob_id()).await.unwrap(),
        Held::Unknown => {
            w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
            fail_list_read(&w);
            wallet.receive(None).await.unwrap();
            fail_list_read(&w);
        }
    }
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    let refused = wallet
        .pay_without_request(unrequested_payment(&w, PayOptions::default()))
        .await
        .outcome
        .unwrap_err();
    match held {
        Held::Blocked => assert!(blocked_send(&refused), "{refused:?}"),
        Held::Unknown => assert!(
            !matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
            "{refused:?}"
        ),
    }
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
    if let Held::Blocked = held {
        wallet.unblock(&w.bob_id()).await.unwrap();
    }
    let waits = wallet
        .pay_without_request(unrequested_payment(&w, PayOptions::default()))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(waits.refusal(), Some(Refusal::WaitingForList { .. })),
        "{waits:?}"
    );
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries + 1);
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_blocked_list_request_to_a_blocked_payee_not_sent_unconfirmed() {
    no_list_asked_while_held(Held::Blocked).await;
}

#[tokio::test]
async fn test_blocked_list_request_while_the_deny_list_is_unknown_not_sent() {
    no_list_asked_while_held(Held::Unknown).await;
}

/// Bob's wallet, holding `paykit_request` and `paykit_manage_contacts`, on `store`, with its copy of
/// the lists read.
async fn contacts_seller_wallet(
    w: &World,
    store: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> Paykit {
    let mut seller_wallet = w
        .join_with(
            &w.bob,
            "seller-wallet",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store,
        )
        .await;
    seller_wallet.receive(None).await.unwrap();
    seller_wallet
}

/// The next read of bob's lists fails.
fn fail_bobs_list_read(w: &World) {
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/allow".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
}

async fn hold_publication(w: &World, shop: &mut Paykit, held: Held) {
    match held {
        Held::Blocked => shop.block(&w.alice_id()).await.unwrap(),
        Held::Unknown => {
            w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
            fail_bobs_list_read(w);
            shop.receive(None).await.unwrap();
            fail_bobs_list_read(w);
        }
    }
}

#[tokio::test]
async fn test_blocked_first_private_list_share_requires_another_host_choice() {
    for held in [Held::Blocked, Held::Unknown] {
        for previously_withdrawn in [false, true] {
            refused_first_share(held, previously_withdrawn).await;
        }
    }
}

async fn refused_first_share(held: Held, previously_withdrawn: bool) {
    use crate::publishing::{offered, target};

    let w = World::new();
    let wallet = w.wallet("wallet").await;
    let recipient = wallet.identity();
    let storage = store();
    let mut shop = contacts_seller_wallet(&w, storage.clone()).await;
    let app = shop.app_id();
    shop.app_mut().invite(&recipient).await.unwrap();
    let key = shop
        .app()
        .record_key(&target(&shop, &recipient, 1))
        .unwrap();
    if previously_withdrawn {
        shop.publish_list_to(recipient, offered("lno1chosen"))
            .await
            .unwrap();
        shop.withdraw_list_from(recipient).await.unwrap();
    }
    let prior = if previously_withdrawn { 2 } else { 0 };
    assert_eq!(w.record_writes(&w.bob, &key), prior);
    let delivered = w.alice.dispatch().entries_from(&w.bob_id());
    hold_publication(&w, &mut shop, held).await;
    let err = shop
        .publish_list_to(recipient, offered("lno1chosen"))
        .await
        .unwrap_err();
    assert!(held.refused(&err), "{err}");
    assert_eq!(w.record_writes(&w.bob, &key), prior);
    assert!(shop.queued_in_delivery().await.unwrap().is_empty());
    drop(shop);

    let mut shop = Paykit::load(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        app,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    if matches!(held, Held::Blocked) {
        shop.unblock(&recipient).await.unwrap();
    }
    shop.receive(None).await.unwrap();
    assert_eq!(
        w.record_writes(&w.bob, &key),
        prior,
        "{held:?}, previously withdrawn {previously_withdrawn}"
    );
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), delivered);
    assert!(shop.queued_in_delivery().await.unwrap().is_empty());
    shop.publish_list_to(recipient, offered("lno1chosen"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), prior + 1);
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), delivered + 1);
}

#[tokio::test]
async fn test_blocked_chosen_list_keeps_its_update_and_can_withdraw_while_held() {
    use crate::publishing::{offered, target};

    for held in [Held::Blocked, Held::Unknown] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let recipient = wallet.identity();
        let storage = store();
        let mut shop = contacts_seller_wallet(&w, storage.clone()).await;
        let app = shop.app_id();
        shop.app_mut().invite(&recipient).await.unwrap();
        shop.publish_list_to(recipient, offered("lno1old"))
            .await
            .unwrap();
        let key = shop
            .app()
            .record_key(&target(&shop, &recipient, 1))
            .unwrap();
        hold_publication(&w, &mut shop, held).await;
        // Each change is kept while held, and the newest goes after (Paykit spec 8.4,
        // "Blocked counterparties"). An unknown copy is read again at the next call.
        let offers: &[&str] = match held {
            Held::Blocked => &["lno1between", "lno1new"],
            Held::Unknown => &["lno1new"],
        };
        for offer in offers {
            shop.publish_list_to(recipient, offered(offer))
                .await
                .unwrap_err();
        }
        assert_eq!(w.record_writes(&w.bob, &key), 1);
        drop(shop);
        let mut shop = Paykit::load(
            w.env(&w.bob, storage),
            PaykitConfig::default(),
            app,
            w.rail.clone(),
            w.timer(),
        )
        .await
        .unwrap();
        if matches!(held, Held::Blocked) {
            shop.unblock(&recipient).await.unwrap();
        }
        crate::common::receive_and_send(&mut shop).await;
        assert_eq!(w.record_writes(&w.bob, &key), 2);
        wallet.receive(None).await.unwrap();
        assert!(matches!(
            wallet
                .pay_without_request(UnrequestedPayment::new(shop.identity(), btc("0.001")))
                .await
                .outcome
                .unwrap(),
            PayOutcome::Paid { .. }
        ));
        assert_eq!(
            w.rail.selections().last().unwrap().0[0].payload.as_str(),
            "lno1new"
        );

        hold_publication(&w, &mut shop, held).await;
        shop.withdraw_list_from(recipient).await.unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), 3);
        let sent = shop.app().sent_to(&recipient, 0, u64::MAX).await.unwrap();
        let withdrawal = sent
            .iter()
            .find(|m| {
                let msg: serde_json::Value = serde_json::from_slice(m.plaintext.json()).unwrap();
                msg["body"]["payment_endpoints"] == serde_json::json!({})
            })
            .expect("the empty withdrawal reached the payer");
        assert!(matches!(
            shop.app().delivery(&withdrawal.msg_id).await.unwrap(),
            Some(pubky_dispatch_client::app::Delivery::Accepted { .. })
        ));
    }
}

/// Bob's wallet holds `paykit_contacts`, and its sends to alice are then `held`. While she is
/// blocked, a new request to her, `recurring` or one-time, is refused, nothing recorded, queued
/// or reaching her, and goes once she is unblocked. While the deny list isn't known, it is
/// recorded and queued, and reaches her only once the list is read (Paykit spec 8.1, "Blocked
/// counterparties").
async fn request_held(held: Held, recurring: bool) {
    let draft = |w: &World| {
        if recurring {
            crate::periods::monthly(w.clock.now_ms(), None)
        } else {
            draft("1", w.clock.now_ms())
        }
    };
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let counts = std::sync::Arc::new(CountsQueued::default());
    let mut seller_wallet = contacts_seller_wallet(
        &w,
        std::sync::Arc::clone(&counts)
            as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
    )
    .await;
    match held {
        Held::Blocked => seller_wallet.block(&w.alice_id()).await.unwrap(),
        Held::Unknown => {
            // The receive's due read fails, and so does the read the request tries.
            w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
            fail_bobs_list_read(&w);
            seller_wallet.receive(None).await.unwrap();
            fail_bobs_list_read(&w);
        }
    }
    let queued = counts.queued.load(std::sync::atomic::Ordering::SeqCst);
    let entries = w.alice.dispatch().entries_from(&w.bob_id());

    let sent = seller_wallet.send_request(w.alice_id(), draft(&w)).await;
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), entries);
    let request = match held {
        Held::Blocked => {
            seller_wallet.flush().await.unwrap();
            assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), entries);
            let refused = sent.unwrap_err();
            assert!(held.refused(&refused), "{refused:?}");
            assert_eq!(
                counts.queued.load(std::sync::atomic::Ordering::SeqCst),
                queued
            );
            assert!(seller_wallet.payee_activity().await.unwrap().is_empty());
            seller_wallet.unblock(&w.alice_id()).await.unwrap();
            request_from(&mut seller_wallet, w.alice_id(), draft(&w)).await
        }
        Held::Unknown => {
            let sent = sent.unwrap();
            let told = &sent.delivery;
            assert!(matches!(told, MessageDelivery::Queued { .. }), "{told:?}");
            assert_eq!(seller_wallet.payee_activity().await.unwrap().len(), 1);
            seller_wallet.receive(None).await.unwrap();
            seller_wallet.flush().await.unwrap();
            sent.request.unwrap()
        }
    };
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), entries + 1);
    wallet.receive(None).await.unwrap();
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Open);
    assert_eq!(view.recurring, recurring);
}

#[tokio::test]
async fn test_blocked_request_to_a_blocked_payer_refused_with_nothing_sent() {
    request_held(Held::Blocked, false).await;
}

#[tokio::test]
async fn test_blocked_request_while_the_deny_list_is_unknown_waits_for_a_read() {
    request_held(Held::Unknown, false).await;
}

#[tokio::test]
async fn test_blocked_recurring_request_to_a_blocked_payer_refused_with_nothing_sent() {
    request_held(Held::Blocked, true).await;
}

#[tokio::test]
async fn test_blocked_recurring_request_while_the_deny_list_is_unknown_waits_for_a_read() {
    request_held(Held::Unknown, true).await;
}

/// A request made while the deny list isn't known, to alice, whom bob blocked on his other
/// phone: it is recorded, and the read that shows the block leaves it held. It goes once she
/// is unblocked, or is cancelled and never goes.
#[tokio::test]
async fn test_blocked_request_queued_before_the_list_showed_the_block_is_held() {
    for cancelled in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut seller_wallet = contacts_seller_wallet(&w, crate::common::store()).await;
        let scopes = AppScopes::new().manage_contacts().build().unwrap();
        let mut phone = w.join(&w.bob, "phone", scopes).await;
        w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
        phone.block(&w.alice_id()).await.unwrap();
        fail_bobs_list_read(&w);
        let entries = w.alice.dispatch().entries_from(&w.bob_id());
        let asked = draft("1", w.clock.now_ms());
        let sent = seller_wallet.send_request(w.alice_id(), asked).await;
        let sent = sent.unwrap();
        for _ in 0..2 {
            seller_wallet.receive(None).await.unwrap();
            seller_wallet.flush().await.unwrap();
        }
        let told = seller_wallet.message_delivery(&sent.msg_id).await.unwrap();
        assert!(
            matches!(told, Some(MessageDelivery::Queued { .. })),
            "{told:?}"
        );
        assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), entries);
        // Another one is refused now.
        let asked = draft("2", w.clock.now_ms());
        let refused = seller_wallet.send_request(w.alice_id(), asked).await;
        assert!(blocked_send(&refused.unwrap_err()));

        if cancelled {
            let record = seller_wallet.payee_activity().await.unwrap()[0].record;
            let cancel = seller_wallet.cancel_sent_request(&record, None);
            Box::pin(cancel).await.unwrap();
        }
        seller_wallet.unblock(&w.alice_id()).await.unwrap();
        seller_wallet.receive(None).await.unwrap();
        seller_wallet.flush().await.unwrap();
        wallet.receive(None).await.unwrap();
        let reached = wallet.requests().await.unwrap();
        assert_eq!(reached.len(), usize::from(!cancelled), "{cancelled}");
    }
}

/// An old copy of the deny list that shows no block is read again with the request, which so
/// reaches alice in the same call.
#[tokio::test]
async fn test_blocked_request_over_an_old_copy_goes_with_its_read() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut seller_wallet = contacts_seller_wallet(&w, crate::common::store()).await;
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    let asked = draft("1", w.clock.now_ms());
    let sent = seller_wallet.send_request(w.alice_id(), asked).await;
    let told = sent.unwrap().delivery;
    assert!(matches!(told, MessageDelivery::Accepted { .. }), "{told:?}");
}

/// An old copy of the deny list that shows alice blocked is read again before a request to her,
/// and refuses it while that read fails: nothing is recorded.
#[tokio::test]
async fn test_blocked_request_over_an_old_copy_that_shows_the_block_is_refused() {
    let w = World::new();
    let mut seller_wallet = contacts_seller_wallet(&w, crate::common::store()).await;
    seller_wallet.block(&w.alice_id()).await.unwrap();
    seller_wallet.receive(None).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    fail_bobs_list_read(&w);
    let asked = draft("1", w.clock.now_ms());
    let refused = seller_wallet.send_request(w.alice_id(), asked).await;
    assert!(Held::Unknown.refused(&refused.unwrap_err()));
    let asked = draft("1", w.clock.now_ms());
    let refused = seller_wallet.send_request(w.alice_id(), asked).await;
    assert!(blocked_send(&refused.unwrap_err()));
    assert!(seller_wallet.payee_activity().await.unwrap().is_empty());
}

/// Bob's wallet with alice blocked and then unblocked, the unblock's batch getting no answer:
/// the client keeps it, and the copy of the deny list stays fresh.
async fn unblocked_without_an_answer(w: &World) -> Paykit {
    let mut seller_wallet = contacts_seller_wallet(w, crate::common::store()).await;
    seller_wallet.block(&w.alice_id()).await.unwrap();
    seller_wallet.receive(None).await.unwrap();
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    seller_wallet.unblock(&w.alice_id()).await.unwrap();
    seller_wallet
}

/// Bob's Dispatch refuses the next write it gets for good.
fn refuse_next_write(w: &World) {
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::Conflict,
        current: serde_json::Value::Null,
    });
}

/// The saved unblock was applied before a request to alice: the request reaches her in the same
/// call, with one read of the lists.
#[tokio::test]
async fn test_blocked_request_after_a_saved_unblock_went_goes_at_once() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut seller_wallet = unblocked_without_an_answer(&w).await;
    seller_wallet.block(&w.carol_id()).await.unwrap();
    let from = w.router.log().len();
    let asked = draft("1", w.clock.now_ms());
    let sent = seller_wallet.send_request(w.alice_id(), asked).await;
    let told = sent.unwrap().delivery;
    assert!(matches!(told, MessageDelivery::Accepted { .. }), "{told:?}");
    let log = w.router.log();
    let reads = log[from..].iter().filter(|line| line.contains("/allow"));
    assert_eq!(reads.count(), 1, "{:?}", &log[from..]);
}

/// The Dispatch refuses the saved unblock, so alice is still blocked: a request to her is
/// refused, with nothing recorded or queued.
#[tokio::test]
async fn test_blocked_request_after_a_saved_unblock_was_dropped_is_refused() {
    let w = World::new();
    let mut seller_wallet = unblocked_without_an_answer(&w).await;
    refuse_next_write(&w);
    seller_wallet.block(&w.carol_id()).await.unwrap();
    let asked = draft("1", w.clock.now_ms());
    let refused = seller_wallet.send_request(w.alice_id(), asked).await;
    assert!(blocked_send(&refused.unwrap_err()));
    assert!(seller_wallet.payee_activity().await.unwrap().is_empty());
}

/// A call that reads the lists when they are due.
#[derive(Clone, Copy, Debug)]
enum DueRead {
    Receive,
    Flush,
    Request,
    Look,
}

/// Once a saved unblock settled, the counterparty shows as blocked until the lists are read,
/// whichever call's read of them fails: the Dispatch may have refused the unblock. The next
/// read decides. A request made meanwhile is recorded and queued, and goes only if that read
/// shows them not blocked.
#[tokio::test]
async fn test_blocked_shows_until_a_read_after_a_saved_unblock_settled() {
    for applied in [false, true] {
        for call in [
            DueRead::Receive,
            DueRead::Flush,
            DueRead::Request,
            DueRead::Look,
        ] {
            let case = format!("{call:?}, applied: {applied}");
            let w = World::new();
            let _wallet = w.wallet("wallet").await;
            let alice = w.alice_id();
            let mut seller_wallet = unblocked_without_an_answer(&w).await;
            let mut queued = None;
            assert!(!seller_wallet.counterparty_blocked(&alice).await.unwrap());
            if !applied {
                refuse_next_write(&w);
            }
            seller_wallet.block(&w.carol_id()).await.unwrap();
            fail_bobs_list_read(&w);
            match call {
                DueRead::Receive => drop(seller_wallet.receive(None).await.unwrap()),
                DueRead::Flush => seller_wallet.flush().await.unwrap(),
                DueRead::Request => {
                    // Its read once the request is recorded fails too.
                    fail_bobs_list_read(&w);
                    let asked = draft("1", w.clock.now_ms());
                    let sent = seller_wallet.send_request(alice, asked).await.unwrap();
                    let waits = matches!(sent.delivery, MessageDelivery::Queued { .. });
                    assert!(waits, "{case}: {:?}", sent.delivery);
                    assert_eq!(seller_wallet.payee_activity().await.unwrap().len(), 1);
                    queued = Some(sent.msg_id);
                }
                DueRead::Look => {
                    let told = seller_wallet.counterparty_blocked_now(&alice).await;
                    assert_eq!(told.unwrap(), None, "{case}");
                }
            }
            assert!(
                seller_wallet.counterparty_blocked(&alice).await.unwrap(),
                "{case}"
            );
            let blocked = seller_wallet.blocked_counterparties().await.unwrap();
            assert!(blocked.contains(&alice), "{case}");
            let told = seller_wallet.counterparty_blocked_now(&alice).await;
            assert_eq!(told.unwrap(), Some(!applied), "{case}");
            let shown = seller_wallet.counterparty_blocked(&alice).await.unwrap();
            assert_eq!(shown, !applied, "{case}");
            if let Some(msg_id) = queued {
                seller_wallet.flush().await.unwrap();
                let told = seller_wallet.message_delivery(&msg_id).await.unwrap();
                let went = matches!(told, Some(MessageDelivery::Accepted { .. }));
                assert_eq!(went, applied, "{case}: {told:?}");
            }
        }
    }
}

/// The receive that sends the saved unblock reads the lists too, so the counterparty doesn't
/// show as blocked after it.
#[tokio::test]
async fn test_blocked_does_not_show_after_the_receive_that_sent_a_saved_unblock() {
    let w = World::new();
    let mut seller_wallet = unblocked_without_an_answer(&w).await;
    seller_wallet.receive(None).await.unwrap();
    let shown = seller_wallet.counterparty_blocked(&w.alice_id()).await;
    assert!(!shown.unwrap());
}

/// Bob's wallet holds `paykit_contacts` and a subscription alice accepted, and its sends to alice
/// are then `held`: its period details are refused, nothing recorded, queued or reaching her
/// (Paykit spec 8.1, "Blocked counterparties"). Once alice is unblocked, or the lists read,
/// the same details go, and her wallet stores them.
async fn details_held(held: Held) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let counts = std::sync::Arc::new(CountsQueued::default());
    let mut seller_wallet = contacts_seller_wallet(
        &w,
        std::sync::Arc::clone(&counts)
            as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
    )
    .await;
    let request = request_from(
        &mut seller_wallet,
        w.alice_id(),
        crate::periods::monthly(w.clock.now_ms(), None),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    seller_wallet.receive(None).await.unwrap();
    let sale = seller_wallet.payee_activity().await.unwrap()[0].record;
    match held {
        Held::Blocked => seller_wallet.block(&w.alice_id()).await.unwrap(),
        Held::Unknown => {
            // The receive's due read fails, and so does the read the send tries first.
            w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
            fail_bobs_list_read(&w);
            seller_wallet.receive(None).await.unwrap();
            fail_bobs_list_read(&w);
        }
    }
    let queued = counts.queued.load(std::sync::atomic::Ordering::SeqCst);
    let entries = w.alice.dispatch().entries_from(&w.bob_id());
    let details = || crate::periods::january_details(w.clock.now_ms() + 24 * HOUR_MS);

    let refused = seller_wallet
        .send_period_details(&sale, details())
        .await
        .unwrap_err();
    assert!(held.refused(&refused), "{held:?}: {refused:?}");
    seller_wallet.flush().await.unwrap();
    assert_eq!(
        counts.queued.load(std::sync::atomic::Ordering::SeqCst),
        queued,
        "{held:?}"
    );
    assert!(
        seller_wallet.payee_activity().await.unwrap()[0]
            .periods
            .is_empty(),
        "{held:?}"
    );
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), entries);

    if let Held::Blocked = held {
        seller_wallet.unblock(&w.alice_id()).await.unwrap();
    }
    let sent = seller_wallet
        .send_period_details(&sale, details())
        .await
        .unwrap();
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), entries + 1);
    wallet.receive(None).await.unwrap();
    let view = wallet.request(&request).await.unwrap();
    assert!(
        view.periods
            .iter()
            .any(|p| p.details.iter().any(|d| d.msg_id == sent.msg_id)),
        "{view:?}"
    );
}

#[tokio::test]
async fn test_blocked_period_details_to_a_blocked_payer_refused_with_nothing_sent() {
    details_held(Held::Blocked).await;
}

#[tokio::test]
async fn test_blocked_period_details_while_the_deny_list_is_unknown_refused_with_nothing_sent() {
    details_held(Held::Unknown).await;
}

#[tokio::test]
async fn test_blocked_period_details_from_an_app_without_contacts_sent_while_the_lists_dont_read() {
    // Bob's shop holds no `paykit_contacts`, so it reads no lists and holds nothing: its period
    // details go while a read of the lists would fail.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        crate::periods::monthly(w.clock.now_ms(), None),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    fail_bobs_list_read(&w);
    let entries = w.alice.dispatch().entries_from(&w.bob_id());
    let sent = shop
        .send_period_details(
            &sale,
            crate::periods::january_details(w.clock.now_ms() + 24 * HOUR_MS),
        )
        .await
        .unwrap();
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), entries + 1);
    wallet.receive(None).await.unwrap();
    let view = wallet.request(&request).await.unwrap();
    assert!(
        view.periods
            .iter()
            .any(|p| p.details.iter().any(|d| d.msg_id == sent.msg_id)),
        "{view:?}"
    );
}

#[tokio::test]
async fn test_blocked_request_from_an_app_without_contacts_sent_while_the_lists_dont_read() {
    // Bob's shop holds no `paykit_contacts`, so it reads no lists and holds nothing: a read of them
    // that would fail decides nothing, and its request goes.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    fail_bobs_list_read(&w);
    let entries = w.alice.dispatch().entries_from(&w.bob_id());
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), entries + 1);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
}

#[tokio::test]
async fn test_blocked_payees_cancellation_to_a_blocked_payer_delivered() {
    // A payee's cancellation stops a payment: Bob's wallet, holding `paykit_contacts`, cancels its
    // request to alice after blocking her, and the cancellation reaches her wallet.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut seller_wallet = contacts_seller_wallet(&w, store()).await;
    let request = request_from(
        &mut seller_wallet,
        w.alice_id(),
        draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    seller_wallet.block(&w.alice_id()).await.unwrap();
    let record = seller_wallet.payee_activity().await.unwrap()[0].record;
    seller_wallet
        .cancel_sent_request(&record, None)
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
}

#[tokio::test]
async fn test_blocked_receipt_to_a_blocked_payer_delivered() {
    // A receipt settles a payment already made: Bob's wallet, holding `paykit_contacts`, confirms
    // alice's payment after blocking her, and the receipt reaches her wallet's record.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut seller_wallet = contacts_seller_wallet(&w, store()).await;
    let request = request_from(
        &mut seller_wallet,
        w.alice_id(),
        draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    seller_wallet.receive(None).await.unwrap();
    seller_wallet.block(&w.alice_id()).await.unwrap();
    let record = seller_wallet.payee_activity().await.unwrap()[0].record;
    assert!(seller_wallet
        .confirm_payment(&record)
        .await
        .unwrap()
        .is_some());
    wallet.receive(None).await.unwrap();
    let key = wallet.request(&request).await.unwrap().record;
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(!value["receipt"].is_null(), "{value}");
}

#[tokio::test]
async fn test_blocked_subscription_cancellation_recorded_and_held_rejection_refused() {
    // Alice's wallet accepted bob's subscription, and bob is then blocked: a rejection after
    // the acceptance is refused as `Subscribed`, nothing recorded; the payer's cancellation is
    // a stop, recorded as when bob isn't blocked, and only its message waits (Paykit spec
    // 8.1, "Blocked counterparties"; 8.2, "Ending").
    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        crate::periods::monthly(w.clock.now_ms(), None),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    let version = |held: Option<pubky_dispatch_client::app::SharedRecord>| held.unwrap().version;
    let before = version(wallet.app().shared_record(&record).await.unwrap());
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    let refused = wallet.reject_request(&request, None).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Subscribed));
    assert_eq!(
        version(wallet.app().shared_record(&record).await.unwrap()),
        before
    );
    wallet.cancel_request(&request, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_ne!(
        version(wallet.app().shared_record(&record).await.unwrap()),
        before
    );
    assert!(!wallet
        .app()
        .protocol_scan("paykit", b"ha/")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
}

#[tokio::test]
async fn test_blocked_restore_reports_a_held_rejection_once_its_record_reads() {
    // The backup carries a rejection held while Bob was blocked. The restored wallet
    // keeps the answer while its request record is unreadable. Once the phone restores
    // the record, the wallet reports the rejection as possibly delivered (Paykit spec 7.2).
    let w = World::new();
    let (mut wallet, _, request) = received(&w, PaykitConfig::default()).await;
    let mut phone = w.wallet("phone").await;
    wallet.block(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ha/")
            .await
            .unwrap()
            .len(),
        1
    );
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    phone.receive(None).await.unwrap();
    let collection = paykit_lib::collections::Collection::PayerActivity;
    let target = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::request_record(&request.payee, &request.request_hash),
    );
    let held = phone.app_mut().read_record(&target).await.unwrap().unwrap();
    let good = held.content.value().unwrap().to_vec();
    let unreadable = serde_json::to_vec(&serde_json::json!({ "v": 99 })).unwrap();
    crate::periods::writes_value(&mut phone, &target, &unreadable).await;
    let mut wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    // The first read can owe a resend request while the unreadable answer remains held.
    // Only that request may have gone; the rejection is still neither queued nor sent.
    let sent = wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap();
    assert!(sent
        .iter()
        .all(|message| message.kind == "paykit.resend_request"));
    let after_asks = w.bob.dispatch().entries_from(&w.alice_id());
    assert_eq!(after_asks, entries + sent.len());
    assert!(wallet.app().delivery(&rejection).await.unwrap().is_none());
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ha/")
            .await
            .unwrap()
            .len(),
        1
    );
    crate::periods::writes_value(&mut phone, &target, &good).await;
    wallet.receive(None).await.unwrap();
    assert!(crate::common::possibly_delivered(&wallet, &rejection).await);
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), after_asks);
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ha/")
        .await
        .unwrap()
        .is_empty());
    wallet.receive(None).await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), after_asks);
}

/// The protocol's verdict on each message the client's outbox holds, by kind and `msg_id`.
async fn verdicts(app: &Paykit) -> Vec<(String, String, bool)> {
    app.queued_in_delivery()
        .await
        .unwrap()
        .into_iter()
        .map(|m| (m.kind, m.msg_id, m.may_send))
        .collect()
}

/// A monthly subscription starting now.
fn monthly(now: u64) -> paykit_sdk::RequestDraft {
    use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
    draft("1", now).with_recurrence(
        Recurrence::new(AnchoredRule::new(now, 1, Unit::Month).unwrap(), now, None).unwrap(),
    )
}

#[tokio::test]
async fn test_blocked_answers_queued_before_a_block_wait_and_a_payments_report_goes() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, mut shop, one_time) = received(&w, PaykitConfig::default()).await;
    let rejected = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    // Bob's inbox takes nothing yet: every answer is queued while he isn't blocked.
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    wallet
        .pay_request(&one_time, PayOptions::default())
        .await
        .outcome
        .unwrap();
    wallet.reject_request(&rejected, None).await.unwrap();
    let subscription = wallet.accept_subscription(&recurring).await.unwrap().msg_id;
    // No list of bob's is held: paying him without a request asks him for one.
    let waiting = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome;
    assert!(
        matches!(
            waiting.as_ref().err().and_then(|e| e.refusal()),
            Some(Refusal::WaitingForList { .. })
        ),
        "{waiting:?}"
    );
    let queued = verdicts(&wallet).await;
    let kinds: Vec<_> = queued.iter().map(|(kind, ..)| kind.as_str()).collect();
    for kind in [
        Kind::PaymentRequestAcceptance,
        Kind::PaymentProof,
        Kind::PaymentRequestRejection,
        Kind::PrivatePaymentListRequest,
    ] {
        assert!(kinds.contains(&kind.as_str()), "{kind:?} in {queued:?}");
    }
    assert!(queued.iter().all(|(.., go)| *go), "{queued:?}");

    wallet.block(&w.bob_id()).await.unwrap();
    for (kind, msg_id, go) in verdicts(&wallet).await {
        // Only the acceptance and the proof of the payment already handed off still go.
        let reports_payment = kind == Kind::PaymentProof.as_str()
            || (kind == Kind::PaymentRequestAcceptance.as_str() && msg_id != subscription);
        assert_eq!(go, reports_payment, "{kind} {msg_id}");
    }
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    let status = |sales: &[paykit_sdk::PayeeActivity], request: &RequestRef| {
        sales
            .iter()
            .find(|sale| sale.request_hash == Some(request.request_hash))
            .map(|sale| sale.status.clone())
    };
    let sales = shop.payee_activity().await.unwrap();
    assert!(matches!(
        status(&sales, &one_time),
        Some(paykit_sdk::PayeeStatus::ProofReceived | paykit_sdk::PayeeStatus::Receipted)
    ));
    assert_eq!(
        status(&sales, &rejected),
        Some(paykit_sdk::PayeeStatus::Requested)
    );
    assert_eq!(
        status(&sales, &recurring),
        Some(paykit_sdk::PayeeStatus::Requested)
    );
}

#[tokio::test]
async fn test_blocked_confirmed_subscription_goes_only_on_a_known_deny_list() {
    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let refused = wallet.accept_subscription(&recurring).await.unwrap_err();
    let shown = shown(refused);
    let accepted = wallet
        .accept_subscription_with(
            &recurring,
            paykit_sdk::AcceptOptions::default().with_blocked_confirmed(shown),
        )
        .await
        .unwrap()
        .msg_id;
    let verdict = |queued: Vec<(String, String, bool)>| {
        queued
            .into_iter()
            .find(|(_, id, _)| *id == accepted)
            .map(|(.., go)| go)
    };
    assert_eq!(verdict(verdicts(&wallet).await), Some(true));
    // Past the refresh interval the deny decision isn't known: the acceptance waits.
    w.clock.advance_ms(11 * 60_000);
    assert_eq!(verdict(verdicts(&wallet).await), Some(false));
}

#[tokio::test]
async fn test_blocked_payee_request_waits_and_its_cancellation_goes() {
    let w = World::new();
    let wallet = w.wallet("wallet").await;
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let second = shop
        .send_request(w.alice_id(), draft("2", w.clock.now_ms()))
        .await
        .unwrap()
        .msg_id;
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|sale| sale.request_hash == Some(first.request_hash))
        .unwrap()
        .record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    assert!(verdicts(&shop).await.iter().all(|(.., go)| *go));
    shop.block(&w.alice_id()).await.unwrap();
    for (kind, msg_id, go) in verdicts(&shop).await {
        let cancellation = kind == paykit_lib::Kind::PaymentRequestCancellation.as_str();
        assert_eq!(go, cancellation, "{kind} {msg_id}");
        if msg_id == second {
            assert!(!go);
        }
    }
    drop(wallet);
}

/// The protocol's verdict on the queued copy of `msg_id`, if the outbox holds one.
async fn verdict(app: &Paykit, msg_id: &str) -> Option<bool> {
    verdicts(app)
        .await
        .into_iter()
        .find(|(_, id, _)| id == msg_id)
        .map(|(.., go)| go)
}

/// The `msg_id`s of the messages of `kinds` that `app` sent `to` and that were accepted.
async fn sent_of(app: &Paykit, to: &[u8; 32], kinds: &[paykit_lib::Kind]) -> Vec<String> {
    app.app()
        .sent_to(to, 0, u64::MAX)
        .await
        .unwrap()
        .into_iter()
        .filter(|sent| kinds.iter().any(|kind| sent.kind == kind.as_str()))
        .map(|sent| sent.msg_id)
        .collect()
}

/// Bob's shop holding `paykit_request` and `paykit_manage_contacts`, which alice has invited.
async fn contacts_shop(w: &World) -> Paykit {
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    shop
}

#[tokio::test]
async fn test_blocked_resent_acceptance_and_proof_wait_once_the_payee_is_blocked() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let reports = sent_of(
        &wallet,
        &w.bob_id(),
        &[Kind::PaymentRequestAcceptance, Kind::PaymentProof],
    )
    .await;
    assert_eq!(reports.len(), 2, "{reports:?}");
    // Re-sent as an answer to a `resend_request` is, while bob's inbox takes nothing.
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    for msg_id in &reports {
        wallet.app_mut().resend(msg_id).await.unwrap();
        assert_eq!(verdict(&wallet, msg_id).await, Some(true), "{msg_id}");
    }
    // A re-send requires a deny copy that permits the payee, whatever reported the payment
    // (Paykit spec 8.1, 9).
    wallet.block(&w.bob_id()).await.unwrap();
    for msg_id in &reports {
        assert_eq!(verdict(&wallet, msg_id).await, Some(false), "{msg_id}");
    }
}

#[tokio::test]
async fn test_blocked_resent_receipt_and_payee_cancellation_wait_once_the_payer_is_blocked() {
    use paykit_lib::Kind;

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let paid = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let cancelled = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let record = |request: &RequestRef| {
        sales
            .iter()
            .find(|sale| sale.request_hash == Some(request.request_hash))
            .unwrap()
            .record
    };
    let receipt = shop.confirm_payment(&record(&paid)).await.unwrap().unwrap();
    let cancellation = shop
        .cancel_sent_request(&record(&cancelled), None)
        .await
        .unwrap();
    let sent = sent_of(
        &shop,
        &w.alice_id(),
        &[Kind::PaymentReceipt, Kind::PaymentRequestCancellation],
    )
    .await;
    for msg_id in [&receipt, &cancellation] {
        assert!(sent.contains(msg_id), "{msg_id} in {sent:?}");
    }
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    for msg_id in [&receipt, &cancellation] {
        shop.app_mut().resend(msg_id).await.unwrap();
        assert_eq!(verdict(&shop, msg_id).await, Some(true), "{msg_id}");
    }
    // Neither the receipt nor the payee's cancellation is re-sent to a blocked payer (Paykit
    // spec 8.1, 9).
    shop.block(&w.alice_id()).await.unwrap();
    for msg_id in [&receipt, &cancellation] {
        assert_eq!(verdict(&shop, msg_id).await, Some(false), "{msg_id}");
    }
}

#[tokio::test]
async fn test_blocked_payer_cancellation_queued_before_a_block_waits() {
    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&recurring).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let cancellation = wallet.cancel_request(&recurring, None).await.unwrap();
    assert_eq!(verdict(&wallet, &cancellation).await, Some(true));
    // A payer's cancellation is a payer's answer: it goes only while the deny decision
    // permits the payee (Paykit spec 8.1, "Messages already queued").
    wallet.block(&w.bob_id()).await.unwrap();
    assert_eq!(verdict(&wallet, &cancellation).await, Some(false));
}

#[tokio::test]
async fn test_blocked_period_details_queued_before_a_block_wait() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        crate::periods::monthly(w.clock.now_ms(), None),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let details = shop
        .send_period_details(
            &sale,
            crate::periods::january_details(w.clock.now_ms() + 24 * HOUR_MS),
        )
        .await
        .unwrap()
        .msg_id;
    assert_eq!(verdict(&shop, &details).await, Some(true));
    shop.block(&w.alice_id()).await.unwrap();
    assert_eq!(verdict(&shop, &details).await, Some(false));
}

/// Overwrite the exemption kept for `msg_id` with one confirmed for `payee` and
/// `request_hash`.
async fn put_confirmed_exemption(
    app: &mut Paykit,
    msg_id: &str,
    payee: &[u8; 32],
    request_hash: &[u8; 32],
) {
    use pubky_dispatch_core::enc::b64;

    let value = serde_json::json!({
        "v": 11,
        "d": {
            "msg_id": msg_id,
            "reason": {
                "confirmed_while_blocked": {
                    "payee": b64(payee),
                    "request_hash": b64(request_hash),
                }
            },
        }
    });
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("ex/{msg_id}").into_bytes(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_blocked_confirmed_exemption_releases_only_its_payee_and_request() {
    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let refused = wallet.accept_subscription(&recurring).await.unwrap_err();
    let accepted = wallet
        .accept_subscription_with(
            &recurring,
            paykit_sdk::AcceptOptions::default().with_blocked_confirmed(shown(refused)),
        )
        .await
        .unwrap()
        .msg_id;
    assert_eq!(verdict(&wallet, &accepted).await, Some(true));
    // Kept for the message's own `msg_id`, but naming another payee or another request, the
    // exemption releases nothing: the acceptance waits for the deny decision (Paykit spec
    // 8.1).
    let bob = w.bob_id();
    let hash = recurring.request_hash;
    for (payee, request_hash) in [(w.carol_id(), hash), (bob, [7; 32])] {
        put_confirmed_exemption(&mut wallet, &accepted, &payee, &request_hash).await;
        assert_eq!(verdict(&wallet, &accepted).await, Some(false));
    }
    put_confirmed_exemption(&mut wallet, &accepted, &bob, &hash).await;
    assert_eq!(verdict(&wallet, &accepted).await, Some(true));
}

#[tokio::test]
async fn test_blocked_confirmed_exemption_releases_no_reconstructed_copy() {
    use pubky_dispatch_client::app::{DeliveryOrigin, OutgoingMessage};

    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let acceptance = || {
        let mut message = OutgoingMessage::new(
            w.bob_id(),
            paykit_lib::Kind::PaymentRequestAcceptance.as_str(),
            serde_json::Map::new(),
        );
        message.refs = vec![recurring.request_hash];
        wallet.app().sign_message(message).unwrap()
    };
    let original = acceptance();
    let reconstructed = acceptance();
    for signed in [&original, &reconstructed] {
        put_confirmed_exemption(
            &mut wallet,
            signed.msg_id(),
            &w.bob_id(),
            &recurring.request_hash,
        )
        .await;
    }
    wallet
        .app_mut()
        .queue_signed(original.clone())
        .await
        .unwrap();
    wallet
        .app_mut()
        .queue_stored(
            reconstructed.plaintext(),
            pubky_dispatch_client::app::ReplyGrantOnRelease::IfOwed,
        )
        .await
        .unwrap();
    let queued = wallet.queued_in_delivery().await.unwrap();
    let origin = |msg_id: &str| {
        queued
            .iter()
            .find(|m| m.msg_id == msg_id)
            .map(|m| (m.origin, m.may_send))
    };
    // Only the original delivery the user confirmed goes; a copy reconstructed from signed
    // plaintext waits for the deny decision (Paykit spec 8.1).
    assert_eq!(
        origin(original.msg_id()),
        Some((DeliveryOrigin::Original, true))
    );
    assert_eq!(
        origin(reconstructed.msg_id()),
        Some((DeliveryOrigin::Reconstructed, false))
    );
}

#[tokio::test]
async fn test_blocked_rejection_after_another_app_blocks_is_held_in_its_record() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, mut shop, request) = received(&w, PaykitConfig::default()).await;
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    phone.block(&w.bob_id()).await.unwrap();
    // The wallet's copy of the deny list, read before the block, is past its refresh
    // interval: it is read again before the rejection is judged, so the rejection is
    // recorded and held, not queued (Paykit spec 8.1, "Blocked counterparties").
    w.clock.advance_ms(11 * 60_000);
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Rejected
    );
    let queued = verdicts(&wallet).await;
    assert!(
        !queued
            .iter()
            .any(|(kind, ..)| kind == Kind::PaymentRequestRejection.as_str()),
        "{queued:?}"
    );
    assert_eq!(verdict(&wallet, &rejection).await, None);
    // Once bob is unblocked and the lists read again, the held rejection goes.
    phone.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * 60_000);
    wallet.receive(None).await.unwrap();
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(
        sales
            .iter()
            .find(|sale| sale.request_hash == Some(request.request_hash))
            .map(|sale| sale.status.clone()),
        Some(paykit_sdk::PayeeStatus::Rejected)
    );
}

#[tokio::test]
async fn test_blocked_rejection_judged_on_a_copy_read_again_once_recording_aged_it() {
    use std::sync::Arc;

    let w = World::new();
    let reads = Arc::new(crate::common::ReadHook::new(Arc::clone(&w.router)));
    let mut wallet = w
        .join_through(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
            Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    // The copy is fresh when the rejection is judged, and past its refresh interval by the
    // time it is recorded: its delivery is judged on a copy read again, which permits bob
    // (Paykit spec 8.1, "Messages already queued").
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS - 60_000);
    let clock = Arc::clone(&w.clock);
    reads.after_read("/claims/", move || clock.advance_ms(2 * 60_000));
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert!(reads.fired());
    assert_eq!(verdict(&wallet, &rejection).await, None);
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::Rejected
    );
}

/// The status of `request` in `shop`'s activity.
async fn sale_status(shop: &Paykit, request: &RequestRef) -> Option<paykit_sdk::PayeeStatus> {
    shop.payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|sale| sale.request_hash == Some(request.request_hash))
        .map(|sale| sale.status)
}

/// The host's notices that `msg_id`, answering `request`, to bob was given up.
async fn given_up_notices(w: &World, wallet: &Paykit, msg_id: &str, request: &RequestRef) -> usize {
    wallet
        .notices()
        .await
        .unwrap()
        .iter()
        .filter(|notice| {
            notice.kind == paykit_sdk::NoticeKind::MessageGivenUp
                && notice.msg_id.as_deref() == Some(msg_id)
                && notice.counterparty == Some(w.bob_id())
                && notice.request_hash == Some(request.request_hash)
        })
        .count()
}

#[tokio::test]
async fn test_blocked_rejection_held_in_the_outbox_given_up_past_its_replay_window() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received(&w, PaykitConfig::default()).await;
    // Bob's inbox takes nothing yet: the rejection is queued, never tried.
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, Some(true));
    wallet.block(&w.bob_id()).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, Some(false));
    // 30 days past its `created_at`, less the clock tolerance, it is never sent; while the
    // copy of the deny list holds bob, nothing is decided on it and the host isn't told
    // (Paykit spec 8.1, "Blocked counterparties").
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, Some(false));
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 0);
    // At the first receive at which the copy is known and doesn't hold bob, its outbox copy
    // ends and the host is told, once; nothing of it goes.
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, None);
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
    wallet.flush().await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale_status(&shop, &request).await,
        Some(paykit_sdk::PayeeStatus::Requested)
    );
}

#[tokio::test]
async fn test_blocked_stop_its_record_lost_given_up_past_its_replay_window() {
    use paykit_lib::collections::Collection;
    use paykit_lib::derive::natural_key;
    use pubky_dispatch_client::app::{Collection as DispatchCollection, OpBatch, RecordTarget};

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural_key::request_record(&request.payee, &request.request_hash),
    );
    let key = wallet.app().record_key(&target).unwrap();
    let open = wallet.app().shared_record(&key).await.unwrap().unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    // A later write of its request record holds neither the rejection nor any stop.
    let rewrite = wallet
        .app_mut()
        .record_op(&target, open.content.value(), Vec::new())
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(rewrite))
        .await
        .unwrap();
    // Past its window the outbox copy never goes: it ends and the host is told once
    // (Paykit spec 8.1, "Blocked counterparties").
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, None);
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
    wallet.receive(None).await.unwrap();
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
}

#[tokio::test]
async fn test_blocked_request_held_in_the_outbox_goes_once_unblocked() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let request = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap()
        .msg_id;
    shop.block(&w.alice_id()).await.unwrap();
    shop.app_mut().release_queued(&w.alice_id()).await.unwrap();
    // Nothing gives a held request up: it waits while sends to alice are held, and goes once
    // they aren't (Paykit spec 8.1, "Messages already queued").
    let before = w.alice.dispatch().entries_from(&w.bob_id());
    shop.flush().await.unwrap();
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
    assert_eq!(verdict(&shop, &request).await, Some(false));
    shop.unblock(&w.alice_id()).await.unwrap();
    shop.flush().await.unwrap();
    assert_eq!(verdict(&shop, &request).await, None);
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before + 1);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_blocked_resend_waits_once_the_certificate_reads_no_lists() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let reports = sent_of(
        &wallet,
        &w.bob_id(),
        &[Kind::PaymentRequestAcceptance, Kind::PaymentProof],
    )
    .await;
    assert_eq!(reports.len(), 2, "{reports:?}");
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    for msg_id in &reports {
        wallet.app_mut().resend(msg_id).await.unwrap();
        assert_eq!(verdict(&wallet, msg_id).await, Some(true), "{msg_id}");
    }
    // Renewed without `paykit_contacts`: re-sending an answer requires it and a known deny
    // copy that permits the counterparty (Paykit spec 3.1, 9).
    let app_id = wallet.app_id();
    let old = wallet.app().cert().clone();
    let scopes = AppScopes::new().allowance().build().unwrap();
    let renewed = crate::certificate::renew(&w, app_id, &scopes, 1_000);
    crate::certificate::list(&w, app_id, &old, &renewed);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), renewed.hash());
    for msg_id in &reports {
        assert_eq!(verdict(&wallet, msg_id).await, Some(false), "{msg_id}");
    }
}

#[tokio::test]
async fn test_blocked_held_answer_stays_held_on_a_copy_aged_during_the_receive() {
    use std::sync::Arc;

    let w = World::new();
    let reads = Arc::new(crate::common::ReadHook::new(Arc::clone(&w.router)));
    let mut wallet = w
        .join_through(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
            Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    phone.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, None);
    phone.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    // The receive reads the lists, which show bob unblocked, and its copy is 10 minutes old
    // by the time the held answer is judged: it stays held in its record, not queued to wait
    // in the outbox (Paykit spec 8.1, "Messages already queued").
    let clock = Arc::clone(&w.clock);
    reads.after_read("/allow", move || {
        clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS)
    });
    wallet.receive(None).await.unwrap();
    assert!(reads.fired());
    assert_eq!(verdict(&wallet, &rejection).await, None);
    // Read again, the copy permits bob: the answer goes from its record.
    wallet.receive(None).await.unwrap();
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale_status(&shop, &request).await,
        Some(paykit_sdk::PayeeStatus::Rejected)
    );
}

#[tokio::test]
async fn test_blocked_queued_list_waits_on_a_stale_deny_copy() {
    use crate::publishing::offered;

    let w = World::new();
    let wallet = w.wallet("wallet").await;
    let recipient = wallet.identity();
    let mut shop = contacts_seller_wallet(&w, store()).await;
    shop.app_mut().invite(&recipient).await.unwrap();
    shop.app_mut().hold_queued(&recipient).await.unwrap();
    shop.publish_list_to(recipient, offered("lno1chosen"))
        .await
        .unwrap();
    let queued = verdicts(&shop).await;
    let list = queued
        .iter()
        .find(|(kind, ..)| kind == paykit_lib::Kind::PrivatePaymentList.as_str())
        .map(|(_, msg_id, _)| msg_id.clone())
        .unwrap_or_else(|| panic!("{queued:?}"));
    assert_eq!(verdict(&shop, &list).await, Some(true));
    // A copy of the deny list past its refresh interval doesn't authorize a nonempty list
    // (Paykit spec 8.1, "Messages already queued").
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    assert_eq!(verdict(&shop, &list).await, Some(false));
    drop(wallet);
}

#[tokio::test]
async fn test_blocked_stops_past_their_replay_window_never_go() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received(&w, PaykitConfig::default()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&recurring).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    let cancellation = wallet.cancel_request(&recurring, None).await.unwrap();
    // Read again on a fresh copy that permits bob, a rejection and a payer's cancellation
    // past 30 days from their `created_at`, less the clock tolerance, are never sent
    // (Paykit spec 8.1, "Blocked counterparties").
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.flush().await.unwrap();
    for msg_id in [&rejection, &cancellation] {
        assert_eq!(verdict(&wallet, msg_id).await, Some(false), "{msg_id}");
    }
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    wallet.app_mut().flush_outbox().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
}

#[tokio::test]
async fn test_blocked_withdrawal_goes_first_and_on_retry_but_its_resend_waits() {
    use paykit_lib::Kind;

    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    shop.publish_list_to(w.alice_id(), crate::publishing::offered("lno1first"))
        .await
        .unwrap();
    // The withdrawal is queued while alice's inbox takes nothing, then alice is blocked.
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    shop.withdraw_list_from(w.alice_id()).await.unwrap();
    let withdrawal = verdicts(&shop)
        .await
        .into_iter()
        .find(|(kind, ..)| kind == Kind::PrivatePaymentList.as_str())
        .map(|(_, id, _)| id)
        .unwrap();
    shop.block(&w.alice_id()).await.unwrap();
    // Its first delivery goes while she is blocked, and so does a retry after a failed try
    // (Paykit spec 8.1, "Messages already queued").
    assert_eq!(verdict(&shop, &withdrawal).await, Some(true));
    shop.app_mut().release_queued(&w.alice_id()).await.unwrap();
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "/inbox".into(),
        after: 0,
    });
    let _ = shop.flush().await;
    assert_eq!(verdict(&shop, &withdrawal).await, Some(true));
    shop.flush().await.unwrap();
    assert!(sent_of(&shop, &w.alice_id(), &[Kind::PrivatePaymentList])
        .await
        .contains(&withdrawal));
    // Sent again as an answer to a `resend_request`, it waits while she is blocked: Section 9
    // decides re-sends, which need a deny copy that permits her (Paykit spec 8.1, 9).
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    shop.app_mut().resend(&withdrawal).await.unwrap();
    assert_eq!(verdict(&shop, &withdrawal).await, Some(false));
    shop.unblock(&w.alice_id()).await.unwrap();
    assert_eq!(verdict(&shop, &withdrawal).await, Some(true));
}

#[tokio::test]
async fn test_blocked_stop_released_from_its_record_given_up_past_its_replay_window() {
    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    phone.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, None);
    // Released from its record once bob is unblocked, into an outbox his inbox takes
    // nothing from: the copy queued from the record ends past its window too, with the
    // host told once. The client can't tell that no copy queued from signed plaintext went,
    // so it is told as possibly delivered (Paykit spec 8.1, "Blocked counterparties").
    phone.unblock(&w.bob_id()).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, Some(true));
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    let told = |notices: Vec<paykit_sdk::Notice>| {
        notices
            .into_iter()
            .filter(|notice| {
                notice.kind == paykit_sdk::NoticeKind::PossiblyDelivered
                    && notice.msg_id.as_deref() == Some(rejection.as_str())
                    && notice.counterparty == Some(w.bob_id())
            })
            .count()
    };
    wallet.receive(None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, None);
    assert_eq!(told(wallet.notices().await.unwrap()), 1);
    wallet.receive(None).await.unwrap();
    assert_eq!(told(wallet.notices().await.unwrap()), 1);
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 0);
}

#[tokio::test]
async fn test_blocked_stop_withdrawn_by_the_host_raises_no_notice() {
    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    let kept = || async {
        wallet
            .app()
            .protocol_scan("paykit", b"qs/")
            .await
            .unwrap()
            .len()
    };
    assert_eq!(kept().await, 1);
    // The host ends the copy itself: the client's report stays the host's, and the kept
    // facts go once no copy is queued.
    let withdrawn = wallet.app_mut().withdraw_queued(&w.bob_id()).await.unwrap();
    assert_eq!(withdrawn, vec![rejection.clone()]);
    wallet.receive(None).await.unwrap();
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 0);
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"qs/")
            .await
            .unwrap()
            .len(),
        0
    );
}

/// Alice's wallet with bob's request received and its rejection queued, never tried, then
/// its request record written again with `value` by `write`. Returns the world, the wallet,
/// the request, the request record's target and the rejection.
async fn rejection_queued_then(
    write: impl AsyncFnOnce(&World, &mut Paykit, &RequestRef, Option<Vec<u8>>) -> Option<Vec<u8>>,
) -> (
    World,
    Paykit,
    RequestRef,
    pubky_dispatch_client::app::RecordTarget,
    String,
) {
    use paykit_lib::collections::Collection;
    use paykit_lib::derive::natural_key;
    use pubky_dispatch_client::app::{Collection as DispatchCollection, OpBatch, RecordTarget};

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural_key::request_record(&request.payee, &request.request_hash),
    );
    let key = wallet.app().record_key(&target).unwrap();
    let open = wallet.app().shared_record(&key).await.unwrap().unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    let value = write(
        &w,
        &mut wallet,
        &request,
        open.content.value().map(<[u8]>::to_vec),
    )
    .await;
    let rewrite = wallet
        .app_mut()
        .record_op(&target, value.as_deref(), Vec::new())
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(rewrite))
        .await
        .unwrap();
    (w, wallet, request, target, rejection)
}

/// The notices of `app` naming `msg_id`, of any kind.
async fn notices_of(app: &Paykit, msg_id: &str) -> usize {
    app.notices()
        .await
        .unwrap()
        .iter()
        .filter(|notice| notice.msg_id.as_deref() == Some(msg_id))
        .count()
}

#[tokio::test]
async fn test_blocked_stop_covered_by_another_stop_ends_unannounced_past_its_replay_window() {
    let (w, mut wallet, request, _, rejection) =
        rejection_queued_then(async |_, _, _, open| open).await;
    // Another own app rejects the request over the record the rejection was lost from: its
    // stop covers the request, and the copy ends past its window with nothing to tell
    // (Paykit spec 8.1, "Undelivered messages").
    let mut phone = w.wallet("phone").await;
    phone.receive(None).await.unwrap();
    let other = phone.reject_request(&request, None).await.unwrap();
    assert_ne!(other, rejection);
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, None);
    wallet.receive(None).await.unwrap();
    assert_eq!(notices_of(&wallet, &rejection).await, 0);
}

#[tokio::test]
async fn test_blocked_stop_its_record_unread_waits_past_its_replay_window() {
    let (w, mut wallet, _, _, rejection) =
        rejection_queued_then(async |_, _, _, _| Some(b"{}".to_vec())).await;
    // A record that doesn't read may still hold the stop: nothing is decided on it, and its
    // copy stays, never sent (Paykit spec 8.1).
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, Some(false));
    assert_eq!(notices_of(&wallet, &rejection).await, 0);
}

#[tokio::test]
async fn test_blocked_stop_undecided_drops_an_earlier_decision() {
    let (w, mut wallet, request, _, rejection) =
        rejection_queued_then(async |_, _, _, _| Some(b"{}".to_vec())).await;
    // A decision to tell, left by an end that didn't happen.
    let (key, value) = wallet
        .app()
        .protocol_scan("paykit", b"qs/")
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let mut kept: serde_json::Value = serde_json::from_slice(&value).unwrap();
    kept["d"]["given_up"] = serde_json::json!("told");
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key,
                value: serde_json::to_vec(&kept).unwrap(),
            }],
        )
        .await
        .unwrap();
    // The record doesn't read: nothing is decided, the earlier decision included, so the
    // host's own withdrawal of the copy stays the host's (Paykit spec 8.1).
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, Some(false));
    wallet.app_mut().withdraw_queued(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 0);
}

/// Renew alice's wallet certificate to `scopes`, `after_ms` from now, and take it with a
/// receive.
async fn renew_wallet(w: &World, wallet: &mut Paykit, scopes: AppScopes, after_ms: u64) {
    let app_id = wallet.app_id();
    let old = wallet.app().cert().clone();
    let renewed = crate::certificate::renew(w, app_id, &scopes.build().unwrap(), after_ms);
    crate::certificate::list(w, app_id, &old, &renewed);
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), renewed.hash());
}

#[tokio::test]
async fn test_blocked_stop_under_a_certificate_without_contacts_waits_for_the_ordinary_rule() {
    for past in [false, true] {
        let w = World::new();
        let full = || AppScopes::new().pay().manage_contacts().allowance();
        let mut wallet = w
            .join_with(
                &w.alice,
                "wallet",
                full().build().unwrap(),
                PaykitConfig::default(),
                store(),
            )
            .await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
        let rejection = wallet.reject_request(&request, None).await.unwrap();
        wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
        // Renewed without `paykit_contacts`, the app can't decide bob isn't blocked: the stop
        // is neither sent, nor given up, nor announced (Paykit spec 3.1, 8.1).
        let before = w.bob.dispatch().entries_from(&w.alice_id());
        renew_wallet(&w, &mut wallet, AppScopes::new().allowance(), 1_000).await;
        if past {
            w.clock.advance_ms(31 * 24 * HOUR_MS);
        }
        wallet.receive(None).await.unwrap();
        wallet.flush().await.unwrap();
        wallet.app_mut().flush_outbox().await.unwrap();
        assert_eq!(
            w.bob.dispatch().entries_from(&w.alice_id()),
            before,
            "{past}"
        );
        assert_eq!(verdict(&wallet, &rejection).await, Some(false), "{past}");
        assert_eq!(notices_of(&wallet, &rejection).await, 0, "{past}");
        // The scope back, the ordinary rule runs: sent in its window, else given up and told
        // once.
        renew_wallet(&w, &mut wallet, full(), 2_000).await;
        // The wider certificate lists the shared records again over a few receives.
        for _ in 0..4 {
            wallet.receive(None).await.unwrap();
        }
        wallet.flush().await.unwrap();
        wallet.receive(None).await.unwrap();
        shop.receive(None).await.unwrap();
        if past {
            assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
            assert_eq!(verdict(&wallet, &rejection).await, None);
            assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
        } else {
            assert_eq!(
                sale_status(&shop, &request).await,
                Some(paykit_sdk::PayeeStatus::Rejected)
            );
            assert_eq!(notices_of(&wallet, &rejection).await, 0);
        }
    }
}

#[tokio::test]
async fn test_blocked_payment_reports_wait_under_a_certificate_without_their_scope() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let queued = verdicts(&wallet).await;
    let reports: Vec<_> = queued
        .iter()
        .filter(|(kind, ..)| {
            kind == Kind::PaymentProof.as_str() || kind == Kind::PaymentRequestAcceptance.as_str()
        })
        .map(|(_, msg_id, _)| msg_id.clone())
        .collect();
    assert_eq!(reports.len(), 2, "{queued:?}");
    // Exempt from the send hold only: a certificate that no longer sends them holds them
    // (Paykit spec 3.1, 8.1, "Messages already queued").
    renew_wallet(&w, &mut wallet, AppScopes::new().allowance(), 1_000).await;
    for msg_id in &reports {
        assert_eq!(verdict(&wallet, msg_id).await, Some(false), "{msg_id}");
    }
}

#[tokio::test]
async fn test_blocked_payers_held_messages_never_go_past_their_replay_window() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let acceptance = wallet.accept_subscription(&recurring).await.unwrap().msg_id;
    // No list of bob's is held: paying him without a request asks him for one.
    let _ = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await;
    let ask = verdicts(&wallet)
        .await
        .into_iter()
        .find(|(kind, ..)| kind == Kind::PrivatePaymentListRequest.as_str())
        .map(|(_, msg_id, _)| msg_id)
        .unwrap();
    // On a fresh copy that permits bob, past 30 days from its `created_at`, less the clock
    // tolerance, neither goes (Paykit spec 8.1, "Messages already queued").
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.flush().await.unwrap();
    for msg_id in [&acceptance, &ask] {
        assert_eq!(verdict(&wallet, msg_id).await, Some(false), "{msg_id}");
    }
}

#[tokio::test]
async fn test_blocked_payees_held_messages_never_go_past_their_replay_window() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let subscription = request_from(
        &mut shop,
        w.alice_id(),
        crate::periods::monthly(w.clock.now_ms(), None),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&subscription).await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let request = shop
        .send_request(w.alice_id(), draft("2", w.clock.now_ms()))
        .await
        .unwrap()
        .msg_id;
    let details = shop
        .send_period_details(
            &sale,
            crate::periods::january_details(w.clock.now_ms() + 24 * HOUR_MS),
        )
        .await
        .unwrap()
        .msg_id;
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    shop.flush().await.unwrap();
    for msg_id in [&request, &details] {
        assert_eq!(verdict(&shop, msg_id).await, Some(false), "{msg_id}");
    }
}

/// The unacknowledged duties of `app` that name `msg_id`.
async fn duties_of(app: &mut Paykit, msg_id: &str) -> usize {
    use pubky_dispatch_client::app::AppEvent;

    app.app_mut()
        .pending_duty_events()
        .await
        .unwrap()
        .iter()
        .filter(|duty| {
            matches!(&duty.event,
                AppEvent::MessageUndelivered { msg_id: id, .. }
                | AppEvent::DeliveryUnknown { msg_id: id, .. } if id == msg_id)
        })
        .count()
}

/// The `qs/` entries `app` keeps.
async fn kept_stops(app: &Paykit) -> usize {
    app.app()
        .protocol_scan("paykit", b"qs/")
        .await
        .unwrap()
        .len()
}

/// Restore `wallet` from a backup taken now.
async fn restored(w: &World, mut wallet: Paykit) -> Paykit {
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_blocked_tried_stop_report_taken_again_after_a_restore() {
    let w = World::new();
    let (mut wallet, mut shop, first) = received(&w, PaykitConfig::default()).await;
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let withdrawn = wallet.reject_request(&first, None).await.unwrap();
    let tried = wallet.reject_request(&second, None).await.unwrap();
    // The host ends one copy itself: the client's report of it stays the host's, and holds
    // back none of the reports after it, which the SDK acknowledges as it takes them.
    assert!(wallet
        .app_mut()
        .withdraw_message("paykit", &withdrawn)
        .await
        .unwrap());
    // The other's one try reaches bob's Dispatch, its answer lost.
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/inbox".into(),
    });
    wallet.flush_outbox_in_delivery().await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert!(crate::common::possibly_delivered(&wallet, &tried).await);
    // Its report is taken, its acknowledgement still owed, and its stop kept with its
    // decision: the backup carries the report.
    assert_eq!(duties_of(&mut wallet, &tried).await, 1);
    assert_eq!(kept_stops(&wallet).await, 1);
    // A restore tells the report of a delivery of unknown outcome again: it is taken as it
    // was decided, told once in all, and acknowledged (Paykit spec 9).
    let mut wallet = restored(&w, wallet).await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(duties_of(&mut wallet, &tried).await, 0);
    assert_eq!(notices_of(&wallet, &tried).await, 1);
    // Told, its stop stays while its record holds the rejection (Paykit spec 8.1, 9).
    wallet.receive(None).await.unwrap();
    assert_eq!(kept_stops(&wallet).await, 1);
}

#[tokio::test]
async fn test_blocked_possibly_delivered_stop_kept_across_a_restart_and_a_restore() {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/inbox".into(),
    });
    wallet.flush_outbox_in_delivery().await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert!(crate::common::possibly_delivered(&wallet, &rejection).await);
    let app_id = wallet.app_id();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, storage, app_id, std::sync::Arc::clone(&w.clock))
        .await;
    wallet.receive(None).await.unwrap();
    assert_eq!(notices_of(&wallet, &rejection).await, 1);
    let mut wallet = restored(&w, wallet).await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(notices_of(&wallet, &rejection).await, 1);
    assert_eq!(duties_of(&mut wallet, &rejection).await, 0);
}

#[tokio::test]
async fn test_blocked_handoff_exemption_kept_across_a_backup_and_restore() {
    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let kept = wallet.app().protocol_scan("paykit", b"ex/").await.unwrap();
    assert_eq!(kept.len(), 1);
    let wallet = restored(&w, wallet).await;
    assert_eq!(
        wallet.app().protocol_scan("paykit", b"ex/").await.unwrap(),
        kept
    );
}

#[tokio::test]
async fn test_blocked_message_of_a_kind_that_does_not_parse_waits() {
    use pubky_dispatch_client::app::OutgoingMessage;

    let w = World::new();
    let (mut wallet, _shop, _) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    // A message whose role can't be established is no exception: it waits (Paykit spec
    // 8.1, "Messages already queued").
    let msg_id = wallet
        .app_mut()
        .queue(OutgoingMessage::new(
            w.bob_id(),
            "paykit.no_such_kind",
            serde_json::Map::new(),
        ))
        .await
        .unwrap();
    assert_eq!(verdict(&wallet, &msg_id).await, Some(false));
}

#[tokio::test]
async fn test_blocked_given_up_stop_told_once_across_an_in_place_restore() {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let withdrawn = wallet.reject_request(&first, None).await.unwrap();
    let rejection = wallet.reject_request(&second, None).await.unwrap();
    // The host ends one copy itself: its report stays the host's, and holds back none of the
    // reports after it, which the SDK acknowledges as it takes them.
    assert!(wallet
        .app_mut()
        .withdraw_message("paykit", &withdrawn)
        .await
        .unwrap());
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &second).await, 1);
    let id = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .unwrap()
        .id;
    wallet.acknowledge_notice(&id).await.unwrap();
    // Its report is taken, its acknowledgement still owed: the backup carries it.
    assert_eq!(duties_of(&mut wallet, &rejection).await, 1);
    // Restored in place, the store keeps the report under its ID while its taken mark
    // goes: taken again, it tells the host nothing more (Paykit spec 8.1).
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &second).await, 0);
}

#[tokio::test]
async fn test_blocked_contact_sends_never_go_past_their_replay_window() {
    use paykit_lib::scopes::ExtensionPrefix;
    use pubky_dispatch_client::app::OutgoingMessage;

    let w = World::new();
    let scopes = AppScopes::new()
        .pay()
        .manage_contacts()
        .allowance()
        .extension(&ExtensionPrefix::parse("paykit-cap").unwrap())
        .build()
        .unwrap();
    let mut wallet = w.join(&w.alice, "wallet", scopes).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    let ask = Box::pin(queued_resend(&w, &mut wallet)).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let offer = wallet
        .app_mut()
        .queue(OutgoingMessage::new(
            w.bob_id(),
            "paykit-cap.offer",
            serde_json::Map::new(),
        ))
        .await
        .unwrap();
    let queued = vec![ask, offer];
    for msg_id in &queued {
        assert_eq!(verdict(&wallet, msg_id).await, Some(true), "{msg_id}");
    }
    // Held, a re-send request and an extension message never go past 30 days from their
    // `created_at`, less the clock tolerance (Paykit spec 8.1, "Messages already queued").
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.flush().await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    wallet.app_mut().flush_outbox().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    for msg_id in &queued {
        assert_eq!(verdict(&wallet, msg_id).await, Some(false), "{msg_id}");
    }
}

#[tokio::test]
async fn test_blocked_allowance_proposal_never_goes_past_its_replay_window() {
    use paykit_lib::allowances::AllowanceTerms;

    let w = World::new();
    let mut wallet = w
        .join(
            &w.alice,
            "wallet",
            AppScopes::new().allowance_execute().build().unwrap(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            AppScopes::new().request().allowance().build().unwrap(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let terms = AllowanceTerms::from_json(&serde_json::json!({
        "asset": "btc",
        "per_payment_amount": { "minimum": "0.0001", "maximum": "0.01" },
        "period_limits": [],
        "lifetime_amount_limit": "0.10",
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    wallet
        .propose_executable_allowance(w.bob_id(), terms, paykit_sdk::UserConfirmed::new())
        .await
        .unwrap();
    let proposal = verdicts(&wallet)
        .await
        .into_iter()
        .find(|(kind, ..)| kind == paykit_lib::Kind::AllowanceProposal.as_str())
        .map(|(_, msg_id, _)| msg_id)
        .unwrap();
    assert_eq!(verdict(&wallet, &proposal).await, Some(true));
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.flush().await.unwrap();
    assert_eq!(verdict(&wallet, &proposal).await, Some(false));
}

#[tokio::test]
async fn test_blocked_confirmed_subscription_never_goes_past_its_replay_window() {
    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let refused = wallet.accept_subscription(&recurring).await.unwrap_err();
    let accepted = wallet
        .accept_subscription_with(
            &recurring,
            paykit_sdk::AcceptOptions::default().with_blocked_confirmed(shown(refused)),
        )
        .await
        .unwrap()
        .msg_id;
    assert_eq!(verdict(&wallet, &accepted).await, Some(true));
    // Read again on a known deny list, the user's confirmation still doesn't carry it past
    // its window (Paykit spec 8.1, "Messages already queued").
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.flush().await.unwrap();
    assert_eq!(verdict(&wallet, &accepted).await, Some(false));
}

#[tokio::test]
async fn test_blocked_held_send_judged_past_its_window_on_the_verified_service_time() {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let acceptance = wallet.accept_subscription(&recurring).await.unwrap().msg_id;
    // The device clock stays behind while the service's runs 31 days on: the verified
    // service time decides the window (Paykit spec 8.1).
    let slow = std::sync::Arc::new(pubky_dispatch_client::clock::TestClock::new(
        w.clock.now_ms() + 60_000,
    ));
    let app_id = wallet.app_id();
    drop(wallet);
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    let mut wallet = w
        .load_on_clock(&w.alice, storage, app_id, std::sync::Arc::clone(&slow))
        .await;
    // A read of the client alone verifies the service time; the flush judges by it before
    // Paykit's receive step would give the acceptance up.
    wallet.app_mut().receive_and_look_up(None).await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(verdict(&wallet, &acceptance).await, Some(false));
}

#[tokio::test]
async fn test_blocked_given_up_stop_told_once_after_an_older_in_place_restore() {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let withdrawn = wallet.reject_request(&first, None).await.unwrap();
    let rejection = wallet.reject_request(&second, None).await.unwrap();
    assert!(wallet
        .app_mut()
        .withdraw_message("paykit", &withdrawn)
        .await
        .unwrap());
    // A backup from before the give-up, its copy still queued and undecided.
    let older = wallet.backup().await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &second).await, 1);
    let id = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .unwrap()
        .id;
    wallet.acknowledge_notice(&id).await.unwrap();
    assert_eq!(duties_of(&mut wallet, &rejection).await, 0);
    drop(wallet);
    // Restored in place from the older backup, the installation's decision is kept: the
    // host is told once in all, and the report is acknowledged (Paykit spec 8.1, 9).
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &older,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.receive(None).await.unwrap();
    // The host acknowledges the report of its own withdrawal, which the store kept too.
    let own = wallet
        .app_mut()
        .pending_duty_events()
        .await
        .unwrap()
        .into_iter()
        .find_map(|duty| match &duty.event {
            pubky_dispatch_client::app::AppEvent::MessageUndelivered { msg_id, .. }
                if *msg_id == withdrawn =>
            {
                duty.event.id()
            }
            _ => None,
        })
        .unwrap();
    wallet
        .app_mut()
        .ack_events_for("paykit", own)
        .await
        .unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &second).await, 0);
    assert_eq!(duties_of(&mut wallet, &rejection).await, 0);
}

#[tokio::test]
async fn test_blocked_payment_reports_and_payee_stop_keep_the_clients_deadline() {
    use paykit_lib::Kind;

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let paid = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let cancelled = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|sale| sale.request_hash == Some(cancelled.request_hash))
        .unwrap()
        .record;
    let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let reports: Vec<_> = verdicts(&wallet)
        .await
        .into_iter()
        .filter(|(kind, ..)| {
            kind == Kind::PaymentProof.as_str() || kind == Kind::PaymentRequestAcceptance.as_str()
        })
        .map(|(_, msg_id, _)| msg_id)
        .collect();
    assert_eq!(reports.len(), 2);
    // Not governed by the counterparty hold, they keep the client's own deadline past 30
    // days (Paykit spec 8.1, "Messages already queued").
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.flush().await.unwrap();
    shop.flush().await.unwrap();
    for msg_id in &reports {
        assert_eq!(verdict(&wallet, msg_id).await, Some(true), "{msg_id}");
    }
    assert_eq!(verdict(&shop, &cancellation).await, Some(true));
}

#[tokio::test]
async fn test_blocked_stop_kept_in_its_window_on_the_verified_service_time() {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    // The device clock jumps 31 days on while the service's stays inside the window: the
    // verified service time decides it, so the stop is neither given up nor withdrawn
    // (Paykit spec 8.1).
    let fast = std::sync::Arc::new(pubky_dispatch_client::clock::TestClock::new(
        w.clock.now_ms() + 31 * 24 * HOUR_MS,
    ));
    let app_id = wallet.app_id();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, storage, app_id, std::sync::Arc::clone(&fast))
        .await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, Some(false));
    assert_eq!(notices_of(&wallet, &rejection).await, 0);
    // Once bob is unblocked, it goes.
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale_status(&shop, &request).await,
        Some(paykit_sdk::PayeeStatus::Rejected)
    );
}

#[tokio::test]
async fn test_blocked_unacknowledged_give_up_notice_kept_across_an_older_in_place_restore() {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let withdrawn = wallet.reject_request(&first, None).await.unwrap();
    let rejection = wallet.reject_request(&second, None).await.unwrap();
    assert!(wallet
        .app_mut()
        .withdraw_message("paykit", &withdrawn)
        .await
        .unwrap());
    let older = wallet.backup().await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &second).await, 1);
    drop(wallet);
    // Restored in place before the host saw it, the notice stays with its told stop: the
    // host is told once (Paykit spec 8.1, "Undelivered messages").
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &older,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &second).await, 1);
}

#[tokio::test]
async fn test_blocked_give_up_notice_kept_across_an_in_place_restore_once_its_report_is_acknowledged(
) {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    let older = wallet.backup().await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    // The client's report of the give-up is taken and acknowledged; the host hasn't seen
    // the notice yet.
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(duties_of(&mut wallet, &rejection).await, 0);
    let notice = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .unwrap();
    drop(wallet);
    // Restored in place from the older backup, the host still holds that one notice, told
    // once (Paykit spec 8.1, "Undelivered messages").
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &older,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    let kept: Vec<_> = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].id, notice.id);
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
}

#[tokio::test]
async fn test_blocked_held_answer_given_up_unqueued_keeps_its_notice_across_an_in_place_restore() {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    phone.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, None);
    let older = wallet.backup().await.unwrap();
    // Released past its window, the client won't queue it: given up, the host told.
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    phone.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
    let notice = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .unwrap();
    drop(wallet);
    // Restored in place from the older backup, the host still holds that one notice: it
    // never went (Paykit spec 8.1).
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &older,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    let kept: Vec<_> = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].id, notice.id);
}

#[tokio::test]
async fn test_blocked_told_stop_keeps_its_decision_while_its_record_is_undecided() {
    let (w, mut wallet, _, _, rejection) =
        rejection_queued_then(async |_, _, _, _| Some(b"{}".to_vec())).await;
    // Told already, by an end whose copy is still queued, as after an in-place restore.
    let (key, value) = wallet
        .app()
        .protocol_scan("paykit", b"qs/")
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let mut kept: serde_json::Value = serde_json::from_slice(&value).unwrap();
    kept["d"]["given_up"] = serde_json::json!("told");
    kept["d"]["told"] = serde_json::json!(true);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key,
                value: serde_json::to_vec(&kept).unwrap(),
            }],
        )
        .await
        .unwrap();
    // Its record doesn't read: nothing new is decided, and the decision told stays, so a
    // report of its end is still taken and acknowledged (Paykit spec 8.1, 9).
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    wallet.app_mut().withdraw_queued(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(duties_of(&mut wallet, &rejection).await, 0);
}

/// Alice's wallet, on its own store, with bob's request received and its rejection queued
/// but not tried. Returns the world, the wallet's store and app ID, the request and the
/// rejection.
async fn rejection_queued_on_a_store() -> (
    World,
    std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
    [u8; 16],
    RequestRef,
    String,
) {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    let app_id = wallet.app_id();
    drop(wallet);
    drop(shop);
    (w, storage, app_id, request, rejection)
}

#[tokio::test]
async fn test_blocked_flush_judges_the_window_on_a_time_it_observed() {
    let (w, storage, app_id, request, rejection) = rejection_queued_on_a_store().await;
    // The device clock stays behind while the service's runs 31 days on, and the copy of
    // the lists reads as fresh: the flush observes the service time itself before a held
    // message goes (Paykit spec 8.1).
    let slow = std::sync::Arc::new(pubky_dispatch_client::clock::TestClock::new(
        w.clock.now_ms() + 60_000,
    ));
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    let mut wallet = w
        .load_on_clock(&w.alice, storage, app_id, std::sync::Arc::clone(&slow))
        .await;
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    let reads = w.router.log().len();
    wallet.flush().await.unwrap();
    // It read the time itself, a request the client may sign again on the service's clock.
    assert_ne!(list_reads(&w.router.log(), reads), 0);
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    // Past its window, the receive step gives it up once and tells the host once.
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
}

#[tokio::test]
async fn test_blocked_flush_outside_a_paykit_operation_holds_governed_messages() {
    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    // A flush no Paykit operation started observed no service time: the rejection waits,
    // and nothing of it is lost (Paykit spec 8.1).
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    wallet.app_mut().flush_outbox().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    assert!(wallet.app().delivery(&rejection).await.unwrap().is_some());
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before + 1);
}

#[tokio::test]
async fn test_blocked_failed_time_read_holds_only_governed_messages() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, mut shop, paid) = received(&w, PaykitConfig::default()).await;
    let rejected = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let rejection = wallet.reject_request(&rejected, None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    // The read that would observe the service time fails: the rejection waits, the
    // payment's reports still go, and the next flush delivers it (Paykit spec 8.1).
    fail_list_read(&w);
    wallet.flush().await.unwrap();
    let sent = sent_of(
        &wallet,
        &w.bob_id(),
        &[
            Kind::PaymentRequestAcceptance,
            Kind::PaymentProof,
            Kind::PaymentRequestRejection,
        ],
    )
    .await;
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(!sent.contains(&rejection));
    wallet.flush().await.unwrap();
    let sent = sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection]).await;
    assert_eq!(sent, vec![rejection]);
}

#[tokio::test]
async fn test_blocked_answer_inside_its_window_goes_in_its_own_operation() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, mut shop, request) = received(&w, PaykitConfig::default()).await;
    // The rejection observes the service time in the call that sends it, from the answer to
    // its own write, and goes with no read of its own.
    let before = w.router.log().len();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(list_reads(&w.router.log(), before), 0);
    let sent = sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection]).await;
    assert_eq!(sent, vec![rejection]);
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale_status(&shop, &request).await,
        Some(paykit_sdk::PayeeStatus::Rejected)
    );
}

#[tokio::test]
async fn test_blocked_acknowledged_give_up_notice_stays_gone_across_an_in_place_restore() {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let withdrawn = wallet.reject_request(&first, None).await.unwrap();
    let rejection = wallet.reject_request(&second, None).await.unwrap();
    assert!(wallet
        .app_mut()
        .withdraw_message("paykit", &withdrawn)
        .await
        .unwrap());
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    // A backup holding the notice; the host then acknowledges it.
    let backup = wallet.backup().await.unwrap();
    let id = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .unwrap()
        .id;
    wallet.acknowledge_notice(&id).await.unwrap();
    drop(wallet);
    // Restored in place, the notice the host acknowledged stays gone (Paykit spec 8.1).
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(notices_of(&wallet, &rejection).await, 0);
}

/// The `GET /allow` reads in `log` from `from` on.
fn list_reads(log: &[String], from: usize) -> usize {
    log[from..]
        .iter()
        .filter(|line| line.starts_with("GET ") && line.contains("/allow"))
        .count()
}

#[tokio::test]
async fn test_blocked_flush_reads_the_time_only_for_a_waiting_governed_message() {
    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    // Nothing governed waits, and the copy of the lists is fresh: no read.
    let before = w.router.log().len();
    wallet.flush().await.unwrap();
    assert_eq!(list_reads(&w.router.log(), before), 0);
    // A governed message waits with no time observed in the call: one read, which observes
    // it, and the message goes (Paykit spec 8.1).
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    let before = w.router.log().len();
    wallet.flush().await.unwrap();
    assert_eq!(list_reads(&w.router.log(), before), 1);
    assert_eq!(
        sent_of(
            &wallet,
            &w.bob_id(),
            &[paykit_lib::Kind::PaymentRequestRejection]
        )
        .await,
        vec![rejection]
    );
}

#[tokio::test]
async fn test_blocked_time_answered_during_the_flush_justifies_no_send() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    // A write of the wallet's whose answer is lost is kept, and the client sends it again
    // first in its next flush.
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    wallet.block(&w.carol_id()).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    // The flush's read of the time fails, so the only service answer in the call is the kept
    // write's, inside the client's flush: it justifies no send, and the rejection waits
    // (Paykit spec 8.1).
    fail_list_read(&w);
    let before = w.router.log().len();
    wallet.flush().await.unwrap();
    let log = w.router.log();
    let ops = log[before..]
        .iter()
        .position(|line| line.starts_with("POST ") && line.contains("/ops"));
    assert!(ops.is_some(), "{:?}", &log[before..]);
    assert!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection])
            .await
            .is_empty()
    );
    // The next call observes the time before it decides, and the rejection goes.
    wallet.flush().await.unwrap();
    assert_eq!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection]).await,
        vec![rejection]
    );
}

/// Alice's wallet on `storage`, holding `paykit_pay` and `paykit_manage_contacts`, which has
/// invited bob, with bob's request received. Returns the wallet, bob's shop and the request.
async fn received_on(
    w: &World,
    storage: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (Paykit, Paykit, RequestRef) {
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    (wallet, shop, request)
}

#[tokio::test]
async fn test_blocked_given_up_stop_stays_told_in_a_later_backup() {
    let w = World::new();
    let storage = store();
    let (mut wallet, _shop, request) = received_on(&w, storage.clone()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(duties_of(&mut wallet, &rejection).await, 0);
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
    let id = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .unwrap()
        .id;
    wallet.acknowledge_notice(&id).await.unwrap();
    wallet.receive(None).await.unwrap();
    // A backup taken after the host acknowledged the notice still holds the decision: the
    // rejection never went, and a restore tells the host nothing more of it (Paykit spec
    // 8.1, "Undelivered messages"; 9).
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(notices_of(&wallet, &rejection).await, 0);
}

#[tokio::test]
async fn test_blocked_exemption_kept_only_while_its_acceptance_is_queued() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let exemptions = async |wallet: &Paykit| {
        wallet
            .app()
            .protocol_scan("paykit", b"ex/")
            .await
            .unwrap()
            .len()
    };
    // Queued, the acceptance keeps what lets it go while sends are held (Paykit spec 8.1).
    wallet.receive(None).await.unwrap();
    assert_eq!(exemptions(&wallet).await, 1);
    // Delivered, it needs it no more: the state doesn't grow with each payment.
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestAcceptance])
            .await
            .len(),
        1
    );
    wallet.receive(None).await.unwrap();
    assert_eq!(exemptions(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_failed_time_read_not_made_again_in_the_call() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    // The due read of the lists fails: the call reads nothing more, and the rejection waits
    // (Paykit spec 8.1; Paykit wire 4.1).
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    fail_list_read(&w);
    let before = w.router.log().len();
    wallet.flush().await.unwrap();
    assert_eq!(list_reads(&w.router.log(), before), 1);
    assert!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection])
            .await
            .is_empty()
    );
    wallet.flush().await.unwrap();
    assert_eq!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection]).await,
        vec![rejection]
    );
    // So too for the flush after a resume, which sends no message: one read of the time,
    // which fails.
    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    fail_list_read(&w);
    let before = w.router.log().len();
    wallet.resume_payments().await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(list_reads(&w.router.log(), before), 1);
    assert!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection])
            .await
            .is_empty()
    );
    wallet.flush().await.unwrap();
    assert_eq!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection]).await,
        vec![rejection]
    );
}

#[tokio::test]
async fn test_blocked_flush_reports_a_store_failure_listing_what_waits() {
    use paykit_lib::Kind;
    use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore};

    let w = World::new();
    let faulty = std::sync::Arc::new(FaultStore::new(store(), StoreFault::None));
    let (mut wallet, _shop, request) = received_on(&w, faulty.clone()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    // The outbox can't be listed for the time read: the flush says so, and nothing is
    // taken as not waiting (Paykit spec 8.1).
    faulty.fail_scan(b"out/", 0);
    assert!(matches!(
        wallet.flush().await,
        Err(paykit_sdk::PaykitError::Client(
            pubky_dispatch_client::app::AppError::Store(_)
        ))
    ));
    wallet.flush().await.unwrap();
    assert_eq!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection]).await,
        vec![rejection]
    );
}

#[tokio::test]
async fn test_blocked_flush_after_a_resume_reads_a_stale_copy_before_a_held_message() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    // The copy of the lists is past its refresh interval: the flush after a resume reads it
    // before the rejection can go, and it goes (Paykit spec 8.1, "Messages already queued").
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    wallet.resume_payments().await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection]).await,
        vec![rejection]
    );
}

#[tokio::test]
async fn test_blocked_flush_reads_no_time_for_a_message_the_client_holds() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    // The client holds the rejection, and the copy of the lists is fresh: the flush reads
    // nothing for it (Paykit spec 8.1).
    let before = w.router.log().len();
    wallet.flush().await.unwrap();
    assert_eq!(list_reads(&w.router.log(), before), 0);
    // Released, it waits only for an observed time: one read, and it goes.
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    let before = w.router.log().len();
    wallet.flush().await.unwrap();
    assert_eq!(list_reads(&w.router.log(), before), 1);
    assert_eq!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection]).await,
        vec![rejection]
    );
}

/// Alice's wallet, reloaded on a store failing as `fault` says, with carol in its copy of
/// the deny list while another app of alice's has unblocked her, and a rejection to bob
/// waiting for a time read. Returns the world, the wallet and the store.
async fn unblock_unseen_on(
    fault: impl Fn(u64) -> pubky_dispatch_client::store::Fault,
) -> (
    World,
    Paykit,
    std::sync::Arc<pubky_dispatch_client::store::FaultStore>,
) {
    use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore};

    let w = World::new();
    let storage = store();
    let (mut wallet, _shop, request) = received_on(&w, storage.clone()).await;
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    phone.block(&w.carol_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    wallet.reject_request(&request, None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    // Unblocked through the client alone, which raises no floor.
    phone.app_mut().undeny(&w.carol_id()).await.unwrap();
    let app_id = wallet.app_id();
    drop(wallet);
    let faulty = std::sync::Arc::new(FaultStore::new(storage, StoreFault::None));
    let probe = w
        .load_on_clock(
            &w.alice,
            faulty.clone(),
            app_id,
            std::sync::Arc::clone(&w.clock),
        )
        .await;
    let loaded = faulty.commits();
    drop(probe);
    let faulty = std::sync::Arc::new(FaultStore::new(faulty.inner(), fault(loaded)));
    let wallet = w
        .load_on_clock(
            &w.alice,
            faulty.clone(),
            app_id,
            std::sync::Arc::clone(&w.clock),
        )
        .await;
    (w, wallet, faulty)
}

#[tokio::test]
async fn test_blocked_flush_reports_a_store_failure_raising_the_floor() {
    // The flush's read of the time shows carol unblocked, and the floor is raised with it;
    // the store fails as the raise settles, its batch kept: the flush says so (Paykit wire
    // 5.6). The failing commit is the flush's sixth, the one after the raise's write.
    let (_w, mut wallet, _store) =
        unblock_unseen_on(|loaded| pubky_dispatch_client::store::Fault::FailBefore(loaded + 6))
            .await;
    let flushed = wallet.flush().await;
    assert!(
        matches!(
            &flushed,
            Err(paykit_sdk::PaykitError::Client(error))
                if matches!(error.unkept(), pubky_dispatch_client::app::AppError::Store(_))
        ),
        "{flushed:?}"
    );
}

#[tokio::test]
async fn test_blocked_changes_need_the_manage_contacts_scope() {
    // The wallet's certificate holds `lists.manage`, as beside another protocol's scope, and no
    // `paykit_manage_contacts`: the permission alone changes no list in Paykit (Paykit spec
    // 3.1, 3.2).
    let w = World::new();
    let scopes = with_every_permission(AppScopes::new().pay());
    let mut wallet = w.join(&w.alice, "wallet", scopes).await;
    wallet.receive(None).await.unwrap();
    let tip = w.alice.dispatch().tip_seq();
    for refused in [
        wallet.block(&w.bob_id()).await,
        wallet.unblock(&w.bob_id()).await,
        wallet.keep_peer(&w.bob_id()).await,
    ] {
        assert!(
            matches!(
                &refused,
                Err(paykit_sdk::PaykitError::Refused(Refusal::ScopeMissing(scope)))
                    if scope == "paykit_manage_contacts"
            ),
            "{refused:?}"
        );
    }
    assert_eq!(w.alice.dispatch().tip_seq(), tip);
    assert!(wallet.blocked_counterparties().await.unwrap().is_empty());
}

/// `scopes` with every Dispatch permission, `lists.manage` among them, as a certificate that
/// holds another protocol's scope beside Paykit's may have.
pub(crate) fn with_every_permission(scopes: AppScopes) -> paykit_sdk::RequestedScopes {
    let mut scopes = scopes.build().unwrap();
    scopes.permissions = pubky_dispatch_core::scopes::Permission::ALL.to_vec();
    scopes
}

#[tokio::test]
async fn test_blocked_own_block_waits_while_a_renewal_leaves_out_the_manage_contacts_scope() {
    // The wallet's block is kept unanswered when the backup is taken, and its certificate is
    // renewed without `paykit_manage_contacts`, while `lists.manage` stays. The restored app
    // still counts the block and doesn't write it, as the permission alone changes no list in
    // Paykit; it writes it once a renewal brings the scope back (Paykit spec 3.1, 8.1).
    let w = World::new();
    let full = || with_every_permission(AppScopes::new().pay().manage_contacts());
    let mut wallet = w.join(&w.alice, "wallet", full()).await;
    wallet.receive(None).await.unwrap();
    keep_ops(&w, 1);
    wallet.block(&w.bob_id()).await.unwrap();
    let (app_id, held) = (wallet.app_id(), wallet.app().cert().clone());
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let paying = with_every_permission(AppScopes::new().pay());
    let renewed = crate::certificate::renew(&w, app_id, &paying, 1_000);
    crate::certificate::list(&w, app_id, &held, &renewed);
    crate::certificate::store_bundle_for(&w.alice, app_id, &renewed);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
        assert_eq!(wallet.app().cert().hash(), renewed.hash());
        let lists = wallet.app_mut().allow_list().await.unwrap();
        assert!(lists.deny.is_empty());
        let counted = wallet.blocked_counterparties().await.unwrap();
        assert_eq!(counted, [w.bob_id()]);
    }
    renew_with_keys(&w, &w.alice, "wallet", &mut wallet, full(), 1_000).await;
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert_eq!(lists.deny, [w.bob_id()]);
}

/// Renew `signer`'s app `name`, `app`, to `scopes`, `after_ms` from now, and take it, then
/// the scope keys its signer stores for the new certificate, with the receives after.
pub(crate) async fn renew_with_keys(
    w: &World,
    signer: &pubky_dispatch_client::testing::TestSigner,
    name: &str,
    app: &mut Paykit,
    scopes: paykit_sdk::RequestedScopes,
    after_ms: u64,
) {
    let app_id = app.app_id();
    let old = app.app().cert().clone();
    let renewed = crate::certificate::renew_for(w, signer, name, app_id, &scopes, after_ms);
    crate::certificate::list_for(signer, app_id, &old, &renewed);
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    app.receive(None).await.unwrap();
    // Taken, it is given the keys of its new scopes.
    crate::certificate::store_bundle_for(signer, app_id, &renewed);
    for _ in 0..3 {
        w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
        app.receive(None).await.unwrap();
    }
    assert_eq!(app.app().cert().hash(), renewed.hash());
}

#[tokio::test]
async fn test_blocked_payee_cancellation_waits_under_a_payer_only_renewal() {
    use paykit_lib::Kind;

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|sale| sale.request_hash == Some(request.request_hash))
        .unwrap()
        .record;
    let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
    assert_eq!(verdict(&shop, &cancellation).await, Some(true));
    // Renewed to pay alone, the shop sends nothing as payee any more, and the cancellation
    // stays queued (Paykit spec 3.3, 3.4).
    let paying = AppScopes::new().pay().manage_contacts().build().unwrap();
    renew_with_keys(&w, &w.bob, "shop", &mut shop, paying, 1_000).await;
    assert_eq!(verdict(&shop, &cancellation).await, Some(false));
    // Its selling scope back, it goes.
    let selling = AppScopes::new()
        .request()
        .manage_contacts()
        .build()
        .unwrap();
    renew_with_keys(&w, &w.bob, "shop", &mut shop, selling, 2_000).await;
    shop.app_mut().release_queued(&w.alice_id()).await.unwrap();
    shop.flush().await.unwrap();
    assert_eq!(
        sent_of(&shop, &w.alice_id(), &[Kind::PaymentRequestCancellation]).await,
        vec![cancellation]
    );
}

#[tokio::test]
async fn test_blocked_payer_cancellation_waits_under_a_selling_only_renewal() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&recurring).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let cancellation = wallet.cancel_request(&recurring, None).await.unwrap();
    assert_eq!(verdict(&wallet, &cancellation).await, Some(true));
    // Renewed to sell alone, the wallet sends nothing as payer any more, and the
    // cancellation stays queued (Paykit spec 3.3, 3.4).
    let selling = AppScopes::new()
        .request()
        .manage_contacts()
        .build()
        .unwrap();
    renew_with_keys(&w, &w.alice, "wallet", &mut wallet, selling, 1_000).await;
    assert_eq!(verdict(&wallet, &cancellation).await, Some(false));
    // `paykit_pay` back, it goes.
    let paying = AppScopes::new().pay().manage_contacts().build().unwrap();
    renew_with_keys(&w, &w.alice, "wallet", &mut wallet, paying, 2_000).await;
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestCancellation]).await,
        vec![cancellation]
    );
}

#[tokio::test]
async fn test_blocked_cancellation_without_its_kept_side_waits() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|sale| sale.request_hash == Some(request.request_hash))
        .unwrap()
        .record;
    let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
    assert_eq!(verdict(&shop, &cancellation).await, Some(true));
    // Without the side it was sent from, its sender's role can't be checked: it waits
    // (Paykit spec 3.3, 3.4).
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Delete {
                key: format!("side/{cancellation}").into_bytes(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(verdict(&shop, &cancellation).await, Some(false));
}

#[tokio::test]
async fn test_blocked_held_answer_lost_from_its_record_keeps_its_notice_across_an_in_place_restore()
{
    use paykit_lib::collections::Collection;
    use paykit_lib::derive::natural_key;
    use pubky_dispatch_client::app::{Collection as DispatchCollection, OpBatch, RecordTarget};

    let w = World::new();
    let storage = store();
    let (mut wallet, _shop, request) = received_on(&w, storage.clone()).await;
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural_key::request_record(&request.payee, &request.request_hash),
    );
    let key = wallet.app().record_key(&target).unwrap();
    let open = wallet.app().shared_record(&key).await.unwrap().unwrap();
    // Rejected while bob is blocked: held in its record, never queued.
    wallet.block(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(verdict(&wallet, &rejection).await, None);
    let older = wallet.backup().await.unwrap();
    // A write of this app's own puts the record back as it was open, without it; once bob is
    // unblocked the answer is given up, the host told.
    let rewrite = wallet
        .app_mut()
        .record_op(&target, open.content.value(), Vec::new())
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(rewrite))
        .await
        .unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(given_up_notices(&w, &wallet, &rejection, &request).await, 1);
    let notice = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .unwrap();
    drop(wallet);
    // Restored in place from the older backup, the host still holds that one notice
    // (Paykit spec 8.1, "Undelivered messages").
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &older,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    let kept: Vec<_> = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.msg_id.as_deref() == Some(rejection.as_str()))
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].id, notice.id);
}

/// A store that moves the clock on by the lists' refresh interval at the first commit,
/// once armed, that queues a message: the copy of the lists ages inside the call that
/// queues it.
struct AgingStore {
    inner: pubky_dispatch_client::store::MemoryStore,
    clock: std::sync::Arc<pubky_dispatch_client::clock::TestClock>,
    armed: std::sync::atomic::AtomicBool,
}

impl AgingStore {
    fn age_at_queueing(&self, batch: &pubky_dispatch_client::store::WriteBatch) {
        let queues = batch.writes().iter().any(|write| {
            matches!(write, pubky_dispatch_client::store::Write::Put { key, .. } if key.starts_with(b"out/"))
        });
        if queues && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
        }
    }
}

impl pubky_dispatch_client::store::StateStore for AgingStore {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        self.age_at_queueing(&batch);
        self.inner.commit(batch)
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        self.age_at_queueing(&batch);
        self.inner.commit_if(ns, owner, batch)
    }
}

#[tokio::test]
async fn test_blocked_acceptance_reads_a_due_copy_before_it_goes() {
    use paykit_lib::Kind;

    let w = World::new();
    let aging = std::sync::Arc::new(AgingStore {
        inner: pubky_dispatch_client::store::MemoryStore::default(),
        clock: std::sync::Arc::clone(&w.clock),
        armed: std::sync::atomic::AtomicBool::new(false),
    });
    let (mut wallet, mut shop, _) = received_on(&w, aging.clone()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    // The copy of the lists passes its refresh interval while the acceptance is recorded,
    // after its write's answer gave a service time: it is still read again before the
    // acceptance goes (Paykit spec 8.1, "Messages already queued").
    aging.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let acceptance = wallet.accept_subscription(&recurring).await.unwrap().msg_id;
    assert!(!aging.armed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestAcceptance]).await,
        vec![acceptance]
    );
}

#[tokio::test]
async fn test_blocked_own_unblock_applied_in_the_read_answers_the_resend_request_once_read() {
    // Bob's request to re-send is kept, and the wallet's unblock of him kept unanswered. The
    // next read sends the unblock and the Dispatch applies it: the unblock counts no more, so
    // the copy of the lists isn't known until it is read again, and the request waits for
    // that, never dropped. The feed brings the unblock, so that read reads the lists again,
    // and answers it (Paykit spec 8.1, 9).
    let w = World::new();
    let (mut wallet, shop, request) = received(&w, PaykitConfig::default()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    keep_unblock_ops(&w, 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    kept_resend_request(&w, &mut wallet, &shop, &request).await;
    let first = wallet.receive(None).await.unwrap();
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(!lists.deny.contains(&w.bob_id()));
    let left = wallet
        .app()
        .protocol_scan("paykit", b"ans/")
        .await
        .unwrap()
        .len();
    assert_eq!((first.resends, left), (1, 0));
    assert_eq!(wallet.receive(None).await.unwrap().resends, 0);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ans/")
        .await
        .unwrap()
        .is_empty());
}

/// The `MessageGivenUp` notices of `app` naming `msg_id`, with the counterparty `to` and,
/// when given, the request `request_hash`.
async fn given_up_of(
    app: &Paykit,
    msg_id: &str,
    to: &[u8; 32],
    request_hash: Option<[u8; 32]>,
) -> usize {
    app.notices()
        .await
        .unwrap()
        .iter()
        .filter(|notice| {
            notice.kind == paykit_sdk::NoticeKind::MessageGivenUp
                && notice.msg_id.as_deref() == Some(msg_id)
                && notice.counterparty == Some(*to)
                && notice.request_hash == request_hash
        })
        .count()
}

#[tokio::test]
async fn test_blocked_request_held_past_its_window_given_up_and_told_once() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    let request = sent.request.unwrap();
    shop.block(&w.alice_id()).await.unwrap();
    shop.app_mut().release_queued(&w.alice_id()).await.unwrap();
    // Past its window it never goes; while alice is blocked nothing is decided on it.
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(verdict(&shop, &sent.msg_id).await, Some(false));
    assert_eq!(notices_of(&shop, &sent.msg_id).await, 0);
    // Once she isn't, its copy ends and the host is told once, its record holding it
    // (Paykit spec 8.1, "Messages already queued", "Undelivered messages").
    shop.unblock(&w.alice_id()).await.unwrap();
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    shop.flush().await.unwrap();
    assert_eq!(verdict(&shop, &sent.msg_id).await, None);
    assert_eq!(
        given_up_of(
            &shop,
            &sent.msg_id,
            &w.alice_id(),
            Some(request.request_hash)
        )
        .await,
        1
    );
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_blocked_period_details_held_past_their_window_given_up_and_told_once() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        crate::periods::monthly(w.clock.now_ms(), None),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let details = shop
        .send_period_details(
            &sale,
            crate::periods::january_details(w.clock.now_ms() + 24 * HOUR_MS),
        )
        .await
        .unwrap()
        .msg_id;
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    assert_eq!(verdict(&shop, &details).await, None);
    assert_eq!(
        given_up_of(&shop, &details, &w.alice_id(), Some(request.request_hash)).await,
        1
    );
}

#[tokio::test]
async fn test_blocked_list_request_held_past_its_window_given_up_untold() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, _) = received(&w, PaykitConfig::default()).await;
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let _ = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await;
    let ask = verdicts(&wallet)
        .await
        .into_iter()
        .find(|(kind, ..)| kind == Kind::PrivatePaymentListRequest.as_str())
        .map(|(_, msg_id, _)| msg_id)
        .unwrap();
    // Past its window its copy ends; no activity record holds a list request, so the host
    // is told only of a possible delivery, and none was tried (Paykit spec 8.1,
    // "Undelivered messages").
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(verdict(&wallet, &ask).await, None);
    assert_eq!(notices_of(&wallet, &ask).await, 0);
    assert_eq!(duties_of(&mut wallet, &ask).await, 0);
}

#[tokio::test]
async fn test_blocked_subscription_acceptance_held_past_its_window_given_up_and_told_once() {
    let w = World::new();
    let (mut wallet, mut shop, _) = received(&w, PaykitConfig::default()).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let acceptance = wallet.accept_subscription(&recurring).await.unwrap().msg_id;
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(verdict(&wallet, &acceptance).await, None);
    assert_eq!(
        given_up_of(
            &wallet,
            &acceptance,
            &w.bob_id(),
            Some(recurring.request_hash)
        )
        .await,
        1
    );
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale_status(&shop, &recurring).await,
        Some(paykit_sdk::PayeeStatus::Requested)
    );
}

#[tokio::test]
async fn test_blocked_held_acceptance_told_once_after_an_older_in_place_restore() {
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let recurring = request_from(&mut shop, w.alice_id(), monthly(w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let withdrawn = wallet.reject_request(&first, None).await.unwrap();
    let acceptance = wallet.accept_subscription(&recurring).await.unwrap().msg_id;
    // The host ends one copy itself, so the reports after it stay unacknowledged.
    assert!(wallet
        .app_mut()
        .withdraw_message("paykit", &withdrawn)
        .await
        .unwrap());
    let older = wallet.backup().await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    let bob = w.bob_id();
    let hash = Some(recurring.request_hash);
    assert_eq!(given_up_of(&wallet, &acceptance, &bob, hash).await, 1);
    let id = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.msg_id.as_deref() == Some(acceptance.as_str()))
        .unwrap()
        .id;
    wallet.acknowledge_notice(&id).await.unwrap();
    drop(wallet);
    // Restored in place from the older backup, its decision is kept: told once in all, and
    // its report acknowledged once the host acknowledges its own (Paykit spec 8.1, 9).
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &older,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.receive(None).await.unwrap();
    let own = wallet
        .app_mut()
        .pending_duty_events()
        .await
        .unwrap()
        .into_iter()
        .find_map(|duty| match &duty.event {
            pubky_dispatch_client::app::AppEvent::MessageUndelivered { msg_id, .. }
                if *msg_id == withdrawn =>
            {
                duty.event.id()
            }
            _ => None,
        })
        .unwrap();
    wallet
        .app_mut()
        .ack_events_for("paykit", own)
        .await
        .unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(given_up_of(&wallet, &acceptance, &bob, hash).await, 0);
    assert_eq!(duties_of(&mut wallet, &acceptance).await, 0);
}

#[tokio::test]
async fn test_blocked_block_the_feed_brings_holds_the_next_delivery() {
    use paykit_lib::Kind;

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    // Another own app blocks bob, and the wallet's feed brings the block while its copy of
    // the lists is still fresh: the block takes effect before the next delivery decision,
    // so the rejection is recorded and held, not sent (Paykit spec 8.1, "Messages already
    // queued").
    phone.block(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Rejected
    );
    assert_eq!(verdict(&wallet, &rejection).await, None);
    assert!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection])
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn test_blocked_receive_stopped_before_any_page_observes_no_time() {
    use crate::publishing::offered;

    let w = World::new();
    let wallet = w.wallet("wallet").await;
    let recipient = wallet.identity();
    let storage = store();
    let mut shop = contacts_seller_wallet(&w, storage.clone()).await;
    shop.app_mut().invite(&recipient).await.unwrap();
    shop.app_mut().hold_queued(&recipient).await.unwrap();
    shop.publish_list_to(recipient, offered("lno1chosen"))
        .await
        .unwrap();
    // A read of the lists the client tells as a gap at its next receive.
    shop.app_mut().allow_list().await.unwrap();
    let slow = std::sync::Arc::new(pubky_dispatch_client::clock::TestClock::new(
        w.clock.now_ms() + 60_000,
    ));
    let app_id = shop.app_id();
    drop(shop);
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    let mut shop = w
        .load_on_clock(&w.bob, storage, app_id, std::sync::Arc::clone(&slow))
        .await;
    shop.app_mut().release_queued(&recipient).await.unwrap();
    // The gap's read fails, so the receive stops before any page: it observed no service
    // time, and the list, 31 days old by the service, never goes (Paykit spec 8.1,
    // "Messages already queued").
    fail_bobs_list_read(&w);
    shop.receive(None).await.unwrap();
    assert!(
        sent_of(&shop, &recipient, &[paykit_lib::Kind::PrivatePaymentList])
            .await
            .is_empty()
    );
    drop(wallet);
}

#[tokio::test]
async fn test_blocked_held_answer_queued_before_a_stop_short_never_told_given_up() {
    use paykit_lib::collections::Collection;
    use paykit_lib::derive::natural_key;
    use paykit_lib::Kind;
    use pubky_dispatch_client::app::{Collection as DispatchCollection, OpBatch, RecordTarget};

    let w = World::new();
    let (mut wallet, _shop, request) = received(&w, PaykitConfig::default()).await;
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural_key::request_record(&request.payee, &request.request_hash),
    );
    let key = wallet.app().record_key(&target).unwrap();
    let open = wallet.app().shared_record(&key).await.unwrap().unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    let held = wallet.app().protocol_scan("paykit", b"ha/").await.unwrap();
    assert_eq!(held.len(), 1);
    // Unblocked, the answer is queued from its record; the client holds its copy.
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(verdict(&wallet, &rejection).await.is_some());
    // The pass stopped before its last commit, which leaves the held answer's entry beside
    // its queued copy; then the record loses the rejection to a write of the same app.
    let writes: Vec<_> = held
        .into_iter()
        .map(|(key, value)| pubky_dispatch_client::app::LocalWrite::Put { key, value })
        .collect();
    wallet
        .app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
    let rewrite = wallet
        .app_mut()
        .record_op(&target, open.content.value(), Vec::new())
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(rewrite))
        .await
        .unwrap();
    // The queued copy is the outbox's: it goes, and the host is never told it was given up
    // (Paykit spec 8.1, "Undelivered messages").
    wallet.receive(None).await.unwrap();
    wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
    wallet.flush().await.unwrap();
    assert!(
        sent_of(&wallet, &w.bob_id(), &[Kind::PaymentRequestRejection])
            .await
            .contains(&rejection)
    );
    assert_eq!(
        given_up_of(&wallet, &rejection, &w.bob_id(), Some(request.request_hash)).await,
        0
    );
}

#[tokio::test]
async fn test_blocked_held_send_past_its_window_crossed_during_the_call_never_goes() {
    use crate::publishing::offered;
    use std::sync::Arc;

    let w = World::new();
    let wallet = w.wallet("wallet").await;
    let recipient = wallet.identity();
    let mut shop = w
        .join_with(
            &w.bob,
            "seller-wallet",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    shop.receive(None).await.unwrap();
    shop.app_mut().invite(&recipient).await.unwrap();
    shop.app_mut().hold_queued(&recipient).await.unwrap();
    let signed_at = w.clock.now_ms();
    shop.publish_list_to(recipient, offered("lno1chosen"))
        .await
        .unwrap();
    let held = shop.app().queued_messages("paykit").await.unwrap();
    let [held] = held.as_slice() else {
        panic!("one list is queued: {held:?}")
    };
    // Five seconds inside its window, the client's hold is released. The flush observes the
    // time, then a slow read of the recipient's `identity.json` runs past the window: the
    // window is judged on the time the call has run, not on the time it observed (Paykit spec
    // 8.1, "Messages already queued").
    let cutoff = signed_at - pubky_dispatch_core::records::CLOCK_TOLERANCE_MS
        + pubky_dispatch_client::app::SENT_RETENTION_MS;
    w.clock.advance_ms(cutoff - 5_000 - w.clock.now_ms());
    shop.app_mut().release_queued(&recipient).await.unwrap();
    w.homeserver
        .slow_reads(recipient, Arc::clone(&w.clock), 10_000);
    shop.flush().await.unwrap();
    assert!(w.clock.now_ms() > cutoff, "the read ran past the window");
    let lists = [paykit_lib::Kind::PrivatePaymentList];
    assert!(sent_of(&shop, &recipient, &lists).await.is_empty());
    // Only the version that renews the list, signed after that, goes.
    crate::common::receive_and_send(&mut shop).await;
    let sent = sent_of(&shop, &recipient, &lists).await;
    assert_eq!(sent.len(), 1);
    assert!(!sent.contains(&held.msg_id));
    drop(wallet);
}

#[tokio::test]
async fn test_blocked_held_answer_send_failing_locally_fails_the_receive() {
    use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore};
    use std::sync::Arc;

    let w = World::new();
    let fault = Arc::new(FaultStore::new(store(), StoreFault::None));
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            fault.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    wallet.reject_request(&request, None).await.unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    // The answer released from its record is delivered, and keeping that fails: the store
    // failure is the receive's, not a send that can wait.
    fault.fail_put_once(b"sent/");
    assert!(wallet.receive(None).await.is_err());
}

/// `backup` restored in place over the installation on `storage`.
pub(crate) async fn restored_in_place(
    w: &World,
    storage: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
    backup: &paykit_sdk::PaykitBackup,
) -> Paykit {
    Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_blocked_own_block_after_the_backup_survives_an_older_in_place_restore() {
    // The wallet is backed up, then blocks bob while its Dispatch doesn't answer: the block is
    // kept as the installation's mark. Restored in place from the older backup, the mark
    // stays and the block is written again, so the list at the Dispatch holds bob and the
    // payment is refused. The user can unblock bob again, and the unblock sticks (Paykit
    // spec 8.1).
    let w = World::new();
    let storage = store();
    let (mut wallet, _shop, request) = received_on(&w, std::sync::Arc::clone(&storage)).await;
    let backup = wallet.backup().await.unwrap();
    keep_ops(&w, 1);
    wallet.block(&w.bob_id()).await.unwrap();
    drop(wallet);
    let mut wallet = restored_in_place(&w, storage, &backup).await;
    // Before any read: the installation's block of bob stands.
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"bk/")
            .await
            .unwrap()
            .len(),
        1
    );
    wallet.receive(None).await.unwrap();
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(lists.deny.contains(&w.bob_id()));
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Blocked { .. })),
        "{refused:?}"
    );
    wallet.unblock(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    let lists = wallet.app_mut().allow_list().await.unwrap();
    assert!(!lists.deny.contains(&w.bob_id()));
}

#[tokio::test]
async fn test_blocked_held_rejection_after_the_backup_survives_an_older_in_place_restore() {
    // The wallet is backed up holding bob's request, then blocks bob and rejects it: the
    // rejection is in the request record, and its message is held, not sent. Restored in
    // place from the older backup, the installation's held rejection stays, marked
    // restored: the request stays rejected, and the rejection is reported as possibly
    // delivered, for the user to send again, never sent on the restore's word (Paykit spec
    // 8.1, "Blocked counterparties").
    let w = World::new();
    let storage = store();
    let (mut wallet, mut shop, request) = received_on(&w, std::sync::Arc::clone(&storage)).await;
    let backup = wallet.backup().await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let msg_id = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ha/")
            .await
            .unwrap()
            .len(),
        1
    );
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    // Before any read: the installation's held rejection is kept, marked restored.
    let held = wallet.app().protocol_scan("paykit", b"ha/").await.unwrap();
    let [(_, value)] = held.as_slice() else {
        panic!("one held answer: {held:?}");
    };
    let value: serde_json::Value = serde_json::from_slice(value).unwrap();
    assert_eq!(value["d"]["restored"], true, "{value}");
    wallet.receive(None).await.unwrap();
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Rejected
    );
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(crate::common::possibly_delivered(&wallet, &msg_id).await);
    // The request stays rejected; a new request of bob's is paid.
    let next = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let options = crate::common::over_hold(&wallet, &next).await;
    let paid = wallet.pay_request(&next, options).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_blocked_settled_unblock_is_read_again_rather_than_asks_the_user() {
    // The wallet's unblock of bob is kept unanswered, then sent again and applied by the
    // next write, a block of carol, while the copy of the deny list is still fresh. The
    // unblock counts no more, so a send to bob reads the lists again first. While that read
    // fails, the send waits: it isn't a block the user has to lift (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    keep_unblock_ops(&w, 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/allow".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    let asked = || paykit_sdk::ResendSelection::default().with_accepted_from_ms(0);
    let refused = wallet
        .request_resend(w.bob_id(), asked())
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::NotNow(
                paykit_sdk::NotNowReason::ReadAgain(_)
            ))
        ),
        "{refused}"
    );
    wallet.request_resend(w.bob_id(), asked()).await.unwrap();
}

#[tokio::test]
async fn test_blocked_contact_is_kept_again_once_the_unblock_is_read() {
    // The user unblocks a contact while the Dispatch doesn't answer. Until the lists show it,
    // nobody is told that the contact was removed. The next receive settles the unblock, also
    // where another write did before it (Paykit spec 8.1).
    for another_write in [false, true] {
        let w = World::new();
        let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
        let bob = w.bob_id();
        assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::NotKept);
        wallet.keep_peer(&bob).await.unwrap();
        assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::Kept);
        wallet.block(&bob).await.unwrap();
        assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::Blocked);

        keep_unblock_ops(&w, 1);
        wallet.unblock(&bob).await.unwrap();
        assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::Unknown);
        if another_write {
            // It applies the unblock, which leaves the views as they are until the next read.
            wallet.block(&w.carol_id()).await.unwrap();
            assert!(wallet.counterparty_blocked(&bob).await.unwrap());
            assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::Blocked);
        }
        wallet.receive(None).await.unwrap();
        assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::Kept);
    }
}

#[tokio::test]
async fn test_blocked_restored_contact_is_unknown_while_the_lists_are_unread() {
    // The lists can't be read after a restore. A contact of the backup isn't told as removed
    // then, nor one the user removed since as kept.
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    let (kept, removed) = (w.bob_id(), w.carol_id());
    wallet.keep_peer(&kept).await.unwrap();
    wallet.keep_peer(&removed).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    wallet.app_mut().remove_kept_peer(&removed).await.unwrap();
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let unknown = async |wallet: &Paykit| {
        for peer in [&kept, &removed] {
            assert_eq!(wallet.kept_peer(peer).await.unwrap(), KeptPeer::Unknown);
        }
    };
    unknown(&wallet).await;
    for _ in 0..4 {
        fail_list_read(&w);
    }
    let read = wallet.receive(None).await.unwrap();
    assert!(read.report.stopped, "{read:?}");
    unknown(&wallet).await;
    // The failures left are used up, then a receive reads the lists.
    for _ in 0..4 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(wallet.kept_peer(&kept).await.unwrap(), KeptPeer::Kept);
    assert_eq!(wallet.kept_peer(&removed).await.unwrap(), KeptPeer::NotKept);
}

#[tokio::test]
async fn test_blocked_contact_another_own_app_removed_is_not_kept_from_the_receive() {
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    let bob = w.bob_id();
    wallet.keep_peer(&bob).await.unwrap();
    let mut phone = blocking_phone(&w).await;
    phone.app_mut().remove_kept_peer(&bob).await.unwrap();

    // Not read yet, so the wallet knows nothing of it.
    assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::Kept);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::NotKept);

    // The due read of the lists fails, and the receive goes on without it.
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    fail_list_read(&w);
    let read = wallet.receive(None).await.unwrap();
    assert!(!read.report.stopped && !read.report.more, "{read:?}");
    assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::Unknown);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.kept_peer(&bob).await.unwrap(), KeptPeer::NotKept);
}

/// An original and a reconstructed copy of a `kind` message from `app` to `to`, each with the
/// local state `local` gives its `msg_id`, queued while `to` is blocked: whether each may go
/// then and, `to` unblocked, past the replay window (Paykit spec 8.1, "Messages already
/// queued": the exceptions cover an owed delivery from a kept batch or outbox, never a
/// copy reconstructed from shared records).
async fn exempt_copies(
    w: &World,
    app: &mut Paykit,
    to: [u8; 32],
    kind: paykit_lib::Kind,
    local: impl Fn(&str) -> Vec<pubky_dispatch_client::app::LocalWrite>,
) -> [(bool, bool); 2] {
    use pubky_dispatch_client::app::{DeliveryOrigin, OutgoingMessage};
    app.block(&to).await.unwrap();
    app.app_mut().hold_queued(&to).await.unwrap();
    let sign = |app: &Paykit| {
        let mut message = OutgoingMessage::new(to, kind.as_str(), serde_json::Map::new());
        message.refs = vec![[3; 32]];
        app.app().sign_message(message).unwrap()
    };
    let original = sign(app);
    let reconstructed = sign(app);
    for signed in [&original, &reconstructed] {
        app.app_mut()
            .protocol_commit("paykit", &local(signed.msg_id()))
            .await
            .unwrap();
    }
    app.app_mut().queue_signed(original.clone()).await.unwrap();
    app.app_mut()
        .queue_stored(
            reconstructed.plaintext(),
            pubky_dispatch_client::app::ReplyGrantOnRelease::IfOwed,
        )
        .await
        .unwrap();
    let may_send = |queued: &[pubky_dispatch_client::app::QueuedMessage],
                    msg_id: &str,
                    origin: DeliveryOrigin| {
        let message = queued.iter().find(|m| m.msg_id == msg_id).unwrap();
        assert_eq!(message.origin, origin);
        message.may_send
    };
    let queued = app.queued_in_delivery().await.unwrap();
    let blocked = (
        may_send(&queued, original.msg_id(), DeliveryOrigin::Original),
        may_send(
            &queued,
            reconstructed.msg_id(),
            DeliveryOrigin::Reconstructed,
        ),
    );
    app.unblock(&to).await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    app.receive(None).await.unwrap();
    let queued = app.queued_in_delivery().await.unwrap();
    let past = (
        may_send(&queued, original.msg_id(), DeliveryOrigin::Original),
        queued
            .iter()
            .find(|m| m.msg_id == reconstructed.msg_id())
            .is_some_and(|m| m.may_send),
    );
    [blocked, past]
}

/// `value` kept under `key` of Paykit's local state, as its stored entries are.
fn kept(key: String, value: serde_json::Value) -> Vec<pubky_dispatch_client::app::LocalWrite> {
    vec![pubky_dispatch_client::app::LocalWrite::Put {
        key: key.into_bytes(),
        value: serde_json::to_vec(&serde_json::json!({ "v": 11, "d": value })).unwrap(),
    }]
}

#[tokio::test]
async fn test_blocked_proof_exempt_only_as_its_original_delivery() {
    let w = World::new();
    let (mut wallet, _shop, _) = received(&w, PaykitConfig::default()).await;
    let bob = w.bob_id();
    let copies = exempt_copies(&w, &mut wallet, bob, paykit_lib::Kind::PaymentProof, |_| {
        Vec::new()
    })
    .await;
    assert_eq!(copies, [(true, false), (true, false)]);
}

#[tokio::test]
async fn test_blocked_handed_off_acceptance_exempt_only_as_its_original_delivery() {
    let w = World::new();
    let (mut wallet, _shop, _) = received(&w, PaykitConfig::default()).await;
    let bob = w.bob_id();
    let copies = exempt_copies(
        &w,
        &mut wallet,
        bob,
        paykit_lib::Kind::PaymentRequestAcceptance,
        |msg_id| {
            kept(
                format!("ex/{msg_id}"),
                serde_json::json!({ "msg_id": msg_id, "reason": "dispatched_payment" }),
            )
        },
    )
    .await;
    assert_eq!(copies, [(true, false), (true, false)]);
}

#[tokio::test]
async fn test_blocked_receipt_exempt_only_as_its_original_delivery() {
    let w = World::new();
    let mut shop = contacts_shop(&w).await;
    let alice = w.alice_id();
    let copies = exempt_copies(
        &w,
        &mut shop,
        alice,
        paykit_lib::Kind::PaymentReceipt,
        |_| Vec::new(),
    )
    .await;
    assert_eq!(copies, [(true, false), (true, false)]);
}

#[tokio::test]
async fn test_blocked_payee_cancellation_exempt_only_as_its_original_delivery() {
    let w = World::new();
    let mut shop = contacts_shop(&w).await;
    let alice = w.alice_id();
    let copies = exempt_copies(
        &w,
        &mut shop,
        alice,
        paykit_lib::Kind::PaymentRequestCancellation,
        |msg_id| {
            kept(
                format!("side/{msg_id}"),
                serde_json::json!({ "msg_id": msg_id, "side": "payee", "label": null }),
            )
        },
    )
    .await;
    assert_eq!(copies, [(true, false), (true, false)]);
}

/// The blocked counterparties `wallet` lists, found with no request, with bob and carol each
/// judged as `counterparty_blocked` judges them.
async fn listed_blocked(w: &World, wallet: &Paykit) -> Vec<[u8; 32]> {
    let before = w.router.log().len();
    let listed = wallet.blocked_counterparties().await.unwrap();
    assert_eq!(w.router.log().len(), before);
    for pubky in [w.bob_id(), w.carol_id()] {
        assert_eq!(
            listed.contains(&pubky),
            wallet.counterparty_blocked(&pubky).await.unwrap()
        );
    }
    listed
}

/// Another of Alice's own apps, which manages her contacts.
async fn phone(w: &World) -> Paykit {
    w.join(
        &w.alice,
        "phone",
        AppScopes::new().pay().manage_contacts().build().unwrap(),
    )
    .await
}

#[tokio::test]
async fn test_blocked_counterparties_own_block_counts_before_the_service_answers() {
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    assert!(listed_blocked(&w, &wallet).await.is_empty());
    wallet.block(&w.carol_id()).await.unwrap();
    keep_ops(&w, 8);
    wallet.block(&w.bob_id()).await.unwrap();
    let mut both = vec![w.bob_id(), w.carol_id()];
    both.sort_unstable();
    assert_eq!(listed_blocked(&w, &wallet).await, both);
}

#[tokio::test]
async fn test_blocked_counterparties_own_unblock_counts_before_the_service_answers() {
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    keep_unblock_ops(&w, 8);
    wallet.unblock(&w.bob_id()).await.unwrap();
    assert_eq!(listed_blocked(&w, &wallet).await, vec![w.carol_id()]);
}

#[tokio::test]
async fn test_blocked_counterparties_unblock_that_counts_no_more_is_listed() {
    // The unblock took bob out of the copy; then its batch is dropped, refused for good.
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    keep_unblock_ops(&w, 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    assert!(listed_blocked(&w, &wallet).await.is_empty());
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::Conflict,
        current: serde_json::Value::Null,
    });
    let _ = wallet.flush().await;
    assert_eq!(listed_blocked(&w, &wallet).await, vec![w.bob_id()]);
}

#[tokio::test]
async fn test_blocked_counterparties_another_apps_block_seen_after_a_receive() {
    let w = World::new();
    let (mut wallet, _, _) = received(&w, PaykitConfig::default()).await;
    phone(&w).await.block(&w.bob_id()).await.unwrap();
    assert!(listed_blocked(&w, &wallet).await.is_empty());
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(listed_blocked(&w, &wallet).await, vec![w.bob_id()]);
}

#[tokio::test]
async fn test_blocked_counterparties_none_without_paykit_contacts() {
    let w = World::new();
    let mut wallet = w
        .join(
            &w.alice,
            "allowances",
            AppScopes::new().allowance().build().unwrap(),
        )
        .await;
    phone(&w).await.block(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(listed_blocked(&w, &wallet).await.is_empty());
}
