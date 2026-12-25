//! A list or withdrawal whose batch got no answer, and which the client no longer keeps: the
//! counter read again tells what goes in its place (Paykit spec 8.4.1, "A batch the client no
//! longer keeps").

use crate::blocked::renew_with_keys;
use crate::common::{
    first_client_read, inject_raw_value, receive_and_send, share_keys, store, ReadHook, World,
    HOUR_MS,
};
use crate::list_renewals::{break_counter, follow, moved};
use crate::publishing::{
    give_up_withdrawal, list_notices, lists_signed_to, offered, pays, target, unknown_list,
    version, Endpoints, HALF_LIFETIME_MS,
};
use paykit_lib::bodies::PRIVATE_LIST_MAX_AGE_MS;
use paykit_lib::records::ListPublicationRecord;
use paykit_lib::ListVersion;
use paykit_sdk::{
    AppScopes, HeldForUserReason, NotNowReason, Paykit, PaykitBackup, PaykitConfig, PaykitError,
    Refusal,
};
use pubky_dispatch_client::app::{KeptBatchDrop, KeptBatchStatus};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::Transport;
use pubky_dispatch_core::http::ErrorCode;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

/// Longer than the client keeps a batch to send again.
const PAST_KEEPING_MS: u64 = 31 * 24 * HOUR_MS;

/// A shop that can share a list with a payer. What the shop reads goes through `hook`.
struct Fixture {
    w: World,
    hook: Arc<ReadHook>,
    shop: Paykit,
    buyer: Paykit,
    payer: [u8; 32],
    /// The payer's counter in the first generation.
    key: [u8; 32],
    /// The list the payer holds from the start, if any.
    shared: Option<ListVersion>,
}

/// The lists an app sent the payer, each with its version and payloads; none in a withdrawal.
type Sent = Vec<(ListVersion, Vec<String>)>;

fn list(counter: u64, payload: &str) -> (ListVersion, Vec<String>) {
    (version(counter), vec![payload.to_owned()])
}

fn withdrawal(counter: u64) -> (ListVersion, Vec<String>) {
    (version(counter), Vec::new())
}

impl Fixture {
    async fn new() -> Self {
        let w = World::new();
        let buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let hook = Arc::new(ReadHook::new(Arc::clone(&w.router)));
        let mut shop = w
            .join_through(
                &w.bob,
                "shop",
                AppScopes::new().request().build().unwrap(),
                PaykitConfig::default(),
                store(),
                Arc::clone(&hook) as Arc<dyn Transport>,
            )
            .await;
        shop.app_mut().invite(&payer).await.unwrap();
        let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
        Self {
            w,
            hook,
            shop,
            buyer,
            payer,
            key,
            shared: None,
        }
    }

    /// The payer holds the shop's first list.
    async fn shared() -> Self {
        let mut f = Self::new().await;
        f.shop
            .publish_list_to(f.payer, offered("lno1shared"))
            .await
            .unwrap();
        f.buyer.receive(None).await.unwrap();
        f.shared = Some(version(1));
        f
    }

    /// The renewal of the shared list got no answer, whether or not the service applied it.
    async fn renewal_unanswered(applied: bool) -> Self {
        let mut f = Self::shared().await;
        f.w.clock.advance_ms(HALF_LIFETIME_MS + 1);
        f.lose_next(applied);
        f.shop.receive(None).await.unwrap();
        assert_eq!(f.writes(), 1 + usize::from(applied));
        assert_eq!(undecided(&f.shop).await.len(), 1);
        f
    }

    /// The next batch gets no answer.
    fn lose_next(&self, applied: bool) {
        let path = "/ops".to_owned();
        self.w.bob.dispatch().fail_next(if applied {
            Fault::LoseAnswer { path }
        } else {
            Fault::Unanswered { path, after: 0 }
        });
    }

    /// The client stops keeping the shop's unanswered batch, its outcome unknown.
    async fn outlast_the_batch(&mut self) {
        self.w.clock.advance_ms(PAST_KEEPING_MS);
        self.shop.app_mut().receive_and_look_up(None).await.unwrap();
        for id in undecided(&self.shop).await {
            let status = self.shop.app().kept_batch(id).await.unwrap();
            assert!(
                matches!(
                    status,
                    Some(KeptBatchStatus::Dropped {
                        reason: KeptBatchDrop::Uncertain,
                        ..
                    })
                ),
                "{status:?}"
            );
        }
    }

