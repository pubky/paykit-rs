//! The app's own certificate by Paykit's checks (Paykit wire 3.1): a Paykit App never runs
//! under a certificate Paykit refuses, whether it comes with the approval at a join, with a
//! backup at a restore, or as a renewal the client takes later.

use std::sync::Arc;

use paykit_sdk::{
    AppScopes, MessageDelivery, Paykit, PaykitBackup, PaykitConfig, PaykitError, PeerWork, Rail,
    Refusal, RequestedScopes,
};
use pubky_dispatch_client::app::{AppError, AppEvent, Refusal as ClientRefusal};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
use pubky_dispatch_client::testing::{issue_cert, AppSpec};
use pubky_dispatch_core::ops::OpKind;
use pubky_dispatch_core::records::{AppCert, ListedApp, RenewedCert};
use pubky_dispatch_core::scopes::Permission;
use serde_json::json;

use crate::common::{draft, store, FinishRestore, World};
use crate::sends::finish;

/// `paykit_pay` without one Dispatch permission its scopes need: the Dispatch takes such a
/// certificate, and its app refuses it (Paykit wire 3.1).
fn refused_scopes() -> RequestedScopes {
    refused(AppScopes::new().pay().build().unwrap())
}

/// `scopes` without the last Dispatch permission they need, which the app refuses as its own.
pub(crate) fn refused(mut scopes: RequestedScopes) -> RequestedScopes {
    scopes.permissions.pop().unwrap();
    scopes
}

fn is_cert_refused(error: &PaykitError) -> bool {
    matches!(error, PaykitError::Refused(Refusal::CertificateRefused(_)))
}

/// Alice's signer renews her `wallet`'s certificate for `scopes`, issued `after_ms` from now,
/// and stores it at her Dispatch (Dispatch wire 3.8). Not listed yet.
pub(crate) fn renew(
    w: &World,
    app_id: [u8; 16],
    scopes: &RequestedScopes,
    after_ms: u64,
) -> AppCert {
    renew_for(w, &w.alice, "wallet", app_id, scopes, after_ms)
}

/// [`renew`] for `signer`'s app `name`.
pub(crate) fn renew_for(
    w: &World,
    signer: &pubky_dispatch_client::testing::TestSigner,
    name: &str,
    app_id: [u8; 16],
    scopes: &RequestedScopes,
    after_ms: u64,
) -> AppCert {
    w.clock.advance_ms(after_ms);
    let keys = signer.identity().app_keys(name);
    let names: Vec<&str> = scopes.scopes.iter().map(String::as_str).collect();
    let renewed = issue_cert(
        signer.identity().key(),
        &keys,
        &AppSpec::new(&names).with_permissions(&scopes.permissions),
        w.clock.now_ms(),
    )
    .unwrap();
    signer
        .dispatch()
        .signer_op(OpKind::CertPut {
            target_app_id: app_id,
            cert: renewed.signed().clone(),
        })
        .unwrap();
    renewed
}

/// Alice's next `identity.json` lists `renewed` for the app, renewing `old`.
pub(crate) fn list(w: &World, app_id: [u8; 16], old: &AppCert, renewed: &AppCert) {
    list_for(&w.alice, app_id, old, renewed);
}

/// [`list`] in `signer`'s next `identity.json`.
pub(crate) fn list_for(
    signer: &pubky_dispatch_client::testing::TestSigner,
    app_id: [u8; 16],
    old: &AppCert,
    renewed: &AppCert,
) {
    signer
        .next_doc(|body| {
            body.apps.retain(|a| a.app_id != app_id);
            body.apps.push(ListedApp {
                app_id,
                cert: renewed.hash(),
            });
            body.renewed.push(RenewedCert {
                app_id,
                cert: old.hash(),
                until: None,
            });
        })
        .unwrap();
}

/// Bob's shop sends alice's `wallet` a payment request, entered at her Dispatch directly.
fn request_to(w: &World, wallet: [u8; 16]) {
    request_from_signer(w, &w.bob, wallet);
}

/// [`request_to`] from `signer`'s shop.
fn request_from_signer(
    w: &World,
    signer: &pubky_dispatch_client::testing::TestSigner,
    wallet: [u8; 16],
) {
    let body = json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "order-1",
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
    });
    w.inject(
        signer,
        "shop",
        &w.alice,
        &[wallet],
        "paykit.payment_request",
        Vec::new(),
        body.as_object().cloned().unwrap(),
    );
}

#[tokio::test]
async fn test_certificate_join_paykit_refuses_writes_and_sends_nothing() {
    let w = World::new();
    let request = w.approve(&w.alice, "wallet", &refused_scopes());
    let app_id = request.keys.app_id_bytes();
    let base = store();
    let fault = Arc::new(FaultStore::new(Arc::clone(&base), Fault::None));
    let tip = w.alice.dispatch().tip_seq();
    let joined = Paykit::join(
        w.env(&w.alice, Arc::clone(&fault) as Arc<dyn StateStore>),
        PaykitConfig::default(),
        request,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await;
    let error = joined.expect_err("a certificate Paykit refuses was joined with");
    assert!(is_cert_refused(&error), "{error:?}");
    // Refused before the client's join: no commit, and no registration at the dispatch.
    assert_eq!(fault.commits(), 0);
    assert_eq!(w.alice.dispatch().tip_seq(), tip);
    assert!(w.alice.dispatch().app(&app_id).cert.is_none());
    let loaded = Paykit::load(
        w.env(&w.alice, base),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await;
    assert!(loaded.is_err(), "the join wrote the app's state");
}

#[tokio::test]
async fn test_certificate_renewal_paykit_refuses_holds_entries_and_refuses_calls() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let _shop = w.shop().await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    // A renewal Paykit refuses, seen, then listed and taken: the read says the certificate
    // fails.
    let refused = renew(&w, me, &refused_scopes(), 1_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &refused);
    let summary = wallet.receive(None).await.unwrap();
    assert!(
        matches!(
            summary.certificate_refused,
            Some(Refusal::CertificateRefused(_))
        ),
        "{summary:?}"
    );
    assert_eq!(wallet.app().cert().hash(), refused.hash());
    // The app still loads, and the host has a notice to show while it lasts.
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&w.clock))
        .await;
    assert!(matches!(
        wallet.certificate_refused(),
        Some(Refusal::CertificateRefused(_))
    ));
    // A request that arrives under it is held, not processed and not dropped, and the
    // client's report of the read still reaches the host.
    request_to(&w, me);
    let summary = wallet.receive(None).await.unwrap();
    assert!(
        matches!(
            summary.certificate_refused,
            Some(Refusal::CertificateRefused(_))
        ),
        "{summary:?}"
    );
    let mut report = summary.report;
    for _ in 0..pubky_dispatch_client::app::RETRY_EVENT_READS {
        assert!(
            report.events.iter().any(|event| matches!(
                event,
                AppEvent::ProtocolDeferred { protocol, reason: "Paykit certificate refused", .. }
                    if protocol == "paykit"
            )),
            "{report:?}"
        );
        assert!(!report
            .events
            .iter()
            .any(|event| matches!(event, AppEvent::StoreFailing { .. })));
        let next = wallet.receive(None).await.unwrap();
        assert!(next.certificate_refused.is_some());
        report = next.report;
    }
    // The records aren't listed under it, and can't be: a call that only reads is refused
    // as not now.
    let unlisted = wallet.requests().await.unwrap_err();
    assert!(is_not_now(&unlisted), "{unlisted:?}");
    // No Paykit call that writes or sends runs under it.
    let error = wallet.flush().await.unwrap_err();
    assert!(is_cert_refused(&error), "{error:?}");
    let error = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap_err();
    assert!(is_cert_refused(&error), "{error:?}");
    let error = wallet.resume_payments().await.unwrap_err();
    assert!(is_cert_refused(&error), "{error:?}");
    // A renewal that passes replaces it: the held request is processed then.
    let fixed = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &refused, &fixed);
    // The listing is read after the held request, which is held once more; the read takes
    // the certificate, and the next one processes the request.
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), fixed.hash());
    let summary = wallet.receive(None).await.unwrap();
    assert!(
        !summary
            .report
            .events
            .iter()
            .any(|e| matches!(e, AppEvent::MessageDropped { .. })),
        "{:?}",
        summary.report.events
    );
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
    assert_eq!(wallet.certificate_refused(), None);
}

/// Under a certificate Paykit refuses, a sender is looked up all the same: the message may be
/// another protocol's of the app.
#[tokio::test]
async fn test_certificate_paykit_refuses_looks_senders_up_all_the_same() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let refused = renew(&w, me, &refused_scopes(), 1_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &refused);
    wallet.receive(None).await.unwrap();
    assert!(wallet.certificate_refused().is_some());
    wallet.send_apart(true);
    w.clock.advance_ms(pubky_dispatch_client::app::DOC_CACHE_MS);
    request_to(&w, me);
    let report = wallet.receive(None).await.unwrap().report;
    assert_eq!(report.senders_awaited, 1);
    let reads = w.homeserver.identity_reads(&w.bob_id());
    wallet.send_now().await.unwrap();
    assert_eq!(w.homeserver.identity_reads(&w.bob_id()), reads + 1);
    let report = wallet.receive(None).await.unwrap().report;
    assert_eq!(report.senders_awaited, 0);
    assert!(report
        .events
        .iter()
        .any(|event| matches!(event, AppEvent::ProtocolDeferred { .. })));
}

/// No more senders are looked up at once than the client allows. Once the first of them is, the
/// next has its place, also when a message to that first one stays under the refused certificate.
#[tokio::test]
async fn test_certificate_paykit_refuses_looks_up_the_sender_past_the_places() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (me, bob) = (wallet.app_id(), w.bob_id());
    let sold = draft("1", w.clock.now_ms());
    let request = crate::common::request_from(&mut shop, w.alice_id(), sold).await;
    wallet.receive(None).await.unwrap();
    // The message to bob is noted, and the certificate changes before its turn.
    wallet.send_apart(true);
    let unsent = wallet.reject_request(&request, None).await.unwrap();
    let old = wallet.app().cert().clone();
    let refused = renew(&w, me, &refused_scopes(), 1_000);
    list(&w, me, &old, &refused);
    wallet.receive(None).await.unwrap();
    assert!(wallet.certificate_refused().is_some());
    w.clock.advance_ms(pubky_dispatch_client::app::DOC_CACHE_MS);
    request_to(&w, me);
    let places = pubky_dispatch_client::app::PEERS_ASKED_AT_ONCE;
    for n in 0..places {
        let name = format!("sender-{n}");
        let sender = w.signer(&name, &format!("https://{name}.example"));
        let scopes = AppScopes::new().request().build().unwrap();
        w.join(&sender, "shop", scopes).await;
        request_from_signer(&w, &sender, me);
    }
    let report = wallet.receive(None).await.unwrap().report;
    assert_eq!(report.senders_awaited, places + 1);

    let (looked_up, sent): (Vec<_>, Vec<_>) =
        wallet.work_due().into_iter().partition(PeerWork::looks_up);
    assert_eq!(looked_up.len(), places);
    assert!(sent.len() == 1 && sent[0].contact() == bob);
    let refused = wallet.peer_step(&sent[0], None).await.unwrap_err();
    assert!(is_cert_refused(&refused), "{refused:?}");
    let delivery = wallet.message_delivery(&unsent).await.unwrap();
    assert!(matches!(delivery, Some(MessageDelivery::Queued { .. })));
    let bobs = looked_up.iter().find(|work| work.contact() == bob);
    finish(&mut wallet, bobs.unwrap(), None).await;
    let mut next = wallet.work_due();
    next.retain(|work| !looked_up.contains(work));
    assert!(next.len() == 1 && next[0].looks_up(), "{next:?}");
}

/// A message queued before the app took a certificate Paykit refuses stays queued, and nothing
/// reaches its recipient's servers, though the certificate has the scope the message needs.
#[tokio::test]
async fn test_certificate_paykit_refuses_sends_no_message_queued_before() {
    let w = World::new();
    let scopes = AppScopes::new().pay().request().build().unwrap();
    let mut wallet = w.join(&w.alice, "wallet", scopes.clone()).await;
    let _shop = w.shop().await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let refused = renew(&w, me, &refused(scopes), 1_000);
    wallet.receive(None).await.unwrap();
    wallet.send_apart(true);
    let request = draft("1", w.clock.now_ms());
    let sent = wallet.send_request(w.bob_id(), request).await.unwrap();
    list(&w, me, &old, &refused);
    wallet.receive(None).await.unwrap();
    assert!(wallet.certificate_refused().is_some());
    assert!(wallet.messages_to_send().contains(&sent.msg_id));

    let (requests, reads) = (
        w.router.log().len(),
        w.homeserver.identity_reads(&w.bob_id()),
    );
    let ended = wallet.send_now().await;
    assert_eq!(w.router.log().len(), requests);
    assert_eq!(w.homeserver.identity_reads(&w.bob_id()), reads);
    let is_refused = ended.as_ref().is_err_and(is_cert_refused);
    assert!(is_refused, "{ended:?}");
    let delivery = wallet.message_delivery(&sent.msg_id).await.unwrap();
    assert!(
        matches!(delivery, Some(MessageDelivery::Queued { tries: 0, .. })),
        "{delivery:?}"
    );
}

#[tokio::test]
async fn test_certificate_renewal_with_more_than_its_scopes_need_taken() {
    // What a later signer may add, a permission and a scope this version doesn't know, holds
    // back nothing the app has the scopes for (Paykit wire 3.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let mut scopes = AppScopes::new().pay().build().unwrap();
    scopes.scopes.push("paykit_future".into());
    assert!(!scopes.permissions.contains(&Permission::ListsManage));
    scopes.permissions = Permission::ALL.to_vec();
    let renewed = renew(&w, me, &scopes, 1_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &renewed);
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(summary.certificate_refused, None);
    assert_eq!(wallet.app().cert().hash(), renewed.hash());
    request_to(&w, me);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
    wallet.flush().await.unwrap();
}

