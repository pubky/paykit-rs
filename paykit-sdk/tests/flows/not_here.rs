//! A record that isn't at the Dispatch in an account whose finished payments were moved to the
//! Homeserver (Paykit spec 6.1, "Not here"; Paykit wire 5.11). Its old payments are never made
//! automatically, and by hand over the doubt that they may already be paid once their claim
//! can't tell any more; its payee opens no second record of an old Billing Period or of a
//! credited payment. An account that moved none goes on as ever.

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::{CLAIM_KEPT_MS, MOVED_AFTER_MS};
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitError, Refusal, RequestDraft, RequestRef,
    RequestStatus,
};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;

use crate::allowances::write_record;
use crate::common::{as_listed, draft, list_version, refuse_writes, World};
use crate::period_payments::{
    by_policy, by_user, details, february, january, march, monthly, period_record, request_record,
    subscribed_to, write_payer_record,
};
use crate::provider_loss::{doubt_of, executions};

/// Write the history record of `app`'s side `history`, as the own app that moved a record does.
pub(crate) async fn moved_some(app: &mut Paykit, history: Collection) {
    let target = RecordTarget::new(
        DispatchCollection::new(history.name(), history.fixed_policy()),
        &natural_key::history(&app.identity()),
    );
    let index = pubky_dispatch_core::enc::b64(&[7; 32]);
    let value = serde_json::json!({ "v": 1, "index": index });
    Box::pin(write_record(
        app,
        &target,
        Some(value.to_string().as_bytes()),
    ))
    .await;
}

/// Bob's request of `draft` to alice, without an end, signed now by his shop and not
/// delivered.
fn signed(w: &World, draft: RequestDraft) -> (MessagePlaintext, RequestRef) {
    let body = paykit_lib::bodies::PaymentRequest {
        amount: draft.amount,
        payment_reference: draft.payment_reference,
        proposal_expires_at: None,
        payment_deadline: None,
        recurrence: draft.recurrence,
        destination: draft.destination,
        per_period_endpoints: false,
        label: None,
        accepted_payment_endpoint_identifiers: None,
        conversion: None,
        metadata: None,
    };
    let plaintext = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.payment_request",
        Vec::new(),
        body.to_body().unwrap(),
    );
    let request = RequestRef {
        payee: w.bob_id(),
        request_hash: paykit_lib::derive::message_hash(plaintext.json()),
    };
    (plaintext, request)
}

/// Alice's wallet and bob's shop, and his request of `draft`, which her inbox accepts only
/// `after_ms` later, as a copy sent again; `moved` whether records of hers were moved. The
/// wallet hasn't read it.
async fn sent_again(
    w: &World,
    draft: RequestDraft,
    after_ms: u64,
    moved: bool,
) -> (Paykit, Paykit, RequestRef) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    if moved {
        moved_some(&mut wallet, Collection::PayerHistory).await;
    }
    let (plaintext, request) = signed(w, draft);
    w.clock.advance_ms(after_ms);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &plaintext);
    (wallet, shop, request)
}

/// Go on to `at_ms`, more than a certificate's life ahead of the start, with the certificates
/// of alice's `wallet` and bob's `shop` renewed on the way.
async fn go_on_to(w: &World, wallet: &mut Paykit, shop: &mut Paykit, at_ms: u64) {
    w.clock.advance_ms(200 * DAY_MS);
    let payer = AppScopes::new().pay().build().unwrap();
    let payee = AppScopes::new().request().build().unwrap();
    for (signer, name, app, scopes) in [
        (&w.alice, "wallet", &mut *wallet, &payer),
        (&w.bob, "shop", &mut *shop, &payee),
    ] {
        let old = app.app().cert().clone();
        let renewed = crate::certificate::renew_for(w, signer, name, app.app_id(), scopes, 1_000);
        app.receive(None).await.unwrap();
        crate::certificate::list_for(signer, app.app_id(), &old, &renewed);
        app.receive(None).await.unwrap();
        assert_eq!(app.app().cert().hash(), renewed.hash());
    }
    w.clock.set_ms(at_ms);
    crate::common::finish_listing(wallet).await;
    crate::common::finish_listing(shop).await;
}

