//! The one pass of the payer's own records before an automatic handoff, and the judgment made
//! again on what it read once `Paying` is journaled (Paykit spec 7.2 step 1, "Handoff window";
//! 8.1; 14, "Payment checks").

use std::sync::{mpsc, Arc};

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{AppScopes, PayOptions, PayOutcome, Paykit, RequestRef, Stage};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::Fault;

use crate::common::{day_window, draft, request_from, ReadHook, World};
use crate::period_payments::{diverge_at_paying, natural_target, StageStore};
use crate::protected_records::inject_proved_delete;

const MINUTE_MS: u64 = 60_000;

/// Alice's wallet holding a one-time request of bob's, and her phone, which writes what the
/// wallet reads.
struct Received {
    w: Arc<World>,
    /// Hooks at the wallet's journal writes, and at its reads.
    stages: Arc<StageStore>,
    reads: Arc<ReadHook>,
    wallet: Paykit,
    phone: Option<Paykit>,
    request: RequestRef,
}

async fn received() -> Received {
    let w = Arc::new(World::new());
    let stages = Arc::new(StageStore::default());
    let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    let mut wallet = w
        .join_through(
            &w.alice,
            "wallet",
            AppScopes::new().pay().build().unwrap(),
            day_window(),
            stages.clone(),
            reads.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let phone = AppScopes::new().pay().manage_contacts().build().unwrap();
    let phone = w.join(&w.alice, "phone", phone).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(MINUTE_MS);
    Received {
        w,
        stages,
        reads,
        wallet,
        phone: Some(phone),
        request,
    }
}

impl Received {
    async fn pays(&mut self) -> PayOutcome {
        Box::pin(
            self.wallet
                .pay_request_automatically(&self.request, PayOptions::default()),
        )
        .await
        .outcome
        .unwrap()
    }

    fn record(&self) -> [u8; 32] {
        let natural = natural_key::request_record(&self.request.payee, &self.request.request_hash);
        let key = self.wallet.app().record_key(&natural_target(&natural));
        key.unwrap()
    }

    /// A part of the path of the wallet's read of the block floor.
    fn floor_path(&self) -> String {
        let floor = Collection::BlockFloor;
        let target = RecordTarget::new(
            DispatchCollection::new(floor.name(), floor.policy(None)),
            &natural_key::block_floor(&self.w.alice_id()),
        );
        records_path(&self.wallet.app().record_key(&target).unwrap())
    }

    /// The wallet's reads of the floor in the requests from line `from` on.
    fn floor_reads(&self, from: usize) -> usize {
        let path = self.floor_path();
        let log = self.w.router.log();
        let read = |line: &&String| line.starts_with("GET") && line.contains(&path);
        log[from..].iter().filter(read).count()
    }

    /// The payment was held: the method not called, and the attempt known unsubmitted.
    async fn assert_held(&self, outcome: &PayOutcome, case: &str) {
        assert!(
            matches!(outcome, PayOutcome::Pending { .. }),
            "{case}: {outcome:?}"
        );
        assert!(self.w.rail.all_pay_calls().is_empty(), "{case}");
        let payment = self.wallet.payments().await.unwrap().remove(0);
        assert_eq!(payment.stage, Stage::Attempted, "{case}");
    }

    fn assert_paid_once(&self, outcome: &PayOutcome, case: &str) {
        assert!(
            matches!(outcome, PayOutcome::Paid { .. }),
            "{case}: {outcome:?}"
        );
        assert_eq!(self.w.rail.pay_calls(&outcome.attempt_id()), 1, "{case}");
        assert_eq!(self.w.rail.all_executions().len(), 1, "{case}");
    }
}

pub(crate) fn records_path(key: &[u8; 32]) -> String {
    format!("/records/{}", pubky_dispatch_core::enc::b64(key))
}

/// Run `flow` to its end on a thread of its own: what another app does inside a hook.
pub(crate) fn aside<T, F>(flow: impl FnOnce() -> F + Send + 'static) -> T
where
    T: Send + 'static,
    F: std::future::Future<Output = T>,
{
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(flow())
    })
    .join()
    .unwrap()
}