#[tokio::test]
async fn test_certificate_restore_then_renewal_paykit_refuses_takes_no_action() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let backup = wallet.backup().await.unwrap();
    // After the backup, the certificate is renewed for scopes Paykit refuses, and the app
    // takes it: the backup's and the current certificate differ in their permissions.
    let refused = renew(&w, me, &refused_scopes(), 1_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &refused);
    let summary = wallet.receive(None).await.unwrap();
    assert!(
        matches!(
            summary.certificate_refused,
            Some(Refusal::CertificateRefused(_))
        ),
        "{summary:?}"
    );
    assert_eq!(wallet.app().cert().hash(), refused.hash());
    drop(wallet);
    // The restore checks the backup's certificate, which passes, and restores.
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(restored.app().cert().hash(), old.hash());
    // Its first read takes the renewed certificate the `identity.json` lists, and from then
    // on it takes no Paykit action under it.
    let summary = restored.receive(None).await.unwrap();
    assert!(
        matches!(
            summary.certificate_refused,
            Some(Refusal::CertificateRefused(_))
        ),
        "{summary:?}"
    );
    assert_eq!(restored.app().cert().hash(), refused.hash());
    let error = restored.reconcile().await.unwrap_err();
    assert!(is_cert_refused(&error), "{error:?}");
    let error = restored.flush().await.unwrap_err();
    assert!(is_cert_refused(&error), "{error:?}");
    assert!(restored.certificate_refused().is_some());
}

#[tokio::test]
async fn test_certificate_refused_is_what_a_finish_answers_however_short_the_reads() {
    // A restored wallet took a certificate Paykit refuses and was reopened, and no read gets to
    // the end of the feed since: a `missed` item owes a listing, and the signer stored no key
    // of the newest data epoch. The finish names the certificate, which no read makes good,
    // however many reads stopped short (Paykit wire 3.1; Dispatch spec 3.5, 8.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let refused = renew(&w, me, &refused_scopes(), 1_000);
    list(&w, me, &old, &refused);
    let storage = store();
    let mut restored = crate::finish_reconcile::restore_on(&w, &backup, Arc::clone(&storage)).await;
    restored.receive(None).await.unwrap();
    assert_eq!(restored.app().cert().hash(), refused.hash());
    drop(restored);
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    let mut restored = w
        .load_on_clock(&w.alice, storage, me, Arc::clone(&w.clock))
        .await;
    for read in 0..8 {
        restored.receive(None).await.unwrap();
        w.clock.advance_ms(1_000);
        let error = restored.finish_reconcile().await.unwrap_err();
        assert!(is_cert_refused(&error), "{read}: {error:?}");
    }
    assert!(restored.app().reconcile_mode());
}

#[tokio::test]
async fn test_certificate_renewal_paykit_refuses_reads_no_lists() {
    // A wallet holding `paykit_contacts` reads its lists at each receive once they are due. Renewed
    // with `paykit_contacts` but without the `lists.read` it needs, a certificate the Dispatch takes
    // and Paykit refuses, it reads no list and writes no local refresh time.
    let w = World::new();
    let scopes = AppScopes::new().pay().contacts().build().unwrap();
    let recording = Arc::new(Recording::default());
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            scopes.clone(),
            PaykitConfig::default(),
            Arc::clone(&recording) as Arc<dyn StateStore>,
        )
        .await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let mut refused = scopes;
    refused.permissions.retain(|p| *p != Permission::ListsRead);
    let renewed = renew(&w, me, &refused, 1_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &renewed);
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.certificate_refused.is_some());
    // The lists are due again: under the refused certificate, no list is asked for.
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS + 1);
    let before = w.router.log().len();
    recording.keys.lock().unwrap().clear();
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.certificate_refused.is_some());
    let refreshed: Vec<String> = recording
        .keys
        .lock()
        .unwrap()
        .iter()
        .filter(|key| key.ends_with("/lr"))
        .cloned()
        .collect();
    assert!(refreshed.is_empty(), "{refreshed:?}");
    let asked: Vec<String> = w.router.log()[before..]
        .iter()
        .filter(|line| line.contains("/allow"))
        .cloned()
        .collect();
    assert!(asked.is_empty(), "{asked:?}");
}

/// A store that records the key of every write it commits.
#[derive(Default)]
pub(crate) struct Recording {
    inner: pubky_dispatch_client::store::MemoryStore,
    pub(crate) keys: std::sync::Mutex<Vec<String>>,
}

impl StateStore for Recording {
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
impl Recording {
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
        let mut keys = self.keys.lock().unwrap();
        for write in batch.writes() {
            let key = match write {
                pubky_dispatch_client::store::Write::Put { key, .. }
                | pubky_dispatch_client::store::Write::Delete { key, .. } => key,
                pubky_dispatch_client::store::Write::DeletePrefix { prefix, .. } => prefix,
            };
            keys.push(String::from_utf8_lossy(key).into_owned());
        }
        drop(keys);
        apply(batch)
    }
}

#[tokio::test]
async fn test_certificate_renewal_dropping_pay_keeps_finished_payments_backed_up() {
    // A request is paid, its acceptance signed under the certificate that held `paykit_pay`. The
    // app is then renewed to `paykit_contacts` only. The finished payment is history: the backup
    // still takes it, and a restore shows it finished.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    let old = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &old, &reduced);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), reduced.hash());
    let backup = wallet.backup().await.unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(
        restored.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
}

#[tokio::test]
async fn test_certificate_renewal_dropping_pay_raises_a_notice_for_a_held_payment() {
    // A payment in flight when the app is renewed without `paykit_pay` waits, and the host is told
    // why, once: a later resume raises nothing new, and an acknowledged notice stays so.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    // Under `paykit_pay`, a payment in flight raises no notice.
    wallet.resume_payments().await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [paykit_sdk::PayOutcome::Pending { .. }]),
        "{resumed:?}"
    );
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, paykit_sdk::NoticeKind::HeldWithoutPay);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    assert_eq!(notices[0].request_hash, Some(request.request_hash));
    wallet.resume_payments().await.unwrap();
    assert_eq!(wallet.notices().await.unwrap(), notices);
    wallet.acknowledge_notice(&notices[0].id).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_certificate_acknowledged_held_payment_notice_raises_none_again_after_a_restore() {
    // The held payment's notice is acknowledged under the certificate without `paykit_pay`, then
    // the app is backed up and restored under it: a resume finds the acknowledged notice at
    // its key and raises nothing again.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    wallet.acknowledge_notice(&notices[0].id).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let backup = paykit_sdk::PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let _ = restored.receive(None).await;
    let _ = restored.resume_payments().await;
    assert!(restored.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_certificate_renewal_bringing_pay_back_drops_the_held_payment_notice() {
    // Renewed without `paykit_pay` while a payment is in flight, then renewed with it again: the
    // payment finishes, and the notice that it was held without `paykit_pay` goes.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert_eq!(wallet.notices().await.unwrap().len(), 1);
    let again = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &reduced, &again);
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.app().cert().hash(), again.hash());
    w.rail.settle(&attempt_id, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [paykit_sdk::PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    assert!(wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_certificate_renewal_dropping_pay_keeps_a_dispatched_payment() {
    // The payment is in flight, its acceptance released, when the app is renewed to
    // `paykit_contacts`. Without `paykit_pay` the app can neither write nor read payer records, so
    // its outcome waits, the proof kept in the journal; the backup and a restore still take the
    // entry. Renewed to `paykit_pay` again, the outcome is written, the acceptance placed under the
    // certificate it was signed under.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), reduced.hash());
    w.rail.settle(&attempt_id, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [paykit_sdk::PayOutcome::PaidOutcomeUnwritten { .. }]
        ),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    let backup = wallet.backup().await.unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(
        restored.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailPaid
    );
    drop(restored);
    // `paykit_pay` again: the outcome goes, with the acceptance signed under the first certificate.
    let regranted = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &reduced, &regranted);
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.app().cert().hash(), regranted.hash());
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    let record = wallet.request(&request).await.unwrap().record;
    let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(!value["response"].is_null(), "{value}");
    assert!(!value["proof"].is_null(), "{value}");
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_certificate_issued_ahead_of_the_apps_clock_keeps_its_acceptance_backed_up() {
    // The signer's and service's clock runs ahead of the app's device clock: a renewal is
    // issued a minute "later" than the app's device clock reads, and the app signs an
    // acceptance under it at once. No reader judges a certificate by its issue time against
    // the device clock, so neither does the journal: the backup takes the payment.
    let w = World::new();
    let app_clock = w.device_clock(w.clock.now_ms());
    let base = store();
    let wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&app_clock))
        .await;
    let ahead = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 60_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &old, &ahead);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), ahead.hash());
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    assert!(ahead.issued_at() > app_clock.now_ms());
    let backup = wallet.backup().await.unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(
        restored.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
}

#[tokio::test]
async fn test_certificate_restored_non_surviving_paid_history_waits_without_pay() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let backup = wallet.backup().await.unwrap();
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    w.rail.settle(&attempt_id, true);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    let resumed = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: pending, .. }] if *pending == attempt_id
        ),
        "{resumed:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Paying);
    assert!(!payments[0].paid_by_method);
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_certificate_restored_lost_acceptance_not_signed_again_without_pay() {
    // In flight, its acceptance released, the payment is backed up while the app holds
    // `paykit_pay`; the app is then renewed to `paykit_contacts`. A restore of that backup on a
    // fresh store, with no outbox, finds the payment paid and its acceptance unknown to the client,
    // so lost: no new one is signed under a certificate without `paykit_pay`, and the entry waits,
    // backed up and restored as it is. Renewed to `paykit_pay` again, the outcome is written once,
    // with the acceptance and the proof.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let backup = wallet.backup().await.unwrap();
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    w.rail.settle(&attempt_id, true);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(restored.app().cert().hash(), reduced.hash());
    // The scope reduction rotated the receive key after the backup was taken; the restore took
    // that registration as its own (Dispatch spec 3.2, 12.4).
    for _ in 0..2 {
        let resumed = restored.resume_payments().await.unwrap();
        assert!(
            matches!(
                resumed.as_slice(),
                [paykit_sdk::PayOutcome::PaidOutcomeUnwritten { .. }]
            ),
            "{resumed:?}"
        );
        assert_eq!(resumed[0].attempt_id(), attempt_id);
    }
    assert_eq!(
        restored.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailPaid
    );
    // The backup still takes the entry, and a restore of it reads.
    let again = restored.backup().await.unwrap();
    let copy = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &again,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(
        copy.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailPaid
    );
    drop(copy);
    let regranted = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = restored.receive(None).await;
    list(&w, me, &reduced, &regranted);
    crate::common::finish_listing(&mut restored).await;
    assert_eq!(restored.app().cert().hash(), regranted.hash());
    let paid = restored.resume_payments().await.unwrap();
    assert!(
        matches!(paid.as_slice(), [paykit_sdk::PayOutcome::Paid { .. }]),
        "{paid:?}"
    );
    let record = restored.request(&request).await.unwrap().record;
    let held = restored
        .app()
        .shared_record(&record)
        .await
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(!value["response"].is_null(), "{value}");
    assert!(!value["proof"].is_null(), "{value}");
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

/// A restored open request payment under a certificate whose scopes no longer include paying.
async fn reduced_scope_restored_open_attempt_with_history(
    history_survives_restore: bool,
) -> (World, Paykit, paykit_lib::AttemptId) {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(history_survives_restore),
    );
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let backup = wallet.backup().await.unwrap();
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    drop(wallet);

    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(restored.app().cert().hash(), reduced.hash());
    (w, restored, attempt_id)
}

#[tokio::test]
async fn test_certificate_reduced_scope_restored_open_attempt_ignores_failed_history_that_does_not_survive_restore(
) {
    let (w, mut restored, attempt_id) =
        reduced_scope_restored_open_attempt_with_history(false).await;
    w.rail.settle(&attempt_id, false);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].attempt_id, attempt_id);
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Paying, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_certificate_reduced_scope_restored_open_attempt_uses_failed_history_that_survives_restore(
) {
    let (w, mut restored, attempt_id) =
        reduced_scope_restored_open_attempt_with_history(true).await;
    w.rail.settle(&attempt_id, false);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].attempt_id, attempt_id);
    assert_eq!(
        payments[0].stage,
        paykit_sdk::Stage::RailFailed,
        "{payments:?}"
    );
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_certificate_reduced_scope_restored_open_attempt_ignores_paid_history_that_does_not_survive_restore(
) {
    let (w, mut restored, attempt_id) =
        reduced_scope_restored_open_attempt_with_history(false).await;
    w.rail.settle(&attempt_id, true);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert!(!payments[0].paid_by_method, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Paying, "{payments:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_certificate_reduced_scope_restored_open_attempt_uses_pending_history_that_does_not_survive_restore(
) {
    let (w, mut restored, attempt_id) =
        reduced_scope_restored_open_attempt_with_history(false).await;
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert!(!payments[0].paid_by_method, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Paying, "{payments:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// Without `paykit_pay`, the method's own `Failed` for a restored handoff whose history
/// showed it running, then no longer lists it: nothing is journaled failed, so no app holding
/// `paykit_pay` later writes `failed` on the open claim from it (Paykit spec 7.2).
#[tokio::test]
async fn test_certificate_reduced_scope_kept_failed_answer_after_running_history_passes_journals_nothing(
) {
    let (w, mut restored, attempt_id) =
        reduced_scope_restored_open_attempt_with_history(true).await;
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    w.rail.forget_history(&attempt_id);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Paying, "{payments:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_certificate_acceptance_kept_under_an_expired_certificate_backs_up() {
    // Paid under the first certificate; renewed (still `paykit_pay`); the clock passes the first
    // certificate's expiry. The acceptance kept under the expired one still backs up.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    let old = wallet.app().cert().clone();
    let renewed = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &old, &renewed);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), renewed.hash());
    let past = old.expires_at() - w.clock.now_ms() + 1;
    assert!(renewed.expires_at() > old.expires_at() + 1);
    w.clock.advance_ms(past);
    assert!(old.expired_at(w.clock.now_ms()) && !renewed.expired_at(w.clock.now_ms()));
    let backup = wallet.backup().await.unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(
        restored.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
}

#[tokio::test]
async fn test_certificate_renewal_dropping_pay_makes_no_rail_call() {
    // A handoff's answer is lost, so a resume would repeat it on an idempotent method. The
    // app is renewed to `paykit_contacts` first: no path calls the payment method again, the
    // attempt stays open, and nothing moves.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let mut declaration = Rail::declaration(&*w.rail);
    declaration.history = false;
    declaration.idempotent = true;
    declaration.idempotency_retention_ms = Some(7 * 24 * crate::common::HOUR_MS);
    w.rail.set_declaration(declaration);
    w.rail.next(paykit_sdk::rail::Behaviour::LoseAnswer);
    let outcome = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    let attempt_id = wallet.payments().await.unwrap()[0].attempt_id;
    assert!(
        !matches!(outcome, Ok(paykit_sdk::PayOutcome::Paid { .. })),
        "{outcome:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    let old = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &old, &reduced);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), reduced.hash());
    let _ = wallet.resume_payments().await;
    let _ = wallet.reconcile().await;
    let _ = wallet.resume_payments().await;
    assert_eq!(w.rail.pay_calls(&attempt_id), 1, "a rail call without pay");
    assert_ne!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
}

#[tokio::test]
async fn test_certificate_renewal_dropping_pay_resumes_without_reading_claims() {
    // A payment in flight, then a renewal to `paykit_contacts`. The service refuses a claim read
    // without `claims.read`, as the scripted Dispatch is made to here: a resume, and a
    // reconcile, read no claim and make no payment, and every entry waits.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let old = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &old, &reduced);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), reduced.hash());
    // The method keeps no history of it and repeats idempotently: with `paykit_pay`, a resume
    // would read the claim to judge a repeat.
    w.rail.forget_history(&attempt_id);
    let mut declaration = Rail::declaration(&*w.rail);
    declaration.history = false;
    declaration.idempotent = true;
    declaration.idempotency_retention_ms = Some(7 * 24 * crate::common::HOUR_MS);
    w.rail.set_declaration(declaration);
    for _ in 0..8 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/claims".into(),
                code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                current: serde_json::Value::Null,
            });
    }
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [paykit_sdk::PayOutcome::Pending { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    wallet.reconcile().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    // The method's "not found" decides nothing: the handoff stays open in the journal, so
    // the claim isn't freed for a second payment once `paykit_pay` is back.
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Paying
    );
}