    /// The shop's app restored from `backup` on another phone, before Paykit's first receive
    /// there. The shop's own phone works on beside it.
    async fn restored(&mut self, backup: &PaykitBackup, through: Arc<dyn Transport>) -> Paykit {
        let mut env = self.w.env(&self.w.bob, store());
        env.transport = through;
        let mut other = Paykit::restore(
            env,
            PaykitConfig::default(),
            backup,
            self.w.rail.clone(),
            self.w.timer(),
        )
        .await
        .unwrap();
        first_client_read(&mut other).await;
        share_keys(&mut self.shop, &other).await;
        other
    }

    fn router(&self) -> Arc<dyn Transport> {
        Arc::clone(&self.w.router) as Arc<dyn Transport>
    }

    /// How many writes of the payer's first counter the service applied.
    fn writes(&self) -> usize {
        self.w.record_writes(&self.w.bob, &self.key)
    }

    /// What the shop sent the payer after the shared list, which the client forgets with time.
    async fn sent(&self) -> Sent {
        let mut sent = lists_signed_to(&self.shop, &self.payer).await;
        sent.retain(|(at, _)| Some(*at) > self.shared);
        sent
    }

    /// The counter of the current generation, as the shop holds it.
    async fn counter(&self) -> u64 {
        let app = self.shop.app();
        let at = target(&self.shop, &self.payer, app.own_identity().generation());
        let held = app.shared_record(&app.record_key(&at).unwrap()).await;
        let held = held.unwrap().unwrap();
        let counter = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
        counter.counter
    }

    async fn receives(&mut self, times: usize) {
        for _ in 0..times {
            receive_and_send(&mut self.shop).await;
        }
    }

    /// The payload the payer pays now from the list it holds, if it can pay.
    async fn paid(&mut self) -> Option<String> {
        self.buyer.receive(None).await.unwrap();
        if !pays(&self.w, &mut self.buyer).await {
            return None;
        }
        let selections = self.w.rail.selections();
        let (candidates, _) = selections.last().unwrap();
        Some(candidates[0].payload.as_str().to_owned())
    }
}

/// The batches of the publications the app keeps as undecided.
async fn undecided(app: &Paykit) -> Vec<[u8; 16]> {
    let held = app.app().protocol_scan("paykit", b"lp/").await.unwrap();
    held.iter()
        .flat_map(|(_, ids)| ids.as_chunks::<16>().0)
        .copied()
        .collect()
}

/// Let `app` receive and send right after the `nth` read of the counter `key` through `hook`,
/// before that read's answer arrives, and hand it back.
fn meanwhile(
    hook: &Arc<ReadHook>,
    key: &[u8; 32],
    nth: usize,
    mut app: Paykit,
) -> Receiver<Paykit> {
    let (done, back) = channel();
    let part = format!("records/{}", pubky_dispatch_core::enc::b64(key));
    let mut step: Box<dyn FnOnce() + Send> = Box::new(move || {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(receive_and_send(&mut app));
            done.send(app).unwrap();
        })
        .join()
        .unwrap();
    });
    for _ in 1..nth {
        let (again, part) = (Arc::clone(hook), part.clone());
        step = Box::new(move || again.after_read(&part, step));
    }
    hook.after_read(&part, step);
    back
}

fn single_use(payload: &str) -> Endpoints {
    let mut endpoints = offered(payload);
    for endpoint in endpoints.values_mut() {
        endpoint.single_use = true;
    }
    endpoints
}

/// The original never left the shop, so its set goes, a single-use one included.
#[tokio::test]
async fn test_undecided_first_list_goes_at_a_later_receive() {
    for (applied, set) in [
        (true, offered("lno1first")),
        (false, offered("lno1first")),
        (true, single_use("lno1first")),
        (false, single_use("lno1first")),
    ] {
        let mut f = Fixture::new().await;
        f.lose_next(applied);
        f.shop.publish_list_to(f.payer, set).await.unwrap_err();
        assert_eq!(f.writes(), usize::from(applied));
        f.outlast_the_batch().await;
        assert!(f.sent().await.is_empty());
        f.receives(1).await;
        assert!(undecided(&f.shop).await.is_empty());
        f.receives(2).await;
        let next = 1 + u64::from(applied);
        assert_eq!(f.sent().await, [list(next, "lno1first")]);
        assert_eq!(f.paid().await.as_deref(), Some("lno1first"));
    }
}

