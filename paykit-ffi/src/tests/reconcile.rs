//! Wallet reconciliation and provider loss (Paykit spec 7.3).

use super::{
    method::Account,
    refusal::categorized,
    signer,
    wallet::{enrolled_payer, enrolled_wallet, run},
};
use crate::{
    ConfirmedResolution, DoubtfulAttempt, NativeWallet, ReconciliationFinish, RuntimeTimer,
    WalletError, WalletReconciliation, WalletScopes,
};
use paykit_lib::{
    collections::Collection,
    derive::request_obligation,
    recovery::{RecoveryCommitments, RecoveryWitness, RECOVERY_UPLOAD_LABEL},
    Asset, AttemptId, Decimal, PaymentAmount, PaymentReference,
};
use paykit_sdk::{AppScopes, Paykit, RequestDestination, RequestDraft, RequestRef};
use pubky_dispatch_client::{
    app::{ClaimOp, Collection as DispatchCollection, ObligationDeadline, OpBatch, RecordTarget},
    store::MemoryStore,
};
use pubky_dispatch_core::{
    claims::Outcome,
    enc::{b64, lp},
    records::{IdentityDoc, DAY_MS},
    shared::ApplicationRef,
};
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use std::{error::Error, sync::Arc};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn refused<T>(result: Result<T, WalletError>, case: &str, code: &str) -> TestResult {
    let (actual, failure) = result
        .err()
        .and_then(categorized)
        .ok_or("expected a categorized wallet refusal")?;
    assert_eq!((actual, failure.code().as_str()), (case, code));
    Ok(())
}

pub(super) async fn receive(wallet: &NativeWallet, generation: u64) -> TestResult {
    for _ in 0..12 {
        let page = wallet.receive_and_look_up().await?;
        if page.generation >= generation
            && !page.stopped
            && !page.more
            && page.records_unlisted.is_none()
        {
            return Ok(());
        }
    }
    Err("wallet did not finish its record listing".into())
}

/// Finish Paykit's part of `wallet`'s reconciliation as a host does after each receive.
pub(super) async fn finish(wallet: &NativeWallet) -> TestResult {
    for _ in 0..8 {
        match wallet.finish_reconciliation().await? {
            ReconciliationFinish::Done { .. } => return Ok(()),
            ReconciliationFinish::Later => {
                wallet.receive_and_look_up().await?;
            }
        }
    }
    Err("Paykit's finish never got past Later".into())
}

/// As [`finish`], then `swap`'s part.
pub(super) async fn finish_with_swap(wallet: &NativeWallet) -> TestResult {
    finish(wallet).await?;
    assert!(matches!(
        wallet.finish_swap_reconciliation().await?,
        ReconciliationFinish::Done { report: None }
    ));
    Ok(())
}

pub(super) async fn reconcile(wallet: &NativeWallet) -> TestResult<WalletReconciliation> {
    for _ in 0..12 {
        match wallet.reconcile().await {
            // The records are still being listed: a wait.
            Err(WalletError::RetryLater { failure }) if failure.code() == "records_unlisted" => {
                continue
            }
            result => return Ok(result?),
        }
    }
    Err("reconciliation did not finish its record listing".into())
}

async fn publish_report(
    wallet: &mut Paykit,
    opening: &IdentityDoc,
    commitments: &RecoveryCommitments,
) -> TestResult<ApplicationRef> {
    let app = wallet.app_mut();
    let original = app.app_id();
    let field = commitments.signing_field(opening, &original)?;
    let signature = app.sign_protocol(RECOVERY_UPLOAD_LABEL, &[&field])?;
    let value = serde_json::to_vec(&serde_json::json!({
        "v": 1,
        "cutoff": b64(&commitments.cutoff),
        "inventory": b64(&commitments.inventory),
        "dispositions": b64(&commitments.dispositions),
        "signature": b64(&signature),
        "author_certificate": app.cert().signed(),
    }))?;
    let family = Collection::RecoveryUploads;
    let target = RecordTarget::new(
        DispatchCollection::new(family.name(), family.fixed_policy()),
        &lp(&[&original, &opening.hash()]),
    );
    app.put_record(&target, &value, vec![]).await?;
    let applied = app
        .read_record_application(&target)
        .await?
        .ok_or("missing report write")?;
    Ok(applied.application)
}