#[tokio::test]
async fn test_certificate_renewal_dropping_pay_rechecks_no_failed_payment() {
    // Reported failed by the method, the payment is finished, asked about again while the
    // method's history keeps it. Renewed to `paykit_contacts`, a resume asks nothing and reports
    // nothing, though the payment completed after all; renewed to `paykit_pay` again, it is
    // reported once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Fail);
    let outcome = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    let paykit_sdk::PayOutcome::Failed { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    wallet.acknowledge_payment_outcome(&outcome).await.unwrap();
    w.rail.complete_after_failure(&attempt_id);
    let old = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &old, &reduced);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), reduced.hash());
    assert_eq!(wallet.resume_payments().await.unwrap(), Vec::new());
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    let regranted = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &reduced, &regranted);
    crate::common::finish_listing(&mut wallet).await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [paykit_sdk::PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

/// Whether `error` is the refusal while no reconcile under `paykit_pay` has run the payer pass
/// since a restore.
pub(crate) fn payer_pass_owed(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::RecoveryNeeded(
            paykit_sdk::RecoveryReason::PayerPassOwed
        ))
    )
}

async fn certificate_restore_without_pay_reconciles_paid_history(history_survives_restore: bool) {
    // Paid after the backup, then the app is renewed to `paykit_contacts` and its device lost. The
    // restored app reconciles without `paykit_pay`, so without the payer pass, and the host ends
    // reconcile mode. Renewed to `paykit_pay` again, no payment goes until a reconcile runs the
    // pass: it finds the payment made after the backup, and the other request is paid once.
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(history_survives_restore),
    );
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let paid = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    let other = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("2", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&paid, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    w.rail.settle(&attempt_id, true);
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(restored.app().cert().hash(), reduced.hash());
    // The scope reduction rotated the receive key after the backup was taken; the restore took
    // that registration as its own (Dispatch spec 3.2, 12.4).
    let report = restored.reconcile().await.unwrap();
    assert!(report.payer_skipped, "{report:?}");
    restored.finish_restore().await.unwrap();
    let regranted = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = restored.receive(None).await;
    list(&w, me, &reduced, &regranted);
    crate::common::finish_listing(&mut restored).await;
    assert_eq!(restored.app().cert().hash(), regranted.hash());
    for request in [&paid, &other] {
        let refused = restored
            .pay_request(request, crate::common::over_hold(&restored, request).await)
            .await
            .outcome
            .unwrap_err();
        assert!(payer_pass_owed(&refused), "{refused:?}");
    }
    assert_eq!(w.rail.all_executions().len(), 1);
    // A reconcile under `paykit_pay` runs the pass. Surviving history resolves the payment made
    // after the backup; non-surviving history leaves its doubt. Payments go again in either case.
    let report = restored.reconcile().await.unwrap();
    assert!(!report.payer_skipped, "{report:?}");
    if history_survives_restore {
        assert!(report.doubtful.is_empty(), "{report:?}");
        assert!(
            matches!(report.resolved.as_slice(), [paykit_sdk::PayOutcome::Paid { attempt_id: a, .. }] if *a == attempt_id),
            "{report:?}"
        );
    } else {
        assert!(report.resolved.is_empty(), "{report:?}");
        assert_eq!(report.doubtful.len(), 1, "{report:?}");
        assert_eq!(report.doubtful[0].attempts, vec![attempt_id]);
    }
    assert!(restored
        .pay_request(&paid, crate::common::over_hold(&restored, &paid).await)
        .await
        .outcome
        .is_err());
    w.rail.next(paykit_sdk::rail::Behaviour::Succeed);
    let outcome = restored
        .pay_request(&other, crate::common::over_hold(&restored, &other).await)
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(outcome, paykit_sdk::PayOutcome::Paid { .. }),
        "{outcome:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 2);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_certificate_restore_without_pay_attempts_nothing_until_a_reconcile_under_pay() {
    certificate_restore_without_pay_reconciles_paid_history(true).await;
}

#[tokio::test]
async fn test_certificate_restore_without_pay_keeps_non_surviving_paid_history_doubtful() {
    certificate_restore_without_pay_reconciles_paid_history(false).await;
}

#[tokio::test]
async fn test_certificate_restore_ended_without_reconcile_pays_nothing_until_one() {
    // Restored with `paykit_pay`, reconcile mode ends without a reconcile: no payment goes until
    // one has run the payer pass, and then one goes once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    let ended = restored.app_mut().end_reconcile_for("paykit").await;
    assert!(ended.unwrap());
    let refused = restored
        .pay_request(
            &request,
            crate::common::over_hold(&restored, &request).await,
        )
        .await
        .outcome
        .unwrap_err();
    assert!(payer_pass_owed(&refused), "{refused:?}");
    assert!(w.rail.all_executions().is_empty());
    let report = restored.reconcile().await.unwrap();
    assert!(!report.payer_skipped, "{report:?}");
    w.rail.next(paykit_sdk::rail::Behaviour::Succeed);
    let outcome = restored
        .pay_request(
            &request,
            crate::common::over_hold(&restored, &request).await,
        )
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(outcome, paykit_sdk::PayOutcome::Paid { .. }),
        "{outcome:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_certificate_restored_payee_ends_reconcile_and_requests() {
    // A shop holds no `paykit_pay`: its reconcile skips the payer pass, which it never needs, and
    // ending reconcile mode lets it work as a payee at once.
    let w = World::new();
    let mut shop = w.shop().await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let report = restored.reconcile().await.unwrap();
    assert!(report.payer_skipped, "{report:?}");
    restored.finish_restore().await.unwrap();
    let mut wallet = w.wallet("wallet").await;
    let request = crate::common::request_from(
        &mut restored,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.is_ok());
}

/// Alice's wallet, holding `paykit_request`, sent bob a request: its `payee_activity` record is
/// alice's. Her wallet holds `paykit_pay` only and reads none of them. Its certificate is then
/// renewed to hold `paykit_request` too, with the scope keys it needs, and listed: the wallet's
/// next read takes it. Returns the wallet, on `base`, and the renewed certificate.
async fn renewed_to_read_more_on(w: &World, base: Arc<dyn StateStore>) -> (Paykit, AppCert) {
    let wider = AppScopes::new().pay().request();
    let (wallet, wider, _) = renewed_to_read_more_with_seller_wallet(w, base, wider).await;
    (wallet, wider)
}

/// Scopes that read more collections than the client lists in one read.
fn scopes_past_one_read() -> AppScopes {
    AppScopes::new()
        .allowance_execute()
        .request()
        .manage_contacts()
}

/// [`renewed_to_read_more_on`] with the scopes `wider`, and the seller wallet that sent the
/// request.
async fn renewed_to_read_more_with_seller_wallet(
    w: &World,
    base: Arc<dyn StateStore>,
    wider: AppScopes,
) -> (Paykit, AppCert, Paykit) {
    let mut wallet = w.wallet_on("wallet", base).await;
    let me = wallet.app_id();
    let mut seller_wallet = w
        .join(
            &w.alice,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    seller_wallet
        .send_request(w.bob_id(), crate::common::draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.payee_activity().await.unwrap().is_empty());
    let old = wallet.app().cert().clone();
    let wider = renew(w, me, &wider.build().unwrap(), 1_000);
    // The signer stores a bundle with the scope keys the renewed certificate needs.
    let epoch = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let parts = pubky_dispatch_core::records::seal_bundle_parts(
        w.alice.identity().key(),
        &wider,
        1,
        epoch,
        &|scope| crate::common::spec().has_keys(scope),
    )
    .unwrap();
    for part in parts {
        w.alice
            .dispatch()
            .signer_op(OpKind::KeyBundlePut(
                pubky_dispatch_core::ops::KeyBundlePut {
                    target_app_id: me,
                    bundle: part.bundle,
                    first_epoch: part.first_epoch,
                    last_epoch: part.last_epoch,
                },
            ))
            .unwrap();
    }
    wallet.receive(None).await.unwrap();
    list(w, me, &old, &wider);
    (wallet, wider, seller_wallet)
}

async fn renewed_to_read_more(w: &World) -> (Paykit, AppCert) {
    renewed_to_read_more_on(w, store()).await
}

/// The wallet's read takes the wider certificate, then fails delivering the record that
/// carries it, and the app is restarted on `base`.
async fn reloaded_after_a_failed_read(w: &World, base: &Arc<dyn StateStore>) -> Paykit {
    let (mut wallet, wider) = renewed_to_read_more_on(w, Arc::clone(base)).await;
    let me = wallet.app_id();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    assert!(wallet.receive(None).await.is_err());
    drop(wallet);
    let wallet = w
        .load_on_clock(&w.alice, Arc::clone(base), me, Arc::clone(&w.clock))
        .await;
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    wallet
}

pub(crate) fn is_not_now(error: &PaykitError) -> bool {
    matches!(error.refusal(), Some(Refusal::NotNow(_)))
}

/// How many listing requests the client makes for `cert`: one per collection it reads,
/// each of one page here.
pub(super) fn client_listing_requests(cert: &AppCert) -> usize {
    use pubky_dispatch_client::app::Protocol as _;
    paykit_sdk::PaykitProtocol::new()
        .collections()
        .iter()
        .filter(|collection| collection.readable_by(cert))
        .count()
}

async fn read_payee_pages(wallet: &mut Paykit) {
    for _ in 0..8 {
        let summary = wallet.receive(None).await.unwrap();
        if summary.records_unlisted.is_some() {
            assert!(is_not_now(&wallet.payee_activity().await.unwrap_err()));
        } else if !summary.report.more && !wallet.app().listing_owed().await.unwrap() {
            return;
        }
    }
    panic!("the wallet's payee records are still unlisted");
}

#[tokio::test]
async fn test_certificate_renewal_reading_more_lists_its_records_first() {
    // The reader's copy lacks the seller wallet's record until the collection is listed: a call that
    // only reads is refused meanwhile, rather than show no requests sent. The read that
    // takes the certificate holds no scope key of it yet, so it doesn't list; the next one
    // fetches the keys, and the client lists before it reads the feed. A read whose
    // listing can't connect fails and leaves the records unlisted for the one after.
    let w = World::new();
    let (mut wallet, wider) = renewed_to_read_more(&w).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    let refused = wallet.payee_activity().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/records".into(),
            after: 0,
        });
    assert!(wallet.receive(None).await.is_err());
    let refused = wallet.payee_activity().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    // The client's pages succeed. Paykit's next listing request after that read
    // cannot connect, so the report must carry the outage and keep the records held.
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/records".into(),
            after: client_listing_requests(&wider),
        });
    let mut summary = wallet.receive(None).await.unwrap();
    for _ in 0..8 {
        if !summary
            .records_unlisted
            .as_deref()
            .is_some_and(|why| why.contains("Call receive again"))
        {
            break;
        }
        assert!(is_not_now(&wallet.payee_activity().await.unwrap_err()));
        summary = wallet.receive(None).await.unwrap();
    }
    assert!(
        summary
            .records_unlisted
            .as_deref()
            .is_some_and(|why| why.contains("connection failed: scripted")),
        "{summary:?}"
    );
    let refused = wallet.payee_activity().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    // The next reads finish the remaining pages before the seller wallet's request can be shown.
    read_payee_pages(&mut wallet).await;
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_certificate_renewal_reading_more_taken_by_a_failed_read_holds_reads() {
    // The read takes the certificate, then fails delivering the record that carries it:
    // the SDK hasn't followed the certificate yet, and a call that only reads is refused
    // all the same.
    let w = World::new();
    let (mut wallet, wider) = renewed_to_read_more(&w).await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    assert!(wallet.receive(None).await.is_err());
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    let refused = wallet.payee_activity().await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NotNow(_))),
        "{refused:?}"
    );
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_certificate_renewal_reading_more_holds_reads_across_a_reload() {
    // The read that took the wider certificate failed, and the app restarted before any
    // listing: the records are still unlisted, so a call that only reads is refused.
    let w = World::new();
    let base = store();
    let wallet = reloaded_after_a_failed_read(&w, &base).await;
    let refused = wallet.payee_activity().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
}

