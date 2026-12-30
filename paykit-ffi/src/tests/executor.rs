//! Payments, consent and reservations under an Allowance (Paykit spec 8.3).

use super::{
    lookups::{as_time_passes, soon},
    method::Account,
    public::sign_again,
    refusal::categorized,
    signer,
    storage::DeviceStore,
    wallet::{enrolled_payer, enrolled_wallet, host, load_app, run},
};
use crate::{
    AllowanceResume, AllowanceRole, AllowanceStatus, CursorStatus, DispatchAlarm, HostRail,
    NativeWallet, PaymentDecision, PaymentOutcome, PaymentResult, PaymentStage, RefusalKind,
    RequestId, ResumeOutcome, ResumeUnavailable, RuntimeTimer, WalletError, WalletFailure,
    WalletHost, WalletScopes,
};
use paykit_lib::{
    allowances::AllowanceTerms, derive::natural_key, AllowanceId, Asset, AttemptId, Collection,
    Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload, PaymentReference,
};
use paykit_sdk::{AppScopes, Paykit, RequestDestination, RequestDraft, UserConfirmed};
use pubky_dispatch_client::{
    app::AppError,
    store::{Fault, FaultStore, MemoryStore, StoreHandle},
    testing::Seeds,
    transport::{BoxFuture, FirstSend, Request, Response, Transport, TransportError},
    StoreError,
};
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use pubky_dispatch_signer::{CertChange, Signer};
use std::{
    collections::BTreeMap,
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

mod ended;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn refusal<T>(
    result: Result<T, WalletError>,
    case: &str,
    code: &str,
) -> TestResult<Arc<WalletFailure>> {
    let (actual, failure) = result
        .err()
        .and_then(categorized)
        .ok_or("expected a wallet refusal")?;
    assert_eq!(actual, case);
    assert_eq!(failure.code(), code);
    Ok(failure)
}

fn invalid<T>(result: Result<T, WalletError>, expected: &str) {
    assert!(matches!(result, Err(WalletError::InvalidInput { field }) if field == expected));
}

fn decision(result: PaymentResult) -> Result<PaymentOutcome, WalletError> {
    assert!(result.public_failures.is_empty());
    match result.decision {
        PaymentDecision::Outcome { outcome } => Ok(outcome),
        PaymentDecision::Error { error } => Err(error),
    }
}

async fn receive(wallet: &NativeWallet) -> TestResult {
    for _ in 0..8 {
        let report = wallet.receive_and_look_up().await?;
        if !report.more && report.records_unlisted.is_none() {
            return Ok(());
        }
    }
    Err("wallet did not finish listing its records".into())
}

async fn receive_app(app: &mut Paykit) -> TestResult {
    for _ in 0..8 {
        let summary = Box::pin(app.receive(None)).await?;
        if !summary.report.more && summary.records_unlisted.is_none() {
            return Ok(());
        }
    }
    Err("app did not finish listing its records".into())
}

async fn join(
    world: &World,
    owner: &str,
    name: &str,
    signer: &mut Signer,
    scopes: AppScopes,
    rail: Arc<HostRail>,
) -> TestResult<Paykit> {
    let identity = world.identity(owner)?;
    let scopes = scopes.build()?;
    let names: Vec<_> = scopes.scopes.iter().map(String::as_str).collect();
    let asking = Asking::for_scopes(world.app_keys(&identity, name)?, &names)?;
    let reviewed = signer.review(asking.request.signed(), &asking.auth)?;
    let approval = Box::pin(signer.approve(reviewed)).await?;
    let mut app = Box::pin(Paykit::join(
        world.app_env(Arc::new(MemoryStore::new())),
        Default::default(),
        asking.join_request(identity.public(), &approval)?,
        rail,
        Arc::new(RuntimeTimer),
    ))
    .await?;
    signer.claim_delivered(&approval.request).await?;
    Box::pin(receive_app(&mut app)).await?;
    Ok(app)
}

struct Parties {
    payer: Arc<NativeWallet>,
    shop: Paykit,
    account: Arc<Account>,
    host: Arc<WalletHost>,
    signer: Signer,
    buyer: [u8; 32],
    _directory: tempfile::TempDir,
}

impl Parties {
    async fn open(world: &World) -> TestResult<Self> {
        Box::pin(Self::open_with(world, false)).await
    }

    /// [`Self::open`], the payer also a payee with `sells`: it then reads more collections
    /// than the client lists in one read.
    async fn open_with(world: &World, sells: bool) -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        let account = Arc::new(Account::open(directory.path(), world.clock().clone()));
        let (host, payer, _, signer) = Box::pin(enrolled_wallet(
            world,
            directory.path(),
            account.clone(),
            WalletScopes {
                pay: true,
                request: sells,
                allowance: true,
                allowance_execute: true,
                manage_contacts: true,
                ..Default::default()
            },
            None,
        ))
        .await?;
        receive(&payer).await?;
        let mut issuer = Box::pin(signer::serving(world, "shop")).await?;
        let mut shop = Box::pin(join(
            world,
            "shop",
            "wallet",
            &mut issuer,
            AppScopes::new().request().allowance(),
            payer.rail(),
        ))
        .await?;
        let buyer = world.identity("buyer")?.public();
        shop.allow_connect(&buyer).await?;
        payer.allow_connect(shop.identity().into()).await?;
        Ok(Self {
            payer,
            shop,
            account,
            host,
            signer,
            buyer,
            _directory: directory,
        })
    }

    async fn accept(&mut self) -> TestResult<Vec<u8>> {
        let record = Box::pin(self.accept_ungranted()).await?;
        self.payer.resume_allowance_executor(record.clone()).await?;
        let view = self.payer.allowance(record.clone()).await?;
        assert!(view.consented && view.executor_app_id == Some(self.payer.app_id().await?));
        Ok(record)
    }

    /// The path of a read of the record of `collection` for the Allowance at `record`.
    async fn read_path(&self, record: &[u8], collection: Collection) -> TestResult<String> {
        let view = self.payer.allowance(record.to_vec()).await?;
        let id = AllowanceId::parse(&view.allowance_id)?;
        let natural = natural_key::allowance(&self.shop.identity(), &id);
        let named = self.payer.lend(async |app| {
            collection.record_key(&app.identity(), app.app().naming_key(), &natural, None)
        });
        Ok(format!("/records/{}", b64(&named.await??)))
    }

    /// An Allowance the payer accepted, before its executor's grant.
    async fn accept_ungranted(&mut self) -> TestResult<Vec<u8>> {
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "per_payment_amount": {"minimum": "0.01", "maximum": "2.00"},
            "period_limits": [], "lifetime_amount_limit": "10.00", "active_from": null,
            "expires_at": null, "allowed_payment_endpoint_identifiers": null
        }))?;
        let proposal = Box::pin(self.shop.propose_allowance(
            self.buyer,
            paykit_sdk::AllowanceRole::Allowee,
            terms,
        ))
        .await?;
        // The first proposal after a provider loss is taken in one receive and shown by a
        // later one.
        let mut proposed = None;
        for _ in 0..4 {
            receive(&self.payer).await?;
            let listed = self.payer.allowances().await?.entries;
            proposed = listed
                .into_iter()
                .find(|v| v.allowance_id == proposal.allowance_id.as_str());
            if proposed.is_some() {
                break;
            }
        }
        let view = proposed.ok_or("missing proposal")?;
        assert_eq!(view.role, Some(AllowanceRole::Allower));
        let record = view.record;
        self.payer
            .accept_executable_allowance(record.clone(), true)
            .await?;
        Box::pin(receive_app(&mut self.shop)).await?;
        let view = self.payer.allowance(record.clone()).await?;
        assert_eq!(view.status, AllowanceStatus::Accepted);
        Ok(record)
    }

    async fn checkout(&mut self, value: &str) -> TestResult<RequestId> {
        let draft = RequestDraft::new(
            PaymentAmount {
                asset: Asset::new("btc")?,
                value: Decimal::new(value)?,
            },
            PaymentReference::new("checkout")?,
            RequestDestination::Endpoints(BTreeMap::from([(
                PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
                PaymentEndpointPayload::new("lnbc1checkout")?,
            )])),
        );
        let sent = Box::pin(self.shop.send_request(self.buyer, draft)).await?;
        assert!(matches!(
            sent.delivery,
            paykit_sdk::MessageDelivery::Accepted { .. }
        ));
        receive(&self.payer).await?;
        Ok(sent.request.ok_or("missing signed request")?.into())
    }

    async fn other_payer(&mut self, world: &World) -> TestResult<Paykit> {
        Box::pin(join(
            world,
            "buyer",
            "second",
            &mut self.signer,
            AppScopes::new().pay().allowance(),
            self.payer.rail(),
        ))
        .await
    }
}