#[tokio::test]
async fn test_handoff_reads_each_record_once_and_nothing_once_paying_starts() {
    let mut s = received().await;
    // The payment stays on its way, so no write of its outcome follows the call.
    s.w.rail.next(Behaviour::Hang);
    let (marks, seen) = mpsc::channel();
    let router = Arc::clone(&s.w.router);
    let (stages, mark) = (Arc::clone(&s.stages), marks.clone());
    s.stages.on_stage("attempted", move || {
        mark.send(router.log().len()).unwrap();
        stages.on_stage("paying", move || marks.send(router.log().len()).unwrap());
    });
    let outcome = s.pays().await;
    assert_eq!(s.w.rail.pay_calls(&outcome.attempt_id()), 1, "{outcome:?}");
    let (attempted, paying) = (seen.try_recv().unwrap(), seen.try_recv().unwrap());
    let log = s.w.router.log();
    let reads = &log[attempted..paying];
    let expected = [
        "/allow".to_owned(),
        records_path(&s.record()),
        s.floor_path(),
    ];
    // Asked at the same time, so in no order of theirs.
    assert_eq!(reads.len(), expected.len(), "{reads:?}");
    for path in &expected {
        let read = |line: &&String| line.starts_with("GET") && line.contains(path);
        assert_eq!(reads.iter().filter(read).count(), 1, "{path}: {reads:?}");
    }
    // Only the acceptance goes out after that, to bob.
    let to_bob = |line: &String| line.contains(" https://bob-dispatch.");
    assert!(log[paying..].iter().all(to_bob), "{:?}", &log[paying..]);
}

#[tokio::test]
async fn test_handoff_reads_a_floor_from_before_the_deny_list_again() {
    // An answer about the floor at an earlier head than the deny list's is read again, once;
    // still from before it, it holds the payment.
    for (case, stale, reads, paid) in [
        ("same head", 0, 1, true),
        ("later head", 0, 1, true),
        ("earlier head once", 1, 2, true),
        ("earlier head twice", 2, 2, false),
    ] {
        let mut s = received().await;
        let (dispatch, path) = (s.w.alice.dispatch().clone(), s.floor_path());
        let (earlier, carol) = (dispatch.tip_seq(), s.w.carol_id());
        let (marks, seen) = mpsc::channel();
        let (router, hook) = (Arc::clone(&s.w.router), Arc::clone(&s.reads));
        let mut phone = s.phone.take().unwrap();
        s.stages.on_stage("attempted", move || {
            marks.send(router.log().len()).unwrap();
            for _ in 0..stale {
                dispatch.fail_next(Fault::Head {
                    path: path.clone(),
                    at: Some(earlier),
                    forked: false,
                });
            }
            if case == "later head" {
                hook.after_read("/allow", move || {
                    aside(move || async move { phone.block(&carol).await.unwrap() });
                });
            }
        });
        let outcome = s.pays().await;
        assert_eq!(s.reads.fired(), case == "later head");
        let attempted = seen.try_recv().unwrap();
        assert_eq!(s.floor_reads(attempted), reads, "{case}");
        if paid {
            s.assert_paid_once(&outcome, case);
        } else {
            s.assert_held(&outcome, case).await;
        }
    }
}

#[tokio::test]
async fn test_handoff_reads_keep_a_deny_list_as_old_as_its_request() {
    // The floor's answer takes nine minutes and the deny list's none. Two minutes later the list
    // is more than ten minutes old, so a payment by hand reads it again.
    let mut s = received().await;
    let mut shop = s.w.labelled_shop("till", "till").await;
    let other = draft("2", s.w.clock.now_ms());
    let other = request_from(&mut shop, s.w.alice_id(), other).await;
    s.wallet.receive(None).await.unwrap();
    let (hook, path) = (Arc::clone(&s.reads), s.floor_path());
    let clock = Arc::clone(&s.w.clock);
    s.stages.on_stage("attempted", move || {
        hook.after_read(&path, move || clock.advance_ms(9 * MINUTE_MS));
    });
    // Too late for this payment.
    let options = PayOptions::default();
    let held = s.wallet.pay_request_automatically(&s.request, options);
    assert!(Box::pin(held).await.outcome.is_err());
    assert!(s.reads.fired());
    s.w.clock.advance_ms(2 * MINUTE_MS);
    let from = s.w.router.log().len();
    let paid = Box::pin(s.wallet.pay_request(&other, PayOptions::default())).await;
    let log = s.w.router.log();
    let read = |line: &String| line.starts_with("GET") && line.contains("/allow");
    assert!(log[from..].iter().any(read), "{:?}: {paid:?}", &log[from..]);
}

#[tokio::test]
async fn test_handoff_reads_no_floor_from_before_its_first_raise_as_none() {
    // The first answer about the floor finds none, at a head from before the deny list's: the
    // identity's first unblock has raised it since, past bob's request. Read again, it holds
    // the payment.
    let mut s = received().await;
    let (dispatch, path) = (s.w.alice.dispatch().clone(), s.floor_path());
    let (earlier, carol) = (dispatch.tip_seq(), s.w.carol_id());
    let hook = Arc::clone(&s.reads);
    let mut phone = s.phone.take().unwrap();
    s.stages.on_stage("attempted", move || {
        dispatch.fail_next(Fault::Head {
            path: path.clone(),
            at: Some(earlier),
            forked: false,
        });
        hook.after_read(&path, move || {
            aside(move || async move {
                phone.block(&carol).await.unwrap();
                phone.unblock(&carol).await.unwrap();
                let floors = phone.app().records_of(Collection::BlockFloor.name()).await;
                assert_eq!(floors.unwrap().len(), 1);
            });
        });
    });
    let outcome = s.pays().await;
    assert!(s.reads.fired());
    s.assert_held(&outcome, "first raise").await;
}