#[tokio::test]
async fn test_certificate_renewal_reading_more_listed_after_a_reload() {
    let w = World::new();
    let base = store();
    let mut wallet = reloaded_after_a_failed_read(&w, &base).await;
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_certificate_renewal_reading_more_listing_lost_before_its_note_lists_again() {
    // The listing went through, and the store lost the write that keeps the certificate it
    // was made under, as a crash between the two commits would: the records count as
    // unlisted again, and the next read lists them once more.
    let w = World::new();
    let base = store();
    let (mut wallet, _wider) = renewed_to_read_more_on(&w, Arc::clone(&base)).await;
    let me = wallet.app_id();
    let held = wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .unwrap();
    wallet.receive(None).await.unwrap();
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 1);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"lc".to_vec(),
                value: held,
            }],
        )
        .await
        .unwrap();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&w.clock))
        .await;
    let refused = wallet.payee_activity().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    read_payee_pages(&mut wallet).await;
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_certificate_store_without_a_listed_certificate_lists_once_then_keeps_it() {
    // A store that keeps no certificate listed under, as after a join or a restore before
    // Paykit's own listing: a load doesn't take the one held as listed, so the records count
    // as unlisted until a read lists them, which keeps it.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let me = wallet.app_id();
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Delete {
                key: b"lc".to_vec(),
            }],
        )
        .await
        .unwrap();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&w.clock))
        .await;
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_none());
    let refused = wallet.payee_activity().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    wallet.receive(None).await.unwrap();
    assert!(wallet.payee_activity().await.unwrap().is_empty());
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn test_certificate_passing_after_a_refused_load_unlisted_across_a_restart() {
    // A load under a certificate Paykit refuses keeps none listed under; a read takes a
    // renewal that passes and fails before Paykit lists; the app restarts. The records
    // still count as unlisted: the load doesn't take the passing certificate as listed.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let me = wallet.app_id();
    let first = wallet.app().cert().clone();
    let refused = renew(&w, me, &refused_scopes(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &refused);
    let _ = wallet.receive(None).await;
    assert_eq!(wallet.app().cert().hash(), refused.hash());
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Delete {
                key: b"lc".to_vec(),
            }],
        )
        .await
        .unwrap();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&w.clock))
        .await;
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_none());
    let fixed = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &refused, &fixed);
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    assert!(wallet.receive(None).await.is_err());
    assert_eq!(wallet.app().cert().hash(), fixed.hash());
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&w.clock))
        .await;
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_none());
    let refused = wallet.payee_activity().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn test_certificate_renewal_reading_more_listing_refused_holds_reads_until_listed() {
    // The client's listing the wider certificate owes is refused for good: the read is
    // refused, and the records stay unlisted until a later read lists them.
    let w = World::new();
    let (mut wallet, wider, _) =
        renewed_to_read_more_with_seller_wallet(&w, store(), scopes_past_one_read()).await;
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/records".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    let error = wallet.receive(None).await.unwrap_err();
    assert_eq!(
        error.code(),
        Some(pubky_dispatch_core::http::ErrorCode::PermissionMissing),
        "{error:?}"
    );
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    let refused = wallet.payee_activity().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    // While Dispatch still owes this certificate its own listing, receive must go first.
    assert!(wallet.app().listing_owed().await.unwrap());
    let waiting = wallet.reconcile().await.unwrap_err();
    assert!(
        matches!(
            waiting.refusal(),
            Some(Refusal::NotNow(paykit_sdk::NotNowReason::RecordsUnlisted {
                retry: paykit_sdk::ListingRetry::Receive
            }))
        ),
        "{waiting:?}"
    );
    let summary = wallet.receive(None).await.unwrap();
    assert!(
        summary
            .records_unlisted
            .as_deref()
            .is_some_and(|why| why.contains("continue the listing")),
        "{summary:?}"
    );
    assert!(is_not_now(&wallet.payee_activity().await.unwrap_err()));
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_certificate_restore_keeps_none_listed_under_until_a_listing() {
    // A restore keeps no certificate as listed under: its copy is empty until a listing
    // runs, so a call that only reads is refused until then. The first read lists, and that
    // listing keeps the certificate.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert!(restored
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_none());
    let refused = restored.requests().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    restored.receive(None).await.unwrap();
    assert!(restored
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_some());
    assert!(restored.requests().await.unwrap().is_empty());
}

/// Alice's wallet, joined on `base` after her phone received bob's request and wrote its
/// record: nothing is read before the call returns. Returns the wallet and the request.
async fn joined_after_a_record_was_written(
    w: &World,
    base: Arc<dyn StateStore>,
) -> (Paykit, paykit_sdk::RequestRef) {
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    phone.receive(None).await.unwrap();
    assert_eq!(phone.requests().await.unwrap().len(), 1);
    let wallet = Paykit::join(
        w.env(&w.alice, base),
        PaykitConfig::default(),
        w.approve(&w.alice, "wallet", &AppScopes::new().pay().build().unwrap()),
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    (wallet, request)
}

/// Before any listing: a call that only reads is refused rather than show the empty copy,
/// and one that acts lists first, so it acts on the record another own app wrote.
async fn reads_and_acts_on_what_was_written(wallet: &mut Paykit, request: &paykit_sdk::RequestRef) {
    let refused = wallet.requests().await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    let refused = wallet.request(request).await.unwrap_err();
    assert!(is_not_now(&refused), "{refused:?}");
    wallet.reject_request(request, None).await.unwrap();
    assert_eq!(
        wallet.request(request).await.unwrap().status,
        paykit_sdk::RequestStatus::Rejected
    );
}

#[tokio::test]
async fn test_certificate_join_reads_nothing_from_its_copy_before_a_listing() {
    // Another own app wrote the request record before the join. Until a listing, the new
    // app's copy lacks it: a read is refused, and an action lists first and finds it.
    let w = World::new();
    let (mut wallet, request) = joined_after_a_record_was_written(&w, store()).await;
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_none());
    reads_and_acts_on_what_was_written(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_certificate_join_reloaded_before_a_listing_reads_nothing_from_its_copy() {
    // As above, with the app reloaded before its first listing.
    let w = World::new();
    let base = store();
    let (wallet, request) = joined_after_a_record_was_written(&w, Arc::clone(&base)).await;
    let me = wallet.app_id();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&w.clock))
        .await;
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_none());
    reads_and_acts_on_what_was_written(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_certificate_join_first_receive_lists_before_taking_its_entries() {
    // Bob's receipt for a payment the phone made before the wallet joined comes to the new
    // wallet, whose copy lacks the payer record until a listing.
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    phone.receive(None).await.unwrap();
    let paid = phone
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    drop(phone);
    let mut wallet = Paykit::join(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        w.approve(&w.alice, "wallet", &AppScopes::new().pay().build().unwrap()),
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    // Bob's shop reads alice's directory again, which lists the new wallet.
    w.clock.advance_ms(11 * 60_000);
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
    // The client's first read lists before it reads the feed, so the receipt's record is
    // there when its entry comes: taken at that read, once, and the listing kept.
    let summary = wallet.receive(None).await.unwrap();
    assert!(received(&summary, "paykit.payment_receipt"), "{summary:?}");
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_some());
    for _ in 0..2 {
        let summary = wallet.receive(None).await.unwrap();
        assert!(!received(&summary, "paykit.payment_receipt"), "{summary:?}");
    }
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["receipt"].is_null(), "{value}");
}

/// Alice's wallet with `scopes`, joined on `base` and not read yet: the client owes its first
/// listing.
async fn joined_unread(w: &World, base: Arc<dyn StateStore>, scopes: AppScopes) -> Paykit {
    let wallet = Paykit::join(
        w.env(&w.alice, base),
        PaykitConfig::default(),
        w.approve(&w.alice, "wallet", &scopes.build().unwrap()),
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert!(wallet.app().listing_owed().await.unwrap());
    assert!(!listed_kept(&wallet).await);
    wallet
}

/// Whether the wallet keeps a certificate as the one its records were listed under.
async fn listed_kept(wallet: &Paykit) -> bool {
    let kept = wallet.app().protocol_get("paykit", b"lc").await.unwrap();
    kept.is_some()
}

/// The listing requests made to `origin` since the log held `before` requests.
fn listings_since(w: &World, origin: &str, before: usize) -> usize {
    w.router.log()[before..]
        .iter()
        .filter(|request| request.contains(origin) && request.contains("records?collection"))
        .count()
}

#[tokio::test]
async fn test_certificate_join_takes_the_clients_first_listing_without_another() {
    // The client lists every collection before its first feed page (Dispatch spec 12.1): the
    // wallet asks for none of them again, nor after a reload. Of a listing longer than one read
    // of the client's, it makes the rest only.
    use crate::common::ALICE_ORIGIN;
    for scopes in [AppScopes::new().pay(), scopes_past_one_read()] {
        let w = World::new();
        let base = store();
        let mut wallet = joined_unread(&w, Arc::clone(&base), scopes).await;
        let me = wallet.app_id();
        let collections = client_listing_requests(wallet.app().cert());
        let before = w.router.log().len();
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
            assert!(listed_kept(&wallet).await);
            drop(wallet);
            wallet = w
                .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&w.clock))
                .await;
        }
        assert_eq!(listings_since(&w, ALICE_ORIGIN, before), collections);
        wallet.receive(None).await.unwrap();
        assert_eq!(listings_since(&w, ALICE_ORIGIN, before), collections);
        assert!(wallet.requests().await.unwrap().is_empty());
    }
}

/// The route to a service that runs `act` just before the first feed request: so what it does
/// comes after the client's first listing, in the same read.
struct BeforeFirstFeed {
    inner: Arc<dyn pubky_dispatch_client::transport::Transport>,
    act: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl pubky_dispatch_client::transport::Transport for BeforeFirstFeed {
    fn send(
        &self,
        request: pubky_dispatch_client::transport::Request,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        if request.path_and_query.contains("/feed?") {
            if let Some(act) = self.act.lock().unwrap().take() {
                act();
            }
        }
        self.inner.send(request)
    }
}

/// Run `act` in the wallet's next read, between its listing and its first feed page.
fn before_first_feed(w: &World, act: impl FnOnce() + Send + 'static) {
    let route = BeforeFirstFeed {
        inner: w.alice.dispatch().transport(),
        act: std::sync::Mutex::new(Some(Box::new(act))),
    };
    w.router.add(w.alice.origin(), Arc::new(route));
}

#[tokio::test]
async fn test_certificate_join_lists_again_under_a_certificate_the_read_took() {
    // The client finishes its first listing, and the same read then takes a renewal: that
    // listing was made under the certificate before, so Paykit makes its own.
    use crate::common::ALICE_ORIGIN;
    let w = Arc::new(World::new());
    let mut wallet = joined_unread(&w, store(), AppScopes::new().pay().request()).await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 1_000);
    {
        let (world, old, reduced) = (Arc::clone(&w), old.clone(), reduced.clone());
        before_first_feed(&w, move || list(&world, me, &old, &reduced));
    }
    let before = w.router.log().len();
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), reduced.hash(), "{summary:?}");
    assert!(listed_kept(&wallet).await);
    assert_eq!(
        listings_since(&w, ALICE_ORIGIN, before),
        client_listing_requests(&old) + client_listing_requests(&reduced)
    );
}

#[tokio::test]
async fn test_certificate_join_lists_again_at_a_service_the_read_followed() {
    // The client finishes its first listing, and the first page of the same read shows that
    // the service was lost: the read goes on at the new one, and nothing listed before it is
    // taken as Paykit's first listing.
    use crate::provider_loss::declare_loss;
    use pubky_dispatch_client::testing::DISPATCH_ORIGIN;
    let w = Arc::new(World::new());
    let mut wallet = joined_unread(&w, store(), AppScopes::new().pay()).await;
    let generation = wallet.app().cursor().generation;
    {
        let world = Arc::clone(&w);
        before_first_feed(&w, move || {
            let _next = declare_loss(&world);
            let doc = world.homeserver.identity_doc(&world.alice_id()).unwrap();
            world.alice.dispatch().deliver_identity(&doc).unwrap();
        });
    }
    let before = w.router.log().len();
    wallet.receive(None).await.unwrap();
    assert!(wallet.app().cursor().generation > generation);
    assert!(!wallet.app().listing_owed().await.unwrap());
    assert!(!listed_kept(&wallet).await);
    wallet.receive(None).await.unwrap();
    assert!(listed_kept(&wallet).await);
    assert_eq!(
        listings_since(&w, DISPATCH_ORIGIN, before),
        client_listing_requests(wallet.app().cert())
    );
}

#[tokio::test]
async fn test_certificate_join_takes_no_listing_an_earlier_read_finished() {
    // The client finished its first listing in a read Paykit has no word of, and the
    // certificate was renewed since: Paykit makes its own under the one it holds.
    use crate::common::ALICE_ORIGIN;
    let w = World::new();
    let mut wallet = joined_unread(&w, store(), AppScopes::new().pay().request()).await;
    let me = wallet.app_id();
    wallet.app_mut().receive_and_look_up(None).await.unwrap();
    assert!(!wallet.app().listing_owed().await.unwrap());
    let old = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 1_000);
    list(&w, me, &old, &reduced);
    wallet.app_mut().receive_and_look_up(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), reduced.hash());
    assert!(!wallet.app().listing_owed().await.unwrap());
    let before = w.router.log().len();
    wallet.receive(None).await.unwrap();
    assert!(listed_kept(&wallet).await);
    assert_eq!(
        listings_since(&w, ALICE_ORIGIN, before),
        client_listing_requests(&reduced)
    );
}

#[tokio::test]
async fn test_certificate_join_takes_no_listing_from_before_a_provider_loss() {
    // What the client listed at the lost service says nothing of the new one's records
    // (Dispatch spec 12.6): the certificate is kept as listed under only once every
    // collection was listed at the new service.
    use crate::provider_loss::declare_loss;
    use pubky_dispatch_client::testing::DISPATCH_ORIGIN;
    for listed_earlier in [true, false] {
        let w = World::new();
        let mut wallet = joined_unread(&w, store(), AppScopes::new().pay()).await;
        if listed_earlier {
            wallet.app_mut().receive_and_look_up(None).await.unwrap();
            assert!(!wallet.app().listing_owed().await.unwrap());
        }
        let generation = wallet.app().cursor().generation;
        let _next = declare_loss(&w);
        wallet.app_mut().refresh_identity().await.unwrap();
        let before = w.router.log().len();
        for _ in 0..8 {
            if listed_kept(&wallet).await {
                break;
            }
            wallet.receive(None).await.unwrap();
        }
        assert!(listed_kept(&wallet).await);
        assert!(wallet.app().cursor().generation > generation);
        let made = listings_since(&w, DISPATCH_ORIGIN, before);
        let collections = client_listing_requests(wallet.app().cert());
        assert!(made >= collections, "{listed_earlier}: {made}");
    }
}