async fn payments(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept()).await?;
    let hold = p.payer.allowance(record.clone()).await?.hold;
    invalid(
        p.payer
            .confirm_allowance_executor(hold.clone(), false)
            .await,
        "user_confirmed",
    );
    p.payer
        .confirm_allowance_executor(hold.clone(), true)
        .await?;
    assert!(p.payer.allowance(record.clone()).await?.consented);

    let inside = Box::pin(p.checkout("2.00")).await?;
    invalid(
        p.payer
            .pay_under_allowance(inside.clone(), record.clone(), Some("".into()))
            .await,
        "endpoint identifier",
    );
    let wrong = p
        .payer
        .pay_under_allowance(
            inside.clone(),
            record.clone(),
            Some("btc-bitcoin-p2wpkh".into()),
        )
        .await?;
    refusal(decision(wrong), "not_sent", "no_destination")?;
    assert_eq!(p.account.calls.load(Ordering::SeqCst), 0);
    let result = p
        .payer
        .pay_under_allowance(inside, record.clone(), Some("btc-lightning-bolt11".into()))
        .await?;
    let PaymentOutcome::Paid { attempt_id, .. } = decision(result)? else {
        return Err("expected the payment at the limit to settle".into());
    };
    assert_eq!(
        *p.account.last_context.lock().unwrap(),
        (false, Some(record.clone()))
    );
    AttemptId::parse(&attempt_id)?;
    assert_eq!(p.account.count(), 1);
    let over = Box::pin(p.checkout("2.01")).await?;
    let result = p
        .payer
        .pay_under_allowance(over.clone(), record.clone(), None)
        .await?;
    refusal(decision(result), "permanent", "not_automatic")?;
    assert_eq!(p.account.count(), 1);
    assert_eq!(p.account.calls.load(Ordering::SeqCst), 1);
    let entries = p.payer.payments().await?;
    let [paid] = entries.as_slice() else {
        return Err("expected only the paid attempt".into());
    };
    assert!(paid.attempt_id == attempt_id);
    // The payment and its request name the Allowance, whose total holds the amount.
    assert_eq!(paid.allowance.as_ref(), Some(&record));
    let requests = p.payer.requests().await?.entries;
    let shown = requests.iter().filter_map(|r| r.allowance.as_ref());
    assert_eq!(shown.collect::<Vec<_>>(), [&record]);
    // Both show the method's proof, and a request that isn't paid none.
    let proof = format!(r#"{{"payment":"{attempt_id}"}}"#).into_bytes();
    assert_eq!(paid.proof_json.as_ref(), Some(&proof));
    let shown = requests.iter().filter_map(|r| r.proof_json.as_ref());
    assert_eq!(shown.collect::<Vec<_>>(), [&proof]);
    let totals = p.payer.allowance(record.clone()).await?.totals;
    let totals = totals.ok_or("expected the ledger's totals")?;
    assert_eq!(
        [&totals.paid, &totals.reserved]
            .map(|amount| (amount.asset.as_str(), amount.value.as_str())),
        [
            (paid.amount.asset.as_str(), "2"),
            (paid.amount.asset.as_str(), "0")
        ]
    );

    p.payer.end_allowance(record.clone()).await?;
    refusal(
        p.payer.resume_allowance_executor(record.clone()).await,
        "permanent",
        "allowance_ended",
    )?;
    refusal(
        p.payer.confirm_allowance_executor(hold, true).await,
        "permanent",
        "allowance_ended",
    )?;
    invalid(
        p.payer
            .pay_under_allowance(over.clone(), vec![0; 31], None)
            .await,
        "allowance",
    );
    let app_id = p.payer.app_id().await?;
    p.payer.shutdown().await?;
    let mut host = (*p.host).clone();
    host.rail = Arc::new(p.account.rail_without_history());
    let reopened = host.load(app_id).await?;
    assert!(matches!(
        reopened.pay_under_allowance(over, record, None).await,
        Err(WalletError::PaymentMethodWithoutLookup)
    ));
    assert_eq!(p.account.count(), 1);
    reopened.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_payment_enforces_terms_and_confirmation() {
    run(Backend::Scripted, payments);
    run(Backend::Service, payments);
}

/// What stops the wallet as a whole after the method has charged the account and before it
/// answers the payment call.
#[derive(Clone, Copy, Debug)]
enum WalletStop {
    /// The device store takes no write, so not even the method's answer is journaled.
    StoreHeld,
    /// The device store fails the commit that keeps the outcome's batch.
    BatchUnkept,
    /// The signer removes the app, so the Dispatch no longer takes its writes.
    AppRemoved,
}

/// Pay `request` automatically, with `stop` happening while the method hasn't answered yet.
/// What the payment call told, which is never an error.
async fn stopped_while_paying(
    p: &mut Parties,
    store: &FaultStore,
    app_id: [u8; 16],
    request: RequestId,
    record: &[u8],
    stop: WalletStop,
) -> TestResult<PaymentOutcome> {
    p.account.park.store(true, Ordering::SeqCst);
    let payer = p.payer.clone();
    let mut paying = Box::pin(payer.pay_under_allowance(request, record.to_vec(), None));
    let account = p.account.clone();
    tokio::select! {
        biased;
        _ = account.entered.notified() => {},
        _ = &mut paying => return Err("payment did not reach the parked method".into()),
    }
    match stop {
        WalletStop::StoreHeld => DeviceStore::hold_installation(p._directory.path(), true),
        WalletStop::BatchUnkept => store.fail_put_once(b"opq/"),
        WalletStop::AppRemoved => {
            let confirmed = pubky_dispatch_signer::UserConfirmed::shown_and_confirmed();
            p.signer.revoke(app_id, None, confirmed).await?;
        }
    }
    p.account.park.store(false, Ordering::SeqCst);
    p.account.finish.notify_one();
    let told = decision(paying.await?)?;
    if matches!(stop, WalletStop::StoreHeld) {
        DeviceStore::hold_installation(p._directory.path(), false);
    }
    Ok(told)
}

/// Automatic payments the method made while the wallet as a whole stopped, told through the
/// bindings: paid and unreported once the method's answer is journaled, pending before that,
/// never the stop's error. A resume then reports the payment paid, unless the app was removed:
/// then the next receive tells the removal.
async fn stopped_after_paying(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let app_id = crate::fixed(p.payer.app_id().await?, "app_id")?;
    p.payer.shutdown().await?;
    let mut faults = None;
    let host = p.host.clone();
    p.payer = host
        .open_wallet(app_id, async |mut env| {
            let store = Arc::new(FaultStore::new(env.store.store().clone(), Fault::None));
            env.store = StoreHandle::new(store.clone());
            faults = Some(store);
            Ok(load_app(&host, env, app_id).await?)
        })
        .await?;
    let store = faults.ok_or("the wallet opened without its store")?;
    let record = Box::pin(p.accept()).await?;

    let stops = [
        WalletStop::StoreHeld,
        WalletStop::BatchUnkept,
        WalletStop::AppRemoved,
    ];
    for (paid_before, stop) in stops.into_iter().enumerate() {
        let request = Box::pin(p.checkout("1")).await?;
        let told = Box::pin(stopped_while_paying(
            &mut p, &store, app_id, request, &record, stop,
        ))
        .await?;
        let (made, journaled) = match told {
            PaymentOutcome::PaidUnreported { attempt_id } => (attempt_id, true),
            PaymentOutcome::Pending { attempt_id } => (attempt_id, false),
            other => {
                let told = match other {
                    PaymentOutcome::Paid { .. } => "paid",
                    PaymentOutcome::PaidOutcomeUnwritten { .. } => "paid, outcome unwritten",
                    PaymentOutcome::Failed { .. } => "failed",
                    PaymentOutcome::Uncertain { .. } => "uncertain",
                    PaymentOutcome::RecordHeld { .. } => "record held",
                    _ => "another outcome",
                };
                return Err(format!("stopped by {stop:?}, the payment told {told}").into());
            }
        };
        assert_eq!(
            journaled,
            !matches!(stop, WalletStop::StoreHeld),
            "{stop:?}"
        );
        let entries = p.payer.payments().await?;
        let entry = entries
            .iter()
            .find(|entry| entry.attempt_id == made)
            .ok_or("the payment made is not listed")?;
        assert_eq!(entry.paid_by_method, journaled, "{stop:?}");
        assert_eq!(
            matches!(entry.stage, PaymentStage::RailPaid),
            journaled,
            "{stop:?}"
        );
        if matches!(stop, WalletStop::AppRemoved) {
            let failure = p
                .payer
                .receive_and_look_up()
                .await
                .err()
                .and_then(categorized);
            let (case, failure) = failure.ok_or("the removal is not told")?;
            assert_eq!(
                (case, failure.code().as_str()),
                ("needs_user", "app_removed")
            );
        } else {
            let resumed = p.payer.resume_payments().await?;
            assert!(
                resumed.iter().any(|outcome| matches!(
                    outcome,
                    PaymentOutcome::Paid { attempt_id, .. } if *attempt_id == made
                )),
                "{stop:?}"
            );
        }
        // The method was called once for each payment.
        assert_eq!(p.account.calls.load(Ordering::SeqCst), paid_before + 1);
    }
    // The shutdown waits until nothing holds the wallet's store.
    drop(store);
    p.payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_payment_made_while_the_wallet_stops_is_never_an_error() {
    run(Backend::Scripted, stopped_after_paying);
    run(Backend::Service, stopped_after_paying);
}

/// The user blocks the shop while an automatic payment reads the deny list. The payment reads,
/// judges and calls the method in one turn of the wallet, so the block gets no turn between the
/// two: its turn hasn't ended when the method is entered. It may end at any time after that, so
/// the method itself looks. The turn may have begun, since the wallet takes up the next call as
/// soon as it has started the method.
async fn block_waits_for_the_payments_turn(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept()).await?;
    let request = Box::pin(p.checkout("1")).await?;
    let blocking = Arc::new(Mutex::new(None));
    let (wallet, shop) = (p.payer.clone(), p.shop.identity());
    let (runtime, started) = (tokio::runtime::Handle::current(), blocking.clone());
    let blocked = Arc::new(AtomicBool::new(false));
    let (peer, applied) = (crate::fixed(shop.to_vec(), "shop")?, blocked.clone());
    world.distort(move |request, _| {
        if request.method == "GET" && request.url().contains("/allow") {
            started.lock().unwrap().get_or_insert_with(|| {
                let (wallet, applied) = (wallet.clone(), applied.clone());
                // As `NativeWallet::block`, and marked before its turn ends.
                let block = async move {
                    let turn = wallet.with_wallet(move |app| {
                        Box::pin(async move {
                            app.block(&peer).await?;
                            applied.store(true, Ordering::SeqCst);
                            Ok(())
                        })
                    });
                    turn.await
                };
                runtime.spawn(block)
            });
        }
    });
    let blocked_at_entry = Arc::new(Mutex::new(None));
    let seen = blocked_at_entry.clone();
    *p.account.at_entry.lock().unwrap() = Some(Box::new(move || {
        *seen.lock().unwrap() = Some(blocked.load(Ordering::SeqCst));
    }));
    p.account.park.store(true, Ordering::SeqCst);
    let payer = p.payer.clone();
    let mut paying = Box::pin(payer.pay_under_allowance(request, record, None));
    let account = p.account.clone();
    tokio::select! {
        biased;
        _ = account.entered.notified() => {},
        _ = &mut paying => return Err("payment did not reach the parked method".into()),
    }
    let block = blocking.lock().unwrap().take();
    let block: tokio::task::JoinHandle<_> = block.ok_or("the deny list was not read")?;
    assert_eq!(
        *blocked_at_entry.lock().unwrap(),
        Some(false),
        "the block had its turn before the method was entered"
    );
    p.account.park.store(false, Ordering::SeqCst);
    p.account.finish.notify_one();
    let told = decision(paying.await?)?;
    assert!(matches!(told, PaymentOutcome::Paid { .. }));
    block.await??;
    assert_eq!(p.payer.blocked_counterparties().await?, [shop.to_vec()]);
    assert_eq!(p.account.count(), 1);
    p.payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_automatic_payment_and_a_block_meanwhile_take_turns() {
    run(Backend::Scripted, block_waits_for_the_payments_turn);
}

/// [`NativeWallet::resume_allowance_executor`] with `fault` set for one of its own reads. Both
/// run while the test holds the wallet's app, so no turn of the wallet that sends a message
/// comes between: it reads the records of the acceptance it sends, and would meet the fault.
async fn resumes_with(
    wallet: &NativeWallet,
    record: &[u8],
    fault: impl FnOnce(),
) -> Result<(), WalletError> {
    let record = crate::fixed(record.to_vec(), "record")?;
    wallet
        .lend(async |app| {
            fault();
            Ok(app.resume_allowance_executor(&record).await?)
        })
        .await?
}

/// Each read of the first grant in turn gets no answer. The payer accepted the Allowance with
/// automatic execution, so its user has nothing to decide: every call asks for a later try and
/// grants nothing, and the next one grants once.
async fn first_grant_unanswered(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept_ungranted()).await?;
    for (read, after) in [
        (Collection::Allowances, 0),
        (Collection::AllowanceLedgers, 0),
        (Collection::AllowanceProposals, 0),
        (Collection::AllowanceProposals, 1),
    ] {
        let path = p.read_path(&record, read).await?;
        let case = format!("{:?}, {read:?} after {after}", world.backend());
        let fault = || match after {
            0 => world.lose_answer("GET", &path),
            _ => world.unreachable_after("GET", &path, after),
        };
        let result = resumes_with(&p.payer, &record, fault).await;
        assert!(result.is_err(), "{case}");
        refusal(result, "retry_later", "dispatch_unavailable")?;
        assert_eq!(world.faults_left(), 0, "{case}");
        assert_eq!(grant_count(&p.payer, &record).await?, 0, "{case}");
    }
    p.payer.resume_allowance_executor(record.clone()).await?;
    assert_eq!(grant_count(&p.payer, &record).await?, 1);
    assert!(p.payer.allowance(record).await?.consented);
    Ok(())
}

#[test]
fn test_first_grant_with_an_unanswered_read_asks_for_a_later_try() {
    run(Backend::Scripted, first_grant_unanswered);
    run(Backend::Service, first_grant_unanswered);
}

/// The Allowance and its ledger in turn give no answer to an automatic payment and to the
/// reconciliation. The host learns to call again and that its user has nothing to decide; the
/// next call pays, once. Each call runs while the test holds the wallet's app, as in
/// [`resumes_with`].
async fn payment_unanswered(world: &World) -> TestResult {
    let mut p = soon(Box::pin(Parties::open(world))).await?;
    let record = soon(Box::pin(p.accept())).await?;
    let request = soon(Box::pin(p.checkout("1"))).await?;
    let key = crate::fixed(record.clone(), "record")?;
    let to_pay = request.clone().try_into()?;
    for read in [Collection::Allowances, Collection::AllowanceLedgers] {
        let path = soon(p.read_path(&record, read)).await?;
        let case = format!("{:?}, {read:?}", world.backend());
        let paid = p.payer.lend(async |app| {
            world.lose_answer("GET", &path);
            PaymentResult::from(Box::pin(app.pay_under_allowance(&to_pay, &key)).await)
        });
        let paid = decision(soon(paid).await?);
        assert!(paid.is_err(), "{case}");
        refusal(paid, "retry_later", "dispatch_unavailable")?;
        assert_eq!(world.faults_left(), 0, "{case}");
        let usage = p.payer.lend(async |app| {
            world.lose_answer("GET", &path);
            Box::pin(app.reconcile_allowance(&key)).await
        });
        let usage = soon(usage).await?.map_err(WalletError::from);
        assert!(usage.is_err(), "{case}: {usage:?}");
        refusal(usage, "retry_later", "dispatch_unavailable")?;
        assert_eq!(world.faults_left(), 0, "{case}");
        // A receive after a call with no answer first asks whether the Dispatch answers again.
        as_time_passes(world, receive(&p.payer)).await?;
        soon(p.payer.resume_payments()).await?;
        assert_eq!(p.account.count(), 0, "{case}");
    }
    let paid = p.payer.pay_under_allowance(request, record.clone(), None);
    let paid = decision(soon(paid).await?)?;
    assert!(matches!(paid, PaymentOutcome::Paid { .. }));
    assert_eq!(p.account.count(), 1);
    assert!(soon(p.payer.reconcile_allowance(record)).await?.is_some());
    soon(p.payer.shutdown()).await?;
    Ok(())
}

#[test]
fn test_automatic_payment_with_an_unanswered_read_asks_for_a_later_try() {
    run(Backend::Scripted, payment_unanswered);
    run(Backend::Service, payment_unanswered);
}

/// What the second read of a record meets in place of its answer.
#[derive(Clone, Copy, Debug)]
enum Met {
    /// The Dispatch's signed `503` with a code the client doesn't know, to come again after
    /// 7 seconds (Dispatch wire 7.6).
    LaterCode,
    /// The same answer, not signed by the Dispatch.
    Unsigned,
    /// An address the client may not connect to.
    RefusedOrigin,
}

/// A transport whose second read of a record, once armed with its path, meets [`Met`].
struct SecondRead {
    inner: Arc<dyn Transport>,
    armed: Mutex<Option<(String, usize, Met)>>,
}

impl SecondRead {
    fn meets(&self, request: &Request) -> Option<Met> {
        let mut armed = self.armed.lock().unwrap();
        let (path, before, met) = armed.as_mut()?;
        if request.method != "GET" || !request.path_and_query.contains(path.as_str()) {
            return None;
        }
        if *before > 0 {
            *before -= 1;
            return None;
        }
        let met = *met;
        *armed = None;
        Some(met)
    }
}

impl Transport for SecondRead {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let met = self.meets(&request);
        Box::pin(async move {
            let secret = match met {
                None => return self.inner.send(request).await,
                Some(Met::RefusedOrigin) => {
                    return Err(TransportError::Refused("a private address".into()))
                }
                // Both backends sign every answer of a Dispatch with the key seeded from its
                // origin.
                Some(Met::LaterCode) => {
                    Seeds::default().seed("service/https://buyer.payments.test")
                }
                Some(Met::Unsigned) => [9; 32],
            };
            let mut response = self.inner.send(request.clone()).await?;
            response.status = 503;
            response.body =
                br#"{"code":"a_later_code","message":"later","retry_after":7}"#.to_vec();
            sign_again(secret, &request, &mut response);
            Ok(response)
        })
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        self.inner.send_before(request, first)
    }
}