#[tokio::test]
async fn test_handoff_reads_take_no_floor_after_the_raise_an_unblock_shown_causes() {
    // An app that pays nothing unblocks carol and raises no floor. The deny list's answer shows
    // the unblock, so the wallet raises the identity's first floor, past bob's request, while the
    // floor's own answer, from before, finds none. That is no floor lost: the payment is held, with
    // no alarm.
    let mut s = received().await;
    let carol = s.w.carol_id();
    let contacts = AppScopes::new().manage_contacts().build().unwrap();
    let mut contacts = s.w.join(&s.w.alice, "contacts", contacts).await;
    contacts.block(&carol).await.unwrap();
    s.wallet.allow_list().await.unwrap();
    s.stages.on_stage("attempted", move || {
        aside(move || async move { contacts.unblock(&carol).await.unwrap() });
    });
    let outcome = s.pays().await;
    s.assert_held(&outcome, "own raise").await;
    let floors = s.wallet.app().records_of(Collection::BlockFloor.name());
    assert_eq!(floors.await.unwrap().len(), 1);
    assert!(s.wallet.app().alarm().is_none());
}

#[tokio::test]
async fn test_handoff_reads_a_deleted_request_record_not_as_none() {
    // Another own app deletes the request's record. The app keeps its copy, and a deleted
    // record isn't one that was never there: read so, it holds the payment. Deleted once the
    // records are read, it is too late for this payment.
    for stage in ["attempted", "paying"] {
        let mut s = received().await;
        let mut phone = s.phone.take().unwrap();
        let natural = natural_key::request_record(&s.request.payee, &s.request.request_hash);
        let w = Arc::clone(&s.w);
        s.stages.on_stage(stage, move || {
            aside(move || async move {
                phone.receive(None).await.unwrap();
                let target = natural_target(&natural);
                inject_proved_delete(&w.alice, &phone, &target, &natural, "pruner").await;
            });
        });
        let outcome = s.pays().await;
        assert!(s.stages.fired());
        if stage == "attempted" {
            s.assert_held(&outcome, stage).await;
        } else {
            assert_eq!(s.w.rail.pay_calls(&outcome.attempt_id()), 1, "{outcome:?}");
            assert_eq!(s.w.rail.all_executions().len(), 1);
        }
    }
}

#[tokio::test]
async fn test_handoff_reads_judged_again_once_paying_is_journaled() {
    // What the wallet holds turns while `Paying` is journaled: its copy of the request's
    // record is found divergent, gone, or doesn't open, or its own identity.json passes the
    // 60 s it is confirmed for. The judgment after that write holds the payment with no
    // request, and a later try pays once where nothing holds it any more.
    for turns in ["divergent", "gone", "unopened", "own identity"] {
        let mut s = received().await;
        let (record, app_id) = (s.record(), s.wallet.app_id());
        let (marks, seen) = mpsc::channel();
        let router = Arc::clone(&s.w.router);
        let (clock, disk) = (
            Arc::clone(&s.w.clock),
            Arc::clone(&s.stages) as Arc<dyn StateStore>,
        );
        if turns == "divergent" {
            diverge_at_paying(&s.stages, app_id, record);
        } else {
            s.stages.on_stage("paying", move || {
                marks.send(router.log().len()).unwrap();
                match turns {
                    "own identity" => clock.advance_ms(61_000),
                    turns => crate::divergent::edit_held(&disk, &app_id, &record, |row| {
                        if turns == "gone" {
                            row["gone"] = true.into();
                        } else {
                            row["content"] = "DoesNotOpen".into();
                        }
                    }),
                }
            });
        }
        let outcome = s.pays().await;
        assert!(s.stages.fired(), "{turns}");
        s.assert_held(&outcome, turns).await;
        if let Ok(paying) = seen.try_recv() {
            let log = s.w.router.log();
            assert_eq!(log[paying..], [] as [String; 0], "{turns}");
        }
        if turns == "own identity" {
            Box::pin(s.wallet.resume_payments()).await.unwrap();
            assert!(s.w.rail.all_pay_calls().is_empty());
            let paid = s.pays().await;
            s.assert_paid_once(&paid, turns);
        }
    }
}