#[tokio::test]
async fn test_certificate_join_takes_no_listing_begun_without_a_scope_key() {
    // The wider certificate's keys come in the read that lists (Dispatch spec 3.5): that
    // listing isn't taken as Paykit's first, and Paykit makes its own with the keys held.
    use crate::common::ALICE_ORIGIN;
    let w = World::new();
    let mut wallet = joined_unread(&w, store(), AppScopes::new().pay()).await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let scopes = AppScopes::new().pay().request().build().unwrap();
    let wider = renew(&w, me, &scopes, 1_000);
    list(&w, me, &old, &wider);
    wallet.app_mut().refresh_identity().await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    assert!(wallet.app().listing_owed().await.unwrap());
    assert!(!listed_kept(&wallet).await);
    store_bundle(&w, me, &wider);
    let before = w.router.log().len();
    wallet.receive(None).await.unwrap();
    assert!(listed_kept(&wallet).await);
    assert_eq!(
        listings_since(&w, ALICE_ORIGIN, before),
        2 * client_listing_requests(&wider)
    );
}

#[tokio::test]
async fn test_certificate_stored_entry_the_app_cant_keep_stays_for_the_host() {
    // A request's step is refused for good, and the app is renewed without `paykit_pay` before
    // Paykit sees the event: no record of its own takes the request, so the event isn't
    // taken, and stays for the host.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    crate::common::look_up(&mut wallet, w.bob_id()).await;
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    list(&w, me, &first, &reduced);
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    let _ = wallet.app_mut().receive_and_look_up(None).await;
    let _ = wallet.app_mut().receive_and_look_up(None).await;
    assert_eq!(wallet.app().cert().hash(), reduced.hash());
    wallet.receive(None).await.unwrap();
    let events = wallet.app_mut().unacknowledged_events().await.unwrap();
    assert!(
        events.iter().any(|e| matches!(
            e,
            pubky_dispatch_client::app::AppEvent::EffectRefused { .. }
        )),
        "{events:?}"
    );
}

/// A payment in flight, its method hanging, when the wallet takes a certificate renewed to
/// read `paykit_request` too, whose scope keys no bundle brings: the records stay unlisted, and
/// can't be listed until the keys come. Returns the wallet, the shop, the request paid and a
/// second request, and the attempt.
async fn in_flight_under_a_wider_certificate_without_keys(
    w: &World,
) -> (
    Paykit,
    Paykit,
    paykit_sdk::RequestRef,
    paykit_sdk::RequestRef,
    paykit_lib::AttemptId,
) {
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let paid = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    let other = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("2", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&paid, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let old = wallet.app().cert().clone();
    let wider = renew(
        w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        1_000,
    );
    wallet.receive(None).await.unwrap();
    list(w, me, &old, &wider);
    wallet.receive(None).await.unwrap();
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.scope_keys_awaited, "{summary:?}");
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    (wallet, shop, paid, other, attempt_id)
}

#[tokio::test]
async fn test_certificate_wider_without_keys_finishes_a_dispatched_payment_once_listed() {
    // The method then completes. The certificate is another than the one the records were
    // listed under, so the payer's side counts as unlisted too, whichever side it widens:
    // one held between may have read less of it. The resume writes nothing while the keys
    // wait; once they come and the records are listed, it writes the outcome and sends the
    // proof once.
    let w = World::new();
    let (mut wallet, _shop, paid, _other, attempt_id) =
        in_flight_under_a_wider_certificate_without_keys(&w).await;
    let me = wallet.app_id();
    let wider = wallet.app().cert().clone();
    let unlisted = wallet.payee_activity().await.unwrap_err();
    assert!(is_not_now(&unlisted), "{unlisted:?}");
    w.rail.settle(&attempt_id, true);
    let before = w.router.log().len();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [paykit_sdk::PayOutcome::PaidOutcomeUnwritten { .. }]
        ),
        "{resumed:?}"
    );
    let writes: Vec<String> = w.router.log()[before..]
        .iter()
        .filter(|line| line.contains("/ops"))
        .cloned()
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
    store_bundle(&w, me, &wider);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    let [paykit_sdk::PayOutcome::Paid {
        proof_msg_id: Some(proof),
        ..
    }] = resumed.as_slice()
    else {
        panic!("{resumed:?}");
    };
    assert!(
        matches!(
            wallet.message_delivery(proof).await.unwrap(),
            Some(paykit_sdk::MessageDelivery::Accepted { .. })
        ),
        "{:?}",
        wallet.message_delivery(proof).await
    );
    // The acceptance, released at the handoff, and the proof: each once.
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), 2);
    assert_eq!(
        claim_done(&mut wallet).await,
        pubky_dispatch_core::claims::Outcome::Done
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert!(wallet.request(&paid).await.is_ok());
}

/// The outcome of the wallet's one payment's attempt on its claim, read from the dispatch.
async fn claim_done(wallet: &mut Paykit) -> pubky_dispatch_core::claims::Outcome {
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let read = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    read.view.attempts[0].outcome
}

#[tokio::test]
async fn test_certificate_wider_without_keys_holds_a_new_payment_and_a_reconcile() {
    // A new payment waits for the keys, as a reconcile does: its payer pass reads the
    // obligations from records a listing can't open yet.
    let w = World::new();
    let (mut wallet, _shop, _paid, other, attempt_id) =
        in_flight_under_a_wider_certificate_without_keys(&w).await;
    let refused = wallet
        .pay_request(&other, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(waits_for_keys(&refused), "{refused:?}");
    let refused = wallet.reconcile().await.unwrap_err();
    assert!(waits_for_keys(&refused), "{refused:?}");
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let refused = wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert!(waits_for_keys(&refused), "{refused:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// The refusal while a wider certificate's scope keys are missing: not now, saying so.
fn waits_for_keys(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::NotNow(
            paykit_sdk::NotNowReason::ScopeKeysAwaited | paykit_sdk::NotNowReason::ValueAwaitsKey
        ))
    )
}

#[tokio::test]
async fn test_certificate_wider_without_the_pay_key_writes_nothing_and_journals_the_payment() {
    // A data epoch rotation besides: the wallet lacks the `paykit_pay` key too. The resume asks the
    // method's history only and journals the payment made; it writes nothing to the Dispatch
    // and sends nothing until the keys come.
    let w = World::new();
    let (mut wallet, _shop, _paid, _other, attempt_id) =
        in_flight_under_a_wider_certificate_without_keys(&w).await;
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    wallet.receive(None).await.unwrap();
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    w.rail.settle(&attempt_id, true);
    let before = w.router.log().len();
    let resumed = wallet.resume_payments().await.unwrap();
    let writes: Vec<String> = w.router.log()[before..]
        .iter()
        .filter(|line| line.contains("/ops") || line.contains("/claims"))
        .cloned()
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
    assert!(
        matches!(
            resumed.as_slice(),
            [paykit_sdk::PayOutcome::PaidOutcomeUnwritten { .. }]
        ),
        "{resumed:?}"
    );
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailPaid
    );
    assert_eq!(
        claim_done(&mut wallet).await,
        pubky_dispatch_core::claims::Outcome::Open
    );
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

/// The signer stores `cert`'s key bundle for app `me`, every data epoch up to the current.
pub(crate) fn store_bundle(w: &World, me: [u8; 16], cert: &AppCert) {
    store_bundle_for(&w.alice, me, cert);
}

/// [`store_bundle`] by `signer`, for its app `me`.
pub(crate) fn store_bundle_for(
    signer: &pubky_dispatch_client::testing::TestSigner,
    me: [u8; 16],
    cert: &AppCert,
) {
    let epoch = signer.dispatch().identity_doc().unwrap().data_epoch();
    let parts = pubky_dispatch_core::records::seal_bundle_parts(
        signer.identity().key(),
        cert,
        1,
        epoch,
        &|scope| crate::common::spec().has_keys(scope),
    )
    .unwrap();
    for part in parts {
        signer
            .dispatch()
            .signer_op(OpKind::KeyBundlePut(
                pubky_dispatch_core::ops::KeyBundlePut {
                    target_app_id: me,
                    bundle: part.bundle,
                    first_epoch: part.first_epoch,
                    last_epoch: part.last_epoch,
                },
            ))
            .unwrap();
    }
}

#[tokio::test]
async fn test_certificate_narrowed_then_widened_lists_again() {
    // Listed under `paykit_pay` and `paykit_request`, renewed to `paykit_pay`, and back: a record
    // written while narrowed is listed once the wider certificate's keys are held.
    let w = World::new();
    let (mut wallet, wider) = renewed_to_read_more(&w).await;
    let me = wallet.app_id();
    wallet.receive(None).await.unwrap();
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 1);
    let narrow = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &wider, &narrow);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), narrow.hash());
    let mut seller_wallet = w
        .join(
            &w.alice,
            "second-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    seller_wallet
        .send_request(w.bob_id(), crate::common::draft("2", w.clock.now_ms()))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let again = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        3_000,
    );
    store_bundle(&w, me, &again);
    wallet.receive(None).await.unwrap();
    list(&w, me, &narrow, &again);
    wallet.receive(None).await.unwrap();
    read_payee_pages(&mut wallet).await;
    assert_eq!(wallet.app().cert().hash(), again.hash());
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 2);
}

/// How the wallet comes to hold a narrower certificate than the one listed under, before it
/// is renewed back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Narrowed {
    /// The read takes it, and the store fails Paykit's write of its state after it.
    StateWriteFails,
    /// The read takes it, and Paykit refuses it.
    Refused,
    /// As [`Narrowed::StateWriteFails`], and the app stops in the read that takes the wider
    /// one, before Paykit's write of its state after it: the app is loaded again.
    Stopped,
}

/// The wallet, listed under `paykit_pay` and `paykit_request`, is narrowed as `narrowed` says, in
/// the read that also brings a request Alice's wallet sent meanwhile, which the narrower certificate
/// doesn't read. It is renewed back to `paykit_pay` and `paykit_request` as the data epoch rotates,
/// and bob's acceptance comes in the read that takes it, before any listing: the copy lacks the
/// request's record, so the acceptance is held, not taken as a reply to a request the wallet didn't
/// send, and stays held while the keys wait. Once they come and the records are listed, it goes
/// into the record, once.
async fn narrowed_then_renewed_back(narrowed: Narrowed) {
    let w = World::new();
    let base = store();
    let fault = Arc::new(FaultStore::new(Arc::clone(&base), Fault::None));
    let (mut wallet, wider) =
        renewed_to_read_more_on(&w, Arc::clone(&fault) as Arc<dyn StateStore>).await;
    let me = wallet.app_id();
    wallet.receive(None).await.unwrap();
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 1);
    let mut payer = w
        .join(&w.bob, "bwallet", AppScopes::new().pay().build().unwrap())
        .await;
    payer.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut seller_wallet = w
        .join(
            &w.alice,
            "second-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    // Bob pays the seller wallet's first request while the wallet reads `paykit_request`: his wallet
    // reads alice's directory, which lists the wallet under the wider certificate, and
    // keeps that copy for the rest of the flow.
    let first = seller_wallet
        .send_request(w.bob_id(), crate::common::draft("1", w.clock.now_ms()))
        .await
        .unwrap()
        .request
        .unwrap();
    wallet.receive(None).await.unwrap();
    payer.receive(None).await.unwrap();
    let paid = payer
        .pay_request(&first, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    wallet.receive(None).await.unwrap();
    let scopes = match narrowed {
        Narrowed::Refused => refused_scopes(),
        _ => AppScopes::new().pay().build().unwrap(),
    };
    let narrow = renew(&w, me, &scopes, 2_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &wider, &narrow);
    let request = seller_wallet
        .send_request(w.bob_id(), crate::common::draft("2", w.clock.now_ms()))
        .await
        .unwrap()
        .request
        .unwrap();
    drop(seller_wallet);
    if narrowed == Narrowed::Refused {
        wallet.receive(None).await.unwrap();
        assert!(wallet.certificate_refused().is_some());
    } else {
        fault.refuse_puts_as_too_large_once(b"p/paykit/lc");
        assert!(wallet.receive(None).await.is_err());
    }
    assert_eq!(wallet.app().cert().hash(), narrow.hash());
    let again = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        3_000,
    );
    list(&w, me, &narrow, &again);
    // The data epoch rotates too, and no bundle brings its keys: the client can't list the
    // records until they come, so the copy still lacks the request's record at later reads.
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let acceptance = "paykit.payment_request_acceptance";
    if narrowed == Narrowed::Stopped {
        fault.refuse_puts_as_too_large_once(b"p/paykit/lc");
        let read = wallet.receive(None).await;
        assert!(
            read.as_ref()
                .map_or(true, |summary| !received(summary, acceptance)),
            "{read:?}"
        );
        drop(wallet);
        wallet = w
            .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&w.clock))
            .await;
    } else {
        let summary = wallet.receive(None).await.unwrap();
        assert!(!received(&summary, acceptance), "{summary:?}");
    }
    assert_eq!(wallet.app().cert().hash(), again.hash());
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.scope_keys_awaited, "{summary:?}");
    assert!(!received(&summary, acceptance), "{summary:?}");
    // The scope reduction cut off earlier receive keys (Dispatch spec 3.2, 3.6); now that the
    // wallet holds `again` and has published its fresh receive key and app record while still
    // waiting for `again`'s scope keys, bob pays and his acceptance reaches the wallet before
    // any listing.
    payer.receive(None).await.unwrap();
    let paid = payer
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.scope_keys_awaited, "{summary:?}");
    assert!(!received(&summary, acceptance), "{summary:?}");
    store_bundle(&w, me, &again);
    let mut acceptances = 0;
    for _ in 0..3 {
        let summary = wallet.receive(None).await.unwrap();
        acceptances += usize::from(received(&summary, acceptance));
    }
    assert_eq!(acceptances, 1);
    let sales = wallet.payee_activity().await.unwrap();
    let sale = sales
        .iter()
        .find(|sale| sale.request_hash == Some(request.request_hash))
        .unwrap();
    assert_ne!(sale.status, paykit_sdk::PayeeStatus::Requested, "{sales:?}");
}