async fn members(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        recovery: true,
        ..Default::default()
    };
    let (_, wallet, id, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    receive(&wallet, 0).await?;
    assert!(wallet.recovery_members().await?.is_none());
    let commitments = wallet
        .lend(async |app| {
            RecoveryCommitments::from_evidence(
                &[RecoveryWitness::Identity(app.app().own_identity())],
                &[],
                &[],
            )
        })
        .await??;

    let buyer = world.identity("buyer")?;
    let successor = "https://recovered-buyer.payments.test";
    world.advance_ms(11 * 60_000);
    world
        .set_account_missing("https://buyer.payments.test", &buyer, true)
        .await?;
    world.add_dispatch(successor, &[&buyer]).await?;
    let opening = Box::pin(signer.declare_provider_loss(
        successor,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    Box::pin(signer.end_staged_admission()).await?;
    receive(&wallet, opening.generation()).await?;
    reconcile(&wallet).await?;
    finish(&wallet).await?;
    world.advance_ms(3_000);
    let write = wallet
        .lend(async |app| Box::pin(publish_report(app, &opening, &commitments)).await)
        .await??;
    receive(&wallet, opening.generation()).await?;
    let members = wallet
        .recovery_members()
        .await?
        .ok_or("missing recovery opening")?;
    assert_eq!(members.opening, opening.hash());
    assert_eq!(members.loss.generation, opening.generation());
    assert!(members.loss.uncertain_until_ms >= members.loss.declared_at_ms);
    assert!(members.loss.payment.is_none());
    assert_eq!(members.originals.as_slice(), std::slice::from_ref(&id));
    assert!(members.removed.is_empty());
    let [report] = members.reports.as_slice() else {
        return Err("expected one verified report".into());
    };
    assert_eq!(report.original, id);
    assert_eq!(report.publisher, id);
    assert_eq!(report.application.generation, write.generation);
    assert_eq!(report.application.seq, write.seq);
    assert_eq!(report.application.item_hash, write.item_hash);
    assert_eq!(report.cutoff, commitments.cutoff);
    assert_eq!(report.inventory, commitments.inventory);
    assert_eq!(report.dispositions, commitments.dispositions);
    wallet.shutdown().await?;
    Ok(())
}

/// Another own app joined before the loss: the wallet publishes that app's report, signed by
/// it, and the signer then removes it. The members show each id where it belongs.
async fn members_of_another_app(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        recovery: true,
        ..Default::default()
    };
    let (_, wallet, id, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    receive(&wallet, 0).await?;
    let buyer = world.identity("buyer")?;
    let grant = AppScopes::new().pay().build()?;
    let names = grant.scopes.iter().map(String::as_str).collect::<Vec<_>>();
    let asking = Asking::for_scopes(world.app_keys(&buyer, "laptop")?, &names)?;
    let review = signer.review(asking.request.signed(), &asking.auth)?;
    let approval = Box::pin(signer.approve(review)).await?;
    let mut laptop = Box::pin(Paykit::join(
        world.app_env(Arc::new(MemoryStore::new())),
        Default::default(),
        asking.join_request(buyer.public(), &approval)?,
        wallet.rail(),
        Arc::new(RuntimeTimer),
    ))
    .await?;
    signer.claim_delivered(&approval.request).await?;
    let laptop_id = laptop.app_id();
    let commitments = RecoveryCommitments::from_evidence(
        &[RecoveryWitness::Identity(laptop.app().own_identity())],
        &[],
        &[],
    )?;

    let successor = "https://recovered-buyer.payments.test";
    world.advance_ms(11 * 60_000);
    world
        .set_account_missing("https://buyer.payments.test", &buyer, true)
        .await?;
    world.add_dispatch(successor, &[&buyer]).await?;
    let opening = Box::pin(signer.declare_provider_loss(
        successor,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    Box::pin(signer.end_staged_admission()).await?;
    receive(&wallet, opening.generation()).await?;
    reconcile(&wallet).await?;
    finish(&wallet).await?;
    world.advance_ms(3_000);
    // The laptop signs its report; the wallet publishes it (Paykit wire 5.10).
    let field = commitments.signing_field(&opening, &laptop_id)?;
    let signature = laptop
        .app_mut()
        .sign_protocol(RECOVERY_UPLOAD_LABEL, &[&field])?;
    let certificate = laptop.app().cert().signed().clone();
    wallet
        .lend(async |app| -> TestResult {
            let value = serde_json::to_vec(&serde_json::json!({
                "v": 1,
                "cutoff": b64(&commitments.cutoff),
                "inventory": b64(&commitments.inventory),
                "dispositions": b64(&commitments.dispositions),
                "signature": b64(&signature),
                "author_certificate": certificate,
            }))?;
            let family = Collection::RecoveryUploads;
            let target = RecordTarget::new(
                DispatchCollection::new(family.name(), family.fixed_policy()),
                &lp(&[&laptop_id, &opening.hash()]),
            );
            app.app_mut().put_record(&target, &value, vec![]).await?;
            Ok(())
        })
        .await??;
    // The signer removes the laptop from the recovered identity.
    Box::pin(signer.revoke(
        laptop_id,
        None,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    receive(&wallet, opening.generation()).await?;
    let members = wallet
        .recovery_members()
        .await?
        .ok_or("missing recovery opening")?;
    assert_eq!(members.originals.as_slice(), std::slice::from_ref(&id));
    assert_eq!(members.removed, [laptop_id.to_vec()]);
    let [report] = members.reports.as_slice() else {
        return Err("expected the laptop's report".into());
    };
    assert_eq!(report.original, laptop_id);
    assert_eq!(report.publisher, id);
    assert_ne!(report.original, report.publisher);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_recovery_members_name_a_removed_app_and_another_publisher() {
    run(Backend::Scripted, members_of_another_app);
    run(Backend::Service, members_of_another_app);
}

#[test]
fn test_recovery_members_follow_the_signed_opening() {
    run(Backend::Scripted, members);
    run(Backend::Service, members);
}

async fn no_recovery_grant(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, wallet, _, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    receive(&wallet, 0).await?;
    refused(
        wallet.recovery_members().await,
        "needs_user",
        "scope_missing",
    )?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_recovery_members_require_the_recovery_grant() {
    run(Backend::Scripted, no_recovery_grant);
    run(Backend::Service, no_recovery_grant);
}

pub(super) async fn shop(world: &World, wallet: &NativeWallet) -> TestResult<Paykit> {
    let owner = world.identity("shop")?;
    let mut signer = Box::pin(signer::serving(world, "shop")).await?;
    let grant = AppScopes::new().request().build()?;
    let names = grant.scopes.iter().map(String::as_str).collect::<Vec<_>>();
    let asking = Asking::for_scopes(world.app_keys(&owner, "wallet")?, &names)?;
    let review = signer.review(asking.request.signed(), &asking.auth)?;
    let approval = Box::pin(signer.approve(review)).await?;
    let mut shop = Box::pin(Paykit::join(
        world.app_env(Arc::new(MemoryStore::new())),
        Default::default(),
        asking.join_request(owner.public(), &approval)?,
        wallet.rail(),
        Arc::new(RuntimeTimer),
    ))
    .await?;
    signer.claim_delivered(&approval.request).await?;
    for _ in 0..8 {
        let page = Box::pin(shop.receive(None)).await?;
        if !page.report.more && page.records_unlisted.is_none() {
            wallet.allow_connect(owner.public().into()).await?;
            shop.app_mut()
                .allow_connect(&world.identity("buyer")?.public())
                .await?;
            return Ok(shop);
        }
    }
    Err("shop did not finish its record listing".into())
}

struct OpenAttempt {
    request: RequestRef,
    obligation: [u8; 32],
    id: AttemptId,
}

impl OpenAttempt {
    // An authenticated request with an open claim, absent from the wallet's journal
    // and the method's history, as can happen after a restore (Paykit spec 7.3).
    async fn on_request(
        world: &World,
        wallet: &NativeWallet,
        shop: &mut Paykit,
        reference: &str,
    ) -> TestResult<Self> {
        let deadline = world
            .now_ms()
            .checked_add(3_600_000)
            .ok_or("deadline overflow")?;
        let draft = RequestDraft::new(
            PaymentAmount {
                asset: Asset::new("btc")?,
                value: Decimal::new("1")?,
            },
            PaymentReference::new(reference)?,
            RequestDestination::Any,
        )
        .with_payment_deadline_ms(deadline);
        let sent = Box::pin(shop.send_request(world.identity("buyer")?.public(), draft)).await?;
        assert!(matches!(
            sent.delivery,
            paykit_sdk::MessageDelivery::Accepted { .. }
        ));
        let request = sent.request.ok_or("missing signed request")?;
        receive(wallet, 0).await?;
        let id = AttemptId::generate()?;
        let pin = deadline.checked_add(1).ok_or("claim deadline overflow")?;
        let obligation = wallet
            .lend(async |app| -> TestResult<[u8; 32]> {
                let key = request_obligation(
                    app.app().naming_key(),
                    &request.payee,
                    &request.request_hash,
                    0,
                );
                let claim = ClaimOp::attempt(key, 0, id.to_bytes(), 300, Some(pin));
                app.app_mut()
                    .submit_batch(
                        OpBatch::for_protocol("paykit")
                            .op(claim.kind())
                            .obligation_deadline(key, ObligationDeadline::At(pin)),
                    )
                    .await?;
                Ok(key)
            })
            .await??;
        Ok(Self {
            request,
            obligation,
            id,
        })
    }

    fn handle(&self, report: &WalletReconciliation) -> TestResult<Arc<DoubtfulAttempt>> {
        let row = report
            .doubtful
            .iter()
            .find(|row| row.obligation == self.obligation)
            .ok_or("missing doubtful obligation")?;
        assert_eq!(
            row.request_hash.as_deref(),
            Some(self.request.request_hash.as_slice())
        );
        let [attempt] = row.attempts.as_slice() else {
            return Err("expected one doubtful attempt".into());
        };
        assert_eq!(attempt.attempt_id(), self.id.to_text());
        Ok(Arc::clone(attempt))
    }

    async fn outcome(&self, wallet: &NativeWallet) -> TestResult<Option<Outcome>> {
        let read = wallet
            .lend(async |app| app.app_mut().read_claim(&self.obligation).await)
            .await??;
        Ok(read.and_then(|claim| {
            claim
                .view
                .attempt(&self.id.to_bytes())
                .map(|attempt| attempt.outcome)
        }))
    }
}

async fn resolve(world: &World) -> TestResult {
    use ConfirmedResolution::{Failed, Paid, Unknown};
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, wallet, _, _) = Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    receive(&wallet, 0).await?;
    let mut shop = Box::pin(shop(world, &wallet)).await?;
    let first = Box::pin(OpenAttempt::on_request(world, &wallet, &mut shop, "first")).await?;
    let second = Box::pin(OpenAttempt::on_request(world, &wallet, &mut shop, "second")).await?;
    world.advance_ms(301_000);
    receive(&wallet, 0).await?;
    let report = reconcile(&wallet).await?;
    assert!(!report.payer_skipped);
    let paid = first.handle(&report)?;
    let uncertain = second.handle(&report)?;

    assert_eq!(first.outcome(&wallet).await?, Some(Outcome::Open));
    wallet.resolve_confirmed_attempt(paid, Paid).await?;
    assert_eq!(first.outcome(&wallet).await?, Some(Outcome::Done));
    assert_eq!(second.outcome(&wallet).await?, Some(Outcome::Open));
    wallet.resolve_confirmed_attempt(uncertain, Unknown).await?;
    assert_eq!(second.outcome(&wallet).await?, Some(Outcome::Unknown));
    let report = reconcile(&wallet).await?;
    assert!(report
        .doubtful
        .iter()
        .all(|row| row.obligation != first.obligation));
    let remaining = second.handle(&report)?;
    wallet
        .resolve_confirmed_attempt(remaining.clone(), Failed)
        .await?;
    assert_eq!(second.outcome(&wallet).await?, Some(Outcome::Failed));
    assert!(reconcile(&wallet).await?.doubtful.is_empty());

    // The failed claim expires after its pinned deadline and reconciliation window (Dispatch wire 6.8).
    world.advance_ms(31 * DAY_MS);
    receive(&wallet, 0).await?;
    assert_eq!(second.outcome(&wallet).await?, None);
    refused(
        wallet.resolve_confirmed_attempt(remaining, Paid).await,
        "permanent",
        "not_found",
    )?;
    assert_eq!(account.count(), 0);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_doubtful_attempt_resolves_its_original_claim_until_expiry() {
    run(Backend::Scripted, resolve);
    run(Backend::Service, resolve);
}

/// A payment the method charged, whose answer was lost, restored from a backup after a
/// provider loss: the new service holds no claim for it, so only the journal entry's own
/// handle can carry the user's answer (Paykit spec 7.2, 7.3).
async fn restored_handoff(world: &World, resolution: ConfirmedResolution) -> TestResult {
    use crate::{PaymentOptions, PaymentStage};
    use paykit_lib::{PaymentEndpointIdentifier, PaymentEndpointPayload};
    use std::sync::atomic::Ordering;
    let root = tempfile::tempdir()?;
    // Its `pay` is held past the wallet's wait.
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        recovery: true,
        ..Default::default()
    };
    let (_, wallet, id, mut signer) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account.clone(),
        scopes,
        None,
    ))
    .await?;
    receive(&wallet, 0).await?;
    let mut shop = Box::pin(shop(world, &wallet)).await?;
    let draft = RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("1")?,
        },
        PaymentReference::new("restored")?,
        RequestDestination::Endpoints(std::collections::BTreeMap::from([(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
            PaymentEndpointPayload::new("lnbc1restored")?,
        )])),
    );
    let request = Box::pin(shop.send_request(world.identity("buyer")?.public(), draft))
        .await?
        .request
        .ok_or("missing request")?;
    receive(&wallet, 0).await?;

    // The method charges, then its answer is lost: the entry stays open in the journal.
    account.throw_after_charge.store(true, Ordering::SeqCst);
    {
        let mut paying = Box::pin(wallet.pay_request(request.into(), PaymentOptions::default()));
        tokio::select! {
            biased;
            _ = account.entered.notified() => {},
            _ = &mut paying => return Err("the payment never reached the method".into()),
        }
    }
    let backup = wallet.backup().await?;
    account.park.store(false, Ordering::SeqCst);
    account.finish.notify_one();
    wallet.shutdown().await?;

    // The provider is lost; the backup comes back on a new device, and the method can't
    // tell yet whether the payment settled.
    world.advance_ms(11 * 60_000);
    let buyer = world.identity("buyer")?;
    let successor = "https://recovered-buyer.payments.test";
    world
        .set_account_missing("https://buyer.payments.test", &buyer, true)
        .await?;
    world.add_dispatch(successor, &[&buyer]).await?;
    let opening = Box::pin(signer.declare_provider_loss(
        successor,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    Box::pin(signer.end_staged_admission()).await?;
    account.lookup_pending.store(true, Ordering::SeqCst);
    let other = tempfile::tempdir()?;
    let host = super::wallet::host(world, other.path(), account.clone());
    let restored = host.restore(id, backup).await?;
    receive(&restored, opening.generation()).await?;
    reconcile(&restored).await?;
    let entries = restored.payments().await?;
    let [entry] = entries.as_slice() else {
        return Err("expected the restored payment".into());
    };
    assert!(entry.restored);
    assert_eq!(entry.attempt.attempt_id(), entry.attempt_id);
    let obligation: [u8; 32] = crate::fixed(entry.obligation.clone(), "obligation")?;
    assert!(restored
        .lend(async |app| app.app_mut().read_claim(&obligation).await)
        .await??
        .is_none());

    // The user's answer goes to the journal entry through its handle.
    restored
        .resolve_confirmed_attempt(entry.attempt.clone(), resolution)
        .await?;
    let after = restored.payments().await?;
    let [settled] = after.as_slice() else {
        return Err("expected the resolved payment".into());
    };
    assert!(matches!(settled.stage, PaymentStage::Finished));
    // The user's word, not the method's, finishes the entry: the method still reports
    // nothing (Paykit spec 7.2).
    assert!(!settled.paid_by_method);
    assert_eq!(settled.attempt_id, entry.attempt_id);
    assert_eq!(account.count(), 1);
    restored.shutdown().await?;
    Ok(())
}

/// The method's own `pay` answers late, after the wallet was restored in this process from a
/// backup taken while it ran. Its history lives only on the device, so no record in it can
/// finish the restored entry, but this answer is the method's own answer to the handoff: it
/// finishes the entry as failed, and the wallet's worker lets the answer go instead of
/// retrying (Paykit spec 7.2; Dispatch spec 12.4). The reconcile runs while the `pay` still
/// counts as in flight (`in_flight`), where the bindings answer `pending` without asking the
/// host, or after that window, where the host's lookup answers; the window is set by the test,
/// not by how long the steps take.
async fn late_answer_after_restore(world: &World, in_flight: bool) -> TestResult {
    use crate::{PaymentDecision, PaymentOptions, PaymentOutcome, PaymentStage};
    use paykit_lib::{PaymentEndpointIdentifier, PaymentEndpointPayload};
    use std::sync::atomic::Ordering;
    let root = tempfile::tempdir()?;
    // Its `pay` is held past the wallet's wait, and then fails.
    let account = Arc::new(
        Account::open_held(root.path(), world.clock().clone()).with_history_lost_at_restore(),
    );
    account.fail_pay.store(true, Ordering::SeqCst);
    let (host, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    receive(&wallet, 0).await?;
    let mut shop = Box::pin(shop(world, &wallet)).await?;
    let draft = RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("1")?,
        },
        PaymentReference::new("late-answer")?,
        RequestDestination::Endpoints(std::collections::BTreeMap::from([(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
            PaymentEndpointPayload::new("lnbc1late")?,
        )])),
    );
    let request = Box::pin(shop.send_request(world.identity("buyer")?.public(), draft))
        .await?
        .request
        .ok_or("missing request")?;
    receive(&wallet, 0).await?;
    let paying = Box::pin(wallet.pay_request(request.into(), PaymentOptions::default())).await?;
    let PaymentDecision::Outcome {
        outcome: PaymentOutcome::Pending { attempt_id },
    } = paying.decision
    else {
        return Err("expected the payment pending past the wallet's wait".into());
    };
    let flights = crate::flights::Flights::process();
    flights.set_in_flight(&attempt_id, in_flight);
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    let restored = host.restore(id.clone(), backup).await?;
    let lookups_before = account.lookups.load(Ordering::SeqCst);
    reconcile(&restored).await?;
    let lookups = account.lookups.load(Ordering::SeqCst) - lookups_before;
    if in_flight {
        // The bindings answered for the running `pay`: the host was not asked.
        assert_eq!(lookups, 0);
    } else {
        assert!(lookups > 0);
    }

    // The method answers now: nothing was paid.
    account.park.store(false, Ordering::SeqCst);
    account.finish.notify_one();
    let app: crate::flights::AppId = crate::fixed(id, "app id")?;
    let mut finished = false;
    for _ in 0..1000 {
        let entries = restored.payments().await?;
        let entry = entries
            .iter()
            .find(|entry| entry.attempt_id == attempt_id)
            .ok_or("the restored payment is gone")?;
        if matches!(entry.stage, PaymentStage::Finished) && flights.late_of(&app).is_empty() {
            assert!(entry.restored);
            finished = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        finished,
        "the late answer did not finish the restored payment"
    );
    assert!(restored
        .payment_outcomes()
        .await?
        .iter()
        .any(|outcome| matches!(
            outcome,
            PaymentOutcome::Failed { attempt_id: failed, .. } if *failed == attempt_id
        )));
    assert_eq!(account.count(), 0);
    restored.shutdown().await?;
    Ok(())
}

/// Another copy of the wallet, restored on another device, takes over: this one says so once it
/// read it, also right after a load, and refuses each call that reads, sends or backs up. A
/// restore of the other copy's newest backup on this device takes it back (Dispatch spec 3.6,
/// 12.4).
async fn another_copy_took_over(world: &World) -> TestResult {
    let (root, other) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, wallet, id, _signer) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    receive(&wallet, 0).await?;
    let backup = wallet.backup().await?;
    let account = Arc::new(Account::open(other.path(), world.clock().clone()));
    let copy = super::wallet::host(world, other.path(), account)
        .restore(id.clone(), backup)
        .await?;
    receive(&copy, 0).await?;
    assert_eq!(copy.paused().await?, None);

    assert_eq!(wallet.paused().await?, None);
    assert!(wallet.receive_and_look_up().await?.stopped);
    let pause = wallet
        .paused()
        .await?
        .ok_or("the first copy didn't pause")?;
    wallet.shutdown().await?;
    let wallet = host.load(id.clone()).await?;
    assert_eq!(wallet.paused().await?, Some(pause));
    for refused in [
        wallet.receive_and_look_up().await.err(),
        wallet.backup().await.err(),
        wallet.flush().await.err(),
    ] {
        let (category, failure) = refused.and_then(categorized).ok_or("a paused call went")?;
        assert_eq!((category, failure.code().as_str()), ("recovery", "paused"));
    }
    wallet.shutdown().await?;

    let newest = copy.backup().await?;
    let back = host.restore(id, newest).await?;
    assert_eq!(back.paused().await?, None);
    receive(&back, 0).await?;
    back.shutdown().await?;
    copy.shutdown().await?;
    Ok(())
}

#[test]
fn test_wallet_pauses_once_another_copy_took_over_until_a_restore_here() {
    run(Backend::Scripted, another_copy_took_over);
    run(Backend::Service, another_copy_took_over);
}

async fn late_answer_after_restore_in_flight(world: &World) -> TestResult {
    late_answer_after_restore(world, true).await
}

async fn late_answer_after_restore_past_the_window(world: &World) -> TestResult {
    late_answer_after_restore(world, false).await
}

#[test]
fn test_doubtful_attempt_restored_in_process_finished_by_the_late_answer() {
    run(Backend::Scripted, late_answer_after_restore_in_flight);
    run(Backend::Service, late_answer_after_restore_in_flight);
}

#[test]
fn test_doubtful_attempt_restored_in_process_finished_by_the_late_answer_past_the_window() {
    run(Backend::Scripted, late_answer_after_restore_past_the_window);
    run(Backend::Service, late_answer_after_restore_past_the_window);
}

/// The host's `pay` for a payment answers late that it failed. Before it does, the host's own
/// history shows the payment running past the in-flight window (`running_history`), and the
/// host records a charge for it (`charged`), or neither. The late answer is the method's own
/// answer to the handoff, never its history: the host's lookup is asked, a charge it shows
/// makes the payment paid, and a doubt its history raised stays, so the payment is never
/// written failed over what the history showed (Paykit spec 7.1, No new attempt once paid;
/// 7.2).
async fn late_failed_answer(world: &World, running_history: bool, charged: bool) -> TestResult {
    use crate::{PaymentDecision, PaymentOptions, PaymentOutcome, PaymentStage};
    use paykit_lib::{PaymentEndpointIdentifier, PaymentEndpointPayload};
    use std::sync::atomic::Ordering;
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    account.fail_pay.store(true, Ordering::SeqCst);
    let (_host, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    receive(&wallet, 0).await?;
    let mut shop = Box::pin(shop(world, &wallet)).await?;
    let draft = RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("1")?,
        },
        PaymentReference::new("late-failed")?,
        RequestDestination::Endpoints(std::collections::BTreeMap::from([(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
            PaymentEndpointPayload::new("lnbc1late")?,
        )])),
    );
    let request = Box::pin(shop.send_request(world.identity("buyer")?.public(), draft))
        .await?
        .request
        .ok_or("missing request")?;
    receive(&wallet, 0).await?;
    let paying = Box::pin(wallet.pay_request(request.into(), PaymentOptions::default())).await?;
    let PaymentDecision::Outcome {
        outcome: PaymentOutcome::Pending { attempt_id },
    } = paying.decision
    else {
        return Err("expected the payment pending past the wallet's wait".into());
    };
    let flights = crate::flights::Flights::process();
    if running_history {
        // Past the in-flight window: the host's own lookup answers, and shows it running.
        flights.set_in_flight(&attempt_id, false);
        account.lookup_pending.store(true, Ordering::SeqCst);
        let lookups_before = account.lookups.load(Ordering::SeqCst);
        Box::pin(wallet.resume_payments()).await?;
        assert!(account.lookups.load(Ordering::SeqCst) > lookups_before);
        account.lookup_pending.store(false, Ordering::SeqCst);
    } else {
        flights.set_in_flight(&attempt_id, true);
    }
    if charged {
        account.record_charge(&attempt_id);
    }
    // The `pay` answers late: failed.
    account.park.store(false, Ordering::SeqCst);
    account.finish.notify_one();
    let app: crate::flights::AppId = crate::fixed(id, "app id")?;
    let mut answered = false;
    for _ in 0..1000 {
        let paid = wallet
            .payment_outcomes()
            .await?
            .iter()
            .any(|outcome| matches!(outcome, PaymentOutcome::Paid { attempt_id: a, .. } | PaymentOutcome::PaidUnreported { attempt_id: a, .. } if *a == attempt_id));
        if !flights.late_of(&app).is_empty() || paid {
            answered = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(answered, "the late answer was not kept");
    let lookups_before = account.lookups.load(Ordering::SeqCst);
    Box::pin(wallet.resume_payments()).await?;
    let outcomes = wallet.payment_outcomes().await?;
    let failed = outcomes.iter().any(|outcome| {
        matches!(outcome, PaymentOutcome::Failed { attempt_id: a, .. } if *a == attempt_id)
    });
    let paid = outcomes.iter().any(|outcome| {
        matches!(outcome, PaymentOutcome::Paid { attempt_id: a, .. } | PaymentOutcome::PaidUnreported { attempt_id: a, .. } if *a == attempt_id)
    });
    assert!(!failed, "the late failed answer wrote the payment failed");
    if charged {
        assert!(paid, "the charge the host's history shows was missed");
    } else {
        // Nothing was asked but the host: the doubt stays, and the payment open.
        assert!(account.lookups.load(Ordering::SeqCst) > lookups_before);
        let entries = wallet.payments().await?;
        let entry = entries
            .iter()
            .find(|entry| entry.attempt_id == attempt_id)
            .ok_or("the payment is gone")?;
        assert!(!matches!(entry.stage, PaymentStage::Finished));
    }
    wallet.shutdown().await?;
    Ok(())
}

/// A wallet's host `pay` answers late, paid, after that wallet closed. Another own app in
/// the same process, whose own lookup of the method's history doesn't hold the payment, then
/// checks the attempt before paying the same request: the late `Paid` is the method's own
/// answer to its maker's handoff, so the other app refuses `AlreadyPaid`, and reading it
/// leaves the answer kept for its maker (Paykit spec 7.1, No new attempt once paid; 7.2).
async fn late_paid_for_a_closed_maker(world: &World) -> TestResult {
    use paykit_sdk::{PayOptions, PaykitError, Refusal, Resolution, UserConfirmed};
    use std::sync::atomic::Ordering;
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    let (_host, wallet, id, mut signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    receive(&wallet, 0).await?;
    let mut shop = Box::pin(shop(world, &wallet)).await?;
    let draft = RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("1")?,
        },
        PaymentReference::new("late-paid")?,
        RequestDestination::Endpoints(std::collections::BTreeMap::from([(
            paykit_lib::PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
            paykit_lib::PaymentEndpointPayload::new("lnbc1latepaid")?,
        )])),
    );
    let request = Box::pin(shop.send_request(world.identity("buyer")?.public(), draft))
        .await?
        .request
        .ok_or("missing request")?;
    let request_ref = request;
    receive(&wallet, 0).await?;
    let paying =
        Box::pin(wallet.pay_request(request.into(), crate::PaymentOptions::default())).await?;
    let crate::PaymentDecision::Outcome {
        outcome: crate::PaymentOutcome::Pending { attempt_id },
    } = paying.decision
    else {
        return Err("expected the payment pending past the wallet's wait".into());
    };
    let attempt = AttemptId::parse(&attempt_id)?;
    // The user marks the orphaned attempt `unknown`, and the maker closes.
    world.advance_ms(DAY_MS);
    wallet
        .lend(async |app| -> TestResult {
            let obligation = app.payments().await?[0].obligation;
            app.resolve_attempt(
                &obligation,
                attempt,
                Resolution::Unknown,
                UserConfirmed::new(),
            )
            .await?;
            Ok(())
        })
        .await??;
    let rail = wallet.rail();
    wallet.shutdown().await?;
    // Another own app of the same identity, over the same host, in this process.
    let buyer = world.identity("buyer")?;
    let grant = AppScopes::new().pay().build()?;
    let names = grant.scopes.iter().map(String::as_str).collect::<Vec<_>>();
    let asking = Asking::for_scopes(world.app_keys(&buyer, "laptop")?, &names)?;
    let review = signer.review(asking.request.signed(), &asking.auth)?;
    let approval = Box::pin(signer.approve(review)).await?;
    let mut laptop = Box::pin(Paykit::join(
        world.app_env(Arc::new(MemoryStore::new())),
        Default::default(),
        asking.join_request(buyer.public(), &approval)?,
        rail,
        Arc::new(RuntimeTimer),
    ))
    .await?;
    signer.claim_delivered(&approval.request).await?;
    // The maker's `pay` answers late: paid. Its wallet is closed, so the answer stays kept.
    let flights = crate::flights::Flights::process();
    let maker: crate::flights::AppId = crate::fixed(id, "app id")?;
    account.park.store(false, Ordering::SeqCst);
    account.finish.notify_one();
    for _ in 0..1000 {
        if flights.late_of(&maker).contains(&attempt_id) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        flights.late_of(&maker).contains(&attempt_id),
        "the late answer was not kept"
    );
    // The other app's lookup doesn't hold the maker's payment.
    account.lookup_silent.store(true, Ordering::SeqCst);
    Box::pin(laptop.receive(None)).await?;
    let paid = Box::pin(laptop.pay_request(&request_ref, PayOptions::default()))
        .await
        .outcome;
    assert!(
        matches!(paid, Err(PaykitError::Refused(Refusal::AlreadyPaid))),
        "{paid:?}"
    );
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    // Reading it for another maker never removes it: it stays for its maker's journal.
    assert!(flights.late_of(&maker).contains(&attempt_id));
    Ok(())
}

#[test]
fn test_doubtful_attempt_late_paid_for_a_closed_maker_stops_another_app() {
    run(Backend::Scripted, late_paid_for_a_closed_maker);
    run(Backend::Service, late_paid_for_a_closed_maker);
}

async fn late_failed_after_running_history(world: &World) -> TestResult {
    late_failed_answer(world, true, false).await
}

async fn late_failed_after_running_history_and_a_charge(world: &World) -> TestResult {
    late_failed_answer(world, true, true).await
}

async fn late_failed_after_a_charge_in_flight(world: &World) -> TestResult {
    late_failed_answer(world, false, true).await
}

#[test]
fn test_doubtful_attempt_late_failed_answer_after_running_history_stays_open() {
    run(Backend::Scripted, late_failed_after_running_history);
    run(Backend::Service, late_failed_after_running_history);
}

#[test]
fn test_doubtful_attempt_late_failed_answer_after_running_history_reads_the_charge() {
    run(
        Backend::Scripted,
        late_failed_after_running_history_and_a_charge,
    );
    run(
        Backend::Service,
        late_failed_after_running_history_and_a_charge,
    );
}

#[test]
fn test_doubtful_attempt_late_failed_answer_in_flight_reads_the_charge() {
    run(Backend::Scripted, late_failed_after_a_charge_in_flight);
    run(Backend::Service, late_failed_after_a_charge_in_flight);
}

async fn restored_paid(world: &World) -> TestResult {
    Box::pin(restored_handoff(world, ConfirmedResolution::Paid)).await
}

async fn restored_failed(world: &World) -> TestResult {
    Box::pin(restored_handoff(world, ConfirmedResolution::Failed)).await
}

#[test]
fn test_doubtful_attempt_journaled_without_a_claim_resolves_paid() {
    run(Backend::Scripted, restored_paid);
    run(Backend::Service, restored_paid);
}

#[test]
fn test_doubtful_attempt_journaled_without_a_claim_resolves_failed() {
    run(Backend::Scripted, restored_failed);
    run(Backend::Service, restored_failed);
}