/// The one-time draft these tests request.
fn one_time(w: &World) -> RequestDraft {
    draft("1", w.clock.now_ms())
}

type Paid = paykit_sdk::Result<PayOutcome>;

async fn pay(wallet: &mut Paykit, request: &RequestRef, options: PayOptions) -> Paid {
    Box::pin(wallet.pay_request(request, options)).await.outcome
}

fn is_paid(paid: &Paid) -> bool {
    matches!(paid, Ok(PayOutcome::Paid { .. }))
}

/// The occurrences these tests judge by the claim: whether records were moved, how long after
/// the request was made, and whether its user is told that it may already be paid.
const BY_THE_CLAIM: [(bool, u64, bool); 3] = [
    (true, CLAIM_KEPT_MS, true),
    (true, CLAIM_KEPT_MS - 1, false),
    (false, CLAIM_KEPT_MS, false),
];

#[tokio::test]
async fn test_not_here_old_request_is_opened_for_payment_by_hand_only() {
    for (moved, after_ms, manual_only) in [
        (true, MOVED_AFTER_MS, true),
        (true, MOVED_AFTER_MS - 1, false),
        (false, 2 * MOVED_AFTER_MS, false),
    ] {
        let w = World::new();
        let (mut wallet, _shop, request) = sent_again(&w, one_time(&w), after_ms, moved).await;
        wallet.receive(None).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Open);
        assert_eq!(shown.manual_only, manual_only, "{moved} {after_ms}");
        // By hand its claim decides: the service holds none, so nobody attempted it.
        let paid = pay(&mut wallet, &request, PayOptions::default()).await;
        assert!(is_paid(&paid), "{paid:?}");
    }
}

#[tokio::test]
async fn test_not_here_old_request_is_paid_over_the_doubt_once_no_claim_can_tell() {
    for (moved, at, doubtful) in BY_THE_CLAIM {
        let w = World::new();
        let (mut wallet, mut shop, request) =
            sent_again(&w, one_time(&w), MOVED_AFTER_MS, moved).await;
        wallet.receive(None).await.unwrap();
        let created = as_listed(&wallet, &request).await.created_at_ms;
        go_on_to(&w, &mut wallet, &mut shop, created + at).await;
        let shown = as_listed(&wallet, &request).await;
        let mut paid = pay(&mut wallet, &request, PayOptions::default()).await;
        if doubtful {
            assert_eq!(shown.status, RequestStatus::MayBePaid);
            let doubt = doubt_of(&paid);
            assert!(doubt.unverified_history && doubt.before_loss.is_none());
            let over = PayOptions::default().with_may_be_paid_confirmed(doubt);
            paid = pay(&mut wallet, &request, over).await;
        } else {
            assert_eq!(shown.status, RequestStatus::Open, "{moved} {at}");
        }
        assert!(is_paid(&paid), "{moved} {at}: {paid:?}");
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Paid);
    }
}