#[tokio::test]
async fn test_certificate_narrowed_with_its_state_write_failed_then_renewed_back_holds_a_reply() {
    narrowed_then_renewed_back(Narrowed::StateWriteFails).await;
}

#[tokio::test]
async fn test_certificate_narrowed_to_a_refused_one_then_renewed_back_holds_a_reply() {
    narrowed_then_renewed_back(Narrowed::Refused).await;
}

#[tokio::test]
async fn test_certificate_narrowed_then_stopped_taking_the_wider_one_holds_a_reply_after_a_load() {
    narrowed_then_renewed_back(Narrowed::Stopped).await;
}

#[tokio::test]
async fn test_certificate_narrowed_on_one_side_widened_on_another_then_back_holds_a_receipt() {
    // `paykit_request` reads the payee's side, whose keys wait, and no longer the payer's.
    narrowed_on_the_payer_side_then_back(AppScopes::new().request().build().unwrap()).await;
}

#[tokio::test]
async fn test_certificate_narrowed_to_allowance_then_back_holds_a_receipt() {
    // `paykit_allowance` reads none of the payer's side.
    narrowed_on_the_payer_side_then_back(AppScopes::new().allowance().build().unwrap()).await;
}

/// The wallet, listed under `paykit_pay`, is renewed to `narrowed`, which doesn't read the payer's
/// side. Bob's request comes, and the phone pays it: the payer record is written while the
/// wallet can't read it. The wallet is renewed back to `paykit_pay`, and bob's receipt comes in the
/// read that takes it. Nothing on the payer's side was listed meanwhile: the receipt's entry
/// is held, and goes into the record, once, after the listing.
async fn narrowed_on_the_payer_side_then_back(narrowed: RequestedScopes) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let first = wallet.app().cert().clone();
    let mixed = renew(&w, me, &narrowed, 1_000);
    // The narrowed certificate's keys are stored, so the listing it owes isn't left waiting,
    // which would hold the feed and the renewal back behind it.
    store_bundle(&w, me, &mixed);
    wallet.receive(None).await.unwrap();
    list(&w, me, &first, &mixed);
    // The shop reads alice's directory while it still lists the wallet under `paykit_pay`, so its
    // receipt goes to the wallet too.
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), mixed.hash());
    phone.receive(None).await.unwrap();
    let paid = phone
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    drop(phone);
    let back = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &mixed, &back);
    // Rotate the data epoch without delivering its bundle yet so the wallet takes `back` and
    // publishes its post-reduction receive key and app record (Dispatch spec 3.2, 3.6) while
    // `payer_activity` remains unlisted until the scope key arrives.
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), back.hash());
    assert!(summary.scope_keys_awaited, "{summary:?}");
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.scope_keys_awaited, "{summary:?}");
    assert!(!received(&summary, "paykit.payment_receipt"), "{summary:?}");
    store_bundle(&w, me, &back);
    let mut receipts = 0;
    for _ in 0..3 {
        let summary = wallet.receive(None).await.unwrap();
        receipts += usize::from(received(&summary, "paykit.payment_receipt"));
    }
    assert_eq!(receipts, 1);
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["receipt"].is_null(), "{value}");
}

#[tokio::test]
async fn test_certificate_reconcile_waits_for_the_scope_keys_then_lists() {
    // A reconcile before the wider certificate's keys lists nothing and keeps nothing as
    // listed: once the keys come, a read lists the records.
    let w = World::new();
    let (mut wallet, wider) = renewed_to_read_more(&w).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    let refused = wallet.reconcile().await.unwrap_err();
    assert!(waits_for_keys(&refused), "{refused:?}");
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_certificate_none_listed_under_a_refused_one_lists_once_one_passes() {
    // A store that keeps no certificate listed under, as after a join or a restore before
    // Paykit's own listing, loads under one Paykit refuses, so it keeps none. Once a renewal
    // passes, its read lists the records.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let refused = renew(&w, me, &refused_scopes(), 1_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &refused);
    wallet.receive(None).await.unwrap();
    assert!(wallet.certificate_refused().is_some());
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Delete {
                key: b"lc".to_vec(),
            }],
        )
        .await
        .unwrap();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), me, Arc::clone(&w.clock))
        .await;
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_none());
    let fixed = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    wallet.receive(None).await.unwrap();
    list(&w, me, &refused, &fixed);
    let before = w.router.log().len();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), fixed.hash());
    assert!(
        w.router.log()[before..]
            .iter()
            .any(|line| line.contains("/records")),
        "{:?}",
        &w.router.log()[before..]
    );
    let listed = wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .unwrap();
    assert!(!listed.is_empty());
}

#[tokio::test]
async fn test_certificate_wider_on_the_payer_side_writes_nothing_while_keys_wait() {
    // In flight, the wallet is narrowed, then renewed to `paykit_pay` and `paykit_request` with no
    // bundle: it holds the `paykit_pay` key from before, but the new certificate reads more of the
    // payer's side than the one listed under: its records, through `paykit_pay`, after either, and
    // its claims too after `paykit_contacts` (`paykit_allowance` reads claims). The resume journals the
    // payment made
    // and writes nothing, rather than build on a copy that may lack what was written
    // meanwhile.
    payer_side_widened(AppScopes::new().contacts().build().unwrap(), false).await;
    payer_side_widened(AppScopes::new().allowance().build().unwrap(), false).await;
}

#[tokio::test]
async fn test_certificate_wider_on_the_payer_side_places_no_kept_cancellation() {
    // As above, and bob cancels the request meanwhile: the wallet keeps his cancellation,
    // and neither its receive nor the resume places it in the request record, which it
    // builds on, while the payer's side waits.
    payer_side_widened(AppScopes::new().contacts().build().unwrap(), true).await;
}

/// The wallet pays bob's request, the payment in flight; it is narrowed to `narrowed`, then renewed
/// to `paykit_pay` and `paykit_request` with no bundle. With `cancelled`, bob cancels the request
/// once the wider certificate is taken. The method then reports it paid, and the resume writes
/// nothing.
async fn payer_side_widened(narrowed: RequestedScopes, cancelled: bool) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let paid = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&paid, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let first = wallet.app().cert().clone();
    let narrow = renew(&w, me, &narrowed, 1_000);
    // The narrowed certificate's keys are stored, so a listing it owes, such as that of
    // `allowances` under `paykit_allowance`, isn't left waiting behind its key.
    store_bundle(&w, me, &narrow);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &narrow);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), narrow.hash());
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        2_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &narrow, &wider);
    wallet.receive(None).await.unwrap();
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    assert!(summary.scope_keys_awaited, "{summary:?}");
    w.rail.settle(&attempt_id, true);
    if cancelled {
        shop.receive(None).await.unwrap();
        let record = shop.payee_activity().await.unwrap()[0].record;
        shop.cancel_sent_request(&record, None).await.unwrap();
        let before = w.router.log().len();
        wallet.receive(None).await.unwrap();
        let writes: Vec<String> = w.router.log()[before..]
            .iter()
            .filter(|line| line.contains("alice-dispatch") && line.contains("/ops"))
            .cloned()
            .collect();
        assert!(writes.is_empty(), "{writes:?}");
    }
    let before = w.router.log().len();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [paykit_sdk::PayOutcome::PaidOutcomeUnwritten { .. }]
        ),
        "{resumed:?}"
    );
    let writes: Vec<String> = w.router.log()[before..]
        .iter()
        .filter(|line| line.contains("/ops"))
        .cloned()
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailPaid
    );
}

/// How many acceptances `shop` takes at its next read.
async fn acceptances_received(shop: &mut Paykit) -> usize {
    shop.receive(None)
        .await
        .unwrap()
        .report
        .events
        .iter()
        .filter(|e| {
            matches!(e, AppEvent::MessageReceived { kind, .. }
                if kind == "paykit.payment_request_acceptance")
        })
        .count()
}

#[tokio::test]
async fn test_certificate_restore_unlisted_with_payee_keys_awaited_resumes_nothing() {
    // The backup holds a payment in flight, which the wallet then finishes; the wallet is
    // renewed to read `paykit_request` too. The restored app's first read takes that renewal from
    // its record, then reads no feed: its copy counts as unlisted since the restore, and the
    // listing waits for the payee's keys. The resume preserves the journal and sends nothing
    // until the first feed read, no acceptance again among it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    assert_eq!(acceptances_received(&mut shop).await, 1);
    let backup = wallet.backup().await.unwrap();
    w.rail.settle(&attempt_id, true);
    wallet.resume_payments().await.unwrap();
    let old = wallet.app().cert().clone();
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        1_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &wider);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let before = w.router.log().len();
    let summary = restored.receive(None).await.unwrap();
    assert!(summary.scope_keys_awaited, "{summary:?}");
    assert!(
        !w.router.log()[before..]
            .iter()
            .any(|line| line.contains("/feed")),
        "{:?}",
        w.router.log()
    );
    assert_eq!(restored.app().cert().hash(), wider.hash());
    let before = w.router.log().len();
    let journal = restored.app().protocol_scan("paykit", b"j/").await.unwrap();
    assert_eq!(journal.len(), 1);
    let error = restored.resume_payments().await.unwrap_err();
    assert!(matches!(
        error,
        PaykitError::Client(AppError::Refused(ClientRefusal::NotNow(_)))
    ));
    assert_eq!(restored.app().restore_held_cursor(), None);
    assert_eq!(
        restored.app().protocol_scan("paykit", b"j/").await.unwrap(),
        journal
    );
    let writes: Vec<String> = w.router.log()[before..]
        .iter()
        .filter(|line| line.contains("/ops"))
        .cloned()
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
    restored.app_mut().flush_outbox().await.unwrap();
    assert_eq!(acceptances_received(&mut shop).await, 0);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_certificate_payee_side_widening_with_a_data_epoch_rotation_writes_nothing() {
    // The attempt is open, nothing handed off. The wallet is renewed to read `paykit_request` too,
    // with no bundle, and the data epoch rotates: it reads no more of the payer's side, but
    // lacks the current `paykit_pay` key. The payer's side waits: the resume writes no `failed`
    // and leaves the attempt as it is.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    let kept = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(kept.kept_batch().is_some(), "{kept:?}");
    wallet.flush().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Attempted
    );
    let old = wallet.app().cert().clone();
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        1_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &wider);
    wallet.receive(None).await.unwrap();
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    assert!(summary.scope_keys_awaited, "{summary:?}");
    let before = w.router.log().len();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [paykit_sdk::PayOutcome::Pending { .. }]),
        "{resumed:?}"
    );
    let writes: Vec<String> = w.router.log()[before..]
        .iter()
        .filter(|line| line.contains("/ops"))
        .cloned()
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Attempted
    );
    assert!(w.rail.all_executions().is_empty());
}

/// A transport to alice's Dispatch that makes `record` divergent there just before the
/// listing request after the first `skip`: so the SDK's own listing, after the client's,
/// is what first shows it.
struct DivergentBeforeSdkListing {
    inner: Arc<pubky_dispatch_client::testing::Router>,
    dispatch: Arc<pubky_dispatch_client::testing::ScriptedDispatch>,
    record: std::sync::Mutex<Option<[u8; 32]>>,
    skip: usize,
    listed: std::sync::atomic::AtomicUsize,
}

impl pubky_dispatch_client::transport::Transport for DivergentBeforeSdkListing {
    fn send(
        &self,
        request: pubky_dispatch_client::transport::Request,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        use std::sync::atomic::Ordering;
        let path = request.path_and_query.split('?').next().unwrap_or_default();
        if path.ends_with("/records") && self.listed.fetch_add(1, Ordering::SeqCst) == self.skip {
            if let Some(record) = self.record.lock().unwrap().take() {
                self.dispatch
                    .make_divergent([0x5a; 16], record, [1; 32])
                    .unwrap();
            }
        }
        Box::pin(async move { self.inner.send(request).await })
    }
}

#[tokio::test]
async fn test_certificate_duty_event_raised_by_the_sdks_listing_reaches_a_report() {
    // The seller wallet's request record turns divergent at the Dispatch: a reader raises
    // `RecordDivergent`, a duty event, when a view first shows it. The SDK's listing after the
    // read is the first.
    let w = World::new();
    let base = store();
    let (wallet, wider, seller_wallet) =
        renewed_to_read_more_with_seller_wallet(&w, Arc::clone(&base), scopes_past_one_read())
            .await;
    let me = wallet.app_id();
    drop(wallet);
    let sale = seller_wallet
        .payee_activity()
        .await
        .unwrap()
        .entries
        .remove(0);
    let transport = Arc::new(DivergentBeforeSdkListing {
        inner: Arc::clone(&w.router),
        dispatch: Arc::clone(w.alice.dispatch()),
        record: std::sync::Mutex::new(Some(sale.record)),
        skip: client_listing_requests(&wider),
        listed: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut wallet = w
        .load_with_transport(&w.alice, Arc::clone(&base), me, transport)
        .await;
    // The post-load base read takes the wider certificate and the receive lists the first
    // pages of the client's owed listing. The following SDK reads finish that listing, then
    // run Paykit's own listing under the new certificate, which shows the record divergent.
    let first = wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    assert!(first.report.more);
    assert!(wallet.app().listing_owed().await.unwrap());
    assert!(!first
        .report
        .events
        .iter()
        .any(|e| matches!(e, AppEvent::RecordDivergent { .. })));
    let mut events = first.report.events;
    for _ in 0..3 {
        events.extend(wallet.receive(None).await.unwrap().report.events);
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AppEvent::RecordDivergent { .. })),
        "{events:?}"
    );
}

