//! Recurring requests, period pricing and Allowance funding (Paykit spec 8.2, 8.3).

use super::{
    delivered, finish_sends,
    lookups::as_time_passes,
    method::Account,
    refusal::categorized,
    request_lists::same_lists,
    signer,
    wallet::{enrolled_payer, enrolled_wallet, run},
    QUEUED,
};
use crate::WalletHost;
use crate::{
    billing_period_at, AcceptOptions, BillingPeriod, ConversionRate, ListEndpoint, NativeWallet,
    PaymentDecision, PaymentOptions, PaymentOutcome, PaymentResult, PeriodDetails,
    PeriodPriceChoice, RecurrenceUnit, RecurringRequest, RecurringRequestStatus, RefusalKind,
    RequestConversion, RequestId, RuntimeTimer, StoppedBy, WalletError, WalletFailure,
    WalletScopes,
};
use paykit_lib::{
    allowances::AllowanceTerms,
    bodies::Conversion,
    periods::{AnchoredRule, PeriodRef, Recurrence, Unit},
    Asset, AttemptId, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{
    AllowanceRole, AppScopes, Paykit, RequestDestination, RequestDraft, UserConfirmed,
};
use pubky_dispatch_client::{app, store::MemoryStore};
use pubky_dispatch_core::{json::check_uuid_v4, time::MAX_TIME_MS};
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use pubky_dispatch_signer::Signer;
use std::{
    collections::BTreeMap,
    error::Error,
    sync::{atomic::Ordering, Arc},
};

type TestResult<T = ()> = std::result::Result<T, Box<dyn Error>>;
pub(super) const ENDPOINT: &str = "btc-lightning-bolt11";

pub(super) fn refusal<T>(
    result: Result<T, WalletError>,
    case: &str,
    code: &str,
) -> TestResult<Arc<WalletFailure>> {
    let (actual, failure) = result
        .err()
        .and_then(categorized)
        .ok_or("expected a categorized wallet error")?;
    assert_eq!(actual, case);
    assert_eq!(failure.code(), code);
    Ok(failure)
}

fn decision(result: PaymentResult) -> Result<PaymentOutcome, WalletError> {
    assert!(result.public_failures.is_empty());
    match result.decision {
        PaymentDecision::Outcome { outcome } => Ok(outcome),
        PaymentDecision::Error { error } => Err(error),
    }
}

pub(super) async fn receive(wallet: &NativeWallet) -> TestResult {
    for _ in 0..8 {
        let report = wallet.receive_and_look_up().await?;
        if !report.more && report.records_unlisted.is_none() {
            return Ok(());
        }
    }
    Err("wallet did not finish listing its records".into())
}

pub(super) fn paid(result: PaymentResult) -> TestResult<String> {
    let PaymentOutcome::Paid {
        attempt_id,
        proof_message_id,
    } = decision(result)?
    else {
        return Err("expected a paid period".into());
    };
    AttemptId::parse(&attempt_id)?;
    check_uuid_v4(&proof_message_id.ok_or("missing signed proof")?)?;
    Ok(attempt_id)
}

pub(super) struct Wallets {
    _directory: tempfile::TempDir,
    pub(super) host: Arc<WalletHost>,
    pub(super) app_id: Vec<u8>,
    pub(super) payer: Arc<NativeWallet>,
    pub(super) seller: Arc<NativeWallet>,
    pub(super) account: Arc<Account>,
    pub(super) signer: Signer,
    buyer: [u8; 32],
    schedule: Recurrence,
}

type OpenAccount = fn(&std::path::Path, Arc<dyn pubky_dispatch_client::clock::Clock>) -> Account;

impl Wallets {
    pub(super) async fn open(world: &World, allowance: bool) -> TestResult<Self> {
        Box::pin(Self::open_with(world, allowance, false, Account::open)).await
    }

    /// The wallets, the payer's one allowed to block a contact.
    pub(super) async fn open_managing_contacts(world: &World) -> TestResult<Self> {
        Box::pin(Self::open_with(world, false, true, Account::open)).await
    }

    /// The wallets, paying through the account `open_account` opens.
    async fn open_with(
        world: &World,
        allowance: bool,
        manage_contacts: bool,
        open_account: OpenAccount,
    ) -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        let account = Arc::new(open_account(directory.path(), world.clock().clone()));
        let (host, payer, app_id, signer) = Box::pin(enrolled_wallet(
            world,
            directory.path(),
            account.clone(),
            WalletScopes {
                pay: true,
                allowance,
                allowance_execute: allowance,
                manage_contacts,
                ..Default::default()
            },
            None,
        ))
        .await?;
        // A newly joined app needs its first listing before it has every request (Paykit spec 8.1).
        assert!(!payer.recurring_requests().await?.complete);
        receive(&payer).await?;
        assert!(payer.recurring_requests().await?.complete);
        let shop = world.identity("shop")?;
        let mut issuer = Box::pin(signer::serving(world, "shop")).await?;
        let mut scopes = AppScopes::new().request().manage_contacts();
        if allowance {
            scopes = scopes.allowance();
        }
        let scopes = scopes.build()?;
        let names = scopes.scopes.iter().map(String::as_str).collect::<Vec<_>>();
        let asking = Asking::for_scopes(world.app_keys(&shop, "wallet")?, &names)?;
        let review = issuer.review(asking.request.signed(), &asking.auth)?;
        let approval = Box::pin(issuer.approve(review)).await?;
        let shop_app = Box::pin(Paykit::join(
            world.app_env(Arc::new(MemoryStore::new())),
            Default::default(),
            asking.join_request(shop.public(), &approval)?,
            payer.rail(),
            Arc::new(RuntimeTimer),
        ))
        .await?;
        issuer.claim_delivered(&approval.request).await?;
        let seller = NativeWallet::opened(
            shop_app,
            payer.rail(),
            crate::own_dispatch::OwnDispatch::over(world.transport()),
            payer.home.clone(),
            crate::relay::Relays::Loopback,
            None,
        )?;
        receive(&seller).await?;
        let buyer = world.identity("buyer")?.public();
        seller.allow_connect(buyer.into()).await?;
        let start = world.now_ms();
        let schedule = Recurrence::new(AnchoredRule::new(start, 1, Unit::Hour)?, start, None)?;
        Ok(Self {
            _directory: directory,
            host,
            app_id,
            payer,
            seller,
            account,
            signer,
            buyer,
            schedule,
        })
    }

    /// `reader`, one of the two wallets, reads what the other sent.
    pub(super) async fn read(&self, reader: &NativeWallet) -> TestResult {
        finish_sends(&self.payer).await?;
        finish_sends(&self.seller).await?;
        receive(reader).await
    }

    pub(super) fn first(&self) -> TestResult<BillingPeriod> {
        Ok(PeriodRef::from(self.schedule.first()?).into())
    }

    pub(super) async fn send_request(&self, asset: &str, recurring: bool) -> TestResult<RequestId> {
        let expiry = self.schedule.first()?.ends_at;
        let invite = self
            .payer
            .lend(async |app| app.app_mut().register_invite_code(expiry, 1).await)
            .await??;
        let mut draft = RequestDraft::new(
            PaymentAmount {
                asset: Asset::new(asset)?,
                value: Decimal::new("7")?,
            },
            PaymentReference::new("hourly service")?,
            RequestDestination::Endpoints(BTreeMap::from([(
                PaymentEndpointIdentifier::new(ENDPOINT)?,
                PaymentEndpointPayload::new("lnbc1request")?,
            )])),
        )
        .with_invite_code(invite.code)
        .with_proposal_expires_at_ms(expiry);
        if recurring {
            draft = draft.with_recurrence(self.schedule);
        }
        if asset != "btc" {
            draft = draft.with_conversion(Conversion::PerPeriod);
        }
        let buyer = self.buyer;
        let sent = self
            .seller
            .with_wallet(move |app| {
                Box::pin(async move { Ok(app.send_request(buyer, draft).await?) })
            })
            .await?;
        self.read(&self.payer).await?;
        Ok(sent.request.ok_or("missing signed request")?.into())
    }

    /// An Allowance the payer accepted for the seller, for 7 btc in all, which this wallet
    /// executes. Returns its record.
    pub(super) async fn allowance(&self) -> TestResult<[u8; 32]> {
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "lifetime_amount_limit": "7", "period_limits": [],
            "per_payment_amount": null, "active_from": null, "expires_at": null,
            "allowed_payment_endpoint_identifiers": null
        }))?;
        // Admit the shop for its Allowance proposal (Dispatch spec 7).
        self.payer
            .allow_connect(self.seller.identity().await?)
            .await?;
        let buyer = self.buyer;
        let proposal = self
            .seller
            .with_wallet(move |app| {
                Box::pin(async move {
                    Ok(app
                        .propose_allowance(buyer, AllowanceRole::Allowee, terms)
                        .await?)
                })
            })
            .await?;
        self.read(&self.payer).await?;
        let key = self
            .payer
            .lend(async |app| app.allowances().await)
            .await??
            .into_iter()
            .find(|offer| offer.allowance_id == proposal.allowance_id)
            .ok_or("missing Allowance proposal")?
            .record;
        self.payer
            .with_wallet(move |app| {
                Box::pin(async move {
                    app.accept_executable_allowance(&key, UserConfirmed::new())
                        .await?;
                    Ok(app.resume_allowance_executor(&key).await?)
                })
            })
            .await?;
        Ok(key)
    }

    async fn sale(&self, id: &RequestId) -> TestResult<paykit_sdk::PayeeActivity> {
        self.read(&self.seller).await?;
        self.seller
            .lend(async |app| app.payee_activity().await)
            .await??
            .into_iter()
            .find(|sale| {
                sale.request_hash
                    .as_ref()
                    .is_some_and(|hash| hash.as_slice() == id.request_hash)
            })
            .ok_or_else(|| "missing payee activity".into())
    }

    /// The payer accepts the recurring request `id`, and the seller's inbox has the acceptance.
    pub(super) async fn subscribe(&self, id: &RequestId) -> TestResult {
        let accepted = self.payer.accept_subscription(id.clone(), None).await?;
        delivered(&self.payer, accepted.msg_id).await
    }

    pub(super) async fn request(&self, id: &RequestId) -> TestResult<RecurringRequest> {
        let mut requests = self.payer.recurring_requests().await?.entries;
        assert_eq!(requests.len(), 1);
        let view = requests.pop().ok_or("missing payer request")?;
        assert_eq!(view.id.payee, id.payee);
        assert_eq!(view.id.request_hash, id.request_hash);
        Ok(view)
    }

    /// Where the payer's store is.
    pub(super) fn root(&self) -> std::path::PathBuf {
        self._directory.path().to_owned()
    }

    pub(super) async fn close(self) -> TestResult {
        self.seller.shutdown().await?;
        self.payer.shutdown().await?;
        Ok(())
    }
}