#[tokio::test]
async fn test_undecided_renewal_goes_once_in_place_of_the_original() {
    for applied in [true, false] {
        let mut f = Fixture::renewal_unanswered(applied).await;
        f.outlast_the_batch().await;
        f.receives(3).await;
        let next = 2 + u64::from(applied);
        assert_eq!(f.sent().await, [list(next, "lno1shared")]);
        assert!(undecided(&f.shop).await.is_empty());
        assert_eq!(f.paid().await.as_deref(), Some("lno1shared"));
    }
}

#[tokio::test]
async fn test_undecided_withdrawal_goes_at_a_later_receive() {
    for applied in [true, false] {
        let mut f = Fixture::shared().await;
        f.lose_next(applied);
        f.shop.withdraw_list_from(f.payer).await.unwrap_err();
        f.outlast_the_batch().await;
        f.receives(3).await;
        let next = 2 + u64::from(applied);
        assert_eq!(f.sent().await, [withdrawal(next)]);
        assert!(undecided(&f.shop).await.is_empty());
        assert_eq!(f.paid().await, None);
    }
}

/// A withdrawal sent again is the current choice too. Where the original never applied,
/// nothing can be paid any more by then, and none goes.
#[tokio::test]
async fn test_undecided_withdrawal_sent_again_goes_in_place_of_the_original() {
    for applied in [true, false] {
        let mut f = Fixture::shared().await;
        give_up_withdrawal(&mut f.shop, f.payer).await;
        receive_and_send(&mut f.shop).await;
        f.w.clock.advance_ms(HOUR_MS);
        f.lose_next(applied);
        f.shop.receive(None).await.unwrap();
        assert_eq!(undecided(&f.shop).await.len(), 1);
        f.outlast_the_batch().await;
        f.receives(3).await;
        let sent: Sent = applied.then(|| withdrawal(4)).into_iter().collect();
        assert_eq!(f.sent().await, sent);
        assert!(undecided(&f.shop).await.is_empty());
    }
}

/// Both phones keep the original as undecided and neither keeps its batch. The other phone's
/// withdrawal lands after the shop's `nth` read of the counter.
#[tokio::test]
async fn test_undecided_renewal_never_goes_above_a_withdrawal_that_applied_first() {
    for (applied, nth) in [(true, 1), (true, 2), (false, 1), (false, 2)] {
        let mut f = Fixture::renewal_unanswered(applied).await;
        let backup = f.shop.backup().await.unwrap();
        f.outlast_the_batch().await;
        let through = f.router();
        let other = f.restored(&backup, through).await;
        assert_eq!(undecided(&other).await.len(), 1);
        let back = meanwhile(&f.hook, &f.key, nth, other);
        f.shop.receive(None).await.unwrap();
        let other = back.try_recv().expect("the other phone's turn came");
        f.receives(3).await;
        let next = 2 + u64::from(applied);
        let case = format!("applied {applied}, read {nth}");
        assert_eq!(f.writes() as u64, next, "{case}");
        assert!(f.sent().await.is_empty(), "{case}");
        let theirs = lists_signed_to(&other, &f.payer).await;
        assert_eq!(theirs.last(), Some(&withdrawal(next)), "{case}");
        assert!(undecided(&f.shop).await.is_empty(), "{case}");
        assert!(undecided(&other).await.is_empty(), "{case}");
        assert_eq!(f.paid().await, None, "{case}");
    }
}