#[tokio::test]
async fn test_not_here_a_request_that_grew_old_here_is_paid_as_ever() {
    // Read in time, so its record was there from the start, whatever was moved since.
    let w = World::new();
    let (mut wallet, mut shop, request) = sent_again(&w, one_time(&w), 0, true).await;
    wallet.receive(None).await.unwrap();
    let created = as_listed(&wallet, &request).await.created_at_ms;
    go_on_to(&w, &mut wallet, &mut shop, created + CLAIM_KEPT_MS).await;
    let shown = as_listed(&wallet, &request).await;
    assert_eq!(shown.status, RequestStatus::Open);
    assert!(!shown.manual_only);
    let paid = pay(&mut wallet, &request, PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
}

#[tokio::test]
async fn test_not_here_old_request_paid_before_is_refused_by_its_claim() {
    // Another own app paid the request, and its record is gone from the Dispatch. The copy
    // sent again opens a new record, and the claim still says that it was paid.
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let (plaintext, request) = signed(&w, one_time(&w));
    w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &plaintext);
    phone.receive(None).await.unwrap();
    let paid = pay(&mut phone, &request, PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
    let record = as_listed(&phone, &request).await.record;
    w.alice.dispatch().drop_record(&record).unwrap();
    w.clock.advance_ms(MOVED_AFTER_MS);
    let mut wallet = w.wallet("wallet").await;
    moved_some(&mut wallet, Collection::PayerHistory).await;
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &plaintext);
    wallet.receive(None).await.unwrap();
    assert!(as_listed(&wallet, &request).await.manual_only);
    let refused = pay(&mut wallet, &request, PayOptions::default()).await;
    let refused = refused.as_ref().err().and_then(PaykitError::refusal);
    assert_eq!(refused, Some(&Refusal::AlreadyPaid));
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_not_here_old_request_written_later_is_paid_only_by_hand() {
    // Its first read can't write the record, so it is stored and written by a later one: shown
    // the same before, and opened with the same mark.
    for moved in [true, false] {
        let w = World::new();
        let (mut wallet, _shop, request) =
            sent_again(&w, one_time(&w), MOVED_AFTER_MS, moved).await;
        refuse_writes(&w.alice, 2);
        wallet.receive(None).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Unrecorded);
        assert_eq!(shown.manual_only, moved);
        wallet.receive(None).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Open);
        let record = request_record(&w, &wallet, &request).await;
        assert_eq!(record.manual_only, moved);
    }
}

#[tokio::test]
async fn test_not_here_old_subscription_is_never_paid_automatically() {
    for moved in [true, false] {
        let w = World::new();
        // Accepted on day 32, in February.
        let after_ms = MOVED_AFTER_MS + 2 * DAY_MS;
        let (mut wallet, _shop, request) = sent_again(&w, monthly(), after_ms, moved).await;
        wallet.receive(None).await.unwrap();
        wallet.accept_subscription(&request).await.unwrap();
        let paid = by_policy(&mut wallet, &request, february()).await;
        if moved {
            let refused = paid.as_ref().err().and_then(PaykitError::refusal);
            assert!(matches!(refused, Some(Refusal::ManualOnly)), "{paid:?}");
        } else {
            assert!(is_paid(&paid), "{paid:?}");
        }
    }
}

/// Alice's subscription of day 0, on day 75, in March: January's date is more than 30 days
/// back, February's 16. `payer` and `payee`: whether records of that side were moved.
async fn on_day_75(w: &World, payer: bool, payee: bool) -> (Paykit, Paykit, RequestRef, [u8; 32]) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, sale) = subscribed_to(w, &mut shop, &mut wallet, monthly()).await;
    if payer {
        moved_some(&mut wallet, Collection::PayerHistory).await;
    }
    if payee {
        moved_some(&mut shop, Collection::PayeeHistory).await;
    }
    w.clock.advance_ms(75 * DAY_MS);
    wallet.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    (wallet, shop, request, sale)
}

#[tokio::test]
async fn test_not_here_later_periods_are_paid_as_ever() {
    // The age of the subscription's request decides nothing for a period, and by hand the
    // claim of an old one still decides.
    let w = World::new();
    let (mut wallet, _shop, request, _) = on_day_75(&w, true, false).await;
    let paid = by_policy(&mut wallet, &request, march()).await;
    assert!(is_paid(&paid), "{paid:?}");
    for period in [january(), february()] {
        let paid = by_user(&mut wallet, &request, period, PayOptions::default()).await;
        assert!(is_paid(&paid), "{paid:?}");
    }
}

/// Alice's subscription of day 0 in January, `at` after its request was made; `moved` whether
/// records of hers were moved.
async fn long_after(w: &World, at: u64, moved: bool) -> (Paykit, RequestRef) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, _) = subscribed_to(w, &mut shop, &mut wallet, monthly()).await;
    if moved {
        moved_some(&mut wallet, Collection::PayerHistory).await;
    }
    let created = as_listed(&wallet, &request).await.created_at_ms;
    go_on_to(w, &mut wallet, &mut shop, created + at).await;
    (wallet, request)
}