/// The second read of the proposal, before the first grant, fails: an answer of the Dispatch
/// keeps the time it asks for, a refused origin says that it comes again, and one the Dispatch
/// didn't sign is no answer. None grants anything, and the next call does.
async fn first_grant_second_read(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept_ungranted()).await?;
    let path = p.read_path(&record, Collection::AllowanceProposals).await?;
    let id = p.payer.app_id().await?;
    p.payer.shutdown().await?;
    let mut host = Arc::into_inner(p.host).ok_or("unique host handle")?;
    let reads = Arc::new(SecondRead {
        inner: host.transport.clone(),
        armed: Mutex::new(None),
    });
    host.transport = reads.clone();
    let payer = Arc::new(host).load(id).await?;
    for (met, case, code, retry_after_ms) in [
        (
            Met::LaterCode,
            "retry_later",
            "dispatch_unknown_wait",
            Some(7_000),
        ),
        (Met::Unsigned, "retry_later", "dispatch_unavailable", None),
        (Met::RefusedOrigin, "not_sent", "transport_refused", None),
    ] {
        let fault = || *reads.armed.lock().unwrap() = Some((path.clone(), 1, met));
        let result = resumes_with(&payer, &record, fault).await;
        assert!(result.is_err(), "{:?}, {met:?}", world.backend());
        let failure = refusal(result, case, code)?;
        assert_eq!(failure.retry_after_ms(), retry_after_ms, "{met:?}");
        assert!(reads.armed.lock().unwrap().is_none(), "{met:?}");
        assert_eq!(grant_count(&payer, &record).await?, 0, "{met:?}");
    }
    payer.resume_allowance_executor(record.clone()).await?;
    assert_eq!(grant_count(&payer, &record).await?, 1);
    payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_first_grant_whose_second_proposal_read_fails_says_what_to_do() {
    run(Backend::Scripted, first_grant_second_read);
    run(Backend::Service, first_grant_second_read);
}