/// The other order: the shop's renewal takes the number, and the withdrawal the restore owes
/// takes the next one.
#[tokio::test]
async fn test_undecided_withdrawal_goes_above_a_renewal_that_applied_first() {
    for applied in [true, false] {
        let mut f = Fixture::renewal_unanswered(applied).await;
        let backup = f.shop.backup().await.unwrap();
        f.outlast_the_batch().await;
        let hook = Arc::new(ReadHook::new(Arc::clone(&f.w.router)));
        let mut other = f
            .restored(&backup, Arc::clone(&hook) as Arc<dyn Transport>)
            .await;
        let next = 2 + u64::from(applied);
        let back = meanwhile(&hook, &f.key, 2, f.shop);
        other.receive(None).await.unwrap();
        f.shop = back.try_recv().expect("the shop's turn came");
        assert_eq!(f.writes() as u64, next);
        let renewed = [list(next, "lno1shared")];
        assert_eq!(f.sent().await, renewed);
        let theirs = lists_signed_to(&other, &f.payer).await;
        assert!(theirs.iter().all(|(at, _)| *at < version(next)));
        receive_and_send(&mut other).await;
        f.receives(3).await;
        assert_eq!(f.writes() as u64, next + 1);
        assert_eq!(f.sent().await, renewed);
        let theirs = lists_signed_to(&other, &f.payer).await;
        assert_eq!(theirs.last(), Some(&withdrawal(next + 1)));
        assert_eq!(f.paid().await, None);
    }
}

/// The shop still keeps the batch and sends it after the other phone's withdrawal.
#[tokio::test]
async fn test_undecided_batch_sent_late_stays_below_a_withdrawal() {
    for applied in [true, false] {
        let mut f = Fixture::renewal_unanswered(applied).await;
        let backup = f.shop.backup().await.unwrap();
        let through = f.router();
        let mut other = f.restored(&backup, through).await;
        receive_and_send(&mut other).await;
        let next = 2 + u64::from(applied);
        assert_eq!(f.writes() as u64, next);
        f.receives(3).await;
        // Told as applied, the renewal goes with the lower number; refused, it never goes.
        let sent: Sent = applied.then(|| list(2, "lno1shared")).into_iter().collect();
        assert_eq!(f.sent().await, sent);
        assert_eq!(f.writes() as u64, next);
        let theirs = lists_signed_to(&other, &f.payer).await;
        assert_eq!(theirs.last(), Some(&withdrawal(next)));
        assert!(undecided(&f.shop).await.is_empty());
        assert_eq!(f.paid().await, None);
    }
}

/// What the shop sent once another phone's withdrawal overtook its changed list, whose write
/// was refused or, when `lost`, never answered.
async fn change_overtaken(lost: bool) -> Sent {
    let mut f = Fixture::shared().await;
    let backup = f.shop.backup().await.unwrap();
    let through = f.router();
    let mut other = f.restored(&backup, through).await;
    if lost {
        f.lose_next(false);
        f.shop
            .publish_list_to(f.payer, offered("lno1changed"))
            .await
            .unwrap_err();
        receive_and_send(&mut other).await;
    } else {
        let back = meanwhile(&f.hook, &f.key, 1, other);
        let refused = f
            .shop
            .publish_list_to(f.payer, offered("lno1changed"))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::Conflict), "{refused}");
        other = back.try_recv().expect("the other phone's turn came");
    }
    assert_eq!(f.writes(), 2);
    let theirs = lists_signed_to(&other, &f.payer).await;
    assert_eq!(theirs.last(), Some(&withdrawal(2)));
    f.w.clock.advance_ms(PAST_KEEPING_MS);
    f.receives(3).await;
    assert_eq!(f.writes(), 3);
    f.sent().await
}

#[tokio::test]
async fn test_undecided_change_ends_as_a_refused_one() {
    let refused = change_overtaken(false).await;
    assert_eq!(refused, [list(3, "lno1changed")]);
    assert_eq!(change_overtaken(true).await, refused);
}

/// Another own app wrote the counter, so nothing tells whether the original applied. The next
/// generation has a counter of its own, above every list of the first.
#[tokio::test]
async fn test_undecided_list_waits_only_for_a_counter_of_the_current_generation() {
    let mut f = Fixture::new().await;
    f.lose_next(true);
    f.shop
        .publish_list_to(f.payer, offered("lno1first"))
        .await
        .unwrap_err();
    f.outlast_the_batch().await;
    let scopes = AppScopes::new().request().build().unwrap();
    let mut second = f.w.join(&f.w.bob, "second", scopes).await;
    let at = target(&f.shop, &f.payer, 1);
    let held = second.app_mut().read_record(&at).await.unwrap().unwrap();
    let value = held.content.value().unwrap().to_vec();
    inject_raw_value(&f.w.bob, "second", &mut second, &at, &value).await;
    f.receives(2).await;
    let refused = f
        .shop
        .publish_list_to(f.payer, offered("lno1first"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::HeldForUser(HeldForUserReason::Unresolved(_)))
        ),
        "{refused}"
    );
    assert_eq!(f.writes(), 2, "the original and the second app's");
    assert_eq!(undecided(&f.shop).await.len(), 1);
    assert!(f.sent().await.is_empty());

    let service = Arc::clone(f.w.bob.dispatch());
    moved(&f.w, &service, 2);
    follow(&mut f.shop).await;
    f.receives(2).await;
    let first = ListVersion::new(2, 1).unwrap();
    assert_eq!(f.sent().await, [(first, vec!["lno1first".to_owned()])]);
    assert!(undecided(&f.shop).await.is_empty());
}