#[tokio::test]
async fn test_not_here_old_period_is_paid_over_the_doubt_once_no_claim_can_tell() {
    for (moved, at, doubtful) in BY_THE_CLAIM {
        let w = World::new();
        let (mut wallet, request) = long_after(&w, at, moved).await;
        let mut paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
        if doubtful {
            let doubt = doubt_of(&paid);
            assert!(doubt.unverified_history && doubt.before_loss.is_none());
            let over = PayOptions::default().with_may_be_paid_confirmed(doubt);
            paid = by_user(&mut wallet, &request, january(), over).await;
        }
        assert!(is_paid(&paid), "{moved} {at}: {paid:?}");
    }
}

#[tokio::test]
async fn test_not_here_old_attempted_period_is_shown_as_maybe_paid() {
    for (moved, at, doubtful) in BY_THE_CLAIM {
        let w = World::new();
        let (mut wallet, request) = long_after(&w, at, moved).await;
        // Another own app attempted January; its record isn't here.
        let mut record = request_record(&w, &wallet, &request).await;
        record.attempted_periods = vec![january().start_secs()];
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        write_payer_record(&mut wallet, &natural, &record).await;
        let shown = as_listed(&wallet, &request).await;
        let maybe: Vec<_> = shown.periods.iter().map(|p| p.may_be_paid).collect();
        let expected = if doubtful { vec![true] } else { vec![] };
        assert_eq!(maybe, expected, "{moved} {at}");
    }
}

#[tokio::test]
async fn test_not_here_details_of_an_old_period_open_it_for_payment_by_hand() {
    // Whether the read of the details writes the record, or a later one does.
    for (moved, later) in [(true, false), (true, true), (false, false), (false, true)] {
        let w = World::new();
        let (mut wallet, mut shop, request, sale) = on_day_75(&w, moved, false).await;
        let until = w.clock.now_ms() + DAY_MS;
        let details = details(january(), "lnbc1january", until);
        shop.send_period_details(&sale, details).await.unwrap();
        if later {
            refuse_writes(&w.alice, 2);
            wallet.receive(None).await.unwrap();
            let record = period_record(&w, &wallet, &request, january()).await;
            assert!(record.is_none(), "{moved}");
        }
        wallet.receive(None).await.unwrap();
        let record = period_record(&w, &wallet, &request, january()).await;
        assert_eq!(record.unwrap().manual_only, moved, "{later}");
        let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
        assert!(is_paid(&paid), "{paid:?}");
    }
}

#[tokio::test]
async fn test_not_here_payee_sends_no_details_for_an_old_period() {
    let w = World::new();
    let (_wallet, mut shop, _, sale) = on_day_75(&w, false, true).await;
    let until = w.clock.now_ms() + DAY_MS;
    let refused = shop
        .send_period_details(&sale, details(january(), "lnbc1january", until))
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::HeldForUser(_))),
        "{refused:?}"
    );
    // A period that isn't old takes them.
    shop.send_period_details(&sale, details(february(), "lnbc1february", until))
        .await
        .unwrap();
}

/// How many Billing Periods `shop` shows of its one subscription, and how many proofs it keeps
/// before their record.
async fn periods_and_kept(shop: &Paykit) -> (usize, usize) {
    let shown = shop.payee_activity().await.unwrap();
    let kept = crate::stored::kept(shop, "pr/").await;
    (shown[0].periods.len(), kept.len())
}

#[tokio::test]
async fn test_not_here_payee_keeps_the_proof_of_an_old_period() {
    for moved in [true, false] {
        let w = World::new();
        let (mut wallet, mut shop, request, _) = on_day_75(&w, false, moved).await;
        let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
        assert!(is_paid(&paid), "{paid:?}");
        // Again at the next receive, whose later write judges it the same.
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
            let expected = if moved { (0, 1) } else { (1, 0) };
            assert_eq!(periods_and_kept(&shop).await, expected, "{moved}");
        }
    }
}