async fn confirmation(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept()).await?;
    let original = p.payer.allowance(record.clone()).await?.hold;
    let id = p.payer.app_id().await?;
    let backup = p.payer.backup().await?;

    // The service cursor moves past the backup, so restoring it holds consent (Paykit spec 8.3).
    Box::pin(p.checkout("1")).await?;
    p.payer
        .lend(async |app| app.app_mut().flush_cursor().await)
        .await??;
    p.payer.shutdown().await?;
    let directory = tempfile::tempdir()?;
    let restored = host(world, directory.path(), p.account.clone())
        .restore(id, backup)
        .await?;
    receive(&restored).await?;
    super::reconcile::finish(&restored).await?;
    let view = restored.allowance(record.clone()).await?;
    assert!(view.confirmation_needed && !view.consented);

    let failure = refusal(
        restored.confirm_allowance_executor(original, true).await,
        "needs_user",
        "allowance_confirmation_needed",
    )?;
    let reason = failure.refusal().ok_or("missing Allowance refusal")?;
    let RefusalKind::AllowanceConfirmationNeeded { record: held } = reason.kind() else {
        return Err("expected an Allowance to confirm".into());
    };
    assert_eq!(held, record);
    let view = restored.allowance(held).await?;
    assert!(view.confirmation_needed && !view.consented);
    restored.confirm_allowance_executor(view.hold, true).await?;
    let view = restored.allowance(record).await?;
    assert!(view.consented && !view.confirmation_needed);
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_confirmation_rejects_a_stale_hold_and_renews_consent() {
    run(Backend::Scripted, confirmation);
    run(Backend::Service, confirmation);
}