/// A read processes bob's request, whose step's write the Dispatch refuses for good, and then
/// takes a renewal Paykit refuses: the receive reports the stored entry's duty event under
/// the refused certificate. With `host_acks`, the host acknowledges up to the last event
/// that report showed. Then a renewal that passes is taken, and the request is written.
async fn stored_entry_reported_under_a_refused_certificate(host_acks: bool) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let refused = renew(&w, me, &refused_scopes(), 1_000);
    wallet.receive(None).await.unwrap();
    crate::common::look_up(&mut wallet, w.bob_id()).await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    list(&w, me, &old, &refused);
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.certificate_refused.is_some(), "{summary:?}");
    let events = summary.report.events;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AppEvent::EffectRefused { .. })),
        "{events:?}"
    );
    if host_acks {
        let last = events.iter().filter_map(AppEvent::id).next_back().unwrap();
        wallet.app_mut().ack_events(last).await.unwrap();
    }
    let fixed = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &refused, &fixed);
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(wallet.certificate_refused(), None);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Open
    );
}

#[tokio::test]
async fn test_certificate_refused_stored_entry_written_once_a_renewal_passes() {
    stored_entry_reported_under_a_refused_certificate(false).await;
}

#[tokio::test]
async fn test_certificate_refused_stored_entry_kept_though_the_host_acknowledges_its_event() {
    stored_entry_reported_under_a_refused_certificate(true).await;
}

/// Whether `summary` shows a message of `kind` received, its effect applied.
fn received(summary: &paykit_sdk::ReceiveSummary, kind: &str) -> bool {
    summary
        .report
        .events
        .iter()
        .any(|e| matches!(e, AppEvent::MessageReceived { kind: k, .. } if k == kind))
}

#[tokio::test]
async fn test_certificate_receipt_for_a_record_not_listed_yet_is_held_until_listed() {
    // The wallet is narrowed to `paykit_contacts`. Meanwhile bob's request comes, and the phone
    // pays it: the payer record is written while the wallet can't read it. The wallet is renewed to
    // `paykit_pay` and `paykit_request` with no bundle, so its records can't be listed, and bob's
    // receipt comes. The record's absence from the wallet's copy decides nothing: the receipt's
    // entry is held, the cursor before it. Once the keys come and the records are listed, the
    // receipt goes into the record, once, and the claim stays settled once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let first = wallet.app().cert().clone();
    let narrow = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &narrow);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), narrow.hash());
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    phone.receive(None).await.unwrap();
    let paid = phone
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    let paykit_sdk::PayOutcome::Paid { attempt_id, .. } = paid else {
        panic!("{paid:?}");
    };
    let obligation = phone.payments().await.unwrap()[0].obligation;
    drop(phone);
    wallet.receive(None).await.unwrap();
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        2_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &narrow, &wider);
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    assert!(summary.scope_keys_awaited, "{summary:?}");
    let before = wallet.receive(None).await.unwrap().report.cursor;
    // Bob's shop reads alice's directory again, which lists the wallet under its new
    // certificate, so the receipt goes to it too.
    w.clock.advance_ms(11 * 60_000);
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
    let summary = wallet.receive(None).await.unwrap();
    assert!(!received(&summary, "paykit.payment_receipt"), "{summary:?}");
    assert_eq!(summary.report.cursor, before);
    let target = crate::outcome_record::payer_record(&request);
    let key = wallet.app().record_key(&target).unwrap();
    assert!(wallet.app().shared_record(&key).await.unwrap().is_none());
    store_bundle(&w, me, &wider);
    let mut receipts = 0;
    for _ in 0..3 {
        let summary = wallet.receive(None).await.unwrap();
        receipts += usize::from(received(&summary, "paykit.payment_receipt"));
    }
    assert_eq!(receipts, 1);
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["receipt"].is_null(), "{value}");
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(
        claim.status,
        pubky_dispatch_core::claims::ClaimStatus::Settled
    );
    let attempt = claim.attempt(&attempt_id.to_bytes()).unwrap();
    assert_eq!(attempt.outcome, pubky_dispatch_core::claims::Outcome::Done);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_certificate_proof_for_a_payee_record_not_listed_yet_is_held_until_listed() {
    // Alice's wallet sends bob a request; its payee record is written while the wallet, which
    // holds `paykit_pay` only, can't read it. The wallet is renewed to read `paykit_request` too, with no
    // bundle, and bob pays. The record's absence from the wallet's copy decides nothing: the
    // proof's entry is held, not taken as a reply to a request the wallet didn't send.
    // Once the keys come and the records are listed, the proof goes into the record, once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut payer = w
        .join(&w.bob, "bwallet", AppScopes::new().pay().build().unwrap())
        .await;
    payer.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut seller_wallet = w
        .join(
            &w.alice,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let request = seller_wallet
        .send_request(w.bob_id(), crate::common::draft("1", w.clock.now_ms()))
        .await
        .unwrap()
        .request
        .unwrap();
    drop(seller_wallet);
    wallet.receive(None).await.unwrap();
    let old = wallet.app().cert().clone();
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        1_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &wider);
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    assert!(summary.scope_keys_awaited, "{summary:?}");
    let before = wallet.receive(None).await.unwrap().report.cursor;
    // Bob's wallet reads alice's directory again, which lists the wallet under its new
    // certificate, so the acceptance and the proof go to it too.
    w.clock.advance_ms(11 * 60_000);
    payer.receive(None).await.unwrap();
    let paid = payer
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    let summary = wallet.receive(None).await.unwrap();
    assert!(!received(&summary, "paykit.payment_proof"), "{summary:?}");
    assert_eq!(summary.report.cursor, before);
    store_bundle(&w, me, &wider);
    let mut proofs = 0;
    for _ in 0..3 {
        let summary = wallet.receive(None).await.unwrap();
        proofs += usize::from(received(&summary, "paykit.payment_proof"));
    }
    assert_eq!(proofs, 1);
    let sales = wallet.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, paykit_sdk::PayeeStatus::ProofReceived);
}

#[tokio::test]
async fn test_certificate_restore_taking_a_wider_one_without_keys_stays_unlisted() {
    // After the backup, the wallet is renewed to read `paykit_request` too, and Alice's wallet sends
    // bob a request. The restored app takes the renewal from its record at its first read,
    // whose scope keys it lacks, so the client skips the restore's listing: the restore's
    // mark stays, and bob's proof, whose payee record the copy lacks, is held. Once the keys
    // come and a read lists, the mark goes and the proof is taken, once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut payer = w
        .join(&w.bob, "bwallet", AppScopes::new().pay().build().unwrap())
        .await;
    payer.app_mut().invite(&w.alice_id()).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let mut seller_wallet = w
        .join(
            &w.alice,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let request = seller_wallet
        .send_request(w.bob_id(), crate::common::draft("1", w.clock.now_ms()))
        .await
        .unwrap()
        .request
        .unwrap();
    drop(seller_wallet);
    let old = wallet.app().cert().clone();
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        1_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &wider);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let before = restored.receive(None).await.unwrap().report.cursor;
    assert_eq!(restored.app().cert().hash(), wider.hash());
    assert!(restored
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_some());
    // Bob's wallet reads alice's directory again, which lists the wallet under its new
    // certificate, so the proof goes to it too.
    w.clock.advance_ms(11 * 60_000);
    payer.receive(None).await.unwrap();
    let paid = payer
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    let summary = restored.receive(None).await.unwrap();
    assert!(!received(&summary, "paykit.payment_proof"), "{summary:?}");
    assert_eq!(summary.report.cursor, before);
    assert!(restored
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_some());
    store_bundle(&w, me, &wider);
    let mut proofs = 0;
    for _ in 0..3 {
        let summary = restored.receive(None).await.unwrap();
        proofs += usize::from(received(&summary, "paykit.payment_proof"));
    }
    assert!(restored
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_none());
    assert_eq!(proofs, 1);
    let sales = restored.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, paykit_sdk::PayeeStatus::ProofReceived);
}

#[tokio::test]
async fn test_certificate_restore_taking_allowance_without_its_key_lists_once_it_comes() {
    // The renewal after the backup adds `paykit_allowance`, whose key the restored app lacks and
    // which reads `allowances`: the client skips the restore's listing, so the restore's
    // mark stays and the Allowances aren't shown. Once the key comes, a read lists, the
    // mark goes and the requests and Allowances show.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let backup = wallet.backup().await.unwrap();
    let old = wallet.app().cert().clone();
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().allowance().build().unwrap(),
        1_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &wider);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(restored.app().cert().hash(), wider.hash());
    assert!(restored
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_some());
    let unlisted = restored.allowances().await.unwrap_err();
    assert!(is_not_now(&unlisted), "{unlisted:?}");
    store_bundle(&w, me, &wider);
    for _ in 0..3 {
        restored.receive(None).await.unwrap();
    }
    assert!(restored
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_none());
    assert!(restored.requests().await.unwrap().is_empty());
    assert!(restored.allowances().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_certificate_restore_taking_a_labelled_one_without_keys_keeps_the_mark() {
    // As above, with a labelled selling scope: the client lists a member of
    // `payee_activity` under it, so without its key the restore's listing waits and the
    // mark stays, until the keys come and a read lists.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let backup = wallet.backup().await.unwrap();
    let old = wallet.app().cert().clone();
    let label = paykit_lib::Label::parse("shop").unwrap();
    let wider = renew(
        &w,
        me,
        &AppScopes::new()
            .pay()
            .request_label(&label)
            .build()
            .unwrap(),
        1_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &wider);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(restored.app().cert().hash(), wider.hash());
    assert!(restored
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_some());
    store_bundle(&w, me, &wider);
    restored.receive(None).await.unwrap();
    restored.receive(None).await.unwrap();
    assert!(restored
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn test_certificate_late_receipt_for_a_record_not_listed_yet_is_held_then_taken_once() {
    // The wallet is narrowed to `paykit_contacts` while the phone pays bob's request: the method
    // reports a failure, `failed` is written, and its history then shows the payment made. Past the
    // claim's window the wallet is renewed to `paykit_pay` with no bundle, so its copy lacks the
    // payer record, and bob's receipt comes. The record's absence decides nothing: the receipt is
    // held, raising nothing. Once the keys come and the records are listed, it is taken once. The
    // wallet neither made the payment nor saw its claim, which the Dispatch no longer holds: it can't
    // tell the payment was marked failed, and raises nothing.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let first = wallet.app().cert().clone();
    let narrow = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &narrow);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), narrow.hash());
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    phone.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Fail);
    let paykit_sdk::PayOutcome::Failed { attempt_id, .. } = phone
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("failed");
    };
    w.rail.complete_after_failure(&attempt_id);
    let resumed = phone.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [paykit_sdk::PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    shop.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    w.clock
        .advance_ms(32 * pubky_dispatch_core::records::DAY_MS);
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        2_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &narrow, &wider);
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    assert!(summary.scope_keys_awaited, "{summary:?}");
    // Bob's shop reads alice's directory again, which lists the wallet under its new
    // certificate, so the receipt goes to it too.
    w.clock.advance_ms(11 * 60_000);
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
    let summary = wallet.receive(None).await.unwrap();
    assert!(!received(&summary, "paykit.payment_receipt"), "{summary:?}");
    assert!(wallet.notices().await.unwrap().is_empty());
    let key = wallet
        .app()
        .record_key(&crate::outcome_record::payer_record(&request))
        .unwrap();
    assert!(wallet.app().shared_record(&key).await.unwrap().is_none());
    store_bundle(&w, me, &wider);
    let mut receipts = 0;
    for _ in 0..3 {
        let summary = wallet.receive(None).await.unwrap();
        receipts += usize::from(received(&summary, "paykit.payment_receipt"));
    }
    assert_eq!(receipts, 1);
    assert!(wallet.notices().await.unwrap().is_empty());
    let _ = attempt_id;
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["receipt"].is_null(), "{value}");
}

#[tokio::test]
async fn test_certificate_refused_before_any_listing_of_paykit_reads_nothing() {
    // A new wallet's first read takes a renewal Paykit refuses: Paykit lists nothing under
    // it and keeps no certificate as listed under, so a call that only reads is refused
    // rather than answer from a copy it never saw listed.
    let w = World::new();
    let mut wallet = Paykit::join(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        w.approve(&w.alice, "wallet", &AppScopes::new().pay().build().unwrap()),
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let me = wallet.app_id();
    let first = wallet.app().cert().clone();
    let refused = renew(&w, me, &refused_scopes(), 1_000);
    list(&w, me, &first, &refused);
    let _ = wallet.receive(None).await;
    let _ = wallet.receive(None).await;
    assert_eq!(wallet.app().cert().hash(), refused.hash());
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lc")
        .await
        .unwrap()
        .is_none());
    let error = wallet.requests().await.unwrap_err();
    assert!(is_not_now(&error), "{error:?}");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestoreListing {
    MissingKeys,
    DelayedPage,
    Current,
}

async fn restored_queued_reply_before_wider_keys(listing: RestoreListing) {
    let keys_present = listing != RestoreListing::MissingKeys;
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/inbox".into(),
            code: pubky_dispatch_core::http::ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
    let msg_id = wallet.reject_request(&request, None).await.unwrap();
    assert!(matches!(
        wallet.message_delivery(&msg_id).await.unwrap(),
        Some(paykit_sdk::MessageDelivery::Queued { .. })
    ));
    let me = wallet.app_id();
    let backup = wallet.backup().await.unwrap();
    let earlier = w.alice.dispatch().tip_seq();
    let old = wallet.app().cert().clone();
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        1_000,
    );
    wallet.receive(None).await.unwrap();
    list(&w, me, &old, &wider);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    if keys_present {
        store_bundle(&w, me, &wider);
    }
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(restored.app().restore_held_cursor(), None);
    if listing == RestoreListing::DelayedPage {
        crate::common::delay_listing_pages(&w.alice, earlier);
    }
    let before = w.router.log().len();
    let mut result = restored.flush().await;
    assert_eq!(restored.app().cert().hash(), wider.hash());
    if listing == RestoreListing::DelayedPage {
        // The delayed page does not cover the reader in the current directory.
        assert!(matches!(
            result,
            Err(PaykitError::Client(AppError::Refused(
                ClientRefusal::NotNow(_)
            )))
        ));
        assert_eq!(restored.app().restore_held_cursor(), None);
        assert!(restored.app().listing_owed().await.unwrap());
        assert!(matches!(
            restored.message_delivery(&msg_id).await.unwrap(),
            Some(paykit_sdk::MessageDelivery::Queued { .. })
        ));
        assert!(!shop.receive(None).await.unwrap().applied.contains(&msg_id));
        crate::common::finish_listing(&mut restored).await;
        result = restored.flush().await;
    }
    let verdict = restored.app().restore_held_cursor();
    if keys_present {
        result.as_ref().unwrap();
        assert_eq!(verdict, Some(pubky_dispatch_client::app::HeldCursor::Clean));
        assert!(!restored.app().listing_owed().await.unwrap());
        // Every collection the renewed certificate reads and the first feed verdict
        // precede delivery, including when the first flush completes the whole listing.
        let requests = w.router.log();
        let mut delivery =
            requests[before..].split(|path| path.starts_with("POST ") && path.contains("/inbox?"));
        let before_delivery = delivery.next().unwrap();
        assert!(delivery.next().is_some());
        assert!(delivery.next().is_none());
        let listed: std::collections::BTreeSet<_> = before_delivery
            .iter()
            .filter(|path| path.contains(crate::common::ALICE_ORIGIN))
            .filter_map(|path| path.split_once("records?collection=").map(|(_, id)| id))
            .collect();
        assert_eq!(listed.len(), client_listing_requests(&wider));
        assert!(before_delivery.iter().any(|path| path.contains("/feed?")));
    } else {
        assert_eq!(verdict, None, "expected the actual client key/listing wait");
    }
    let summary = shop.receive(None).await.unwrap();
    assert_eq!(summary.applied.contains(&msg_id), keys_present, "queued reply delivery before first feed verdict; keys={keys_present}, flush={result:?}, verdict={verdict:?}");
    if !keys_present {
        assert!(matches!(
            result.unwrap_err(),
            PaykitError::Client(AppError::Refused(ClientRefusal::NotNow(_)))
        ));
        let error = restored.block(&w.bob_id()).await.unwrap_err();
        assert!(matches!(
            error,
            PaykitError::Client(AppError::Refused(ClientRefusal::NotNow(_)))
        ));
        let marks = restored
            .app()
            .protocol_scan("paykit", b"bk/")
            .await
            .unwrap();
        assert_eq!(marks.len(), 1);
        let mark: serde_json::Value = serde_json::from_slice(&marks[0].1).unwrap();
        assert_eq!(mark["d"]["blocked"], true);
        assert!(mark["d"]["batch"].is_null());
        assert!(matches!(
            restored.message_delivery(&msg_id).await.unwrap(),
            Some(paykit_sdk::MessageDelivery::Queued { .. })
        ));
    }
}