#[tokio::test]
async fn test_not_here_payee_keeps_nothing_of_a_payment_credited_before_its_move() {
    for (moved, marked) in [(true, true), (true, false), (false, true)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (attempt, _) = crate::waiting_proofs::alice_may_open(&w, &mut wallet, &mut shop).await;
        if moved {
            moved_some(&mut shop, Collection::PayeeHistory).await;
        }
        if marked {
            crate::waiting_proofs::mark_credited(&w, &mut shop, attempt).await;
        }
        shop.receive(None).await.unwrap();
        let opened = shop.payee_activity().await.unwrap().len();
        assert_eq!(opened, usize::from(!(moved && marked)), "{moved} {marked}");
        assert!(shop.waiting_proofs().await.unwrap().is_empty());
        assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
        let given_up = paykit_sdk::NoticeKind::MessageGivenUp;
        let notices = shop.notices().await.unwrap();
        assert!(notices.iter().all(|n| n.kind != given_up), "{notices:?}");
    }
}

/// Whether `wallet` holds bob's list of `shop` back, or uses it: `(held, record)`.
async fn list_held_or_placed(wallet: &Paykit, shop: &Paykit) -> (bool, bool) {
    let lists = Collection::PaymentLists;
    let target = RecordTarget::new(
        DispatchCollection::new(lists.name(), lists.fixed_policy()),
        &natural_key::payment_list(&shop.identity(), &shop.app_id()),
    );
    let key = wallet.app().record_key(&target).unwrap();
    let record = wallet.app().shared_record(&key).await.unwrap();
    let held = wallet.held_lists().await.unwrap();
    (!held.is_empty(), record.is_some())
}

#[tokio::test]
async fn test_not_here_old_list_is_held_for_a_newer_one() {
    for (moved, after_ms) in [
        (true, MOVED_AFTER_MS),
        (true, MOVED_AFTER_MS - 1),
        (false, MOVED_AFTER_MS),
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        if moved {
            moved_some(&mut wallet, Collection::PayerHistory).await;
        }
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        w.clock.advance_ms(after_ms);
        let held = moved && after_ms == MOVED_AFTER_MS;
        // Again at the next receive, which places a list it can.
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
            let shown = list_held_or_placed(&wallet, &shop).await;
            assert_eq!(shown, (held, !held), "{moved} {after_ms}");
        }
    }
}

#[tokio::test]
async fn test_not_here_old_list_waits_while_the_history_record_may_be_missing() {
    // Entries were deleted before the wallet read them, so its copy may lack the history
    // record until it has listed the records again: an old list waits for that, and a younger
    // one doesn't.
    for (after_ms, waits) in [(MOVED_AFTER_MS, true), (MOVED_AFTER_MS - 1, false)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        crate::allowances::missed_and_listing_fails(&w, &wallet);
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        w.clock.advance_ms(after_ms);
        let got = wallet.receive(None).await.unwrap();
        assert!(got.records_unlisted.is_some(), "{got:?}");
        let shown = list_held_or_placed(&wallet, &shop).await;
        assert_eq!(shown, (waits, !waits), "{after_ms}");
        crate::common::finish_listing(&mut wallet).await;
        wallet.receive(None).await.unwrap();
        let shown = list_held_or_placed(&wallet, &shop).await;
        assert_eq!(shown, (false, true), "{after_ms}");
    }
}

#[tokio::test]
async fn test_not_here_a_history_record_that_does_not_read_counts() {
    // Whatever it holds, records were moved.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let history = Collection::PayerHistory;
    let target = RecordTarget::new(
        DispatchCollection::new(history.name(), history.fixed_policy()),
        &natural_key::history(&w.alice_id()),
    );
    Box::pin(write_record(&mut wallet, &target, Some(b"{}"))).await;
    let (plaintext, request) = signed(&w, one_time(&w));
    w.clock.advance_ms(MOVED_AFTER_MS);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &plaintext);
    wallet.receive(None).await.unwrap();
    assert!(as_listed(&wallet, &request).await.manual_only);
}