/// The shop's own app wrote a counter that doesn't read, or one that names another message at
/// the version the payer holds. Nothing goes in that generation, and what the host chose goes
/// in the next one.
#[tokio::test]
async fn test_undecided_choice_goes_past_a_broken_counter_of_an_earlier_generation() {
    for conflicting in [true, false] {
        for withdrawn in [true, false] {
            let mut f = Fixture::renewal_unanswered(false).await;
            f.outlast_the_batch().await;
            break_counter(&f.w, &mut f.shop, &f.payer, conflicting).await;
            let refused = if withdrawn {
                f.shop.withdraw_list_from(f.payer).await
            } else {
                let changed = offered("lno1changed");
                f.shop.publish_list_to(f.payer, changed).await
            };
            let refused = refused.unwrap_err();
            assert!(matches!(refused, PaykitError::Lib(_)), "{refused:?}");
            assert_eq!(undecided(&f.shop).await.len(), 1);
            assert!(f.sent().await.is_empty());

            let service = Arc::clone(f.w.bob.dispatch());
            moved(&f.w, &service, 2);
            follow(&mut f.shop).await;
            f.receives(2).await;
            let payloads = (!withdrawn).then(|| "lno1changed".to_owned());
            let first = ListVersion::new(2, 1).unwrap();
            assert_eq!(
                f.sent().await,
                [(first, payloads.into_iter().collect())],
                "conflicting {conflicting}"
            );
            assert!(undecided(&f.shop).await.is_empty());
        }
    }
}

/// The version in place of the original got no answer either, and the client still keeps its
/// batch. That batch is waited for, whatever the counter would tell of the original.
#[tokio::test]
async fn test_undecided_original_beside_a_batch_still_kept_waits_for_it() {
    let mut f = Fixture::renewal_unanswered(true).await;
    f.outlast_the_batch().await;
    f.lose_next(false);
    f.shop.receive(None).await.unwrap();
    assert_eq!(undecided(&f.shop).await.len(), 2);
    break_counter(&f.w, &mut f.shop, &f.payer, false).await;
    f.lose_next(false);
    let refused = f
        .shop
        .publish_list_to(f.payer, offered("lno1changed"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::NotNow(NotNowReason::EarlierWriteUnresolved(_)))
        ),
        "{refused:?}"
    );
    assert_eq!(undecided(&f.shop).await.len(), 2);
}

/// After a move the original's counter still names it. The renewal goes in its place only
/// while no version of the new generation exists.
#[tokio::test]
async fn test_undecided_renewal_after_a_move_goes_only_as_the_newest_version() {
    for withdrawn in [false, true] {
        let mut f = Fixture::renewal_unanswered(true).await;
        let backup = f.shop.backup().await.unwrap();
        f.outlast_the_batch().await;
        let service = Arc::clone(f.w.bob.dispatch());
        moved(&f.w, &service, 2);
        follow(&mut f.shop).await;
        let first = ListVersion::new(2, 1).unwrap();
        let mut sent = Sent::new();
        if withdrawn {
            let through = f.router();
            let mut other = f.restored(&backup, through).await;
            receive_and_send(&mut other).await;
            let theirs = lists_signed_to(&other, &f.payer).await;
            assert_eq!(theirs.last(), Some(&(first, Vec::new())));
        } else {
            sent.push((first, vec!["lno1shared".to_owned()]));
        }
        f.receives(3).await;
        assert_eq!(f.sent().await, sent, "withdrawn {withdrawn}");
        assert!(undecided(&f.shop).await.is_empty());
        let payable = (!withdrawn).then_some("lno1shared");
        assert_eq!(f.paid().await.as_deref(), payable);
    }
}

