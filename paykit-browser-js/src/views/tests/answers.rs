//! Samples of every shape a page gets, as the TypeScript of `paykit-browser-npm/test/answers.gen.ts`.
//! The compiler checks there that the package's types say exactly what the shapes here are.
//!
//! The samples follow from the types of the members, so that none is left out: a member that may be
//! `null` is so in one sample and isn't in another, a whole number comes as a number and as text, and
//! a name comes as each name it can be. Only the form of a value counts: most texts are just `text`.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::fs;
use std::path::Path;

use paykit_sdk::{PaykitError, WasPaid};

use super::super::delivery::MessageDeliveryView;
use super::super::enrollment::*;
use super::super::error::*;
use super::super::event::*;
use super::super::feed::*;
use super::super::notice::*;
use super::super::payee::*;
use super::super::payment::*;
use super::super::peer::*;
use super::super::receipt::ReceiptView;
use super::super::receive::*;
use super::super::refusal::*;
use super::super::request::*;
use super::*;
use crate::error::{WalletFailure, QUOTA_LIMITS};
use crate::input::payment_outcome;
use crate::testing::assert_written;

/// A type with samples of all its forms.
trait Sample: Sized {
    /// At least one, and the first has a value wherever there can be one.
    fn samples() -> Vec<Self>;

    /// Those to show in a member of another shape. A shape shows one there, and one of each case if
    /// it has cases: the rest is in its own list.
    fn as_member() -> Vec<Self> {
        Self::samples()
    }
}

/// The turn of a sample, which gives each member its next value.
#[derive(Default)]
struct Turn {
    n: usize,
    /// The turns it takes until each member had all its values.
    needed: Cell<usize>,
}

impl Turn {
    /// The value of this turn among `values`.
    fn of<T>(&self, mut values: Vec<T>) -> T {
        self.needed.set(self.needed.get().max(values.len()));
        values.swap_remove(self.n % values.len())
    }

    fn any<T: Sample>(&self) -> T {
        self.of(T::as_member())
    }
}

/// What `make` gives in as many turns as its members need.
fn each<T>(make: impl Fn(&Turn) -> T) -> Vec<T> {
    let mut turn = Turn::default();
    let mut made = Vec::new();
    loop {
        made.push(make(&turn));
        turn.n += 1;
        if turn.n >= turn.needed.get() {
            return made;
        }
    }
}