#[tokio::test]
async fn test_restore_first_read_listing_key_wait_holds_the_queued_reply() {
    Box::pin(restored_queued_reply_before_wider_keys(
        RestoreListing::MissingKeys,
    ))
    .await;
}

#[tokio::test]
async fn test_restore_first_read_listing_with_keys_sends_the_queued_reply() {
    Box::pin(restored_queued_reply_before_wider_keys(
        RestoreListing::DelayedPage,
    ))
    .await;
}

#[tokio::test]
async fn test_restore_first_flush_with_complete_listing_delivers_the_queued_reply() {
    Box::pin(restored_queued_reply_before_wider_keys(
        RestoreListing::Current,
    ))
    .await;
}

async fn wallet_with_multiple_listing_pages(w: &World, storage: Arc<dyn StateStore>) -> Paykit {
    w.join_with(
        &w.alice,
        "wallet",
        scopes_past_one_read().build().unwrap(),
        PaykitConfig::default(),
        storage,
    )
    .await
}

#[tokio::test]
async fn test_reconcile_waits_for_the_last_collection_of_the_wallet() {
    use pubky_dispatch_client::app::LISTING_PAGES_PER_READ;
    let w = World::new();
    let storage = store();
    let mut wallet = wallet_with_multiple_listing_pages(&w, Arc::clone(&storage)).await;
    let collections = client_listing_requests(wallet.app().cert());
    let budget = LISTING_PAGES_PER_READ as usize;
    assert!(collections > budget);
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert!(!wallet.app().listing_owed().await.unwrap());
    let before = w.router.log().len();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "records?collection".into(),
            after: budget,
        });
    let result = wallet.reconcile().await;
    let pages = w.router.log()[before..]
        .iter()
        .filter(|request| request.contains("records?collection"))
        .count();
    assert!(matches!(
        result.unwrap_err().refusal(),
        Some(Refusal::NotNow(paykit_sdk::NotNowReason::RecordsUnlisted {
            retry: paykit_sdk::ListingRetry::Reconcile
        }))
    ));
    assert_eq!(pages, budget);

    // This scan was opened by reconcile. A feed read has no owed listing to finish.
    let before = w.router.log().len();
    let read = wallet.receive(None).await.unwrap();
    assert!(read.records_unlisted.is_none(), "{read:?}");
    assert!(w.router.log()[before..]
        .iter()
        .all(|route| !route.contains("records?collection")));

    let id = wallet.app_id();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, storage, id, w.clock.clone())
        .await;
    // The next collection is unavailable once. Its error leaves the listing at that page.
    assert!(wallet.reconcile().await.is_err());
    let mut remaining = collections - budget;
    while remaining > 0 {
        let before = w.router.log().len();
        let result = wallet.reconcile().await;
        let pages = w.router.log()[before..]
            .iter()
            .filter(|request| request.contains("records?collection"))
            .count();
        assert_eq!(pages, remaining.min(budget));
        remaining -= pages;
        if remaining == 0 {
            result.unwrap();
        } else {
            assert!(matches!(
                result.unwrap_err().refusal(),
                Some(Refusal::NotNow(paykit_sdk::NotNowReason::RecordsUnlisted {
                    retry: paykit_sdk::ListingRetry::Reconcile
                }))
            ));
        }
    }
}

#[tokio::test]
async fn test_restore_keeps_records_unlisted_until_the_last_page_after_reload() {
    let w = World::new();
    let mut wallet = wallet_with_multiple_listing_pages(&w, store()).await;
    let id = wallet.app_id();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let storage = store();
    let mut wallet = Box::pin(Paykit::restore(
        w.env(&w.alice, Arc::clone(&storage)),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    let collections = client_listing_requests(wallet.app().cert());
    let budget = pubky_dispatch_client::app::LISTING_PAGES_PER_READ as usize;
    assert!(collections > budget);
    let partial = wallet.receive(None).await.unwrap();
    assert!(partial.report.more);
    assert!(!partial.report.stopped);
    assert!(wallet.app().listing_owed().await.unwrap());
    assert!(wallet
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_some());
    drop(wallet);

    let mut wallet = w
        .load_on_clock(&w.alice, storage, id, Arc::clone(&w.clock))
        .await;
    assert!(wallet
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_some());
    for first_page in (budget..collections).step_by(budget) {
        let read = wallet.receive(None).await.unwrap();
        let more = collections - first_page > budget;
        assert_eq!(wallet.app().listing_owed().await.unwrap(), more);
        if more {
            assert!(read.report.more && !read.report.stopped);
            assert!(wallet
                .app()
                .protocol_get("paykit", b"nl")
                .await
                .unwrap()
                .is_some());
        }
    }
    assert!(wallet
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn test_certificate_keys_awaited_after_a_restore_raise_no_floor_alarm() {
    // Paykit wire 5.6, Seen floor and permanence: the wallet saw the floor live and is renewed
    // to read more, the new scope's keys not given yet, then restored on a fresh device. It
    // holds `paykit_pay` but lists nothing while it waits for those keys, so the floor it
    // doesn't hold is no absence: no rollback alarm.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let floor = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            "paykit.block_floor",
            paykit_lib::collections::Collection::BlockFloor.fixed_policy(),
        ),
        &paykit_lib::derive::natural_key::block_floor(&w.alice_id()),
    );
    wallet
        .app_mut()
        .put_record(
            &floor,
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let first = wallet.app().cert().clone();
    let wider = renew(
        &w,
        me,
        &AppScopes::new().pay().request().build().unwrap(),
        1_000,
    );
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &wider);
    let _ = wallet.receive(None).await;
    assert!(wallet
        .app()
        .cert()
        .scopes()
        .iter()
        .any(|s| s == "paykit_request"));
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Box::pin(Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    for _ in 0..3 {
        let _ = restored.receive(None).await;
    }
    assert!(restored
        .app()
        .shared_record(&restored.app().record_key(&floor).unwrap())
        .await
        .unwrap()
        .is_none());
    // A backup keeps what the app holds of the floor first, as a receive's end does.
    let _ = restored.backup().await;
    assert!(restored.app().alarm().is_none());
}

#[tokio::test]
async fn test_certificate_renewed_without_pay_raises_no_floor_alarm_after_a_restore() {
    // Paykit wire 5.6, Seen floor and permanence: the wallet saw the floor live, is renewed
    // without `paykit_pay` and restored on a fresh device. Its listing doesn't read the floor,
    // so the floor's absence from what it holds is no absence: no rollback alarm.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let floor = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            "paykit.block_floor",
            paykit_lib::collections::Collection::BlockFloor.fixed_policy(),
        ),
        &paykit_lib::derive::natural_key::block_floor(&w.alice_id()),
    );
    wallet
        .app_mut()
        .put_record(
            &floor,
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    assert!(!wallet
        .app()
        .cert()
        .scopes()
        .iter()
        .any(|s| s == "paykit_pay"));
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Box::pin(Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    for _ in 0..3 {
        restored.receive(None).await.unwrap();
    }
    assert!(restored.app().alarm().is_none());
}

/// The outcome `attempt` shows on the claim of `obligation`.
async fn attempt_shows(
    wallet: &mut Paykit,
    obligation: &[u8; 32],
    attempt: paykit_lib::AttemptId,
) -> pubky_dispatch_core::claims::Outcome {
    wallet
        .app_mut()
        .read_claim(obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .outcome
}

/// A payment left running, backed up, then marked `unknown` by its user and the app renewed
/// to `paykit_contacts`. Restored under that scope, the resume asks the method about the entry
/// without writing; the method's own answer is `Failed`, while its history shows the payment
/// paid (`history_paid`) or still running. Renewed to `paykit_pay` again, the resume writes
/// no `failed` over the `unknown`: paid history goes the paid way, running history holds
/// (Paykit spec 7.1, 7.2, 7.3).
async fn restored_unknown_held_without_pay(history_paid: bool) {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let backup = wallet.backup().await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let orphan_after_s = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt_id.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Unknown,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    if history_paid {
        w.rail.settle(&attempt_id, true);
    }
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(restored.app().cert().hash(), reduced.hash());
    restored.resume_payments().await.unwrap();
    let regranted = renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = restored.receive(None).await;
    list(&w, me, &reduced, &regranted);
    crate::common::finish_listing(&mut restored).await;
    assert_eq!(restored.app().cert().hash(), regranted.hash());
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, paykit_sdk::PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let shown = attempt_shows(&mut restored, &obligation, attempt_id).await;
    let expected = if history_paid {
        pubky_dispatch_core::claims::Outcome::Done
    } else {
        pubky_dispatch_core::claims::Outcome::Unknown
    };
    assert_eq!(shown, expected);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_certificate_restored_unknown_held_without_pay_kept_failed_paid_history_is_done() {
    restored_unknown_held_without_pay(true).await;
}

#[tokio::test]
async fn test_certificate_restored_unknown_held_without_pay_kept_failed_pending_history_holds() {
    restored_unknown_held_without_pay(false).await;
}

/// Restored under `paykit_contacts`, a payment whose method keeps the `Pending` its `pay`
/// gave, while its history, which survives the restore, shows it made since: the lookup
/// without `paykit_pay` reads the history and journals the proof (Paykit spec 7.2).
#[tokio::test]
async fn test_certificate_restored_kept_pending_answer_reads_paid_history_without_pay() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let backup = wallet.backup().await.unwrap();
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    w.rail.settle(&attempt_id, true);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    let resumed = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [paykit_sdk::PayOutcome::PaidOutcomeUnwritten { attempt_id: paid, .. }] if *paid == attempt_id
        ),
        "{resumed:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert!(payments[0].paid_by_method, "{payments:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// Without `paykit_pay`, a restored handoff whose history's retention ends while the method
/// looks it up: the empty history is judged when it answers, past the retention, so nothing
/// is journaled failed (Paykit spec 7.2).
#[tokio::test]
async fn test_certificate_reduced_scope_retention_ending_during_the_lookup_journals_nothing() {
    const RETENTION_MS: u64 = 24 * crate::common::HOUR_MS;
    let (w, mut restored, attempt_id) =
        reduced_scope_restored_open_attempt_with_history(true).await;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(RETENTION_MS)
        .with_history_survives_restore(true),
    );
    w.rail.forget_history(&attempt_id);
    // Journaled before now: at now plus the retention, the retention has ended.
    let ended = w.clock.now_ms() + RETENTION_MS;
    let clock = Arc::clone(&w.clock);
    w.rail.during_next_lookup(move || clock.set_ms(ended));
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, paykit_sdk::PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Paying, "{payments:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_certificate_closed_confirms_no_own_identity() {
    // The app still holds its earlier certificate: one its signer renewed counts until the
    // renewal is closed (Dispatch spec 3.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let scopes = AppScopes::new().pay().build().unwrap();
    let renewed = renew_for(&w, &w.alice, "wallet", me, &scopes, 1_000);
    list_for(&w.alice, me, &old, &renewed);
    w.clock.advance_ms(61_000);
    wallet.confirm_own_identity().await.unwrap();

    let until = w.clock.now_ms();
    w.alice
        .next_doc(|body| body.renewed.iter_mut().for_each(|r| r.until = Some(until)))
        .unwrap();
    w.clock.advance_ms(61_000);
    let error = wallet.confirm_own_identity().await.unwrap_err();
    assert!(
        matches!(error.refusal(), Some(Refusal::NotCurrent(_))),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_certificate_expired_confirms_no_own_identity() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    wallet.confirm_own_identity().await.unwrap();
    let left = wallet.app().cert().expires_at() - w.clock.now_ms();
    w.clock.advance_ms(left + 1_000);
    let error = wallet.confirm_own_identity().await.unwrap_err();
    assert!(
        matches!(error.refusal(), Some(Refusal::NotCurrent(_))),
        "{error:?}"
    );
}
