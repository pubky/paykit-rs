use crate::{method::SupportedEndpoint, *};
use rusqlite::{params, OptionalExtension};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Notify;

/// How long a wallet waits for an account's `pay`. Generous, as a loaded runner shares the
/// bindings runtime's two workers among the tests running in parallel: it only bounds the
/// wait, and a `pay` that answers sooner never waits it out.
const PAY_LIMIT: Duration = Duration::from_secs(10);
const _: () = assert!(
    PAY_LIMIT.as_secs() >= 5,
    "a loaded runner needs seconds of headroom in the wallet's wait for `pay`"
);
/// How long a wallet waits for `pay` on an account whose test holds `pay` past that wait on
/// purpose ([`Account::open_held`]), so the test doesn't sit out [`PAY_LIMIT`].
pub(super) const HELD_PAY_LIMIT: Duration = Duration::from_millis(300);

pub(super) struct Account {
    file: PathBuf,
    /// The clock the account stamps each payment's verified time from.
    clock: Arc<dyn pubky_dispatch_client::clock::Clock>,
    pub calls: AtomicUsize,
    pub last_context: std::sync::Mutex<(bool, Option<Vec<u8>>)>,
    /// The payer and the payee of the last `pay` and of the last `verify`.
    pub paid_parties: std::sync::Mutex<Option<(Vec<u8>, Vec<u8>)>>,
    pub checked_parties: std::sync::Mutex<Option<(Vec<u8>, Vec<u8>)>>,
    /// What the last checked payment is for.
    pub checked_for: std::sync::Mutex<Option<PaidFor>>,
    /// Where each candidate of the last choice comes from, and what it is to be paid for.
    pub offered_for: std::sync::Mutex<Vec<(EndpointSource, PaidFor)>>,
    pub lookups: AtomicUsize,
    /// A proof check never answers.
    pub stall_verify: AtomicBool,
    /// Whether the account states who paid its endpoint ([`Account::stating_payers`]).
    states_payer: bool,
    /// What the account answers when asked who paid: that the sender did, that it didn't, or
    /// `None` for an answer that throws.
    pub payer_answer: std::sync::Mutex<Option<bool>>,
    /// Asked who paid, the account never answers.
    pub stall_payer_answer: AtomicBool,
    /// Every question the account was asked about who paid.
    pub payers_asked: std::sync::Mutex<Vec<PayerQuestion>>,
    /// After its charge, `pay` throws instead of answering.
    pub throw_after_charge: AtomicBool,
    /// `transfer` and `settlement_id` throw instead of answering.
    pub throw_callbacks: AtomicBool,
    /// The amount `transfer` answers instead of the one it is asked about, if any.
    pub other_transfer: std::sync::Mutex<Option<Amount>>,
    /// A second Payment Endpoint Identifier `select_endpoints` pays, after
    /// `btc-lightning-bolt11`, if any.
    pub other_endpoint: std::sync::Mutex<Option<String>>,
    /// A payment lookup answers that the payment hasn't settled yet.
    pub lookup_pending: AtomicBool,
    /// A payment lookup answers nothing, as a history that doesn't hold the payment, such as
    /// one another app made.
    pub lookup_silent: AtomicBool,
    /// A payment lookup answers that the payment failed, whatever `pay` comes to.
    pub lookup_failed: AtomicBool,
    /// `payment` fails: the history can't be read.
    pub lookup_throws: AtomicBool,
    /// `pay` waits for `finish` before it answers. Set from the start on an account opened
    /// with [`Account::open_held`].
    pub park: AtomicBool,
    /// `pay` waits for `finish` before it records or charges anything, as one the system froze
    /// with the app.
    pub freeze: AtomicBool,
    /// `pay` charges nothing and answers that the payment failed, definitively.
    pub fail_pay: AtomicBool,
    /// `pay` refuses the payment: it charges nothing, and its history doesn't hold the attempt.
    pub refuse_pay: AtomicBool,
    /// The verified time every `Paid` answer carries.
    pub paid_at_ms: std::sync::Mutex<Option<u64>>,
    /// The record of calls the hosts over this account share, as those of one process do. Each
    /// test has its own, since other tests pay as the same identity, whose history has to hold
    /// them all.
    pub flights: crate::flights::Flights,
    /// The next lookup lets the parked `pay` answer, waits until that late answer is kept, and
    /// answers this: what the history held before the answer.
    pub answers_in_lookup: std::sync::Mutex<Option<Option<MethodOutcome>>>,
    /// Notified once `pay` has recorded the payment. A test that races it against the payment
    /// call lists it first in a `biased` select, so a stored notification wins when both are
    /// ready, as when the test task gets no time until the wallet's wait has passed.
    pub entered: Notify,
    /// Run once, as `pay` is entered and before it does anything, so a test can record what
    /// stood at that moment.
    pub at_entry: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub finish: Notify,
    /// Raw JSON members every proof carries after its `payment`, as written, such as
    /// `,"fee":1.50`.
    pub proof_members: std::sync::Mutex<String>,
    coverage: std::sync::Mutex<Coverage>,
    /// How long a wallet over this account waits for its `pay` ([`Account::rail`]).
    pay_limit: Duration,
    /// The account's history lives only on the device, so a restore of the device may lose
    /// what it recorded after the backup ([`Account::rail`]).
    history_survives_restore: bool,
    /// How long the account declares to keep its history, `None` for good.
    history_retention_ms: Option<u64>,
    /// The endpoint identifier the account pays.
    pays: &'static str,
}
/// The endpoint identifier an account pays unless told otherwise.
const LIGHTNING: &str = "btc-lightning-bolt11";
/// What the account is told when it is asked whether a proof's sender paid.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PayerQuestion {
    pub sender: Vec<u8>,
    pub payer: Vec<u8>,
    pub payee: Vec<u8>,
    pub paid_for: PaidFor,
}
#[derive(Clone, Copy)]
enum Coverage {
    Complete,
    Incomplete,
    Unavailable,
}
impl Account {
    pub fn open(root: &Path, clock: Arc<dyn pubky_dispatch_client::clock::Clock>) -> Self {
        let file = root.join("account.sqlite");
        super::storage::create(&file, "CREATE TABLE IF NOT EXISTS payments(attempt TEXT PRIMARY KEY,asset TEXT NOT NULL,amount TEXT NOT NULL,endpoint TEXT NOT NULL,payload TEXT NOT NULL,paid_at INTEGER NOT NULL);");
        Self {
            file,
            clock,
            calls: AtomicUsize::new(0),
            last_context: std::sync::Mutex::new((true, None)),
            paid_parties: std::sync::Mutex::new(None),
            checked_parties: std::sync::Mutex::new(None),
            checked_for: std::sync::Mutex::new(None),
            offered_for: std::sync::Mutex::new(Vec::new()),
            lookups: AtomicUsize::new(0),
            stall_verify: AtomicBool::new(false),
            states_payer: false,
            payer_answer: std::sync::Mutex::new(None),
            stall_payer_answer: AtomicBool::new(false),
            payers_asked: std::sync::Mutex::new(Vec::new()),
            throw_after_charge: AtomicBool::new(false),
            other_transfer: std::sync::Mutex::new(None),
            other_endpoint: std::sync::Mutex::new(None),
            throw_callbacks: AtomicBool::new(false),
            lookup_pending: AtomicBool::new(false),
            lookup_silent: AtomicBool::new(false),
            lookup_failed: AtomicBool::new(false),
            lookup_throws: AtomicBool::new(false),
            park: AtomicBool::new(false),
            freeze: AtomicBool::new(false),
            fail_pay: AtomicBool::new(false),
            refuse_pay: AtomicBool::new(false),
            paid_at_ms: std::sync::Mutex::new(None),
            flights: Default::default(),
            answers_in_lookup: std::sync::Mutex::new(None),
            entered: Notify::new(),
            at_entry: std::sync::Mutex::new(None),
            finish: Notify::new(),
            proof_members: std::sync::Mutex::new(String::new()),
            coverage: std::sync::Mutex::new(Coverage::Complete),
            pay_limit: PAY_LIMIT,
            history_survives_restore: true,
            history_retention_ms: None,
            pays: LIGHTNING,
        }
    }
    /// The same account, paying the endpoint `identifier` instead.
    pub fn paying(self, identifier: &'static str) -> Self {
        Self {
            pays: identifier,
            ..self
        }
    }
    /// The same account, with an endpoint declared as one whose payer the account states.
    pub fn stating_payers(self) -> Self {
        Self {
            states_payer: true,
            ..self
        }
    }
    /// The same account, declared with a history that lives only on the device.
    pub fn with_history_lost_at_restore(self) -> Self {
        Self {
            history_survives_restore: false,
            ..self
        }
    }
    /// An account whose `pay` the test holds past the wallet's wait on purpose: its `pay`
    /// starts parked, and a wallet over it waits only [`HELD_PAY_LIMIT`]. Its rails are built
    /// with that wait, so the test opens it before building any host.
    pub fn open_held(root: &Path, clock: Arc<dyn pubky_dispatch_client::clock::Clock>) -> Self {
        Self {
            park: AtomicBool::new(true),
            pay_limit: HELD_PAY_LIMIT,
            ..Self::open(root, clock)
        }
    }
    /// The same account, whose `pay` starts parked, and a wallet over it that waits `limit` for
    /// it.
    pub fn held_for(self, limit: Duration) -> Self {
        Self {
            park: AtomicBool::new(true),
            pay_limit: limit,
            ..self
        }
    }
    /// The same account, declared with a history that keeps a payment for `retention_ms`.
    pub fn with_history_kept_for(self, retention_ms: u64) -> Self {
        Self {
            history_retention_ms: Some(retention_ms),
            ..self
        }
    }
    /// The asset, amount and payload `pay` was handed for `attempt`, if it was called for it.
    pub fn handed(&self, attempt: &str) -> Option<(String, String, String)> {
        super::storage::connect(&self.file)
            .query_row(
                "SELECT asset, amount, payload FROM payments WHERE attempt = ?1",
                [attempt],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok()
    }
    pub fn count(&self) -> usize {
        super::storage::connect(&self.file)
            .query_row("SELECT count(*) FROM payments", [], |r| r.get(0))
            .unwrap()
    }
    /// What the host declares for this account; `history: false` for a method that can't look
    /// a payment up.
    pub fn declaration(history: bool) -> MethodDeclaration {
        MethodDeclaration {
            idempotent: true,
            idempotency_retention_ms: None,
            history,
            history_retention_ms: None,
            history_survives_restore: true,
            longest_completion_ms: 1000,
            payment_time_tolerance_ms: 7_200_000,
        }
    }
    /// The endpoint the account pays, with its fractional digits and whether the account
    /// states who paid it.
    pub fn endpoints(states_payer: bool) -> Vec<SupportedEndpoint> {
        Self::endpoints_at(LIGHTNING, states_payer)
    }
    fn endpoints_at(identifier: &str, states_payer: bool) -> Vec<SupportedEndpoint> {
        vec![SupportedEndpoint {
            id: paykit_lib::PaymentEndpointIdentifier::new(identifier).unwrap(),
            fraction_digits: Some(8),
            states_payer,
        }]
    }
    /// A rail over this account, as the host would declare it, waiting the account's limit
    /// for its `pay`.
    pub fn rail(self: &Arc<Self>) -> HostRail {
        let declaration = MethodDeclaration {
            history_survives_restore: self.history_survives_restore,
            history_retention_ms: self.history_retention_ms,
            ..Self::declaration(true)
        };
        HostRail::new(
            self.clone(),
            declaration,
            Self::endpoints_at(self.pays, self.states_payer),
        )
        .with_pay_limit(self.pay_limit)
        .with_flights(self.flights.clone())
    }
    /// A rail over this account whose lookups last for good but whose history doesn't
    /// survive a restore: the method an Allowance resume after a restore serves (Paykit spec
    /// 8.3, Resuming on confirmation).
    pub fn rail_without_restored_history(self: &Arc<Self>) -> HostRail {
        let mut declaration = Self::declaration(true);
        declaration.history_survives_restore = false;
        HostRail::new(
            self.clone(),
            declaration,
            Self::endpoints_at(self.pays, self.states_payer),
        )
        .with_pay_limit(self.pay_limit)
        .with_flights(self.flights.clone())
    }
    /// A rail over this account declared without a history.
    pub fn rail_without_history(self: &Arc<Self>) -> HostRail {
        HostRail::new(
            self.clone(),
            Self::declaration(false),
            Self::endpoints_at(self.pays, self.states_payer),
        )
        .with_pay_limit(self.pay_limit)
        .with_flights(self.flights.clone())
    }
    /// Record a charge for `attempt` in the account, as a payment the host completed outside
    /// the call that answers late: its lookup then shows it paid.
    pub fn record_charge(&self, attempt: &str) {
        super::storage::connect(&self.file)
            .execute(
                "INSERT INTO payments VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(attempt) DO NOTHING",
                params![
                    attempt,
                    "btc",
                    "1",
                    "btc-lightning-bolt11",
                    "lnbc1charged",
                    i64::try_from(self.clock.now_ms()).unwrap()
                ],
            )
            .unwrap();
    }
    pub fn paid(&self, id: &str) -> MethodOutcome {
        let members = self.proof_members.lock().unwrap().clone();
        MethodOutcome::Paid {
            proof_json: format!(r#"{{"payment":"{id}"{members}}}"#).into_bytes(),
            paid_at_ms: *self.paid_at_ms.lock().unwrap(),
        }
    }
}
#[async_trait::async_trait]
impl PaymentMethod for Account {
    fn select_endpoints(
        &self,
        candidates: Vec<EndpointCandidate>,
        _: Option<Amount>,
    ) -> Result<SelectedEndpoints, MethodError> {
        *self.offered_for.lock().unwrap() =
            candidates.iter().map(|c| (c.source, c.paid_for)).collect();
        let other = self.other_endpoint.lock().unwrap();
        let mut payable = Vec::new();
        for identifier in std::iter::once(self.pays).chain(other.as_deref()) {
            payable.extend(
                candidates
                    .iter()
                    .filter(|c| c.identifier == identifier)
                    .map(|c| c.id),
            );
        }
        Ok(SelectedEndpoints {
            payable,
            undecided: Vec::new(),
        })
    }
    fn transfer(
        &self,
        _: String,
        _: String,
        amount: Amount,
    ) -> Result<Arc<MethodTransfer>, MethodError> {
        if self.throw_callbacks.load(Ordering::SeqCst) {
            return Err(MethodError::Unknown {
                reason: "transfer threw".into(),
            });
        }
        let other = self.other_transfer.lock().unwrap().clone();
        Ok(MethodTransfer::new(Some(other.unwrap_or(amount))).unwrap())
    }
    async fn pay(&self, p: MethodPayment) -> Result<MethodOutcome, MethodError> {
        if let Some(look) = self.at_entry.lock().unwrap().take() {
            look();
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last_context.lock().unwrap() = (p.user_started, p.allowance_record_key);
        *self.paid_parties.lock().unwrap() = Some((p.payer, p.payee));
        if self.freeze.load(Ordering::SeqCst) {
            self.finish.notified().await;
        }
        let refuses = self.refuse_pay.load(Ordering::SeqCst);
        // Read before the test is told, which may end the wait at once: its `finish` would be left
        // over then, and the next payment not held.
        let parked = self.park.load(Ordering::SeqCst);
        if refuses || self.fail_pay.load(Ordering::SeqCst) {
            self.entered.notify_one();
            if parked {
                self.finish.notified().await;
            }
            if refuses {
                return Err(MethodError::NotSubmitted {
                    reason: "no route".into(),
                });
            }
            return Ok(MethodOutcome::Failed);
        }
        super::storage::connect(&self.file)
            .execute(
                "INSERT INTO payments VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(attempt) DO NOTHING",
                params![
                    p.attempt_id,
                    p.amount.asset,
                    p.amount.value,
                    p.endpoint,
                    p.payload,
                    i64::try_from(self.clock.now_ms()).unwrap()
                ],
            )
            .unwrap();
        self.entered.notify_one();
        if parked {
            self.finish.notified().await;
        }
        if self.throw_after_charge.load(Ordering::SeqCst) {
            return Err(MethodError::Unknown {
                reason: "answer lost after the charge".into(),
            });
        }
        Ok(self.paid(&p.attempt_id))
    }
    async fn payment(&self, id: String) -> Result<Option<MethodOutcome>, MethodError> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        if self.lookup_throws.load(Ordering::SeqCst) {
            return Err(MethodError::Unknown {
                reason: "the history can't be read now".into(),
            });
        }
        let before_the_answer = self.answers_in_lookup.lock().unwrap().take();
        if let Some(listed) = before_the_answer {
            self.park.store(false, Ordering::SeqCst);
            self.finish.notify_one();
            for _ in 0..1000 {
                if self.flights.late(&id).is_some() {
                    return Ok(listed);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            return Err(MethodError::Unknown {
                reason: "the held payment never answered".into(),
            });
        }
        if self.lookup_pending.load(Ordering::SeqCst) {
            return Ok(Some(MethodOutcome::Pending));
        }
        if self.lookup_silent.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if self.lookup_failed.load(Ordering::SeqCst) {
            return Ok(Some(MethodOutcome::Failed));
        }
        let paid = super::storage::connect(&self.file)
            .query_row("SELECT attempt FROM payments WHERE attempt=?1", [id], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .unwrap();
        Ok(paid.as_deref().map(|id| self.paid(id)))
    }
    async fn allowance_history(
        &self,
        _: Vec<u8>,
    ) -> Result<Option<Vec<MethodHandoff>>, MethodError> {
        match *self.coverage.lock().unwrap() {
            Coverage::Complete => {}
            Coverage::Incomplete => return Ok(None),
            Coverage::Unavailable => {
                return Err(MethodError::Unknown {
                    reason: "account history unavailable".into(),
                })
            }
        }
        let db = super::storage::connect(&self.file);
        let mut query = db
            .prepare("SELECT attempt,asset,amount FROM payments ORDER BY attempt")
            .unwrap();
        let rows = query
            .query_map([], |r| {
                let id: String = r.get(0)?;
                Ok(MethodHandoff {
                    outcome: self.paid(&id),
                    attempt_id: id,
                    amount: Amount {
                        asset: r.get(1)?,
                        value: r.get(2)?,
                    },
                })
            })
            .unwrap();
        Ok(Some(rows.collect::<Result<_, _>>().unwrap()))
    }
    async fn verify(&self, p: MethodProof) -> Result<Option<u64>, MethodError> {
        *self.checked_parties.lock().unwrap() = Some((p.payer, p.payee));
        *self.checked_for.lock().unwrap() = Some(p.paid_for);
        if self.stall_verify.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let proof: serde_json::Value = serde_json::from_slice(&p.proof_json).unwrap();
        if proof["payment"].as_str() != Some(p.attempt_id.as_str()) {
            return Ok(None);
        }
        // The proof the payee holds carries every member the account wrote, by value.
        let members = self.proof_members.lock().unwrap().clone();
        let written: serde_json::Value =
            serde_json::from_str(&format!(r#"{{"payment":"{}"{members}}}"#, p.attempt_id)).unwrap();
        if written
            .as_object()
            .unwrap()
            .iter()
            .any(|(k, v)| proof.get(k) != Some(v))
        {
            return Ok(None);
        }
        let found=super::storage::connect(&self.file).query_row("SELECT paid_at FROM payments WHERE attempt=?1 AND asset=?2 AND amount=?3 AND endpoint=?4 AND (?5 IS NULL OR payload=?5)",params![p.attempt_id,p.amount.asset,p.amount.value,p.endpoint,p.payload],|r|r.get::<_,i64>(0)).optional().unwrap();
        Ok(found.map(|at| u64::try_from(at).unwrap()))
    }
    async fn paid_by(&self, p: MethodProof, sender: Vec<u8>) -> Result<bool, MethodError> {
        self.payers_asked.lock().unwrap().push(PayerQuestion {
            sender,
            payer: p.payer,
            payee: p.payee,
            paid_for: p.paid_for,
        });
        if self.stall_payer_answer.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let answer = *self.payer_answer.lock().unwrap();
        answer.ok_or(MethodError::Unknown {
            reason: "the payer can't be read now".into(),
        })
    }
    /// The account names a settlement by the endpoint paid and the proof's `payment`, so
    /// two endpoints whose proofs carry the same value are two settlements.
    fn settlement_id(
        &self,
        endpoint: String,
        proof: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, MethodError> {
        if self.throw_callbacks.load(Ordering::SeqCst) {
            return Err(MethodError::Unknown {
                reason: "settlement id threw".into(),
            });
        }
        Ok(serde_json::from_slice::<serde_json::Value>(&proof)
            .ok()
            .and_then(|proof| Some(proof.get("payment")?.as_str()?.to_owned()))
            .map(|payment| format!("{endpoint}/{payment}").into_bytes()))
    }
}

#[test]
fn test_method_settlement_id_gets_the_endpoint_through_the_host_callback() {
    use paykit_sdk::Rail;
    let directory = tempfile::tempdir().unwrap();
    let account = Arc::new(Account::open(
        directory.path(),
        Arc::new(pubky_dispatch_client::clock::TestClock::new(0)),
    ));
    let rail = account.rail();
    let proof = serde_json::json!({ "payment": "same" })
        .as_object()
        .cloned()
        .unwrap();
    let first = paykit_lib::PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap();
    let second = paykit_lib::PaymentEndpointIdentifier::new("btc-bitcoin-p2wpkh").unwrap();
    // The same inner value at two endpoints is two settlements, as the method names them.
    assert_eq!(
        rail.settlement_id(&first, &proof),
        Some(b"btc-lightning-bolt11/same".to_vec())
    );
    assert_eq!(
        rail.settlement_id(&second, &proof),
        Some(b"btc-bitcoin-p2wpkh/same".to_vec())
    );
    // A proof the method names no settlement for stays unnamed.
    let none = serde_json::json!({ "other": "same" })
        .as_object()
        .cloned()
        .unwrap();
    assert_eq!(rail.settlement_id(&first, &none), None);
}

#[test]
fn test_method_settlement_answer_tells_none_from_not_now() {
    use paykit_sdk::{Rail, SettlementAnswer};
    let directory = tempfile::tempdir().unwrap();
    let account = Arc::new(Account::open(
        directory.path(),
        Arc::new(pubky_dispatch_client::clock::TestClock::new(0)),
    ));
    let rail = account.rail();
    let endpoint = Account::endpoints(false).remove(0).id;
    let proof = serde_json::Map::from_iter([("payment".into(), serde_json::json!("a1"))]);
    let none = serde_json::Map::from_iter([("other".into(), serde_json::json!("a1"))]);
    // An ID the callback returns names that settlement.
    assert_eq!(
        rail.settlement_answer(&endpoint, &proof),
        SettlementAnswer::Named(format!("{}/a1", endpoint.as_str()).into_bytes())
    );
    // Null names no settlement.
    assert_eq!(
        rail.settlement_answer(&endpoint, &none),
        SettlementAnswer::NoSettlement
    );
    // A thrown callback is a method that can't say now, never "names none".
    account.throw_callbacks.store(true, Ordering::SeqCst);
    assert_eq!(
        rail.settlement_answer(&endpoint, &proof),
        SettlementAnswer::NotNow
    );
    assert_eq!(
        rail.settlement_answer(&endpoint, &none),
        SettlementAnswer::NotNow
    );
}

#[tokio::test]
async fn test_method_history_distinguishes_complete_empty_from_missing_and_unavailable() {
    use paykit_sdk::{Rail, RailError};
    let directory = tempfile::tempdir().unwrap();
    let account = Arc::new(Account::open(
        directory.path(),
        Arc::new(pubky_dispatch_client::clock::TestClock::new(0)),
    ));
    let rail = account.rail();
    let payer = [17; 32];
    assert_eq!(
        rail.allowance_history(payer).await.unwrap(),
        Some(Vec::new())
    );
    *account.coverage.lock().unwrap() = Coverage::Incomplete;
    assert_eq!(rail.allowance_history(payer).await.unwrap(), None);
    *account.coverage.lock().unwrap() = Coverage::Unavailable;
    assert!(matches!(
        rail.allowance_history(payer).await,
        Err(RailError::Unavailable(_))
    ));
}

#[test]
fn test_method_declaration_forwards_the_payment_time_tolerance() {
    use paykit_sdk::Rail;
    let directory = tempfile::tempdir().unwrap();
    let rail = Arc::new(Account::open(
        directory.path(),
        Arc::new(pubky_dispatch_client::clock::TestClock::new(0)),
    ))
    .rail();
    assert_eq!(rail.declaration().payment_time_tolerance_ms, 7_200_000);
    assert_eq!(rail.declaration().longest_completion_ms, 1000);
}

#[test]
fn test_method_thrown_transfer_and_settlement_id_answer_unknown_and_none() {
    use paykit_lib::{Asset, Decimal, PaymentAmount, PaymentEndpointPayload};
    use paykit_sdk::Rail;
    let directory = tempfile::tempdir().unwrap();
    let account = Arc::new(Account::open(
        directory.path(),
        Arc::new(pubky_dispatch_client::clock::TestClock::new(0)),
    ));
    let rail = account.rail();
    let endpoint = Account::endpoints(false).remove(0).id;
    let payload = PaymentEndpointPayload::new("lnbc1").unwrap();
    let amount = PaymentAmount {
        asset: Asset::new("btc").unwrap(),
        value: Decimal::new("7").unwrap(),
    };
    let proof = serde_json::Map::from_iter([("payment".into(), serde_json::json!("a1"))]);
    assert_eq!(
        rail.transfer(&endpoint, &payload, &amount).amount,
        Some(amount.clone())
    );
    assert_eq!(
        rail.settlement_id(&endpoint, &proof),
        Some(format!("{}/a1", endpoint.as_str()).into_bytes())
    );
    assert_eq!(rail.fraction_digits(&endpoint), Some(8));
    account.throw_callbacks.store(true, Ordering::SeqCst);
    // A thrown transfer is an amount the method can't tell, which the user confirms.
    let transfer = rail.transfer(&endpoint, &payload, &amount);
    assert_eq!(transfer.amount, None);
    assert_eq!(rail.settlement_id(&endpoint, &proof), None);
}

#[test]
fn test_method_told_where_each_endpoint_comes_from_and_what_it_pays() {
    use paykit_sdk::{EndpointSource as Source, PaidFor as For, Rail};
    let directory = tempfile::tempdir().unwrap();
    let account = Arc::new(Account::open(
        directory.path(),
        Arc::new(pubky_dispatch_client::clock::TestClock::new(0)),
    ));
    let endpoint = Account::endpoints(false).remove(0).id;
    let payload = paykit_lib::PaymentEndpointPayload::new("lnbc1").unwrap();
    let candidates = [
        (Source::Request, For::Request),
        (Source::PeriodDetails, For::BillingPeriod),
        (Source::PrivatePaymentList, For::Unrequested),
        (Source::Public, For::Unrequested),
    ]
    .map(|(source, paid_for)| {
        paykit_sdk::PaymentEndpointCandidate::new(
            paykit_sdk::CandidateId::new(0),
            endpoint.clone(),
            payload.clone(),
            source,
            paid_for,
        )
    });
    account.rail().select_endpoints(&candidates, None).unwrap();
    assert_eq!(
        *account.offered_for.lock().unwrap(),
        [
            (EndpointSource::Request, PaidFor::Request),
            (EndpointSource::PeriodDetails, PaidFor::BillingPeriod),
            (EndpointSource::PrivatePaymentList, PaidFor::Unrequested),
            (EndpointSource::Public, PaidFor::Unrequested),
        ]
    );
}

#[test]
fn test_method_fraction_digits_come_from_the_declared_endpoints() {
    use paykit_sdk::Rail;
    let directory = tempfile::tempdir().unwrap();
    let account = Arc::new(Account::open(
        directory.path(),
        Arc::new(pubky_dispatch_client::clock::TestClock::new(0)),
    ));
    let other = paykit_lib::PaymentEndpointIdentifier::new("btc-onchain").unwrap();
    let rail = HostRail::new(
        account,
        Account::declaration(true),
        vec![SupportedEndpoint {
            id: other.clone(),
            fraction_digits: None,
            states_payer: false,
        }],
    );
    assert_eq!(rail.fraction_digits(&other), None);
    let lightning = Account::endpoints(false).remove(0).id;
    assert_eq!(rail.fraction_digits(&lightning), None);
}

#[test]
fn test_method_states_the_payer_only_on_the_endpoints_declared_for_it() {
    use paykit_sdk::Rail;
    let directory = tempfile::tempdir().unwrap();
    let account = Arc::new(Account::open(
        directory.path(),
        Arc::new(pubky_dispatch_client::clock::TestClock::new(0)),
    ));
    let endpoint = |identifier: &str, states_payer| crate::EndpointSupport {
        identifier: identifier.into(),
        fraction_digits: Some(6),
        states_payer,
    };
    let declared = crate::environment::supported_endpoints(vec![
        endpoint("btc-lightning-bolt11", true),
        endpoint("btc-bitcoin-p2tr", false),
    ])
    .unwrap();
    let rail = HostRail::new(account, Account::declaration(true), declared);
    let states = |identifier: &str| {
        rail.states_payer(&paykit_lib::PaymentEndpointIdentifier::new(identifier).unwrap())
    };
    assert!(states("btc-lightning-bolt11"));
    assert!(!states("btc-bitcoin-p2tr"));
    // An endpoint the host didn't list says nothing (Paykit spec 8.4, "Who paid").
    assert!(!states("btc-bitcoin-p2wpkh"));
}

#[test]
fn test_method_paid_proof_settles_whatever_numbers_it_holds() {
    let paid = |proof: &[u8]| {
        crate::MethodOutcome::Paid {
            proof_json: proof.to_vec(),
            paid_at_ms: None,
        }
        .into_rail()
    };
    // The money moved: a proof that reads settles the payment and is carried, whatever its
    // numbers, so a resume never meets a refusal for it.
    for proof in [
        br#"{"settlement":"a1","fee":1.50}"#.as_slice(),
        br#"{"settlement":18446744073709551617}"#,
    ] {
        assert!(matches!(paid(proof), Ok(paykit_sdk::RailOutcome::Paid(_))));
    }
    // A repeated member is no refusal either: decoding keeps the last value, as it always has.
    let Ok(paykit_sdk::RailOutcome::Paid(repeated)) = paid(br#"{"tx":"a","tx":"b"}"#) else {
        panic!("a proof with a repeated member settles the payment");
    };
    assert_eq!(repeated.proof.get("tx"), Some(&serde_json::json!("b")));
    assert!(matches!(
        paid(b"not json"),
        Err(paykit_sdk::RailError::Unavailable(_))
    ));
}