/// The values of a member that holds one of `names`.
fn some_or_none(names: &[&'static str]) -> Vec<Option<&'static str>> {
    let names = names.iter().copied();
    names.map(Some).chain([None]).collect()
}

/// The values of a member whose names aren't a closed set.
const OPEN: &[&str] = &["text"];

macro_rules! sample_values {
    ($($of:ty: $samples:expr;)+) => {
        $(impl Sample for $of {
            fn samples() -> Vec<Self> {
                $samples
            }
        })+
    };
}

sample_values! {
    bool: vec![true, false];
    u8: vec![1];
    u16: vec![23];
    u32: vec![2];
    String: vec!["text".into()];
    WholeNumber: vec![WholeNumber(5), WholeNumber(MAX_SAFE_INTEGER + 1)];
}

impl<T: Sample> Sample for Option<T> {
    fn samples() -> Vec<Self> {
        let values = T::as_member().into_iter();
        values.map(Some).chain([None]).collect()
    }
}

impl<T: Sample> Sample for Vec<T> {
    fn samples() -> Vec<Self> {
        vec![T::as_member(), Vec::new()]
    }
}

impl<T: Sample> Sample for Box<T> {
    fn samples() -> Vec<Self> {
        T::as_member().into_iter().map(Box::new).collect()
    }
}

/// The name of a case, and what makes a sample of it.
type Case<T> = (&'static str, fn(&Turn) -> T);

/// A shape with members, or with cases that have them. One with members alone is a case by itself.
trait Shape: Sized {
    fn cases() -> Vec<Case<Self>>;
}

/// Make a type a [`Shape`] with its samples: one with members in `{}`, or one with cases in `[]`. A
/// member with `= values` takes those, and any other the samples of its type. A member or a case that
/// is left out doesn't compile.
macro_rules! shape {
    (@value $turn:ident) => { $turn.any() };
    (@value $turn:ident $values:expr) => { $turn.of($values) };
    (@sample $view:ident) => {
        impl Sample for $view {
            fn samples() -> Vec<Self> {
                let cases = Self::cases().into_iter();
                cases.flat_map(|(_, make)| each(make)).collect()
            }

            fn as_member() -> Vec<Self> {
                let cases = Self::cases().into_iter();
                cases.map(|(_, make)| make(&Turn::default())).collect()
            }
        }
    };
    ($view:ident { $($member:ident $(= $values:expr)?),+ $(,)? }) => {
        impl Shape for $view {
            fn cases() -> Vec<Case<Self>> {
                vec![(stringify!($view), |turn| Self {
                    $($member: shape!(@value turn $($values)?)),+
                })]
            }
        }
        shape!(@sample $view);
    };
    ($view:ident [
        $($case:ident $({ $($member:ident $(= $values:expr)?),+ $(,)? })?),+ $(,)?
    ]) => {
        impl Shape for $view {
            fn cases() -> Vec<Case<Self>> {
                // Every case is here.
                let _ = |view: Self| match view {
                    $(Self::$case { .. } => (),)+
                };
                vec![$((stringify!($case), |_turn| Self::$case {
                    $($($member: shape!(@value _turn $($values)?)),+)?
                })),+]
            }
        }
        shape!(@sample $view);
    };
}

/// The samples of many shapes, and `listed`, which writes them. Each line has the name of the list
/// and the type of the package that its entries have.
macro_rules! samples {
    ($($list:ident: $type:literal = $view:ident $form:tt)+) => {
        $(shape!($view $form);)+

        fn listed(file: &mut File) {
            $(file.list::<$view>(stringify!($list), $type);)+
        }
    };
}

type OneTimeRequestListView = ActivityListView<OneTimeRequestView>;
type PayeeRequestListView = ActivityListView<PayeeRequestView>;
type ReceiptListView = ActivityListView<ReceiptView>;

samples! {
    amounts: "Amount" = AmountView { asset, value }
    requestIds: "RequestId" = RequestIdView { payee, request_hash }
    billingPeriods: "BillingPeriod" = BillingPeriodView { starts_at, ends_at }
    messageDeliveries: "MessageDelivery" = MessageDeliveryView [
        Kept { batch_id },
        Queued { tries, last_error = some_or_none(OPEN) },
        WaitingForAdmission { since_ms, tries },
        CertificateNotCurrent { since_ms, tries },
        Accepted { accepted_at_ms },
        Failed { reason = OPEN.to_vec(), failed_at_ms },
        Other,
    ]

    enrollmentInfos: "EnrollmentInfo" = EnrollmentInfoView { app_id, capabilities }
    enrollmentRequests: "EnrollmentRequest" = EnrollmentRequestView {
        app_id, request_hash, signed_request,
    }

    walletErrors: "WalletError" = ErrorView {
        kind = WalletError::samples().iter().map(WalletError::case).collect(),
        code, context, field = some_or_none(OPEN), service_code, retry_after_ms,
        quota_limit = some_or_none(&QUOTA_LIMITS), settlement_bucket,
        settlement_warning = some_or_none(SETTLEMENT_WARNINGS), kept_batch, refusal,
    }
    paymentRefusals: "PaymentRefusal" = RefusalView {
        reference, code = OPEN.to_vec(), reason, attempt_failed, evidence,
    }
    refusalEvidence: "RefusalEvidence" = EvidenceView [
        HeldAfterRestore { record },
        Blocked { payee, request, period, amount },
        MayBePaid { doubt },
        Transfer { payee, app_id, endpoint, payload_hash, requested, amount },
        PricedByRate {
            request, period, source_hash, app_id, endpoint, payload_hash, requested,
            detail_message_id, rate, amount,
        },
        Divergent { records },
        ScopeMissing { scope },
        SettlementBucketFull { bucket },
        EndpointReused { identifier },
    ]
    priorPaymentDoubts: "PriorPaymentDoubt" = DoubtView {
        obligation, step, restored, unknown, orphaned, next_possibly_duplicate, pending_at_method,
        other_app_failed, divergent, after_distrust, early_pin, before_loss, unverified_history,
        may_be_moved, claim_deleted_by_age,
    }
    providerLossBoundaries: "ProviderLossBoundary" = LossView {
        generation, declared_at_ms, uncertain_until_ms,
    }
    divergences: "Divergence" = DivergenceView {
        record, collection = Collection::ALL.map(Collection::name).to_vec(), paused, divergent,
        version, may_hold_credit, writes_waiting,
    }
    versions: "Version" = VersionView { generation, version }

    walletReceiveReports: "WalletReceiveReport" = ReceiveReportView {
        generation, sequence, stopped, more, held_cursor, senders_awaited, events, applied,
        held_messages, resends, resend_refused, records_unlisted, scope_keys_awaited,
        key_epochs_awaited, account_gone, divergent, app_record_owed,
    }
    cursorStatuses: "CursorStatus" = CursorView [
        Clean,
        Ahead { held, position },
        Unknown,
        Other,
    ]
    walletHeldMessages: "WalletHeldMessages" = HeldMessagesView {
        released, withdrawn, still_held,
    }

    entryReceipts: "EntryReceipt" = EntryReceiptView {
        entry_id, invite_code_hash, service_key, read_at_ms,
    }
    eventStoreFailures: "EventStoreFailure" = EventStoreFailureView { error, of_entry }
    storedMessageIdentities: "StoredMessageIdentity" = StoredMessageView {
        app_id, msg_id, kind, hash, certificate_hash,
    }
    dropReasons: "DropReason" = DropReasonView [
        Age,
        PerSender,
        Total,
        Rules { check },
        Other,
    ]
    waitingReasons: "WaitingReason" = WaitingReasonView [
        Sender,
        Key { data_epoch },
        Admission,
    ]
    dispatchAlarms: "DispatchAlarm" = AlarmView [
        Rollback { reason },
        ProtocolRollback { protocol, reason },
        Equivocation { version },
        IdentityRollback { reason },
        ServiceTimeBackwards { highest, signed },
        Other,
    ]
    certificateRefusals: "CertificateRefusal" = CertificateRefusalView [
        UnownedRoot { value },
        Protocol { protocol, reason },
        Other,
    ]
    walletRecoveryNotices: "WalletRecoveryNotice" = RecoveryNoticeView {
        generation, reason = some_or_none(RECOVERY_REASONS), permanent, first_seen_ms,
        service_time_ms,
    }

    walletNotices: "WalletNotice" = NoticeView {
        id, kind = NOTICE_KINDS.to_vec(), settlement, attempt_id, message_id, counterparty,
        settlement_marks, request_hash, message_hash, raised_at_ms, lost_from_ms, lost_until_ms,
        endpoints_withdrawn, endpoints_offered, endpoints_changed, stop,
        request_count = some_or_none(REQUEST_COUNTS), most_counted,
    }
    noticeSubjects: "NoticeSubject" = SettlementSubjectView [
        Bucket { number },
        Changed { bucket, writer, generation, sequence, item_hash },
        Conflicting { bucket, settlement },
        Tag { tag },
        RequestedProof { record, proof },
        CreditedElsewhere { record, proof },
        DuplicateProof { record },
        Other,
    ]
    settlementMarks: "SettlementMark" = SettlementMarkView {
        settlement, occurrence_kind, occurrence,
    }
    stopSubjects: "StopSubject" = StopSubjectView [
        Request { id },
        SentRequest { record },
        Allowance { record },
        Other,
    ]

    peerAnswers: "PeerAnswer" = PeerAnswerView { peer, error }
    allowLists: "AllowList" = AllowListView { peers, deny, flagged, invite_codes }
    allowedPeers: "AllowedPeer" = AllowedPeerView { pubky, kept, reply }
    replyGrants: "ReplyGrant" = ReplyGrantView { origin, at_ms, last_used_ms }
    replyOrigins: "ReplyOrigin" = ReplyOriginView [
        App { app_id },
        Invite { code_hash },
    ]
    flaggedSenders: "FlaggedSender" = FlaggedSenderView { pubky, hits }
    inviteCodeStatuses: "InviteCodeStatus" = InviteCodeView {
        code_hash, expires_at_ms, max_uses, uses, written_by,
    }

    oneTimeRequestLists: "ActivityList<OneTimeRequest>" = OneTimeRequestListView {
        entries, left_out, not_loaded, complete,
    }
    oneTimeRequests: "OneTimeRequest" = OneTimeRequestView {
        id, record, amount, payment_reference, label, proposal_expires_at_ms, created_at_ms,
        payment_deadline_ms, accepted_endpoint_identifiers, conversion, metadata_json,
        status = REQUEST_STATUSES.to_vec(), stop_reason, stopped_by = some_or_none(SIDES), held,
        manual_only, divergent, receipt, allowance, proof_json,
    }
    requestConversions: "RequestConversion" = ConversionView [
        Fixed { rates },
        PerPeriod,
    ]

    shownDestinations: "ShownDestination" = ShownDestinationView {
        app_id, identifier, payload, payload_hash, amount, public_endpoints, confirmations,
    }
    paymentResults: "PaymentResult" = PaymentResultView { outcome, public_failures }
    paymentErrors: "PaymentError" = PaymentErrorView {
        error = ErrorView::samples(), public_failures,
    }
    publicEndpointFailures: "PublicEndpointFailure" = PublicFailureView {
        app_id, kind = PUBLIC_FAILURES.to_vec(),
    }
    paymentEntries: "PaymentEntry" = PaymentEntryView {
        attempt_id, obligation, payee, request_hash, period, allowance, amount, endpoint,
        stage = STAGES.to_vec(), commit_pending, restored, paid_by_method, proof_json, record_held,
        paid, rate, receipt,
    }
    receiptLists: "ActivityList<Receipt>" = ReceiptListView {
        entries, left_out, not_loaded, complete,
    }
    receipts: "Receipt" = ReceiptView {
        record, payee, request_hash, period, attempt_id, message_id, accepted_at_ms,
        payment_reference, metadata_json,
    }

    sentRequests: "SentRequest" = SentRequestView { message_id, delivery, request }
    payeeActivityLists: "PayeeActivityList" = PayeeActivityView {
        list = ActivityListView::samples(), recurring_left_out,
    }
    payeeRequests: "PayeeRequest" = PayeeRequestView {
        record, payer, request_hash, payment_reference, destination, amount, label, attempt_id,
        status = PAYEE_STATUSES.to_vec(), stop_reason, stopped_by = some_or_none(SIDES), divergent,
        created_at_ms, acceptance_created_at_ms, proposal_expires_at_ms, payment_deadline_ms,
        accepted_endpoint_identifiers, conversion, metadata_json,
    }
    requestDestinations: "RequestDestination" = RequestDestinationView [
        Endpoints { endpoints },
        RequiredApp { app_id },
        Any,
    ]
    requestEndpoints: "RequestEndpoint" = RequestEndpointView { identifier, payload }
    retainedReceipts: "RetainedReceipt" = RetainedReceiptView { record, receipt }
    signedReceipts: "SignedReceipt" = SignedReceiptView {
        message_id, sender, certificate_body, certificate_signature, plaintext, accepted_at_ms,
    }
}

// An activity list in a list of the payee's, which has the members of both.
shape!(PayeeRequestListView {
    entries,
    left_out,
    not_loaded,
    complete
});

// Every case of an error, for its name.
shape!(WalletError [
    InvalidInput { field = OPEN.to_vec() },
    NotJoined,
    EnrollmentUnavailable,
    EnrollmentConflict,
    ApprovalRefused,
    RandomUnavailable,
    Storage { failure = vec![StorageError::Other] },
    Closed,
    Reentrant,
    PaymentMethodWithoutLookup,
    NeedsUser { failure = vec![failure()] },
    RetryLater { failure = vec![failure()] },
    OutcomeUnknown { failure = vec![failure()] },
    NotSent { failure = vec![failure()] },
    Permanent { failure = vec![failure()] },
    Recovery { failure = vec![failure()] },
]);

fn failure() -> Box<WalletFailure> {
    let error = WalletError::from(PaykitError::from(Refusal::AlreadyPaid));
    Box::new(error.failure().unwrap().clone())
}

// An event has its fields beside its name.
shape!(EventFieldsView [
    MessageReceived { receipt, seq, message_kind, msg_id, sender },
    ProtocolDeferred { seq, stored_id, protocol, reason },
    StoreFailing { seq, stored_id, reads, since_ms, failure },
    StoredEntryDropped {
        stored_id, seq, generation, sender, accepted_at_ms, reason, waiting, message,
        sender_verified, receipt, notice_id,
    },
    MessageUndelivered { msg_id, resend },
    DeliveryUnknown { msg_id },
    KeptBatchesWaiting { kept, code },
    KeptBatchDropped { batch_id },
    BatchRefused { batch_id, code },
    WriteFlagged { key, writer, reason },
    SeenMarksIncomplete { protocol },
    Alarm { value },
    AlarmEnded { alarm, generation },
    RegisteredElsewhere { n, at_ms },
    CertificateRefused { issued_at, refusal },
    RecordEditsHeld { protocols, accepts_changed },
    RecordBaseUnread { cause = RECORD_BASE_CAUSES.to_vec() },
    ListsUnverified { kept, replies, contributed, left_out = LISTS_LEFT_OUT.to_vec() },
    ListsDiffer { added, unverified_kept_peers, withdrawn_codes },
    RecoveryRequired { notice },
    RecoveryNoticeCleared { generation },
    RestoreLeftBehind { duty_events, owed_calls, record_edits },
    MessagesHeldAtRestore { held },
]);

/// The samples of the fields of the event `name`, `None` for one that comes with its name alone.
fn fields_of(name: &str) -> Vec<Option<EventFieldsView>> {
    let mut cases = EventFieldsView::cases().into_iter();
    match cases.find(|(case, _)| *case == name) {
        Some((_, make)) => each(make).into_iter().map(Some).collect(),
        None => vec![None],
    }
}

/// What makes a sample of each event.
fn events() -> impl Iterator<Item = impl Fn(&Turn) -> EventView> {
    EVENTS.iter().map(|(family, kind)| {
        |turn: &Turn| EventView {
            id: turn.any(),
            family,
            kind,
            fields: turn.of(fields_of(kind)),
        }
    })
}

impl Sample for EventView {
    fn samples() -> Vec<Self> {
        events().flat_map(each).collect()
    }

    fn as_member() -> Vec<Self> {
        events().map(|make| make(&Turn::default())).collect()
    }
}

// Of a read, either the report or the error is there.
impl Sample for FeedReadView {
    fn samples() -> Vec<Self> {
        let report = ReceiveReportView::as_member().into_iter().next();
        let error = ErrorView::as_member().into_iter().next();
        [(report, None), (None, error)]
            .map(|(report, error)| Self { report, error })
            .into()
    }
}

shape!(PaymentOutcomeCase [
    Paid { attempt_id = attempt_ids(), proof_message_id },
    PaidUnreported { attempt_id = attempt_ids() },
    Failed { attempt_id = attempt_ids(), reason },
    Pending { attempt_id = attempt_ids() },
    Uncertain { attempt_id = attempt_ids() },
    PaidOutcomeUnwritten { attempt_id = attempt_ids() },
    RecordHeld { attempt_id = attempt_ids() },
    RecordDivergent { attempt_id = attempt_ids(), record = vec![text::<32>(2)] },
    Resolved { attempt_id = attempt_ids() },
    Other { attempt_id = attempt_ids() },
]);

fn attempt_ids() -> Vec<String> {
    vec![attempt(1)]
}

// An outcome has its `paid` by its case. The wallet takes back only what it can have given.
impl Sample for PaymentOutcomeView {
    fn samples() -> Vec<Self> {
        let answers = [WasPaid::Yes, WasPaid::Maybe, WasPaid::No];
        let of_each = answers.into_iter().flat_map(|was_paid| {
            let cases = PaymentOutcomeCase::samples().into_iter();
            cases.filter_map(move |case| {
                let unknown = matches!(case, PaymentOutcomeCase::Other { .. });
                let outcome = Self::new(case, was_paid);
                let given = match unknown {
                    true => was_paid == WasPaid::Maybe,
                    false => payment_outcome(&json_of(&outcome).to_string()).is_ok(),
                };
                given.then_some(outcome)
            })
        });
        of_each.collect()
    }
}

/// The TypeScript file with the samples.
#[derive(Default)]
struct File {
    lists: String,
    /// The type of each list.
    types: String,
    /// The names of the package's types.
    imports: BTreeSet<String>,
}

impl File {
    /// Add the samples of `T` as the list `name`, whose entries have the `type_name` of the package.
    fn list<T: Sample + Serialize>(&mut self, name: &str, type_name: &str) {
        self.values(name, type_name, T::samples());
    }

    fn values(&mut self, name: &str, type_name: &str, values: Vec<impl Serialize>) {
        writeln!(self.lists, "\nexport const {name} = [").unwrap();
        for value in values {
            writeln!(self.lists, "  {},", serde_json::to_string(&value).unwrap()).unwrap();
        }
        writeln!(self.lists, "] as const satisfies readonly {type_name}[];").unwrap();
        writeln!(self.types, "  {name}: {type_name};").unwrap();
        let words = type_name.split(|c: char| !c.is_ascii_alphanumeric());
        let types = words.filter(|word| !word.is_empty());
        self.imports.extend(types.map(str::to_owned));
    }

    fn text(&self) -> String {
        let imports = self.imports.iter();
        let imports: String = imports.map(|name| format!("  {name},\n")).collect();
        format!(
            "import type {{\n{imports}}} from \"../src/index.js\";\n{}\n\
             /** The type of the entries of each list. */\n\
             export interface SampleTypes {{\n{}}}\n",
            self.lists, self.types
        )
    }
}

#[test]
fn test_answers_have_the_types_of_the_npm_package() {
    let mut file = File::default();
    file.list::<WholeNumber>("wholeNumbers", "WholeNumber");
    listed(&mut file);
    file.list::<EventView>("walletEvents", "WalletEvent");
    file.list::<FeedReadView>("feedReads", "FeedRead");
    file.values("feedEnds", "FeedEnd", FEED_ENDS.to_vec());
    file.values("keptPeers", "KeptPeer", KEPT_PEERS.to_vec());
    file.list::<PaymentOutcomeView>("paymentOutcomes", "PaymentOutcome");
    assert_written("answers.gen.ts", &file.text());
}

#[test]
fn test_answers_have_samples_of_every_view() {
    let views = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views");
    let mut sources = include_str!("../../views.rs").to_owned();
    for entry in fs::read_dir(views).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            sources += &fs::read_to_string(path).unwrap();
        }
    }
    let declared = sources.lines().filter_map(|line| {
        let shape = line
            .strip_prefix("pub struct ")
            .or(line.strip_prefix("pub enum "))?;
        shape.split(|c: char| !c.is_ascii_alphanumeric()).next()
    });
    let declared: Vec<&str> = declared.collect();
    assert!(declared.contains(&"AmountView") && declared.contains(&"EvidenceView"));
    for view in declared {
        assert!(include_str!("answers.rs").contains(view), "{view}");
    }
}

#[test]
fn test_answers_have_a_sample_of_each_event_with_fields() {
    for (name, _) in EventFieldsView::cases() {
        assert!(EVENTS.iter().any(|(_, kind)| *kind == name), "{name}");
    }
}

#[test]
fn test_answers_have_each_outcome_once_for_each_form() {
    let outcomes = PaymentOutcomeView::samples();
    assert_eq!(outcomes.len(), PaymentOutcomeCase::samples().len());
    let answers: BTreeSet<&str> = outcomes.iter().map(|outcome| outcome.paid).collect();
    assert_eq!(answers, PAID.iter().copied().collect());
    for outcome in outcomes {
        let failed = matches!(outcome.case, PaymentOutcomeCase::Failed { .. });
        assert_eq!(outcome.paid == "No", failed);
    }
}