/// The original never left the shop, so a withdrawal that takes its place ends only the lists
/// before it. Those have expired by then: one that never arrived isn't sent again, and one of
/// unknown delivery asks nothing of the user.
#[tokio::test]
async fn test_undecided_withdrawal_is_over_once_the_lists_before_it_expired() {
    for renewed in [true, false] {
        for unknown in [true, false] {
            let mut f = if renewed {
                Fixture::renewal_unanswered(true).await
            } else {
                let mut f = Fixture::shared().await;
                f.lose_next(true);
                f.shop.withdraw_list_from(f.payer).await.unwrap_err();
                f
            };
            f.outlast_the_batch().await;
            let payer = f.payer;
            if unknown {
                unknown_list(&f.w, &mut f.shop, payer, async |shop| {
                    shop.withdraw_list_from(payer).await.unwrap();
                })
                .await;
            } else {
                give_up_withdrawal(&mut f.shop, payer).await;
            }
            assert_eq!(f.counter().await, 3);
            for _ in 0..3 {
                f.w.clock.advance_ms(24 * HOUR_MS);
                f.receives(1).await;
            }
            let case = format!("renewed {renewed}, unknown {unknown}");
            assert_eq!(f.counter().await, 3, "{case}");
            assert!(list_notices(&f.shop).await.is_empty(), "{case}");
            f.shop.withdraw_list_from(payer).await.expect(&case);
        }
    }
}

/// How the list that takes the original's place comes about.
#[derive(Clone, Copy, Debug)]
enum InPlaceOf {
    FirstList,
    Renewal,
    RenewalBeforeAMove,
}

/// The list that takes the original's place says when a later withdrawal is over, as one after
/// an ordinary list does: once it expired.
#[tokio::test]
async fn test_undecided_list_replaced_bounds_a_later_withdrawal() {
    for original in [
        InPlaceOf::FirstList,
        InPlaceOf::Renewal,
        InPlaceOf::RenewalBeforeAMove,
    ] {
        let mut f = if matches!(original, InPlaceOf::FirstList) {
            let mut f = Fixture::new().await;
            f.lose_next(true);
            let set = offered("lno1first");
            f.shop.publish_list_to(f.payer, set).await.unwrap_err();
            f
        } else {
            Fixture::renewal_unanswered(true).await
        };
        f.outlast_the_batch().await;
        if matches!(original, InPlaceOf::RenewalBeforeAMove) {
            let service = Arc::clone(f.w.bob.dispatch());
            moved(&f.w, &service, 2);
            follow(&mut f.shop).await;
        }
        f.receives(2).await;
        assert_eq!(f.sent().await.len(), 1, "{original:?}");
        give_up_withdrawal(&mut f.shop, f.payer).await;
        let withdrawn = f.counter().await;
        f.w.clock.advance_ms(PRIVATE_LIST_MAX_AGE_MS + HOUR_MS);
        f.receives(2).await;
        assert_eq!(f.counter().await, withdrawn, "{original:?}");
    }
}

/// The payer can hold nothing where its only list never left the shop: a withdrawal sends
/// nothing, and a list chosen later goes above the original.
#[tokio::test]
async fn test_undecided_first_list_withdrawn_sends_nothing() {
    for applied in [true, false] {
        let mut f = Fixture::new().await;
        f.lose_next(applied);
        let set = offered("lno1first");
        f.shop.publish_list_to(f.payer, set).await.unwrap_err();
        f.outlast_the_batch().await;
        f.shop.withdraw_list_from(f.payer).await.unwrap();
        f.receives(2).await;
        assert_eq!(f.writes(), usize::from(applied));
        assert!(f.sent().await.is_empty());

        let set = offered("lno1later");
        f.shop.publish_list_to(f.payer, set).await.unwrap();
        f.receives(1).await;
        let next = 1 + u64::from(applied);
        assert_eq!(f.sent().await, [list(next, "lno1later")]);
        assert!(undecided(&f.shop).await.is_empty());
        assert_eq!(f.paid().await.as_deref(), Some("lno1later"));
    }
}

