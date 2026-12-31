//! Two payer apps of one identity (Paykit spec 7.1, 8.5): both receive the request, exactly
//! one pays, and the other shows "being handled by your other wallet", then "Paid" only after
//! SETTLED.

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{PayOptions, PayOutcome, Refusal, RequestStatus};
use pubky_dispatch_client::clock::Clock;

use crate::common::{draft, inject_raw_value, pay_hanging, received_request, request_from, World};

#[tokio::test]
async fn test_wallets_race_and_exactly_one_pays() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    assert_eq!(
        phone.request(&request).await.unwrap().status,
        RequestStatus::Open
    );

    // The wallet's payment is in flight.
    let attempt_id = pay_hanging(&w, &mut wallet, &request).await;

    // The phone sees the claim and makes no attempt.
    let refused = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::BeingHandledByOtherWallet));
    phone.receive(None).await.unwrap();
    assert_eq!(
        crate::common::as_listed(&phone, &request).await.status,
        RequestStatus::BeingHandledByOtherWallet
    );

    // "Paid" only after SETTLED.
    w.rail.settle(&attempt_id, true);
    wallet.resume_payments().await.unwrap();
    phone.receive(None).await.unwrap();
    assert_eq!(
        crate::common::as_listed(&phone, &request).await.status,
        RequestStatus::Paid
    );
    let refused = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid));
    assert_eq!(w.rail.all_executions().len(), 1);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_wallets_one_rejects_the_other_cannot_pay() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();

    // The phone still holds the request record as it was: the wallet's rejection changed
    // it, so the phone's attempt, conditioned on the version it read, fails, and the record
    // read again says why.
    wallet.reject_request(&request, None).await.unwrap();
    let raced = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(raced.refusal(), Some(&Refusal::Rejected));
    phone.receive(None).await.unwrap();
    let refused = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Rejected));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_wallets_payment_crossing_the_others_rejection_past_the_deadline_shows_it() {
    // The phone rejects the request; past the request's deadline, the wallet, which still
    // holds the record as it was and last heard from its Dispatch before the deadline, pays
    // it. Its attempt is refused with `409`, answered past the deadline: the record the
    // Dispatch holds says the request was rejected, as its status does, and that comes first.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    phone.reject_request(&request, None).await.unwrap();
    w.clock.advance_ms(25 * crate::common::HOUR_MS);
    let raced = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(raced.refusal(), Some(&Refusal::Rejected), "{raced:?}");
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Rejected
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_wallets_payment_past_the_deadline_shows_the_others_open_attempt() {
    // The phone's payment is in flight when the request's deadline passes. The wallet, which
    // has heard from its Dispatch since, pays: the claim it reads shows the phone's open
    // attempt, and that is what it answers, not that the deadline passed. The phone's attempt
    // carries an orphan age of two days, so it is still live, not orphaned, 25 hours on.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let outcome = phone
        .pay_request(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    w.clock.advance_ms(25 * crate::common::HOUR_MS);
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::BeingHandledByOtherWallet),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_wallets_payment_past_the_deadline_shows_the_others_orphaned_attempt() {
    // As above, but the phone's attempt has its default orphan age, so 25 hours on it is
    // orphaned: the wallet answers that the request may already be paid, with no doubt to
    // confirm, not that the deadline passed (Paykit spec 7.1, 7.3). Once the attempt is
    // reconciled and the doubt it leaves is confirmed, the deadline refuses the payment.
    let w = World::new();
    let (mut wallet, request, attempt, obligation) =
        the_phone_hangs_for(&w, 25 * crate::common::HOUR_MS).await;
    // The orphaned attempt is shown before the deadline: the request may be paid, not
    // expired.
    assert_eq!(
        crate::common::as_listed(&wallet, &request).await.status,
        RequestStatus::MayBePaid
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_may_be_paid_with_no_doubt(&refused);
    wallet
        .resolve_attempt(
            &obligation,
            attempt,
            paykit_sdk::Resolution::Unknown,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    let doubt = doubt_of(
        &wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err(),
    );
    let refused = wallet
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::DeadlinePassed),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// What the Dispatch's `409` to the wallet's attempt carries, and what follows it.
enum Crossing {
    /// The claim, in `state`, with another app's attempt, which the Dispatch shows orphaned
    /// when the flag is set.
    Claim(pubky_dispatch_core::claims::ClaimStatus, bool),
    /// No claim; then the request record can't be read again.
    RecordUnreadable,
    /// No claim; then the Dispatch holds no request record (`404`), though the wallet keeps
    /// its copy.
    RecordNotFound,
    /// No claim; then the Dispatch answers for the request record as it stood before it held
    /// one, which says nothing of the record now.
    RecordFromBefore,
    /// No claim; another own app wrote the request record over with a value the wallet
    /// refuses, keeping its copy.
    RecordRefused,
}

/// Alice's wallet holds bob's request; its copy of bob's `identity.json` is old, so the
/// check before the attempt reads it again, and that read takes 25 hours: past the request's
/// deadline. The Dispatch then answers the attempt's batch with `409`, as `crossing` says, at
/// its own time. Returns the wallet's error.
async fn attempt_answered_past_the_deadline(crossing: Crossing) -> paykit_sdk::PaykitError {
    use pubky_dispatch_client::testing::Fault;
    use pubky_dispatch_core::claims::{AttemptView, ClaimView, Outcome};
    use std::sync::Arc;
    let w = World::new();
    let base = crate::common::store();
    let wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let before = w.alice.dispatch().tip_seq();
    let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
    let reads = Arc::new(crate::common::ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut wallet = w
        .load_with_homeserver(
            &w.alice,
            Arc::clone(&base),
            app_id,
            Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>,
        )
        .await;
    wallet.receive(None).await.unwrap();
    if let Crossing::RecordRefused = crossing {
        let mut phone = w.wallet("phone").await;
        phone.receive(None).await.unwrap();
        crate::outcome_record::phone_writes(
            &mut phone,
            &request,
            Some(crate::outcome_record::INVALID),
        )
        .await;
    }
    w.clock.advance_ms(11 * 60_000);
    reads.then(w.alice_id(), 0, false);
    reads.then(w.bob_id(), 25 * crate::common::HOUR_MS, false);
    let current = match crossing {
        Crossing::Claim(status, orphaned) => {
            let attempt_id = [9; 16];
            let other = [7; 16];
            let view = ClaimView {
                claim_key: [0; 32],
                status,
                owner: (status == pubky_dispatch_core::claims::ClaimStatus::Attempting)
                    .then_some(other),
                attempt_id: (status == pubky_dispatch_core::claims::ClaimStatus::Attempting)
                    .then_some(attempt_id),
                step: 2,
                attempts: vec![AttemptView {
                    attempt_id,
                    owner: other,
                    outcome: if status == pubky_dispatch_core::claims::ClaimStatus::Settled {
                        Outcome::Done
                    } else {
                        Outcome::Open
                    },
                    opened_at: now,
                    // Longer than the wait before the answer: only `orphaned` says so here.
                    orphan_after: 7 * 86_400,
                    orphaned,
                    possibly_duplicate: false,
                    duplicate: false,
                    resolved_by: (status == pubky_dispatch_core::claims::ClaimStatus::Settled)
                        .then_some(other),
                }],
                tombstone: false,
                deadline: None,
                divergent: false,
                next_possibly_duplicate: false,
                rebuilt: false,
            };
            serde_json::json!({ "claim": view.to_value() })
        }
        Crossing::RecordUnreadable
        | Crossing::RecordNotFound
        | Crossing::RecordFromBefore
        | Crossing::RecordRefused => serde_json::Value::Null,
    };
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::Conflict,
        current,
    });
    if let Crossing::RecordUnreadable = crossing {
        w.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/records/".into(),
            after: 0,
        });
    }
    if let Crossing::RecordFromBefore = crossing {
        let key = wallet
            .app()
            .record_key(&crate::outcome_record::payer_record(&request))
            .unwrap();
        w.alice.dispatch().drop_record(&key).unwrap();
        w.alice.dispatch().fail_next(Fault::Head {
            path: "/records/".into(),
            at: Some(before),
            forked: false,
        });
    }
    if let Crossing::RecordNotFound = crossing {
        w.alice.dispatch().fail_next(Fault::Error {
            path: "/records/".into(),
            code: pubky_dispatch_core::http::ErrorCode::NotFound,
            current: serde_json::Value::Null,
        });
    }
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(w.rail.all_executions().is_empty());
    error
}

#[tokio::test]
async fn test_wallets_attempt_conflict_past_the_deadline_shows_the_claim() {
    // The `409` carries the claim: another wallet's open attempt, or the payment made. That
    // is the answer, though the Dispatch answered past the deadline.
    use pubky_dispatch_core::claims::ClaimStatus;
    for (status, expected) in [
        (ClaimStatus::Attempting, Refusal::BeingHandledByOtherWallet),
        (ClaimStatus::Settled, Refusal::AlreadyPaid),
    ] {
        let error = attempt_answered_past_the_deadline(Crossing::Claim(status, false)).await;
        assert_eq!(error.refusal(), Some(&expected), "{status:?}: {error:?}");
    }
}

#[tokio::test]
async fn test_wallets_attempt_conflict_past_the_deadline_shows_the_others_orphaned_attempt() {
    // The `409` carries the claim with another wallet's attempt open and orphaned: the
    // request may already be paid, with no doubt to confirm until the attempt is reconciled
    // (Paykit spec 7.1, 7.3), though the Dispatch answered past the deadline.
    use pubky_dispatch_core::claims::ClaimStatus;
    let error =
        attempt_answered_past_the_deadline(Crossing::Claim(ClaimStatus::Attempting, true)).await;
    assert_may_be_paid_with_no_doubt(&error);
}

#[tokio::test]
async fn test_wallets_attempt_conflict_past_the_deadline_with_the_record_unread_is_an_error() {
    // The `409` carries no claim, and the request record can't be read again: whether
    // another own app rejected the request meanwhile isn't known, so the read's failure is
    // the answer, never that the deadline passed.
    let error = attempt_answered_past_the_deadline(Crossing::RecordUnreadable).await;
    assert!(
        matches!(error.refusal(), Some(Refusal::DispatchUnavailable(_))),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_wallets_attempt_conflict_past_the_deadline_with_the_record_not_found_is_the_conflict()
{
    // The `409` carries no claim, and the Dispatch answers the record's read `404`: the copy
    // the wallet keeps shows nothing of the request now, so the conflict is the answer, not
    // that the deadline passed.
    let error = attempt_answered_past_the_deadline(Crossing::RecordNotFound).await;
    assert!(
        matches!(error, paykit_sdk::PaykitError::Conflict(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_wallets_attempt_conflict_past_the_deadline_over_an_answer_from_before_the_record() {
    // The record read again after the `409` answers as the Dispatch stood before the record: it
    // says nothing of it now, so the payment is made again later, as for a read that fails.
    let error = attempt_answered_past_the_deadline(Crossing::RecordFromBefore).await;
    assert!(
        matches!(error.refusal(), Some(Refusal::DispatchUnavailable(_))),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_wallets_attempt_conflict_past_the_deadline_with_a_newer_write_refused_is_the_conflict(
) {
    // Another own app wrote the request record over with a value the wallet refuses: the
    // copy it keeps is no evidence the request is still open, so the conflict is the
    // answer, not that the deadline passed.
    let error = attempt_answered_past_the_deadline(Crossing::RecordRefused).await;
    assert!(
        matches!(error, paykit_sdk::PaykitError::Conflict(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_wallets_payment_past_the_deadline_shows_the_payees_cancellation_placed_elsewhere() {
    // Bob cancelled the request before its deadline, and the phone placed it in the record;
    // the wallet still holds the record as it was. Past the deadline, the record read again
    // says the request was cancelled.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[phone.app_id()],
        "paykit.payment_request_cancellation",
        vec![request.request_hash],
        serde_json::Map::new(),
    );
    phone.receive(None).await.unwrap();
    assert_eq!(
        phone.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    w.clock.advance_ms(25 * crate::common::HOUR_MS);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled), "{refused:?}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_wallets_payment_past_the_deadline_over_a_record_gone_or_unreadable() {
    // The phone writes a value that doesn't read or the record of another request there; the
    // wallet keeps no mark of what it saw and holds the record as it was. Past the deadline,
    // the record read again shows no open request: a conflict, never that the deadline passed.
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    for write in ["invalid", "another"] {
        let w = World::new();
        let store = Arc::new(crate::outcome_record::NoSeenMarks::default());
        let mut wallet = w
            .wallet_on(
                "wallet",
                Arc::clone(&store) as Arc<dyn pubky_dispatch_client::store::StateStore>,
            )
            .await;
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        w.clock.advance_ms(1);
        let other = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        phone.receive(None).await.unwrap();
        store.armed.store(true, Ordering::SeqCst);
        match write {
            "invalid" => {
                crate::outcome_record::phone_writes(
                    &mut phone,
                    &request,
                    Some(crate::outcome_record::INVALID),
                )
                .await;
            }
            _ => {
                let target = crate::outcome_record::payer_record(&other);
                let held = phone.app_mut().read_record(&target).await.unwrap().unwrap();
                inject_raw_value(
                    &w.alice,
                    "phone",
                    &mut phone,
                    &crate::outcome_record::payer_record(&request),
                    held.content.value().unwrap(),
                )
                .await;
            }
        }
        w.clock.advance_ms(25 * crate::common::HOUR_MS);
        let error = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert!(
            matches!(error, paykit_sdk::PaykitError::Conflict(_)),
            "{write}: {error:?}"
        );
        assert!(w.rail.all_executions().is_empty());
    }
}

/// The doubt a refusal "may already be paid" shows the user.
fn doubt_of(refused: &paykit_sdk::PaykitError) -> paykit_sdk::PaymentDoubt {
    match refused.refusal() {
        Some(Refusal::MayBePaid {
            doubt: Some(doubt), ..
        }) => (**doubt).clone(),
        _ => panic!("not a doubt the user may pay over: {refused:?}"),
    }
}

/// The time after which an attempt opened now is orphaned, with a second to spare.
const PAST_ORPHAN_MS: u64 = 4201 * 1000;

#[tokio::test]
async fn test_wallets_confirmed_doubt_changed_since_refused_again() {
    // The phone's attempt turned `unknown`: the wallet's payment may already be paid, and
    // the user confirms that doubt. Before the wallet pays, the tablet makes an attempt
    // over the same doubt, which turns `unknown` too: the confirmed doubt isn't this one,
    // so the wallet is refused again with the new one, nothing paid. Confirmed in turn, it
    // pays.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut tablet = w.wallet("tablet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    for app in [&mut wallet, &mut phone, &mut tablet] {
        app.receive(None).await.unwrap();
    }
    w.rail.next(Behaviour::Hang);
    let first = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = phone.payments().await.unwrap()[0].obligation;
    w.clock.advance_ms(PAST_ORPHAN_MS);
    let confirmed = pubky_dispatch_client::app::UserConfirmed::new();
    wallet
        .resolve_attempt(
            &obligation,
            first,
            paykit_sdk::Resolution::Unknown,
            confirmed,
        )
        .await
        .unwrap();
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let seen = doubt_of(&refused);
    assert_eq!(seen.obligation, obligation);
    assert_eq!(seen.unknown, [first]);
    // The tablet pays over the same doubt; its attempt turns `unknown` too.
    tablet.receive(None).await.unwrap();
    let tablet_doubt = doubt_of(
        &tablet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err(),
    );
    w.rail.next(Behaviour::Hang);
    let second = tablet
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(tablet_doubt),
        )
        .await
        .outcome
        .unwrap()
        .attempt_id();
    w.clock.advance_ms(PAST_ORPHAN_MS);
    wallet.receive(None).await.unwrap();
    wallet
        .resolve_attempt(
            &obligation,
            second,
            paykit_sdk::Resolution::Unknown,
            confirmed,
        )
        .await
        .unwrap();
    let again = wallet
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(seen.clone()),
        )
        .await
        .outcome
        .unwrap_err();
    let now = doubt_of(&again);
    assert_ne!(now, seen);
    let mut both = vec![first, second];
    both.sort();
    assert_eq!(now.unknown, both);
    assert!(wallet.payments().await.unwrap().is_empty());
    let outcome = wallet
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(now),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_wallets_status_shows_the_records_cancellation_over_a_kept_open_attempt() {
    // The wallet keeps the claim with the phone's attempt open; bob then cancels the
    // request, and the wallet reads his cancellation. The request shows cancelled, as its
    // record says, not as being handled by the other wallet.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::BeingHandledByOtherWallet
    );
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
}

#[tokio::test]
async fn test_wallets_receipt_waits_for_its_proof_before_reading_an_unseen_claim() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let attempt_id = pay_hanging(&w, &mut wallet, &request).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;

    // The payer record does not yet hold the named proof. The receipt waits even
    // though the new wallet has never read the claim.
    let mut tablet = w.wallet("tablet").await;
    assert!(tablet
        .app()
        .claim_evidence(&obligation)
        .await
        .unwrap()
        .is_none());
    let receipt = w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[tablet.app_id()],
        "paykit.payment_receipt",
        vec![[9; 32], request.request_hash],
        paykit_lib::bodies::PaymentReceipt {
            attempt_id,
            billing_period: None,
            metadata: None,
            payment_reference: None,
        }
        .to_body(2)
        .unwrap(),
    );
    tablet.receive(None).await.unwrap();
    let kept = tablet.app().protocol_scan("paykit", b"pr/").await.unwrap();
    assert_eq!(kept.len(), 1);
    assert!(kept[0].0.ends_with(receipt.as_bytes()));
    let claim = tablet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.step, 1);
    assert_eq!(
        claim.view.attempt(&attempt_id.to_bytes()).unwrap().outcome,
        pubky_dispatch_core::claims::Outcome::Open
    );
}

/// Asserts that `refused` is "may already be paid" with no doubt the user may pay over.
#[track_caller]
fn assert_may_be_paid_with_no_doubt(refused: &paykit_sdk::PaykitError) {
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::MayBePaid { doubt: None, .. })
        ),
        "{refused:?}"
    );
}

/// The phone's payment of a request to Alice hangs, both wallets having received the
/// request. Returns the wallet, the phone, the request, the phone's attempt and its
/// obligation.
async fn the_phone_hangs(
    w: &World,
) -> (
    paykit_sdk::Paykit,
    paykit_sdk::Paykit,
    paykit_sdk::RequestRef,
    paykit_sdk::AttemptId,
    [u8; 32],
) {
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = phone.payments().await.unwrap()[0].obligation;
    (wallet, phone, request, attempt, obligation)
}

/// The phone's payment hangs, and the phone never comes back; the wallet hears from its
/// Dispatch `after_ms` later. Returns the wallet, the request, the phone's attempt and its
/// obligation.
async fn the_phone_hangs_for(
    w: &World,
    after_ms: u64,
) -> (
    paykit_sdk::Paykit,
    paykit_sdk::RequestRef,
    paykit_sdk::AttemptId,
    [u8; 32],
) {
    let (mut wallet, _phone, request, attempt, obligation) = the_phone_hangs(w).await;
    w.clock.advance_ms(after_ms);
    wallet.receive(None).await.unwrap();
    (wallet, request, attempt, obligation)
}

/// A second on, Alice's signer removes `app` from her `identity.json`, distrusted from
/// then; another second passes.
pub(crate) fn remove_from_alice(w: &World, app: [u8; 16]) {
    w.clock.advance_ms(1000);
    let now = w.clock.now_ms();
    w.alice
        .next_doc(|body| {
            body.apps.retain(|a| a.app_id != app);
            body.removed.push(pubky_dispatch_core::records::RemovedApp {
                app_id: app,
                distrust_from: now,
            });
        })
        .unwrap();
    w.clock.advance_ms(1000);
}

#[tokio::test]
async fn test_wallets_orphaned_attempt_of_the_other_shows_may_be_paid() {
    // Past its orphan age the phone's open attempt is orphaned: the request may already be
    // paid (Paykit spec 7.1), and the wallet shows that, not "being handled by your other
    // wallet", a state that would never clear. Paying is refused with no doubt to confirm,
    // as no new attempt is taken until the orphan is reconciled (Paykit spec 7.3), and
    // reconcile lists it.
    let w = World::new();
    let (mut wallet, request, attempt, obligation) = the_phone_hangs_for(&w, PAST_ORPHAN_MS).await;
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_may_be_paid_with_no_doubt(&refused);
    assert_eq!(w.rail.executions(&attempt), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
    let report = wallet.reconcile().await.unwrap();
    assert!(
        report
            .doubtful
            .iter()
            .any(|d| d.obligation == obligation && d.attempts == [attempt]),
        "{:?}",
        report.doubtful
    );
}

#[tokio::test]
async fn test_wallets_open_attempt_of_the_other_within_its_orphan_age_is_being_handled() {
    // Before its orphan age the phone's open attempt is live: the wallet shows it as being
    // handled by the other wallet, and refuses to pay for that.
    let w = World::new();
    let (mut wallet, request, attempt, _) = the_phone_hangs_for(&w, 4000 * 1000).await;
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::BeingHandledByOtherWallet
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::BeingHandledByOtherWallet),
        "{refused:?}"
    );
    assert_eq!(w.rail.executions(&attempt), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_wallets_open_attempt_of_a_removed_app_shows_may_be_paid() {
    // The phone's attempt hangs, well within its orphan age, and then the phone is removed
    // from the identity: its open attempt is orphaned at once (Dispatch spec 10.2), so the
    // wallet shows that the request may already be paid, and refuses to pay with no doubt
    // to confirm until the orphan is reconciled (Paykit spec 7.1, 7.3).
    let w = World::new();
    let (mut wallet, phone, request, attempt, _) = the_phone_hangs(&w).await;
    remove_from_alice(&w, phone.app_id());
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_may_be_paid_with_no_doubt(&refused);
    assert_eq!(w.rail.executions(&attempt), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_wallets_open_attempt_of_a_removed_app_reconciled_failed_then_deadline_refuses() {
    // The removed phone's orphaned attempt is listed by reconcile, and the user resolves it
    // `failed`, which an orphan whose owner isn't current allows (Paykit spec 7.3; Dispatch
    // spec 10.2). Another own app's `failed` attempt still leaves a doubt the user confirms
    // (Paykit spec 7.1); past the deadline, the confirmed payment is then refused as expired,
    // and nothing more is paid.
    let w = World::new();
    let (mut wallet, phone, request, attempt, obligation) = the_phone_hangs(&w).await;
    remove_from_alice(&w, phone.app_id());
    wallet.receive(None).await.unwrap();
    let report = wallet.reconcile().await.unwrap();
    assert!(
        report
            .doubtful
            .iter()
            .any(|d| d.obligation == obligation && d.attempts == [attempt]),
        "{:?}",
        report.doubtful
    );
    wallet
        .resolve_attempt(
            &obligation,
            attempt,
            paykit_sdk::Resolution::Failed,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.clock.advance_ms(25 * crate::common::HOUR_MS);
    wallet.receive(None).await.unwrap();
    let doubt = doubt_of(
        &wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err(),
    );
    assert_eq!(doubt.other_app_failed, [attempt], "{doubt:?}");
    let refused = wallet
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::DeadlinePassed),
        "{refused:?}"
    );
    assert_eq!(w.rail.executions(&attempt), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// The phone's payment hangs and the wallet hears of it at once, keeping the claim view
/// with the phone's attempt live. Returns the wallet, the phone, the request, the phone's
/// attempt and its obligation.
async fn the_wallet_sees_the_phone_hang(
    w: &World,
) -> (
    paykit_sdk::Paykit,
    paykit_sdk::Paykit,
    paykit_sdk::RequestRef,
    paykit_sdk::AttemptId,
    [u8; 32],
) {
    let (mut wallet, phone, request, attempt, obligation) = the_phone_hangs(w).await;
    wallet.receive(None).await.unwrap();
    assert!(!kept_view_shows_orphaned(&wallet, &obligation, attempt).await);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::BeingHandledByOtherWallet
    );
    (wallet, phone, request, attempt, obligation)
}

/// Whether the claim view the wallet keeps shows `attempt` orphaned.
async fn kept_view_shows_orphaned(
    wallet: &paykit_sdk::Paykit,
    obligation: &[u8; 32],
    attempt: paykit_sdk::AttemptId,
) -> bool {
    wallet
        .app()
        .claim_evidence(obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .orphaned
}

#[tokio::test]
async fn test_wallets_live_attempt_kept_past_its_orphan_age_shows_may_be_paid() {
    // The wallet keeps the claim view while the phone's attempt is live. Past the orphan
    // age, with nothing new to read, that kept view still shows the attempt live; its
    // orphan age has passed on the service time verified, so the request may already be
    // paid (Paykit spec 7.1, 7.3; Dispatch wire 6.8), before any payment re-reads the claim.
    let w = World::new();
    let (mut wallet, _phone, request, attempt, obligation) =
        the_wallet_sees_the_phone_hang(&w).await;
    w.clock.advance_ms(PAST_ORPHAN_MS);
    wallet.receive(None).await.unwrap();
    assert!(!kept_view_shows_orphaned(&wallet, &obligation, attempt).await);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_wallets_live_attempt_kept_before_its_app_is_removed_shows_may_be_paid() {
    // The wallet keeps the claim view while the phone's attempt is live, well within its
    // orphan age, and then the phone is removed from the identity. The kept view still
    // shows the attempt live, but the wallet's copy of the identity lists its owner as
    // removed, so it is orphaned (Dispatch spec 10.2): the request may already be paid, as
    // paying refuses (Paykit spec 7.1, 7.3).
    let w = World::new();
    let (mut wallet, phone, request, attempt, obligation) =
        the_wallet_sees_the_phone_hang(&w).await;
    remove_from_alice(&w, phone.app_id());
    wallet.receive(None).await.unwrap();
    assert!(!kept_view_shows_orphaned(&wallet, &obligation, attempt).await);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_may_be_paid_with_no_doubt(&refused);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_wallets_attempt_the_dispatch_shows_orphaned_alone_shows_may_be_paid() {
    // The Dispatch shows the phone's open attempt orphaned for a reason the wallet can't see
    // itself, such as a claim rebuilt from an upload (Dispatch spec 10.2; Dispatch wire 6.8):
    // the phone is still listed and the orphan age hasn't passed on the service time
    // verified, so only the kept view's flag says so. The request may already be paid
    // (Paykit spec 7.1, 7.3).
    use pubky_dispatch_client::testing::Fault;
    let w = World::new();
    let (mut wallet, _phone, request, attempt, obligation) =
        the_wallet_sees_the_phone_hang(&w).await;
    let mut view = wallet
        .app()
        .claim_evidence(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    view.attempts
        .iter_mut()
        .find(|a| a.attempt_id == attempt.to_bytes())
        .unwrap()
        .orphaned = true;
    w.alice.dispatch().fail_next(Fault::Replace {
        path: "claims/".into(),
        member: "claim".into(),
        value: view.to_value(),
    });
    wallet.app_mut().read_claim(&obligation).await.unwrap();
    assert!(kept_view_shows_orphaned(&wallet, &obligation, attempt).await);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_wallets_live_attempt_of_an_app_the_wallet_has_not_seen_join_is_being_handled() {
    // The wallet holds the request, and then the phone joins the identity and opens an
    // attempt that hangs, well within its orphan age. The wallet hasn't read the feed since,
    // so its copy of the identity doesn't list the phone yet. The attempt is still live, not
    // orphaned (Dispatch spec 10.2): paying is refused as being handled by the other wallet,
    // and the request shows the same (Paykit spec 7.1, 8.5).
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let mut phone = w.wallet("phone").await;
    phone.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    w.clock.advance_ms(1000);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::BeingHandledByOtherWallet),
        "{refused:?}"
    );
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::BeingHandledByOtherWallet
    );
    assert_eq!(w.rail.executions(&attempt), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_wallets_orphaned_attempt_of_the_other_on_a_period_shows_may_be_paid() {
    // The phone's automatic payment of January hangs past its orphan age: the period may
    // already be paid (Paykit spec 7.1), so the wallet's payment of it, by hand or by its
    // automatic policy, is refused with no doubt to confirm until the orphan is reconciled
    // (Paykit spec 7.3, 8.2), and nothing more is paid. The phone pays by policy, as a
    // payment by hand would mark the period manual only and stop the wallet's policy first
    // (Paykit spec 8.3).
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let january = crate::periods::january();
    let request = shop
        .send_request(
            w.alice_id(),
            crate::periods::monthly(pubky_dispatch_client::testing::START_MS, None),
        )
        .await
        .unwrap()
        .request
        .unwrap();
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    phone.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = phone
        .pay_period_automatically(&request, &january, paykit_sdk::PeriodPrice::RequestedAmount)
        .await
        .outcome
        .unwrap()
        .attempt_id();
    wallet.receive(None).await.unwrap();
    // The period may be paid while the phone pays it and once its attempt is orphaned, and
    // the wallet isn't the one paying it.
    let may_be_paid_elsewhere = async |wallet: &paykit_sdk::Paykit| {
        let shown = wallet.request(&request).await.unwrap().periods;
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(shown[0].may_be_paid && !shown[0].paid, "{shown:?}");
        assert!(!shown[0].being_paid_here, "{shown:?}");
    };
    may_be_paid_elsewhere(&wallet).await;
    w.clock.advance_ms(PAST_ORPHAN_MS);
    wallet.receive(None).await.unwrap();
    may_be_paid_elsewhere(&wallet).await;
    let by_hand = wallet
        .pay_period(&request, &january, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_may_be_paid_with_no_doubt(&by_hand);
    let automatic = wallet
        .pay_period_automatically(&request, &january, paykit_sdk::PeriodPrice::RequestedAmount)
        .await
        .outcome
        .unwrap_err();
    assert_may_be_paid_with_no_doubt(&automatic);
    assert_eq!(w.rail.executions(&attempt), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// Asserts that the claim view the wallet keeps holds `closed`, no longer open, beside
/// `live`, open and not orphaned.
async fn assert_kept_view_shows_closed_beside_live(
    wallet: &paykit_sdk::Paykit,
    obligation: &[u8; 32],
    closed: paykit_sdk::AttemptId,
    live: paykit_sdk::AttemptId,
) {
    use pubky_dispatch_core::claims::Outcome;
    let view = wallet
        .app()
        .claim_evidence(obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_ne!(
        view.attempt(&closed.to_bytes()).unwrap().outcome,
        Outcome::Open
    );
    let live = view.attempt(&live.to_bytes()).unwrap();
    assert_eq!(live.outcome, Outcome::Open);
    assert!(!live.orphaned);
}

#[tokio::test]
async fn test_wallets_failed_attempt_past_its_orphan_age_beside_a_live_one_is_being_handled() {
    // The phone's first payment fails, and its attempt is closed `failed`. Past that
    // attempt's orphan age, the phone pays again, and the new attempt hangs well within its
    // own. Only an open attempt can be orphaned (Dispatch spec 10.2; Dispatch wire 6.8): the
    // closed one's passed orphan age makes no doubt, so the wallet shows the live attempt
    // as being handled by the other wallet, as paying refuses (Paykit spec 7.1, 8.5).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let failed = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
    let failed = failed.attempt_id();
    let obligation = phone.payments().await.unwrap()[0].obligation;
    w.clock.advance_ms(PAST_ORPHAN_MS);
    w.rail.next(Behaviour::Hang);
    let live = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    wallet.receive(None).await.unwrap();
    assert_kept_view_shows_closed_beside_live(&wallet, &obligation, failed, live).await;
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::BeingHandledByOtherWallet
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::BeingHandledByOtherWallet),
        "{refused:?}"
    );
    assert_eq!(w.rail.executions(&failed), 0);
    assert_eq!(w.rail.executions(&live), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_wallets_failed_attempt_of_a_removed_app_beside_a_live_one_is_being_handled() {
    // The phone's payment fails, and its attempt is closed `failed`; the phone is then
    // removed from the identity. The tablet, confirming the doubt the phone's failure
    // leaves (Paykit spec 7.1), pays again, and its attempt hangs well within its orphan
    // age. Only an open attempt can be orphaned (Dispatch spec 10.2; Dispatch wire 6.8): the
    // closed attempt's removed owner makes no doubt, so the wallet shows the tablet's
    // attempt as being handled by the other wallet, as paying refuses (Paykit spec 7.1, 8.5).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut tablet = w.wallet("tablet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    for app in [&mut wallet, &mut phone, &mut tablet] {
        app.receive(None).await.unwrap();
    }
    w.rail.next(Behaviour::Fail);
    let failed = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
    let failed = failed.attempt_id();
    let obligation = phone.payments().await.unwrap()[0].obligation;
    remove_from_alice(&w, phone.app_id());
    tablet.receive(None).await.unwrap();
    let doubt = doubt_of(
        &tablet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err(),
    );
    w.rail.next(Behaviour::Hang);
    let live = tablet
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome
        .unwrap()
        .attempt_id();
    wallet.receive(None).await.unwrap();
    assert_kept_view_shows_closed_beside_live(&wallet, &obligation, failed, live).await;
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::BeingHandledByOtherWallet
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::BeingHandledByOtherWallet),
        "{refused:?}"
    );
    assert_eq!(w.rail.executions(&failed), 0);
    assert_eq!(w.rail.executions(&live), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_wallets_resolve_attempt_kept_batch_reports_resolved_and_acknowledges() {
    // When `resolve_attempt`'s batch is kept unanswered (`AppError::Kept`) and later applied
    // by `send_kept()`, `payment_outcomes()` and `payment_outcome()` derive `Resolved` from
    // the finished journal entry instead of exposing stale `Pending`, and acknowledging that
    // `Resolved` outcome clears it from `payment_outcomes()` (Paykit spec 7.2, 7.3).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let pending = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
    let attempt = pending.attempt_id();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    assert!(
        wallet
            .payment_outcomes()
            .await
            .unwrap()
            .iter()
            .any(|o| o.attempt_id() == attempt && matches!(o, PayOutcome::Pending { .. })),
        "unacknowledged Pending outcome should exist before resolution"
    );
    w.clock.advance_ms(25 * crate::common::HOUR_MS);
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::RateLimited,
            current: serde_json::Value::Null,
        });
    let kept = wallet
        .resolve_attempt(
            &obligation,
            attempt,
            paykit_sdk::Resolution::Unknown,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert!(kept.kept_batch().is_some(), "expected kept batch: {kept:?}");
    w.clock.advance_ms(crate::common::HOUR_MS);
    wallet.send_kept().await.unwrap();
    assert!(!wallet.kept_to_send(), "kept batch should have been sent");
    let remaining = wallet.payment_outcomes().await.unwrap();
    assert_eq!(
        remaining,
        vec![PayOutcome::resolved(attempt)],
        "applying the kept resolve_attempt batch must replace stale Pending with Resolved"
    );
    assert_eq!(
        wallet.payment_outcome(&attempt).await.unwrap(),
        Some(PayOutcome::resolved(attempt)),
    );
    wallet
        .acknowledge_payment_outcome(&PayOutcome::resolved(attempt))
        .await
        .unwrap();
    assert!(wallet.payment_outcomes().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_wallets_resolve_attempt_kept_batch_survives_journal_pruning() {
    // When a kept user-resolution batch finishes an attempt while `p/po/` still holds an
    // earlier `Pending` outcome (whether or not `Pending` was acknowledged), pruning the
    // finished journal entry must persist the derived `Resolved` outcome unacknowledged in
    // the same commit so neither `payment_outcome` nor `payment_outcomes` reverts to
    // `Pending` or drops the result (Paykit spec 7.2).
    for ack_pending in [false, true] {
        const DAY_MS: u64 = 24 * crate::common::HOUR_MS;
        let w = World::new();
        w.rail.set_declaration(
            paykit_sdk::RailDeclaration::new(
                paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
                paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
            )
            .with_history(true)
            .with_history_retention_ms(2 * DAY_MS),
        );
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let now = w.clock.now_ms();
        let request = request_from(
            &mut shop,
            w.alice_id(),
            draft("1", now).with_payment_deadline_ms(now + DAY_MS),
        )
        .await;
        wallet.receive(None).await.unwrap();
        w.rail.next(Behaviour::Hang);
        let pending = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
        let attempt = pending.attempt_id();
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        // Record running sighting in history, then forget history after resolution so
        // `prune_journal` can prune the finished entry past the 30-day window.
        let _ = wallet.resume_payments().await.unwrap();
        if ack_pending {
            wallet.acknowledge_payment_outcome(&pending).await.unwrap();
        }

        w.clock.advance_ms(25 * crate::common::HOUR_MS);
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::RateLimited,
                current: serde_json::Value::Null,
            });
        let kept = wallet
            .resolve_attempt(
                &obligation,
                attempt,
                paykit_sdk::Resolution::Unknown,
                pubky_dispatch_client::app::UserConfirmed::new(),
            )
            .await
            .unwrap_err();
        assert!(kept.kept_batch().is_some(), "expected kept batch: {kept:?}");
        w.clock.advance_ms(crate::common::HOUR_MS);
        wallet.send_kept().await.unwrap();
        w.rail
            .keep_handoff_answer(&attempt, paykit_sdk::rail::RailOutcome::Failed);
        w.rail.forget_history(&attempt);

        // Advance past the journal pruning bound while leaving `Resolved` unacknowledged.
        w.clock.advance_ms(32 * DAY_MS);
        wallet.receive(None).await.unwrap();
        wallet.resume_payments().await.unwrap();
        assert!(
            crate::local_state::held(&wallet, &format!("j/{}", attempt.to_text()))
                .await
                .is_none(),
            "finished journal entry should be pruned (ack_pending={ack_pending})"
        );
        assert_eq!(
            wallet.payment_outcome(&attempt).await.unwrap(),
            Some(PayOutcome::resolved(attempt)),
            "pruning must preserve Resolved in payment_outcome (ack_pending={ack_pending})"
        );
        assert_eq!(
            wallet.payment_outcomes().await.unwrap(),
            vec![PayOutcome::resolved(attempt)],
            "pruning must keep Resolved unacknowledged in payment_outcomes (ack_pending={ack_pending})"
        );
        wallet
            .acknowledge_payment_outcome(&PayOutcome::resolved(attempt))
            .await
            .unwrap();
        assert!(wallet.payment_outcomes().await.unwrap().is_empty());
    }
}