fn details(period: BillingPeriod) -> PeriodDetails {
    PeriodDetails {
        expires_at_ms: period.ends_at,
        billing_period: period,
        payment_endpoints: Some(vec![ListEndpoint {
            identifier: ENDPOINT.into(),
            payload: "lnbc1period".into(),
        }]),
        rates: None,
    }
}

async fn manual_period(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    let payer = &w.payer;
    let one_time = w.send_request("btc", false).await?;
    let id = w.send_request("btc", true).await?;
    let one_time_views = payer.requests().await?.entries;
    assert_eq!(one_time_views.len(), 1);
    assert!(one_time_views
        .iter()
        .any(|r| r.id.request_hash == one_time.request_hash));

    let period = w.first()?;
    let open = w.request(&id).await?;
    assert_eq!(open.record.len(), 32);
    assert_eq!(open.payment_reference, "hourly service");
    assert_eq!(
        (open.amount.asset.as_str(), open.amount.value.as_str()),
        ("btc", "7")
    );
    assert!(matches!(open.status, RecurringRequestStatus::Open));
    assert!(open.label.is_none() && open.held.is_none() && open.receipt.is_none());
    assert!(!open.divergent && !open.manual_only && open.periods.is_empty());
    assert_eq!(open.proposal_expires_at_ms, Some(period.ends_at));
    assert_eq!(open.recurrence.anchor, period.starts_at);
    assert_eq!(open.recurrence.starts_at, period.starts_at);
    assert_eq!(open.recurrence.ends_at, None);
    assert_eq!(open.recurrence.every, 1);
    assert!(matches!(open.recurrence.unit, RecurrenceUnit::Hour));

    let sale = w.sale(&id).await?.record;
    refusal(
        w.seller
            .send_period_details(sale.into(), details(period.clone()))
            .await,
        "needs_user",
        "not_subscribed",
    )?;
    // Shown before the user accepts, and paid as shown below, once they have.
    let proposed = payer
        .period_destination_preview(id.clone(), period.clone(), PaymentOptions::default())
        .await?;
    let [proposed] = proposed.as_slice() else {
        return Err("expected one destination".into());
    };
    assert_eq!(proposed.payload, "lnbc1request");
    assert_eq!(
        (
            proposed.amount.asset.as_str(),
            proposed.amount.value.as_str()
        ),
        ("btc", "7")
    );
    assert!(proposed.confirmations.is_empty());
    let not_subscribed = refusal(
        decision(
            payer
                .pay_period(id.clone(), period.clone(), PaymentOptions::default())
                .await?,
        ),
        "needs_user",
        "not_subscribed",
    )?;
    let unrelated = not_subscribed
        .refusal()
        .ok_or("missing subscription refusal")?;
    for (field, options) in [
        (
            "possibly_cancelled_confirmed",
            AcceptOptions {
                possibly_cancelled_confirmed: Some(unrelated.clone()),
                ..Default::default()
            },
        ),
        (
            "blocked_confirmed",
            AcceptOptions {
                blocked_confirmed: Some(unrelated.clone()),
                ..Default::default()
            },
        ),
    ] {
        let result = payer.accept_subscription(id.clone(), Some(options)).await;
        assert!(
            matches!(result, Err(WalletError::InvalidInput { field: actual }) if actual == field)
        );
    }
    let result = payer
        .pay_period_automatically(
            id.clone(),
            period.clone(),
            PeriodPriceChoice::AtRate { quote: unrelated },
        )
        .await;
    assert!(matches!(result, Err(WalletError::InvalidInput { field }) if field == "quote"));
    let acceptance = payer.accept_subscription(id.clone(), None).await?;
    check_uuid_v4(&acceptance.msg_id)?;
    assert_eq!(acceptance.delivery, QUEUED);
    delivered(payer, acceptance.msg_id).await?;
    refusal(
        payer
            .accept_subscription(id.clone(), Some(AcceptOptions::default()))
            .await,
        "permanent",
        "subscribed",
    )?;
    assert_eq!(w.account.count(), 0);

    w.read(&w.seller).await?;
    // Opened by the test, the seller's app sends within its calls. It sends as a wallet from here.
    w.seller.lend(async |app| app.send_apart(true)).await?;
    let message = w
        .seller
        .send_period_details(sale.into(), details(period.clone()))
        .await?;
    check_uuid_v4(&message.msg_id)?;
    assert_eq!(message.delivery, QUEUED);
    delivered(&w.seller, message.msg_id.clone()).await?;
    w.read(payer).await?;
    let accepted = w.request(&id).await?;
    assert!(matches!(
        accepted.status,
        RecurringRequestStatus::Subscribed
    ));
    let [view] = accepted.periods.as_slice() else {
        return Err("expected one period".into());
    };
    assert_eq!(view.record.len(), 32);
    assert_ne!(view.record, accepted.record);
    assert_eq!(view.billing_period.starts_at, period.starts_at);
    assert_eq!(view.billing_period.ends_at, period.ends_at);
    assert!(!view.paid && !view.credited && view.receipt.is_none());
    let [sent] = view.details.as_slice() else {
        return Err("expected one set of details".into());
    };
    assert_eq!(sent.msg_id, message.msg_id);
    assert_eq!(sent.app_id, w.seller.app_id().await?);
    assert_eq!(sent.created_at_ms, world.now_ms());
    assert_eq!(sent.expires_at_ms, period.ends_at);
    assert_eq!(sent.endpoint_ids, [ENDPOINT]);
    assert!(sent.rates.is_empty());

    let shown = payer
        .period_destination_preview(id.clone(), period.clone(), PaymentOptions::default())
        .await?;
    let [shown] = shown.as_slice() else {
        return Err("expected one destination".into());
    };
    assert_eq!(shown.identifier, ENDPOINT);
    assert!(shown.confirmations.is_empty());
    // The period details received since change neither the destination nor the amount.
    assert_eq!(shown.payload_hash, proposed.payload_hash);
    let named = |value: &str| PaymentOptions {
        endpoint: Some(proposed.identifier.clone()),
        list_app: Some(proposed.app_id.clone()),
        expected_payload_hash: Some(proposed.payload_hash.clone()),
        expected_amount: Some(crate::Amount {
            asset: "btc".into(),
            value: value.into(),
        }),
        ..PaymentOptions::default()
    };
    let again = payer
        .period_destination_preview(id.clone(), period.clone(), named("7"))
        .await;
    assert!(
        matches!(again, Err(WalletError::InvalidInput { field }) if field == "preview options")
    );
    refusal(
        decision(
            payer
                .pay_period(id.clone(), period.clone(), named("8"))
                .await?,
        ),
        "needs_user",
        "destination_changed",
    )?;
    // The method takes its time: the period shows that this wallet is paying it.
    let slow = |slow: bool| {
        w.account.throw_after_charge.store(slow, Ordering::SeqCst);
        w.account.lookup_pending.store(slow, Ordering::SeqCst);
    };
    slow(true);
    let result = payer
        .pay_period(id.clone(), period.clone(), named("7"))
        .await?;
    let PaymentOutcome::Pending { attempt_id, .. } = decision(result)? else {
        return Err("expected a payment in progress".into());
    };
    let paying = w.request(&id).await?;
    let [view] = paying.periods.as_slice() else {
        return Err("expected one period being paid".into());
    };
    assert!(view.being_paid_here && view.may_be_paid && !view.paid);
    assert_eq!(view.proof_json, None);
    slow(false);
    let resumed = payer.resume_payments().await?;
    let [PaymentOutcome::Paid {
        attempt_id: attempt,
        proof_message_id: Some(_),
    }] = resumed.as_slice()
    else {
        return Err("expected the period paid".into());
    };
    assert_eq!(*attempt, attempt_id);
    let sale = w.sale(&id).await?;
    let [occurrence] = sale.periods.as_slice() else {
        return Err("expected one payee period".into());
    };
    let receipt = w
        .seller
        .lend(async |app| Box::pin(app.confirm_payment(&occurrence.record)).await)
        .await??
        .ok_or("missing period receipt")?;
    // Both methods get the payer's and the payee's identity (Paykit spec 7.2).
    let parties = Some((payer.identity().await?, w.seller.identity().await?));
    assert_eq!(*w.account.paid_parties.lock().unwrap(), parties);
    assert_eq!(*w.account.checked_parties.lock().unwrap(), parties);
    let checked_for = *w.account.checked_for.lock().unwrap();
    assert_eq!(checked_for, Some(crate::PaidFor::BillingPeriod));
    w.read(payer).await?;
    let confirmed = w.request(&id).await?;
    let [view] = confirmed.periods.as_slice() else {
        return Err("missing paid period".into());
    };
    assert!(view.paid && view.credited);
    assert!(!view.may_be_paid && !view.being_paid_here);
    let proof = format!(r#"{{"payment":"{attempt_id}"}}"#).into_bytes();
    assert_eq!(view.proof_json, Some(proof));
    let held = view.receipt.as_ref().ok_or("missing payer receipt")?;
    assert_eq!(held.message_id, receipt);
    assert_eq!(held.attempt_id, attempt_id);
    assert_eq!(held.request_hash.as_ref(), Some(&id.request_hash));
    assert_eq!(
        held.period.as_ref().map(|p| (p.starts_at, p.ends_at)),
        Some((period.starts_at, period.ends_at))
    );
    assert_eq!(w.account.count(), 1);
    w.close().await
}

#[test]
fn test_recurring_requests_manual_period_and_receipt() {
    run(Backend::Scripted, manual_period);
    run(Backend::Service, manual_period);
}

/// A Billing Period that hasn't started is neither shown nor paid until the user chose to pay
/// it early, and then once (Paykit spec 8.2).
async fn early_period(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    let payer = &w.payer;
    let id = w.send_request("btc", true).await?;
    w.subscribe(&id).await?;
    let first = w.first()?;
    let next = BillingPeriod {
        starts_at: first.ends_at,
        ends_at: first.ends_at + 3_600_000,
    };
    let preview = |options| payer.period_destination_preview(id.clone(), next.clone(), options);
    let pay = |options| payer.pay_period(id.clone(), next.clone(), options);
    refusal(
        preview(PaymentOptions::default()).await,
        "needs_user",
        "period_not_started",
    )?;
    refusal(
        decision(pay(PaymentOptions::default()).await?),
        "needs_user",
        "period_not_started",
    )?;
    assert_eq!(w.account.count(), 0);

    let early = PaymentOptions {
        early_payment_confirmed: true,
        ..PaymentOptions::default()
    };
    let shown = preview(early).await?;
    let [shown] = shown.as_slice() else {
        return Err("expected one destination".into());
    };
    let approved = |early_payment_confirmed| PaymentOptions {
        endpoint: Some(shown.identifier.clone()),
        list_app: Some(shown.app_id.clone()),
        expected_payload_hash: Some(shown.payload_hash.clone()),
        expected_amount: Some(shown.amount.clone()),
        early_payment_confirmed,
        ..PaymentOptions::default()
    };
    // Approving the destination isn't the choice to pay early.
    refusal(
        decision(pay(approved(false)).await?),
        "needs_user",
        "period_not_started",
    )?;
    assert_eq!(w.account.count(), 0);
    paid(pay(approved(true)).await?)?;
    assert_eq!(w.account.count(), 1);
    let subscription = w.request(&id).await?;
    let [view] = subscription.periods.as_slice() else {
        return Err("expected one period".into());
    };
    assert_eq!(view.billing_period.starts_at, next.starts_at);
    assert!(view.paid);
    w.close().await
}

#[test]
fn test_recurring_requests_early_period_only_by_the_users_choice() {
    run(Backend::Scripted, early_period);
    run(Backend::Service, early_period);
}

/// After the payer's provider loss, the wallet pays one Billing Period of an earlier
/// subscription by passing back the refusal it showed for it, and the next one, which starts
/// after the loss's window, with nothing to confirm.
async fn period_after_loss(world: &World) -> TestResult {
    let mut w = Box::pin(Wallets::open(world, false)).await?;
    let id = w.send_request("btc", true).await?;
    w.subscribe(&id).await?;
    let mut periods = w.schedule.periods(2)?.into_iter().map(PeriodRef::from);
    let first: BillingPeriod = periods.next().ok_or("no first period")?.into();
    let next: BillingPeriod = periods.next().ok_or("no second period")?.into();

    let recovery = "https://buyer-recovery.payments.test";
    world.lose_dispatch("https://buyer.payments.test");
    let buyer = world.identity("buyer")?;
    world.add_dispatch(recovery, &[&buyer]).await?;
    Box::pin(w.signer.declare_provider_loss(
        recovery,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    world.advance_ms(1_000);
    let payer = &w.payer;
    payer
        .lend(async |app| Box::pin(app.app_mut().refresh_identity()).await.map(drop))
        .await??;
    for _ in 0..4 {
        receive(payer).await?;
    }
    super::reconcile::reconcile(payer).await?;
    super::reconcile::finish(payer).await?;

    let pay = async |period: &BillingPeriod, options: PaymentOptions| {
        payer.pay_period(id.clone(), period.clone(), options).await
    };
    let shown = refusal(
        decision(pay(&first, PaymentOptions::default()).await?),
        "needs_user",
        "may_be_paid",
    )?;
    let shown = shown.refusal().ok_or("missing payment doubt")?;
    let RefusalKind::MayBePaid { doubt: Some(doubt) } = shown.kind() else {
        return Err("expected the doubt to confirm".into());
    };
    assert!(doubt.before_loss.is_some());
    let confirmed = PaymentOptions {
        confirmed_refusals: vec![shown.clone()],
        ..Default::default()
    };
    assert_eq!(w.account.count(), 0);
    paid(pay(&first, confirmed).await?)?;
    assert_eq!(w.account.count(), 1);
    world.advance_ms(next.starts_at.saturating_sub(world.now_ms()));
    receive(payer).await?;
    paid(pay(&next, PaymentOptions::default()).await?)?;
    assert_eq!(w.account.count(), 2);
    w.close().await
}

#[test]
fn test_periods_after_a_provider_loss_go_on_once_one_doubt_is_confirmed() {
    run(Backend::Scripted, period_after_loss);
    run(Backend::Service, period_after_loss);
}

async fn automatic_price(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    let payer = &w.payer;
    let id = w.send_request("usd", true).await?;
    let period = w.first()?;
    // Its rates come with period details, sent only after the acceptance.
    refusal(
        payer
            .period_destination_preview(id.clone(), period.clone(), PaymentOptions::default())
            .await,
        "needs_user",
        "not_subscribed",
    )?;
    check_uuid_v4(
        &payer
            .accept_subscription(id.clone(), Some(AcceptOptions::default()))
            .await?
            .msg_id,
    )?;
    let record = w.sale(&id).await?.record;
    let mut price = details(period.clone());
    price.rates = Some(vec![ConversionRate {
        asset: "btc".into(),
        value: "0.0001".into(),
    }]);
    let message = w.seller.send_period_details(record.into(), price).await?;
    w.read(payer).await?;
    let request = w.request(&id).await?;
    let [occurrence] = request.periods.as_slice() else {
        return Err("missing priced period".into());
    };
    let [details] = occurrence.details.as_slice() else {
        return Err("missing signed rate".into());
    };
    let [rate] = details.rates.as_slice() else {
        return Err("expected one rate".into());
    };
    assert_eq!(
        (rate.asset.as_str(), rate.value.as_str()),
        ("btc", "0.0001")
    );
    let shown = payer
        .pay_period_automatically(
            id.clone(),
            period.clone(),
            PeriodPriceChoice::QuoteFor {
                endpoint: ENDPOINT.into(),
            },
        )
        .await?;
    let failure = refusal(decision(shown), "needs_user", "priced_by_rate")?;
    let quote = failure.refusal().ok_or("missing priced payment")?;
    assert!(
        matches!(quote.kind(), RefusalKind::PricedByRate { request, period: Some(p), detail_message_id: Some(source), amount, .. }
        if request.request_hash == id.request_hash && (p.starts_at, p.ends_at) == (period.starts_at, period.ends_at)
        && source == message.msg_id && amount.asset == "btc" && amount.value == "0.0007")
    );
    assert_eq!(w.account.count(), 0);
    paid(
        payer
            .pay_period_automatically(id, period, PeriodPriceChoice::AtRate { quote })
            .await?,
    )?;
    assert_eq!(*w.account.last_context.lock().unwrap(), (false, None));
    assert_eq!(w.account.count(), 1);
    w.close().await
}

#[test]
fn test_period_automatic_payment_uses_the_authorized_rate() {
    run(Backend::Scripted, automatic_price);
    run(Backend::Service, automatic_price);
}

async fn funded_period(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, true)).await?;
    let id = w.send_request("btc", true).await?;
    let period = w.first()?;
    let key = w.allowance().await?;
    refusal(
        w.payer
            .accept_subscription_under_allowance(id.clone(), vec![0; 32])
            .await,
        "permanent",
        "not_found",
    )?;
    let accepted = w
        .payer
        .accept_subscription_under_allowance(id.clone(), key.into())
        .await?;
    check_uuid_v4(&accepted.msg_id)?;
    assert_eq!(accepted.delivery, QUEUED);
    delivered(&w.payer, accepted.msg_id).await?;
    assert_eq!(w.account.count(), 0);
    refusal(
        decision(
            w.payer
                .pay_period_automatically(
                    id.clone(),
                    period.clone(),
                    PeriodPriceChoice::RequestedAmount,
                )
                .await?,
        ),
        "permanent",
        "manual_only",
    )?;
    paid(
        w.payer
            .pay_period_under_allowance(id.clone(), period.clone(), Some(ENDPOINT.into()))
            .await?,
    )?;
    assert_eq!(
        *w.account.last_context.lock().unwrap(),
        (false, Some(key.into()))
    );
    refusal(
        decision(w.payer.pay_period_under_allowance(id, period, None).await?),
        "permanent",
        "already_paid",
    )?;
    assert_eq!(w.account.count(), 1);
    w.close().await
}

#[test]
fn test_period_under_allowance_uses_only_the_selected_grant() {
    run(Backend::Scripted, funded_period);
    run(Backend::Service, funded_period);
}

async fn payment_guards(world: &World) -> TestResult {
    let directory = tempfile::tempdir()?;
    let account = Arc::new(Account::open(directory.path(), world.clock().clone()));
    let (host, wallet, app_id, _) =
        Box::pin(enrolled_payer(world, directory.path(), account.clone())).await?;
    wallet.shutdown().await?;
    let mut host = (*host).clone();
    host.rail = Arc::new(account.rail_without_history());
    let wallet = host.load(app_id).await?;
    let id = RequestId {
        payee: world.identity("shop")?.public().into(),
        request_hash: vec![0; 32],
    };
    let period = BillingPeriod {
        starts_at: 0,
        ends_at: world.now_ms(),
    };
    for result in [
        wallet
            .pay_period(id.clone(), period.clone(), PaymentOptions::default())
            .await,
        wallet
            .pay_period_automatically(
                id.clone(),
                period.clone(),
                PeriodPriceChoice::RequestedAmount,
            )
            .await,
        wallet
            .pay_period_under_allowance(id.clone(), period.clone(), None)
            .await,
    ] {
        assert!(matches!(
            result,
            Err(WalletError::PaymentMethodWithoutLookup)
        ));
    }
    let previewed = wallet
        .period_destination_preview(id.clone(), period.clone(), PaymentOptions::default())
        .await;
    assert!(matches!(
        previewed,
        Err(WalletError::PaymentMethodWithoutLookup)
    ));
    // A bad price choice is the host's input error before the method's lookup is checked.
    let choice = wallet
        .pay_period_automatically(
            id.clone(),
            period,
            PeriodPriceChoice::QuoteFor {
                endpoint: "bad/endpoint".into(),
            },
        )
        .await;
    assert!(
        matches!(choice, Err(WalletError::InvalidInput { field }) if field == "endpoint identifier")
    );
    for period in [
        BillingPeriod {
            starts_at: 1,
            ends_at: 1,
        },
        BillingPeriod {
            starts_at: 1,
            ends_at: 0,
        },
        BillingPeriod {
            starts_at: 0,
            ends_at: u64::MAX,
        },
    ] {
        assert!(
            matches!(wallet.pay_period(id.clone(), period, PaymentOptions::default()).await,
            Err(WalletError::InvalidInput { field }) if field == "billing period")
        );
    }
    assert!(wallet.payments().await?.is_empty());
    assert_eq!(account.count(), 0);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_period_payments_validate_bounds_and_require_lookup() {
    run(Backend::Scripted, payment_guards);
    run(Backend::Service, payment_guards);
}

async fn running_pay(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open_with(world, false, false, Account::open_held)).await?;
    let id = w.send_request("btc", false).await?;
    w.read(&w.payer).await?;
    // The host's `pay` is entered and keeps running after the wallet stops waiting for it.
    {
        let mut paying = Box::pin(w.payer.pay_request(id, PaymentOptions::default()));
        tokio::select! {
            biased;
            _ = w.account.entered.notified() => {},
            _ = &mut paying => return Err("the payment never reached the method".into()),
        }
    }
    let entries = w.payer.payments().await?;
    let [entry] = entries.as_slice() else {
        return Err("expected one payment".into());
    };
    let attempt = entry.attempt_id.clone();
    // A resume reports the running attempt and pays nothing again: pending while it counts as
    // in flight, paid once the host's lookup decides, whichever this runner's speed gives
    // (Paykit spec 7.2).
    let resumed = Box::pin(w.payer.resume_payments()).await?;
    let reported: Vec<_> = resumed
        .iter()
        .filter(|outcome| match outcome {
            PaymentOutcome::Pending { attempt_id } | PaymentOutcome::Paid { attempt_id, .. } => {
                *attempt_id == attempt
            }
            _ => false,
        })
        .collect();
    assert_eq!(reported.len(), 1, "one report for the running attempt");
    assert_eq!(w.account.calls.load(Ordering::SeqCst), 1);
    // The host's `pay` answers; the payment is recorded paid with that single charge.
    w.account.park.store(false, Ordering::SeqCst);
    w.account.finish.notify_one();
    let mut paid = false;
    for _ in 0..200 {
        Box::pin(w.payer.resume_payments()).await?;
        // Recorded paid: the method reported this payment made, not only a finished entry,
        // which a recorded failure is too.
        if w.payer.payments().await?.iter().any(|p| {
            p.attempt_id == attempt
                && p.paid_by_method
                && matches!(
                    p.stage,
                    crate::PaymentStage::RailPaid
                        | crate::PaymentStage::AcceptanceOwed
                        | crate::PaymentStage::Finished
                )
        }) {
            paid = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(paid, "the running payment was never recorded");
    assert_eq!(w.account.calls.load(Ordering::SeqCst), 1);
    assert_eq!(w.account.count(), 1);
    Ok(())
}

#[test]
fn test_payments_resume_reports_a_pay_still_running() {
    run(Backend::Scripted, running_pay);
    run(Backend::Service, running_pay);
}

/// A binding recurrence anchored at its start.
fn anchored(
    every: u64,
    unit: RecurrenceUnit,
    starts_at: u64,
    ends_at: Option<u64>,
) -> crate::Recurrence {
    crate::Recurrence {
        every,
        unit,
        anchor: starts_at,
        starts_at,
        ends_at,
    }
}

/// The bounds of the Billing Period at `at_ms`, if any.
fn period_at(recurrence: &crate::Recurrence, at_ms: u64) -> TestResult<Option<(u64, u64)>> {
    Ok(billing_period_at(recurrence.clone(), at_ms)?.map(|p| (p.starts_at, p.ends_at)))
}

#[test]
fn test_billing_period_at_returns_the_period_containing_a_time() -> TestResult {
    // 2026-01-01T00:00:00Z, every hour: 05:30 lies in 05:00 to 06:00 (Paykit wire 4.4).
    let hourly = anchored(1, RecurrenceUnit::Hour, 1_767_225_600_000, None);
    assert_eq!(
        period_at(&hourly, 1_767_245_400_000)?,
        Some((1_767_243_600_000, 1_767_247_200_000))
    );
    // The first period is the one at starts_at, and the next starts at its end.
    let first = period_at(&hourly, hourly.starts_at)?.ok_or("no first period")?;
    assert_eq!(first, (1_767_225_600_000, 1_767_229_200_000));
    assert_eq!(
        period_at(&hourly, first.1)?,
        Some((1_767_229_200_000, 1_767_232_800_000))
    );

    // 2026-01-31T00:00:00Z, every month: 2026-03-01 lies in Feb 28 to Mar 31, the boundary
    // clamped to the month's last day and then stepped again from the anchor (Paykit wire 4.4).
    let monthly = anchored(1, RecurrenceUnit::Month, 1_769_817_600_000, None);
    assert_eq!(
        period_at(&monthly, 1_772_323_200_000)?,
        Some((1_772_236_800_000, 1_774_915_200_000))
    );
    assert_eq!(
        period_at(&monthly, 1_774_915_200_000)?,
        Some((1_774_915_200_000, 1_777_507_200_000))
    );

    // Anchored at 00:00 but starting at 00:30, every hour: the first period starts at the
    // anchor, before starts_at, and holds every time from 00:00 (Paykit wire 4.4).
    let offset = crate::Recurrence {
        anchor: 1_767_225_600_000,
        ..anchored(1, RecurrenceUnit::Hour, 1_767_227_400_000, None)
    };
    let first = Some((1_767_225_600_000, 1_767_229_200_000));
    assert_eq!(period_at(&offset, 1_767_225_600_000)?, first);
    assert_eq!(period_at(&offset, offset.starts_at - 1)?, first);
    assert_eq!(period_at(&offset, 1_767_225_600_000 - 1)?, None);
    Ok(())
}

#[test]
fn test_billing_period_at_returns_none_outside_the_recurrence() -> TestResult {
    // Hourly from 00:00 to 02:30 on 2026-01-01 (Paykit wire 4.4, Paykit spec 8.2).
    let ending = anchored(
        1,
        RecurrenceUnit::Hour,
        1_767_225_600_000,
        Some(1_767_234_600_000),
    );
    assert_eq!(period_at(&ending, 1_767_225_599_999)?, None);
    // The last period is whole, so it ends after the recurrence's end.
    assert_eq!(
        period_at(&ending, 1_767_234_600_000)?,
        Some((1_767_232_800_000, 1_767_236_400_000))
    );
    assert_eq!(period_at(&ending, 1_767_236_400_000)?, None);

    // Times well before the first period, whose grid period would start before the Unix
    // epoch, are still before the recurrence (Paykit spec 8.2, Paykit wire 4.4).
    let half_past = anchored(1, RecurrenceUnit::Hour, 1_767_227_400_000, None);
    assert_eq!(period_at(&half_past, 0)?, None);
    let monthly = anchored(1, RecurrenceUnit::Month, 1_769_817_600_000, None);
    assert_eq!(period_at(&monthly, 0)?, None);
    let long = anchored(60, RecurrenceUnit::Year, 1_767_225_600_000, None);
    assert_eq!(period_at(&long, long.starts_at - 1)?, None);

    // Yearly from 9998-01-01 to 9998-06-01: the last period ends at 9999-01-01, and times
    // from then on, whose grid period would end past the latest time, are after the
    // recurrence (Paykit spec 8.2, Paykit wire 4.4).
    let late = anchored(
        1,
        RecurrenceUnit::Year,
        253_339_228_800_000,
        Some(253_352_275_200_000),
    );
    assert_eq!(
        period_at(&late, late.starts_at)?,
        Some((253_339_228_800_000, 253_370_764_800_000))
    );
    assert_eq!(period_at(&late, 253_370_764_800_000)?, None);
    assert_eq!(period_at(&late, MAX_TIME_MS)?, None);

    // Hourly from the Unix epoch: the first period starts at 0, and nothing comes before it
    // (Paykit wire 4.4).
    let epoch = anchored(1, RecurrenceUnit::Hour, 0, None);
    assert_eq!(period_at(&epoch, 0)?, Some((0, 3_600_000)));
    Ok(())
}

#[test]
fn test_billing_period_at_returns_none_for_a_payee_recurrence_without_wire_periods() -> TestResult {
    // Recurrences a payee can send, as the wallet reads them (Paykit wire 4.4): hourly,
    // anchored at 00:30 but starting at the epoch, so the first period would start before
    // it; yearly from 9999-01-01, so the first period would end past the latest time; and
    // yearly from 9998-01-01 to 9999-06-01, whose first period is valid but whose last would
    // end past the latest time.
    for (anchor, starts_at, unit, ends_at) in [
        (
            "1970-01-01T00:30:00.000Z",
            "1970-01-01T00:00:00.000Z",
            "hour",
            None,
        ),
        (
            "9999-01-01T00:00:00.000Z",
            "9999-01-01T00:00:00.000Z",
            "year",
            None,
        ),
        (
            "9998-01-01T00:00:00.000Z",
            "9998-01-01T00:00:00.000Z",
            "year",
            Some("9999-06-01T00:00:00.000Z"),
        ),
    ] {
        let received = Recurrence::from_json(&serde_json::json!({
            "anchor": anchor, "starts_at": starts_at, "every": 1, "unit": unit, "ends_at": ends_at
        }))?;
        // Only the ending recurrence has a valid first period; each fails at its first or
        // last.
        assert_eq!(received.first().is_ok(), ends_at.is_some());
        assert!(received.first().and(received.last()).is_err());
        // The listed recurrence has no period at any time, rather than the host's input
        // error.
        let listed = crate::Recurrence::from(received);
        for at_ms in [0, listed.starts_at, listed.anchor, MAX_TIME_MS - 1]
            .into_iter()
            .chain(listed.ends_at)
        {
            assert_eq!(period_at(&listed, at_ms)?, None);
        }
    }
    Ok(())
}

#[test]
fn test_billing_period_at_rejects_invalid_input() {
    let start = 1_767_225_600_000;
    let invalid = |recurrence: crate::Recurrence, at_ms: u64, expected: &str| {
        let result = billing_period_at(recurrence, at_ms);
        assert!(
            matches!(&result, Err(WalletError::InvalidInput { field }) if field == expected),
            "expected invalid {expected}"
        );
    };
    invalid(
        anchored(0, RecurrenceUnit::Hour, start, None),
        start,
        "recurrence",
    );
    invalid(
        anchored(1, RecurrenceUnit::Hour, start, Some(start)),
        start,
        "recurrence",
    );
    // Times the wire format does not carry (Paykit wire 4.4).
    invalid(
        anchored(1, RecurrenceUnit::Hour, MAX_TIME_MS + 1, None),
        start,
        "recurrence",
    );
    // An anchor alone past that time, with an in-range start (Paykit wire 4.4).
    invalid(
        crate::Recurrence {
            anchor: MAX_TIME_MS + 1,
            ..anchored(1, RecurrenceUnit::Hour, start, None)
        },
        start,
        "recurrence",
    );
    invalid(
        anchored(1, RecurrenceUnit::Hour, start, Some(MAX_TIME_MS + 1)),
        start,
        "recurrence",
    );
    let hourly = anchored(1, RecurrenceUnit::Hour, start, None);
    invalid(hourly.clone(), MAX_TIME_MS + 1, "at_ms");
    // The period at the latest wire time would end past it (Paykit wire 4.4).
    invalid(hourly, MAX_TIME_MS, "at_ms");
}

async fn listed_request_terms(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    let expiry = w.schedule.first()?.ends_at;
    let rate = || ConversionRate {
        asset: "btc-lightning".into(),
        value: "0.25".into(),
    };
    for (recurring, full) in [(false, true), (true, true), (false, false), (true, false)] {
        let invite = w
            .payer
            .lend(async |app| app.app_mut().register_invite_code(expiry, 1).await)
            .await??;
        let sent = w
            .seller
            .send_request(
                w.buyer.into(),
                crate::RequestDraft {
                    amount: crate::Amount {
                        asset: if full { "usd" } else { "btc" }.into(),
                        value: "7".into(),
                    },
                    destination: crate::RequestDestination::Endpoints {
                        endpoints: vec![ListEndpoint {
                            identifier: ENDPOINT.into(),
                            payload: "lnbc1order".into(),
                        }],
                    },
                    payment_reference: "order-7".into(),
                    proposal_expires_at_ms: full.then_some(expiry),
                    payment_deadline_ms: (full && !recurring).then_some(expiry),
                    accepted_endpoint_identifiers: full.then(|| vec![ENDPOINT.into()]),
                    conversion: full.then(|| {
                        if recurring {
                            RequestConversion::PerPeriod
                        } else {
                            RequestConversion::Fixed {
                                rates: vec![rate()],
                            }
                        }
                    }),
                    recurrence: recurring.then(|| w.schedule.into()),
                    period_deadline_s: (full && recurring).then_some(600),
                    per_period_endpoints: full && recurring,
                    metadata_json: full.then(|| br#"{"order":[7,"tea"]}"#.to_vec()),
                    invite_code: Some(invite.code),
                },
            )
            .await?;
        let hash = sent.request.ok_or("missing signed request")?.request_hash;
        w.read(&w.payer).await?;
        let created_at_ms = world.now_ms();
        let paid_to = |destination: &crate::RequestDestination| {
            matches!(destination, crate::RequestDestination::Endpoints { endpoints }
                if matches!(endpoints.as_slice(), [only]
                    if only.identifier == ENDPOINT && only.payload == "lnbc1order"))
        };
        let accepted = full.then(|| vec![ENDPOINT.to_owned()]);
        let metadata = full.then(|| br#"{"order":[7,"tea"]}"#.to_vec());
        let priced = |conversion: Option<RequestConversion>| match conversion {
            None => !full,
            Some(RequestConversion::PerPeriod) => full && recurring,
            Some(RequestConversion::Fixed { rates }) => {
                full && !recurring
                    && matches!(rates.as_slice(), [only]
                        if only.asset == rate().asset && only.value == rate().value)
            }
        };

        if recurring {
            let mut views = w.payer.recurring_requests().await?.entries;
            views.retain(|view| view.id.request_hash == hash);
            let view = views.pop().ok_or("missing recurring request")?;
            assert_eq!(view.created_at_ms, created_at_ms);
            assert_eq!(view.acceptance_created_at_ms, None);
            assert_eq!(view.period_deadline_s, full.then_some(600));
            assert!(paid_to(&view.destination));
            assert_eq!(view.per_period_endpoints, full);
            assert_eq!(view.accepted_endpoint_identifiers, accepted);
            assert_eq!(view.metadata_json, metadata);
            assert!(priced(view.conversion));
        } else {
            let mut views = w.payer.requests().await?.entries;
            views.retain(|view| view.id.request_hash == hash);
            let view = views.pop().ok_or("missing one-time request")?;
            assert_eq!(view.created_at_ms, created_at_ms);
            assert_eq!(view.payment_deadline_ms, full.then_some(expiry));
            assert_eq!(view.accepted_endpoint_identifiers, accepted);
            assert_eq!(view.metadata_json, metadata);
            assert!(priced(view.conversion));
        }

        let mut sales = w.seller.payee_activity().await?.entries;
        sales.retain(|sale| sale.request_hash.as_ref() == Some(&hash));
        let sale = sales.pop().ok_or("missing payee activity")?;
        assert_eq!(sale.created_at_ms, Some(created_at_ms));
        assert_eq!(sale.acceptance_created_at_ms, None);
        assert_eq!(sale.proposal_expires_at_ms, full.then_some(expiry));
        assert_eq!(
            sale.payment_deadline_ms,
            (full && !recurring).then_some(expiry)
        );
        assert_eq!(sale.period_deadline_s, (full && recurring).then_some(600));
        assert!(sale.destination.as_ref().is_some_and(paid_to));
        assert_eq!(sale.per_period_endpoints, full && recurring);
        assert_eq!(sale.recurrence, recurring.then(|| w.schedule.into()));
        assert_eq!(sale.accepted_endpoint_identifiers, accepted);
        assert_eq!(sale.metadata_json, metadata);
        assert!(priced(sale.conversion));
    }
    w.close().await
}

async fn listed_acceptance_time(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    let id = w.send_request("btc", true).await?;
    w.subscribe(&id).await?;
    // The binding carries the acceptance's signed `created_at` as the SDK view gives it.
    let signed = w.sale(&id).await?.acceptance_created_at_ms;
    assert!(signed.is_some());
    assert_eq!(w.request(&id).await?.acceptance_created_at_ms, signed);
    let mut sales = w.seller.payee_activity().await?.entries;
    sales.retain(|sale| sale.request_hash.as_ref() == Some(&id.request_hash));
    let sale = sales.pop().ok_or("missing payee activity")?;
    assert_eq!(sale.acceptance_created_at_ms, signed);
    w.close().await
}

async fn listed_stop_reason(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    for recurring in [false, true] {
        for payee_stops in [true, false] {
            for reason in [Some("sold out".to_owned()), None] {
                let id = w.send_request("btc", recurring).await?;
                if payee_stops {
                    let record = w.sale(&id).await?.record;
                    w.seller
                        .cancel_sent_request(record.into(), reason.clone())
                        .await?;
                    w.read(&w.payer).await?;
                } else {
                    w.payer.cancel_request(id.clone(), reason.clone()).await?;
                    w.read(&w.seller).await?;
                }
                let shown = if recurring {
                    let mut views = w.payer.recurring_requests().await?.entries;
                    views.retain(|view| view.id.request_hash == id.request_hash);
                    views.pop().map(|view| (view.stop_reason, view.stopped_by))
                } else {
                    let mut views = w.payer.requests().await?.entries;
                    views.retain(|view| view.id.request_hash == id.request_hash);
                    views.pop().map(|view| (view.stop_reason, view.stopped_by))
                };
                let mut sales = w.seller.payee_activity().await?.entries;
                sales.retain(|sale| sale.request_hash.as_ref() == Some(&id.request_hash));
                let sold = sales.pop().ok_or("missing payee activity")?;
                let (to_payer, to_payee, by) = if payee_stops {
                    (reason, None, StoppedBy::Payee)
                } else {
                    (None, reason, StoppedBy::Payer)
                };
                assert_eq!(shown, Some((to_payer, Some(by))));
                assert_eq!((sold.stop_reason, sold.stopped_by), (to_payee, Some(by)));
            }
        }
    }
    w.close().await
}

#[test]
fn test_requests_list_who_stopped_and_the_other_sides_reason() {
    run(Backend::Scripted, listed_stop_reason);
    run(Backend::Service, listed_stop_reason);
}

async fn listed_unrecorded_cancellation(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    let id = w.send_request("btc", true).await?;
    world.unreachable("POST", "/ops");
    let failure = refusal(
        w.payer.cancel_request(id.clone(), None).await,
        "outcome_unknown",
        "transport",
    )?;
    assert!(failure.kept_batch().is_some());
    let view = w.request(&id).await?;
    assert!(matches!(view.status, RecurringRequestStatus::Cancelled));
    assert_eq!(view.stopped_by, None);
    // It first asks whether the Dispatch answers again, with a wait for the feed.
    as_time_passes(world, receive(&w.payer)).await?;
    let view = w.request(&id).await?;
    assert!(matches!(view.status, RecurringRequestStatus::Cancelled));
    assert_eq!(view.stopped_by, Some(StoppedBy::Payer));
    w.close().await
}

#[test]
fn test_requests_show_a_cancellation_that_isnt_recorded_yet() {
    run(Backend::Scripted, listed_unrecorded_cancellation);
    run(Backend::Service, listed_unrecorded_cancellation);
}

async fn listed_crossing_cancellation(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    for recurring in [false, true] {
        let id = w.send_request("btc", recurring).await?;
        let record = w.sale(&id).await?.record;
        let status = if recurring {
            let request = id.clone().try_into()?;
            w.payer
                .lend(async |app| {
                    app.reject_request(&request, Some("too expensive".into()))
                        .await
                })
                .await??;
            crate::PayeeStatus::Cancelled
        } else {
            paid(
                w.payer
                    .pay_request(id.clone(), PaymentOptions::default())
                    .await?,
            )?;
            crate::PayeeStatus::ProofReceived
        };
        w.seller
            .cancel_sent_request(record.into(), Some("sold out".into()))
            .await?;
        w.read(&w.payer).await?;
        w.read(&w.seller).await?;

        if recurring {
            let view = w.request(&id).await?;
            assert!(matches!(view.status, RecurringRequestStatus::Rejected));
            assert_eq!(view.stop_reason, None);
            assert_eq!(view.stopped_by, Some(StoppedBy::Payer));
        } else {
            let view = w
                .payer
                .requests()
                .await?
                .entries
                .pop()
                .ok_or("missing request")?;
            assert!(matches!(view.status, crate::OneTimeRequestStatus::Paid));
            assert_eq!((view.stop_reason, view.stopped_by), (None, None));
        }
        let sale = w
            .seller
            .payee_activity()
            .await?
            .entries
            .into_iter()
            .find(|sale| sale.request_hash.as_ref() == Some(&id.request_hash))
            .ok_or("missing payee activity")?;
        assert_eq!(sale.status, status);
        assert_eq!(sale.stop_reason, None);
        assert_eq!(sale.stopped_by, recurring.then_some(StoppedBy::Payee));
    }
    w.close().await
}

async fn payer_left_out(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    w.send_request("btc", false).await?;
    let damaged: paykit_sdk::RequestRef = w.send_request("btc", true).await?.try_into()?;
    let one_time = w.payer.requests().await?;
    let recurring = w.payer.recurring_requests().await?;
    assert_eq!((one_time.entries.len(), one_time.left_out), (1, 0));
    assert_eq!((recurring.entries.len(), recurring.left_out), (1, 0));

    // A value the wallet can't bind, written over the subscription's record.
    let collection = paykit_lib::collections::Collection::PayerActivity;
    let target = app::RecordTarget::new(
        app::Collection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::request_record(&damaged.payee, &damaged.request_hash),
    );
    w.payer
        .lend(async |wallet| -> Result<(), app::AppError> {
            let write = wallet
                .app_mut()
                .record_op(&target, Some(br#"{"v":99}"#), Vec::new())
                .await?;
            wallet
                .app_mut()
                .submit_batch(app::OpBatch::for_protocol("paykit").entry(write))
                .await?;
            Ok(())
        })
        .await??;
    let one_time = w.payer.requests().await?;
    let recurring = w.payer.recurring_requests().await?;
    assert_eq!((one_time.entries.len(), one_time.left_out), (1, 1));
    assert_eq!((recurring.entries.len(), recurring.left_out), (0, 1));
    assert_eq!(same_lists(&w.payer).await?.left_out, 1);
    not_found(w.payer.recurring_request(damaged.into()).await)?;
    w.close().await
}

fn not_found<T>(result: Result<T, WalletError>) -> TestResult {
    refusal(result, "permanent", "not_found").map(|_| ())
}

async fn one_request_read(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    let one_time = w.send_request("btc", false).await?;
    let stopped = w.send_request("btc", false).await?;
    let recurring = w.send_request("btc", true).await?;
    w.subscribe(&recurring).await?;
    let sale = w.sale(&stopped).await?.record;
    w.seller
        .cancel_sent_request(sale.into(), Some("sold out".into()))
        .await?;
    receive(&w.payer).await?;

    // Each is the entry its list gives.
    let listed = w.payer.requests().await?.entries;
    assert_eq!(listed.len(), 2);
    for entry in listed {
        let view = w.payer.request(entry.id.clone()).await?;
        assert_eq!(view.id.payee, entry.id.payee);
        assert_eq!(view.id.request_hash, entry.id.request_hash);
        assert_eq!(view.record, entry.record);
        assert_eq!(view.payment_reference, entry.payment_reference);
        assert_eq!(view.stop_reason, entry.stop_reason);
        assert_eq!(view.stopped_by, entry.stopped_by);
    }
    let view = w.payer.request(one_time.clone()).await?;
    assert!(matches!(view.status, crate::OneTimeRequestStatus::Open));
    let view = w.payer.request(stopped).await?;
    assert!(matches!(
        view.status,
        crate::OneTimeRequestStatus::Cancelled
    ));
    assert_eq!(view.stop_reason.as_deref(), Some("sold out"));
    let entry = w.request(&recurring).await?;
    let view = w.payer.recurring_request(recurring.clone()).await?;
    assert!(matches!(view.status, RecurringRequestStatus::Subscribed));
    assert_eq!(view.id.request_hash, recurring.request_hash);
    assert_eq!(view.record, entry.record);
    assert_eq!(
        view.acceptance_created_at_ms,
        entry.acceptance_created_at_ms
    );
    assert_eq!(view.recurrence, entry.recurrence);

    // The other kind and an unknown request aren't found; a malformed ID is the host's error.
    not_found(w.payer.request(recurring.clone()).await)?;
    not_found(w.payer.recurring_request(one_time.clone()).await)?;
    let unknown = RequestId {
        request_hash: vec![7; 32],
        ..one_time.clone()
    };
    not_found(w.payer.request(unknown.clone()).await)?;
    not_found(w.payer.recurring_request(unknown).await)?;
    let short = RequestId {
        request_hash: vec![7; 31],
        ..one_time
    };
    assert!(matches!(
        w.payer.request(short.clone()).await,
        Err(WalletError::InvalidInput { .. })
    ));
    assert!(matches!(
        w.payer.recurring_request(short).await,
        Err(WalletError::InvalidInput { .. })
    ));
    w.close().await
}

#[test]
fn test_requests_one_reads_as_its_list_entry_or_not_found() {
    run(Backend::Scripted, one_request_read);
    run(Backend::Service, one_request_read);
}

#[test]
fn test_requests_left_out_counts_through_the_bindings() {
    run(Backend::Scripted, payer_left_out);
    run(Backend::Service, payer_left_out);
}

#[test]
fn test_requests_omit_the_stop_reason_when_a_cancellation_crosses_a_payment_or_rejection() {
    run(Backend::Scripted, listed_crossing_cancellation);
    run(Backend::Service, listed_crossing_cancellation);
}

#[test]
fn test_requests_list_the_acceptance_time_on_both_sides() {
    run(Backend::Scripted, listed_acceptance_time);
    run(Backend::Service, listed_acceptance_time);
}

#[test]
fn test_requests_list_the_signed_terms_on_both_sides() {
    run(Backend::Scripted, listed_request_terms);
    run(Backend::Service, listed_request_terms);
}

async fn first_period_of_a_listed_request(world: &World) -> TestResult {
    let w = Box::pin(Wallets::open(world, false)).await?;
    let id = w.send_request("btc", true).await?;
    let view = w.request(&id).await?;
    // No period record exists yet, so the host names the period from the recurrence.
    assert!(view.periods.is_empty());
    let named = period_at(&view.recurrence, view.recurrence.starts_at)?;
    let first = w.first()?;
    assert_eq!(named, Some((first.starts_at, first.ends_at)));
    w.close().await
}

#[test]
fn test_billing_period_at_names_a_listed_request_first_period() {
    run(Backend::Scripted, first_period_of_a_listed_request);
    run(Backend::Service, first_period_of_a_listed_request);
}