/// The shop's own phone went on after the backup and sent the original, which outlives the
/// list before it. The restored phone can't tell, so its withdrawal goes until it arrives.
#[tokio::test]
async fn test_undecided_original_another_phone_may_have_sent_is_withdrawn_until_it_arrives() {
    let mut f = Fixture::renewal_unanswered(true).await;
    let backup = f.shop.backup().await.unwrap();
    f.receives(2).await;
    assert_eq!(f.sent().await, [list(2, "lno1shared")]);
    f.buyer.receive(None).await.unwrap();
    let through = f.router();
    let mut other = f.restored(&backup, through).await;
    assert_eq!(undecided(&other).await.len(), 1);
    give_up_withdrawal(&mut other, f.payer).await;
    assert_eq!(f.writes(), 3);
    // The first list has expired, and the renewed one hasn't.
    f.w.clock.advance_ms(HALF_LIFETIME_MS + 24 * HOUR_MS);
    assert_eq!(f.paid().await.as_deref(), Some("lno1shared"));
    receive_and_send(&mut other).await;
    assert_eq!(f.writes(), 4);
    assert_eq!(f.paid().await, None);
}

/// Another phone's list lies between the shop's last one and the original, and the shop doesn't
/// know when it expires: its withdrawal goes until it arrives.
#[tokio::test]
async fn test_undecided_original_above_another_phones_list_is_withdrawn_until_it_arrives() {
    let mut f = Fixture::shared().await;
    let backup = f.shop.backup().await.unwrap();
    let through = f.router();
    let mut other = f.restored(&backup, through).await;
    receive_and_send(&mut other).await;
    let theirs = offered("lno1theirs");
    other.publish_list_to(f.payer, theirs).await.unwrap();
    assert_eq!(f.writes(), 3);
    f.lose_next(true);
    let changed = offered("lno1changed");
    f.shop.publish_list_to(f.payer, changed).await.unwrap_err();
    assert_eq!(f.writes(), 4);
    f.outlast_the_batch().await;
    give_up_withdrawal(&mut f.shop, f.payer).await;
    assert_eq!(f.counter().await, 5);
    f.w.clock.advance_ms(24 * HOUR_MS);
    f.receives(1).await;
    assert_eq!(f.counter().await, 6);
}

/// The Dispatch refuses the read of the original's counter for good, which waiting doesn't
/// change: the host is told so, and the original stays for a read that is answered.
#[tokio::test]
async fn test_undecided_list_whose_counter_read_is_refused_is_held() {
    for after_a_move in [false, true] {
        let mut f = Fixture::renewal_unanswered(true).await;
        f.outlast_the_batch().await;
        let mut service = Arc::clone(f.w.bob.dispatch());
        if after_a_move {
            service = moved(&f.w, &service, 2);
            follow(&mut f.shop).await;
        }
        service.fail_next(Fault::Error {
            path: format!("records/{}", pubky_dispatch_core::enc::b64(&f.key)),
            code: ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
        let changed = offered("lno1changed");
        let refused = f.shop.publish_list_to(f.payer, changed).await.unwrap_err();
        assert!(
            matches!(
                refused.refusal(),
                Some(Refusal::HeldForUser(HeldForUserReason::Unresolved(_)))
            ),
            "{after_a_move}: {refused:?}"
        );
        assert_eq!(undecided(&f.shop).await.len(), 1, "{after_a_move}");
        f.receives(2).await;
        let next = if after_a_move {
            ListVersion::new(2, 1).unwrap()
        } else {
            version(3)
        };
        let changed = vec!["lno1changed".to_owned()];
        assert_eq!(f.sent().await, [(next, changed)]);
        assert!(undecided(&f.shop).await.is_empty());
    }
}

#[tokio::test]
async fn test_undecided_list_without_the_request_scope_names_the_scope() {
    let mut f = Fixture::renewal_unanswered(true).await;
    f.outlast_the_batch().await;
    let scopes = AppScopes::new().contacts().build().unwrap();
    renew_with_keys(&f.w, &f.w.bob, "shop", &mut f.shop, scopes, 1_000).await;
    let refused = f.shop.withdraw_list_from(f.payer).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::ScopeMissing(scope)) if scope == "paykit_request"),
        "{refused:?}"
    );
    assert_eq!(undecided(&f.shop).await.len(), 1);
}