async fn resume(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept()).await?;
    // Never restored: nothing to resume.
    assert!(!p.payer.allowance(record.clone()).await?.resume_needed);
    assert!(matches!(
        p.payer.allowance_resume(record.clone()).await?,
        AllowanceResume::NotOffered {
            reason: ResumeUnavailable::NotHeld
        }
    ));
    let id = p.payer.app_id().await?;
    let backup = p.payer.backup().await?;

    // The service cursor moves past the backup, so the restore isn't clean; the method's
    // lookups last, but its history doesn't survive the restore, so the user confirms a
    // resume (Paykit spec 8.3, Resuming on confirmation).
    Box::pin(p.checkout("1")).await?;
    p.payer
        .lend(async |app| app.app_mut().flush_cursor().await)
        .await??;
    p.payer.shutdown().await?;
    let directory = tempfile::tempdir()?;
    let mut restoring = (*host(world, directory.path(), p.account.clone())).clone();
    restoring.rail = Arc::new(p.account.rail_without_restored_history());
    let restored = restoring.restore(id, backup).await?;
    receive(&restored).await?;
    super::reconcile::finish(&restored).await?;
    let view = restored.allowance(record.clone()).await?;
    assert!(view.resume_needed && view.confirmation_needed && !view.consented);
    let AllowanceResume::Offered { offer } = restored.allowance_resume(record.clone()).await?
    else {
        return Err("expected a resume to confirm".into());
    };
    assert_eq!(offer.record, record);
    assert_eq!(offer.token.record(), record);
    assert!(offer.confirms_allowance);
    assert_eq!(offer.usage.lifetime, "0");
    invalid(
        restored
            .confirm_allowance_resume(offer.token.clone(), false)
            .await,
        "user_confirmed",
    );
    assert!(matches!(
        restored
            .confirm_allowance_resume(offer.token.clone(), true)
            .await?,
        ResumeOutcome::Resumed
    ));
    // One confirmation lifted both holds.
    let view = restored.allowance(record.clone()).await?;
    assert!(!view.resume_needed && !view.confirmation_needed && view.consented);
    assert!(matches!(
        restored.confirm_allowance_resume(offer.token, true).await?,
        ResumeOutcome::Changed {
            now: AllowanceResume::NotOffered {
                reason: ResumeUnavailable::NotHeld
            }
        }
    ));
    invalid(restored.allowance_resume(vec![0; 31]).await, "record");
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_resume_confirms_both_holds_after_a_restore() {
    run(Backend::Scripted, resume);
    run(Backend::Service, resume);
}

/// A wallet pays under an Allowance, reads its feed to the end and is backed up, and nothing
/// reads the feed before it is restored into an empty store. The first read ends within the
/// listing, seconds after the restore, and the restore is clean all the same (Dispatch spec
/// 12.4, "The held cursor"), so no request waits for the user.
async fn restored_after_payment(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open_with(world, true)).await?;
    let record = Box::pin(p.accept()).await?;
    let request = Box::pin(p.checkout("1")).await?;
    let result = p
        .payer
        .pay_under_allowance(request, record, Some("btc-lightning-bolt11".into()))
        .await?;
    assert!(matches!(decision(result)?, PaymentOutcome::Paid { .. }));
    receive(&p.payer).await?;
    let id = p.payer.app_id().await?;
    let backup = p.payer.backup().await?;
    p.payer.shutdown().await?;

    let directory = tempfile::tempdir()?;
    let restoring = host(world, directory.path(), p.account.clone());
    let restored = restoring.restore(id, backup).await?;
    world.advance_ms(3_000);
    let report = restored.receive_and_look_up().await?;
    assert!(report.more && report.held_cursor.is_none());
    assert!(restored.restore_state().await?.cursor.is_none());
    for _ in 0..8 {
        world.advance_ms(3_000);
        if !restored.receive_and_look_up().await?.more {
            break;
        }
    }
    let state = restored.restore_state().await?;
    assert!(matches!(state.cursor, Some(CursorStatus::Clean)));
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_payment_then_a_slow_restore_is_clean() {
    run(Backend::Scripted, restored_after_payment);
    run(Backend::Service, restored_after_payment);
}

async fn scopes(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let other = Box::pin(p.other_payer(world)).await?;
    let wallet = NativeWallet::opened(
        other,
        p.payer.rail(),
        crate::own_dispatch::OwnDispatch::over(world.transport()),
        p.payer.home.clone(),
        crate::relay::Relays::Loopback,
        None,
    )?;
    let record = Box::pin(p.accept()).await?;
    let request = Box::pin(p.checkout("1")).await?;
    receive(&wallet).await?;
    let hold = wallet.allowance(record.clone()).await?.hold;
    let result = wallet
        .pay_under_allowance(request, record.clone(), None)
        .await?;
    let missing = [
        refusal(decision(result), "needs_user", "scope_missing")?,
        refusal(
            wallet.resume_allowance_executor(record.clone()).await,
            "needs_user",
            "scope_missing",
        )?,
        refusal(
            wallet.confirm_allowance_executor(hold, true).await,
            "needs_user",
            "scope_missing",
        )?,
    ];
    for failure in missing {
        let refused = failure.refusal().ok_or("missing executor scope refusal")?;
        assert!(
            matches!(refused.kind(), RefusalKind::ScopeMissing { scope } if scope == "paykit_allowance_execute")
        );
    }
    assert_eq!(p.account.count(), 0);
    wallet.shutdown().await?;
    p.payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_executor_scope_is_required_on_another_payer() {
    run(Backend::Scripted, scopes);
    run(Backend::Service, scopes);
}

async fn release(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let mut other = Box::pin(p.other_payer(world)).await?;
    // Only the original executor expires while the reservation is held (Dispatch spec 10.2).
    let app_id = crate::fixed(p.payer.app_id().await?, "app_id")?;
    let lifetime = 3_600_000;
    let expiry = world
        .now_ms()
        .checked_add(lifetime)
        .ok_or("certificate expiry overflow")?;
    p.signer
        .renew(
            app_id,
            CertChange {
                expires_at: Some(expiry),
                ..Default::default()
            },
        )
        .await?;
    receive(&p.payer).await?;
    assert_eq!(
        p.payer
            .lend(async |app| app.app().cert().expires_at())
            .await?,
        expiry
    );
    let record = Box::pin(p.accept()).await?;
    let request = Box::pin(p.checkout("1.25")).await?;

    // The service applied the reservation but its reply never reached the executor (Paykit spec 8.3).
    world.lose_answer("POST", "/ops");
    let result = p
        .payer
        .pay_under_allowance(request, record.clone(), None)
        .await?;
    let lost = refusal(decision(result), "outcome_unknown", "transport_no_answer")?;
    assert!(lost.kept_batch().is_some());
    receive(&p.payer).await?;
    let entries = p.payer.payments().await?;
    let [entry] = entries.as_slice() else {
        return Err("missing reserved attempt".into());
    };
    assert_eq!(p.account.count(), 0);

    world.advance_ms(lifetime + 1);
    Box::pin(receive_app(&mut other)).await?;
    let attempt = AttemptId::parse(&entry.attempt_id)?;
    let obligation = crate::fixed(entry.obligation.clone(), "obligation")?;
    Box::pin(other.resolve_attempt(
        &obligation,
        attempt,
        paykit_sdk::Resolution::Failed,
        UserConfirmed::new(),
    ))
    .await?;
    p.signer.renew(app_id, CertChange::default()).await?;
    // The executor copies the other app's confirmed failure with no one acting, and the
    // reservation comes back (Paykit spec 8.3, `failed` releases).
    receive(&p.payer).await?;
    p.payer.resume_payments().await?;
    let usage = p
        .payer
        .reconcile_allowance(record)
        .await?
        .ok_or("missing verified ledger")?;
    assert_eq!(
        (usage.reserved, usage.released, usage.lifetime.as_str()),
        (0, 1, "0")
    );
    assert_eq!(p.account.calls.load(Ordering::SeqCst), 0);
    p.payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_reservation_comes_back_on_another_apps_confirmed_failure() {
    run(Backend::Scripted, release);
    run(Backend::Service, release);
}

/// The refusal that leads the user to a resume, or to ending the Allowance: no retry clears it.
fn not_resumed<T>(result: Result<T, WalletError>) -> TestResult {
    let failure = refusal(result, "needs_user", "allowance_not_resumed_after_restore")?;
    let refused = failure.refusal().ok_or("missing the typed refusal")?;
    assert!(matches!(
        refused.kind(),
        RefusalKind::HeldForUser {
            reason: crate::HeldForUserKind::AllowanceNotResumedAfterRestore
        }
    ));
    Ok(())
}

/// The grants this app holds on the Allowance record, as its store has it.
async fn grant_count(wallet: &NativeWallet, record: &[u8]) -> TestResult<usize> {
    let key = crate::fixed(record.to_vec(), "record")?;
    wallet
        .lend(async |app| {
            let held = app
                .app()
                .shared_record(&key)
                .await?
                .ok_or("missing the Allowance record")?;
            let value = held
                .content
                .value()
                .ok_or("the Allowance record doesn't read")?;
            let allowance = paykit_lib::records::AllowanceRecord::read(value, &app.identity())?;
            Ok::<_, Box<dyn Error>>(allowance.grants.len())
        })
        .await?
}

/// The buyer's service loses its data, the signer declares it, and `payer` has followed the
/// loss to where a request sent now is one from after it (Paykit spec 7.3).
async fn lose_service(world: &World, p: &mut Parties, payer: &NativeWallet) -> TestResult {
    let buyer = world.identity("buyer")?;
    let successor = "https://recovered-buyer.payments.test";
    world.advance_ms(11 * 60_000);
    world
        .set_account_missing("https://buyer.payments.test", &buyer, true)
        .await?;
    world.add_dispatch(successor, &[&buyer]).await?;
    let opening = Box::pin(p.signer.declare_provider_loss(
        successor,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    Box::pin(p.signer.end_staged_admission()).await?;
    after_loss(payer, opening.generation()).await?;
    let shop = p.shop.identity();
    payer
        .lend(async move |app| app.app_mut().invite(&shop).await)
        .await??;
    let window = payer
        .lend(async |app| app.app().recovery_info().await)
        .await??
        .ok_or("missing the loss")?
        .loss
        .uncertain_until_ms;
    let past = window
        .checked_add(24 * 3_600_000)
        .ok_or("clock overflow")?
        .saturating_sub(world.now_ms());
    world.advance_ms(past.max(pubky_dispatch_client::app::DOC_CACHE_MS + 1));
    Box::pin(receive_app(&mut p.shop)).await?;
    receive(payer).await
}

/// After a provider loss the Allowance waits for its user: the view shows a resume, and the
/// grant and an automatic payment answer the same code, whatever is retried. The resume shows
/// what was paid; its reply is lost, and the same confirmation given again is taken, with one
/// grant written. Then a new request is paid automatically (Paykit spec 8.3, After provider
/// loss).
async fn resumed_after_loss(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let payer = p.payer.clone();
    let record = Box::pin(p.accept()).await?;
    let request = Box::pin(p.checkout("1")).await?;
    let paid = payer
        .pay_under_allowance(request, record.clone(), None)
        .await?;
    assert!(matches!(decision(paid)?, PaymentOutcome::Paid { .. }));
    let before = grant_count(&payer, &record).await?;
    Box::pin(lose_service(world, &mut p, &payer)).await?;

    let view = payer.allowance(record.clone()).await?;
    assert!(view.resume_needed && !view.confirmation_needed);
    not_resumed(payer.resume_allowance_executor(record.clone()).await)?;
    let request = Box::pin(p.checkout("1.25")).await?;
    let waiting = payer
        .pay_under_allowance(request.clone(), record.clone(), None)
        .await?;
    not_resumed(decision(waiting))?;
    assert_eq!(p.account.count(), 1);

    let AllowanceResume::Offered { offer } = payer.allowance_resume(record.clone()).await? else {
        return Err("expected a resume to confirm".into());
    };
    assert_eq!(offer.usage.lifetime, "1");
    world.lose_answer("POST", "/ops");
    let lost = payer
        .confirm_allowance_resume(offer.token.clone(), true)
        .await;
    let (case, _) = lost
        .err()
        .and_then(categorized)
        .ok_or("the confirmation's answer is lost")?;
    assert_eq!(case, "outcome_unknown");
    assert!(matches!(
        payer.confirm_allowance_resume(offer.token, true).await?,
        ResumeOutcome::Resumed
    ));
    assert_eq!(grant_count(&payer, &record).await?, before + 1);

    let view = payer.allowance(record.clone()).await?;
    assert!(!view.resume_needed && !view.confirmation_needed && view.consented);
    payer.resume_allowance_executor(record.clone()).await?;
    let paid = payer
        .pay_under_allowance(request, record.clone(), None)
        .await?;
    assert!(matches!(decision(paid)?, PaymentOutcome::Paid { .. }));
    assert_eq!(p.account.count(), 2);
    let usage = payer
        .reconcile_allowance(record)
        .await?
        .ok_or("missing verified ledger")?;
    assert_eq!(usage.lifetime, "2.25");
    payer.shutdown().await?;
    Ok(())
}

/// A copy restored and not resumed before the loss gets no resume: the view shows none, the
/// grant and an automatic payment still answer the code that leads to the user, and the
/// resume's reason is final: the user ends the Allowance (Paykit spec 8.3, After provider
/// loss).
async fn not_offered_after_loss(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept()).await?;
    let id = p.payer.app_id().await?;
    let backup = p.payer.backup().await?;
    p.payer.shutdown().await?;
    let directory = tempfile::tempdir()?;
    let mut restoring = (*host(world, directory.path(), p.account.clone())).clone();
    restoring.rail = Arc::new(p.account.rail_without_restored_history());
    let restored = restoring.restore(id, backup).await?;
    receive(&restored).await?;
    super::reconcile::finish(&restored).await?;
    assert!(restored.allowance(record.clone()).await?.resume_needed);
    p.payer = restored.clone();
    Box::pin(lose_service(world, &mut p, &restored)).await?;

    let view = restored.allowance(record.clone()).await?;
    assert!(!view.resume_needed && !view.confirmation_needed);
    assert!(matches!(
        restored.allowance_resume(record.clone()).await?,
        AllowanceResume::NotOffered {
            reason: ResumeUnavailable::ProviderLoss
        }
    ));
    not_resumed(restored.resume_allowance_executor(record.clone()).await)?;
    let request = Box::pin(p.checkout("1")).await?;
    let waiting = restored
        .pay_under_allowance(request, record.clone(), None)
        .await?;
    not_resumed(decision(waiting))?;
    assert_eq!(p.account.count(), 0);
    restored.end_allowance(record.clone()).await?;
    assert_eq!(
        restored.allowance(record).await?.status,
        AllowanceStatus::Ended
    );
    restored.shutdown().await?;
    Ok(())
}

/// An Allowance accepted before the loss and never granted has nothing to resume: the view asks
/// for no confirmation, and the grant and an automatic payment answer a permanent refusal, not
/// the code that leads to a resume. The user ends it, and a new one pays automatically (Paykit
/// spec 8.3, Acceptance).
async fn never_granted_before_loss(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let payer = p.payer.clone();
    let record = Box::pin(p.accept_ungranted()).await?;
    assert!(payer
        .allowance(record.clone())
        .await?
        .executor_app_id
        .is_none());
    Box::pin(lose_service(world, &mut p, &payer)).await?;

    let view = payer.allowance(record.clone()).await?;
    assert!(!view.resume_needed && !view.confirmation_needed);
    refusal(
        payer.resume_allowance_executor(record.clone()).await,
        "permanent",
        "not_automatic",
    )?;
    let request = Box::pin(p.checkout("1")).await?;
    let refused = payer
        .pay_under_allowance(request.clone(), record.clone(), None)
        .await?;
    refusal(decision(refused), "permanent", "not_automatic")?;
    assert!(matches!(
        payer.allowance_resume(record.clone()).await?,
        AllowanceResume::NotOffered {
            reason: ResumeUnavailable::NoExecutorState
        }
    ));
    assert_eq!(p.account.count(), 0);

    payer.end_allowance(record.clone()).await?;
    assert_eq!(
        payer.allowance(record).await?.status,
        AllowanceStatus::Ended
    );
    let next = Box::pin(p.accept()).await?;
    let paid = payer.pay_under_allowance(request, next, None).await?;
    assert!(matches!(decision(paid)?, PaymentOutcome::Paid { .. }));
    assert_eq!(p.account.count(), 1);
    payer.shutdown().await?;
    Ok(())
}

/// The wallet follows the provider loss to `generation`: it lists its records and ends the
/// reconciliation the loss opened.
async fn after_loss(wallet: &NativeWallet, generation: u64) -> TestResult {
    let mut listed = false;
    for _ in 0..12 {
        let page = wallet.receive_and_look_up().await?;
        if page.generation >= generation
            && !page.stopped
            && !page.more
            && page.records_unlisted.is_none()
        {
            listed = true;
            break;
        }
    }
    if !listed {
        return Err("the wallet did not list its records after the loss".into());
    }
    super::reconcile::finish(wallet).await
}

#[test]
fn test_allowance_after_a_provider_loss_resumes_on_one_confirmation() {
    run(Backend::Scripted, resumed_after_loss);
    run(Backend::Service, resumed_after_loss);
}

#[test]
fn test_allowance_after_a_provider_loss_not_offered_answers_the_same_code() {
    run(Backend::Scripted, not_offered_after_loss);
    run(Backend::Service, not_offered_after_loss);
}

#[test]
fn test_allowance_never_granted_before_a_provider_loss_is_not_automatic() {
    run(Backend::Scripted, never_granted_before_loss);
    run(Backend::Service, never_granted_before_loss);
}

const MISSING_LEDGER: &str =
    "the current service is missing the executor's accepted permanent ledger";

fn missing_ledger_alarm(alarm: Option<DispatchAlarm>) -> bool {
    matches!(alarm, Some(DispatchAlarm::ProtocolRollback { protocol, reason })
        if protocol == "paykit" && reason == MISSING_LEDGER)
}

async fn ledger(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    assert!(p.payer.ledger_alarm().await?.is_none());
    Box::pin(p.accept()).await?;
    let id = p.payer.app_id().await?;
    p.payer
        .lend(async |app| app.app_mut().raise_rollback("paykit", MISSING_LEDGER).await)
        .await??;
    for _ in 0..2 {
        assert!(missing_ledger_alarm(p.payer.ledger_alarm().await?));
    }
    p.payer.shutdown().await?;
    assert!(matches!(
        p.payer.ledger_alarm().await,
        Err(WalletError::Closed)
    ));
    let reopened = p.host.load(id).await?;
    assert!(missing_ledger_alarm(reopened.ledger_alarm().await?));
    reopened.shutdown().await?;
    Ok(())
}

#[test]
fn test_ledger_alarm_survives_reopening() {
    run(Backend::Scripted, ledger);
    run(Backend::Service, ledger);
}

async fn unknown_alarm(world: &World) -> TestResult {
    let directory = tempfile::tempdir()?;
    let account = Arc::new(Account::open(directory.path(), world.clock().clone()));
    let (host, payer, id, _) = Box::pin(enrolled_payer(world, directory.path(), account)).await?;
    payer.shutdown().await?;
    let id = crate::fixed(id, "app_id")?;
    let payer = host
        .open_wallet(id, async |mut env| {
            let store = FaultStore::new(env.store.store().clone(), Fault::FailAfter(1));
            env.store = StoreHandle::new(Arc::new(store));
            Ok(load_app(&host, env, id).await?)
        })
        .await?;
    assert!(payer.ledger_alarm().await?.is_none());
    let raised = payer
        .lend(async |app| app.app_mut().raise_rollback("paykit", MISSING_LEDGER).await)
        .await?;
    assert!(matches!(raised, Err(AppError::Store(StoreError::Unknown))));
    assert!(missing_ledger_alarm(payer.ledger_alarm().await?));
    payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_ledger_alarm_reloads_an_unknown_commit_on_the_open_wallet() {
    run(Backend::Scripted, unknown_alarm);
    run(Backend::Service, unknown_alarm);
}

#[test]
fn test_resume_unavailable_maps_each_sdk_reason_to_its_own() {
    // Each reason the SDK gives keeps its meaning across the bindings, the reasons that send
    // the user elsewhere included (Paykit spec 8.3, Resuming on confirmation).
    use crate::executor::ResumeUnavailable as Ffi;
    use paykit_sdk::ResumeUnavailable as Sdk;
    for (sdk, ffi) in [
        (Sdk::NotHeld, Ffi::NotHeld),
        (Sdk::NoExecutorState, Ffi::NoExecutorState),
        (Sdk::Inactive, Ffi::Inactive),
        (Sdk::GrantChanged, Ffi::GrantChanged),
        (Sdk::ProviderLoss, Ffi::ProviderLoss),
        (Sdk::RecoveryNotice, Ffi::RecoveryNotice),
        (Sdk::RollbackAlarm, Ffi::RollbackAlarm),
        (Sdk::LedgerNotAccepted, Ffi::LedgerNotAccepted),
        (Sdk::HistoryUnreadable, Ffi::HistoryUnreadable),
        (Sdk::NoLastingLookups, Ffi::NoLastingLookups),
        (Sdk::UsageNotEstablished, Ffi::UsageNotEstablished),
    ] {
        assert_eq!(Ffi::from(sdk), ffi);
    }
    assert_ne!(Ffi::from(Sdk::NoLastingLookups), Ffi::Other);
}
