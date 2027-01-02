//! [`Paykit`]: one Paykit App of an identity, on the client's [`App`], with Paykit's API.
//!
//! It is async only at the edges and returns plain owned types. The Dispatch's mechanics
//! (sending, receiving checks, records, claims, batches, cursors, moves) are the client's;
//! [`Paykit::app`] and [`Paykit::app_mut`] give the client's API for what Paykit doesn't wrap,
//! such as contacts and invite codes.
//!
//! The flows live in their own modules, each an `impl Paykit` block: receiving
//! (`receive.rs`), requests and their answers (`requests.rs`), paying (`pay.rs`), destination
//! checks (`destination.rs`), re-sends (`resend.rs`) and reconciliation (`reconcile.rs`).
//! Recurring requests' Billing Periods have theirs (`periods.rs`); Allowances and publishing
//! Private Payment Lists add their own the same way.

use std::collections::BTreeMap;
use std::sync::Arc;

use paykit_lib::app_record::PROTOCOL_NAME;
use paykit_lib::derive::request_obligation_blinded;
use paykit_lib::scopes::{acts_as_payee, MANAGE_CONTACTS};
use paykit_lib::Label;
use pubky_dispatch_client::app::{
    App, AppBackup, AppConfig, AppEnv, AppError, AppEvent, EventId, HeldCursor, IdentityRefresh,
    JoinRequest, ProtocolSet, ReceiveReport, WaitingCalls,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::records::{AppRecordBody, Approval, IdentityDoc, IDENTITY_PATH};
use pubky_dispatch_core::scopes::owns_root;

use crate::error::{Refusal, Result};
use crate::heap::on_heap;
use crate::hold::OwnResendOwed;
use crate::own_record::{
    capabilities_for, check_join_capabilities, holds_capabilities, read_to_feed_end,
};
use crate::protocol::PaykitProtocol;
use crate::rail::{Rail, RailDeclaration};
use crate::state::{key, Tx};
use crate::timer::Timer;

/// The longest a first handoff may take from its attempt's answer to the payment method's
/// call: 10 minutes. Between them come the destination and identity checks, the
/// acceptance's journaling, the final payment check and the journal write of `Paying`: a few
/// requests in sequence, each bounded by the client's request timeout (40 s, with 10 s to
/// connect), so a few minutes at worst. The fence judges the attempt's age with the clock
/// tolerance (5 minutes) added, so a handoff goes only within 5 minutes of its answer,
/// and the budget, added to the rail's longest time in the floor of `orphan_after`, keeps
/// the attempt from being orphaned while its payment may still run (Dispatch spec 10.2).
pub const PRE_HANDOFF_BUDGET_MS: u64 = 10 * 60_000;

/// The least `orphan_after`, in seconds, for an app paying through a rail that declares
/// `declaration`: the rail's longest time to complete or fail, plus
/// [`PRE_HANDOFF_BUDGET_MS`], rounded up (Dispatch spec 10.2: the attempting app sets
/// `orphan_after` to the longest its method can take). Below it, another own app could
/// resolve an attempt as orphaned while its handoff was still to come or still running.
pub fn orphan_floor_s(declaration: &RailDeclaration) -> u64 {
    declaration
        .longest_completion_ms
        .saturating_add(PRE_HANDOFF_BUDGET_MS)
        .div_ceil(1000)
}

/// Refuse a `config` whose `orphan_after_s` is set below the floor its rail needs.
pub(crate) fn check_orphan_window(config: &PaykitConfig, rail: &dyn Rail) -> Result<()> {
    check_orphan_window_override(None, config, rail)
}

/// Refuse an explicit per-attempt `orphan_after_s` override or `config.orphan_after_s`
/// below the floor `rail` needs (Dispatch spec 10.2).
pub(crate) fn check_orphan_window_override(
    override_s: Option<u64>,
    config: &PaykitConfig,
    rail: &dyn Rail,
) -> Result<()> {
    let floor = orphan_floor_s(&rail.declaration());
    for set in [config.orphan_after_s, override_s].into_iter().flatten() {
        if set < floor {
            return Err(paykit_lib::Error::Validation(format!(
                "Dispatch spec 10.2: orphan_after_s {set} is below the rail's floor of {floor} s, its \
                 longest completion plus the pre-handoff budget"
            ))
            .into());
        }
    }
    Ok(())
}

/// The default number of messages re-sent to one requester identity a day (Paykit spec 9).
pub const DEFAULT_RESEND_BUDGET: u64 = 500;

/// The integrator's choices for one Paykit App.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PaykitConfig {
    /// The client's choices when Paykit opens the app. An attached app has its own choices.
    pub app: AppConfig,
    /// Seconds after which an open attempt of this app is orphaned (Dispatch spec 10.2).
    /// `None`, the default, is [`orphan_floor_s`] for the app's rail: its declared longest
    /// time to complete or fail plus [`PRE_HANDOFF_BUDGET_MS`], so a default config suits
    /// any rail. A value set below that floor is refused when opening the app and on
    /// every attempt. An idempotent handoff is repeated after a crash only while the rail's
    /// longest time still fits before the orphan age (Paykit spec 7.2, "Handoff window"):
    /// at the floor that leaves only the pre-handoff budget, less the clock tolerance, so
    /// an app that wants later repeats sets a larger value.
    pub orphan_after_s: Option<u64>,
    /// The label a payee app sends its requests under (Paykit spec 3.1, 8.1). An app holding
    /// only labelled selling scopes needs one unless it holds exactly one label.
    pub selling_label: Option<Label>,
    /// How many messages the app re-sends to one requester identity a day (Paykit spec 9).
    pub resend_budget: u64,
    /// The extension kinds the host's extension handles (Paykit spec 3.3): the record
    /// accepts each one whose prefix the certificate holds, and the receive step keeps them
    /// for the host ([`Paykit::extension_messages`]).
    pub extension_kinds: Vec<paykit_lib::kinds::ExtensionKind>,
}

/// What the client's restore or backup `answered`. Both check Paykit's layer, whose refusal
/// the client gives only as text: a store failure behind it, one of reading the installation
/// or a layer over the store's sizes, is answered as the store failure it is.
fn layer_checked<T>(
    answered: std::result::Result<T, AppError>,
    protocol: &PaykitProtocol,
) -> std::result::Result<T, AppError> {
    match (answered, protocol.take_restore_store_failure()) {
        (Err(AppError::InvalidData(_)), Some(failure)) => Err(AppError::Store(failure)),
        (answered, _) => answered,
    }
}

impl PaykitConfig {
    /// The client's choices.
    #[must_use]
    pub fn with_app(mut self, app: AppConfig) -> Self {
        self.app = app;
        self
    }

    /// Seconds after which an open attempt of this app is orphaned (Dispatch spec 10.2). When
    /// not set it is [`orphan_floor_s`] for the app's rail: its declared longest time to
    /// complete or fail plus [`PRE_HANDOFF_BUDGET_MS`], so a default config suits any rail.
    /// A value set below that floor is refused by `join`, `load`, `restore` and every
    /// attempt. An idempotent handoff is repeated after a crash only while the rail's
    /// longest time still fits before the orphan age (Paykit spec 7.2, "Handoff window"):
    /// at the floor that leaves only the pre-handoff budget, less the clock tolerance, so
    /// an app that wants later repeats sets a larger value.
    #[must_use]
    pub fn with_orphan_after_s(mut self, orphan_after_s: u64) -> Self {
        self.orphan_after_s = Some(orphan_after_s);
        self
    }

    /// The label a payee app sends its requests under (Paykit spec 3.1, 8.1). An app holding
    /// only labelled selling scopes needs one unless it holds exactly one label.
    #[must_use]
    pub fn with_selling_label(mut self, selling_label: Label) -> Self {
        self.selling_label = Some(selling_label);
        self
    }

    /// How many messages the app re-sends to one requester identity a day (Paykit spec 9).
    #[must_use]
    pub fn with_resend_budget(mut self, resend_budget: u64) -> Self {
        self.resend_budget = resend_budget;
        self
    }

    /// The extension kinds the host's extension handles (Paykit spec 3.3, Paykit wire 4.3),
    /// replacing any set before. A kind whose `ext:<prefix>` the certificate doesn't hold is
    /// neither accepted nor kept.
    #[must_use]
    pub fn with_extension_kinds(mut self, kinds: Vec<paykit_lib::kinds::ExtensionKind>) -> Self {
        self.extension_kinds = kinds;
        self
    }

    /// Build the Paykit protocol to register when the host opens its own Dispatch app
    /// for [`Paykit::attach`]. It handles this wallet's registered extension kinds.
    pub fn protocol(&self, rail: Arc<dyn Rail>) -> Arc<PaykitProtocol> {
        Arc::new(PaykitProtocol::with_rail(rail).with_extension_kinds(self.extension_kinds.clone()))
    }

    /// The `orphan_after` the app's attempts carry for a rail that declares `declaration`:
    /// the value set, or else the rail's floor ([`orphan_floor_s`]).
    pub fn orphan_after_s_for(&self, declaration: &RailDeclaration) -> u64 {
        self.orphan_after_s
            .unwrap_or_else(|| orphan_floor_s(declaration))
    }
}

impl Default for PaykitConfig {
    fn default() -> Self {
        Self {
            app: AppConfig::default(),
            orphan_after_s: None,
            selling_label: None,
            resend_budget: DEFAULT_RESEND_BUDGET,
            extension_kinds: Vec::new(),
        }
    }
}

/// A Paykit App's backup: the client's [`AppBackup`] with Paykit's layer, its local state
/// and in it the payment journal, which a restore installs with the client's state in one
/// commit (Paykit spec 2, 7.2; Dispatch spec 12.4). It holds the app's signing key: keep it as
/// [`AppBackup`] says. Its `Debug` shows no key.
#[derive(Clone)]
pub struct PaykitBackup {
    app: AppBackup,
    taken_service_ms: Option<u64>,
}

mod backup_bytes {
    use std::fmt;

    use pubky_dispatch_client::app::{AppBackup, AppError, SCHEMA_VERSION};
    use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
    use serde::{Deserialize, Deserializer};

    #[derive(Deserialize)]
    struct VersionFields {
        v: u32,
    }

    struct Version {
        v: u32,
    }

    struct VersionVisitor;

    impl<'de> Deserialize<'de> for Version {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_any(VersionVisitor)
        }
    }

    impl<'de> Visitor<'de> for VersionVisitor {
        type Value = Version;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a backup version")
        }

        fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            VersionFields::deserialize(de::value::MapAccessDeserializer::new(map))
                .map(|fields| Version { v: fields.v })
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let v = seq
                .next_element::<u32>()?
                .ok_or_else(|| de::Error::invalid_length(0, &self))?;
            while seq.next_element::<de::IgnoredAny>()?.is_some() {}
            Ok(Version { v })
        }
    }

    pub(super) fn from_slice(bytes: &[u8]) -> Result<(AppBackup, Option<u64>), AppError> {
        let mut preflight = serde_json::Deserializer::from_slice(bytes);
        let version = Version::deserialize(&mut preflight).map_err(|_| unread())?;
        preflight.end().map_err(|_| unread())?;
        if version.v != SCHEMA_VERSION {
            return Err(AppError::InvalidData(
                "the backup is of another schema version".into(),
            ));
        }

        let mut deserializer = serde_json::Deserializer::from_slice(bytes);
        let mut version = None;
        let mut taken_service_ms = None;
        let app = AppBackup::deserialize(Capture {
            inner: &mut deserializer,
            version: &mut version,
            taken_service_ms: &mut taken_service_ms,
        });
        if version.is_some_and(|version| version != SCHEMA_VERSION) {
            return Err(AppError::InvalidData(
                "the backup is of another schema version".into(),
            ));
        }
        let app = app.map_err(|_| unread())?;
        deserializer.end().map_err(|_| unread())?;
        Ok((app, taken_service_ms))
    }

    /// The member of the client's `AppBackup` that holds the service time the backup verified.
    const TAKEN_SERVICE_MS: &str = "taken_service_ms";

    fn unread() -> AppError {
        AppError::InvalidData("the backup doesn't read".into())
    }

    struct Capture<'a, D> {
        inner: D,
        version: &'a mut Option<u32>,
        taken_service_ms: &'a mut Option<u64>,
    }

    impl<'de, D> Deserializer<'de> for Capture<'_, D>
    where
        D: Deserializer<'de>,
    {
        type Error = D::Error;

        fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
        where
            V: Visitor<'de>,
        {
            self.inner.deserialize_any(CaptureVisitor {
                inner: visitor,
                version: self.version,
                taken_service_ms: self.taken_service_ms,
                taken_service_position: None,
            })
        }

        fn deserialize_struct<V>(
            self,
            name: &'static str,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error>
        where
            V: Visitor<'de>,
        {
            // The positional form lists the members in the order the client's `AppBackup`
            // declares them, which a new member can change: take the position from that list.
            let taken_service_position = fields.iter().position(|field| *field == TAKEN_SERVICE_MS);
            self.inner.deserialize_struct(
                name,
                fields,
                CaptureVisitor {
                    inner: visitor,
                    version: self.version,
                    taken_service_ms: self.taken_service_ms,
                    taken_service_position,
                },
            )
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map
            enum identifier ignored_any
        }
    }

    struct CaptureVisitor<'a, V> {
        inner: V,
        version: &'a mut Option<u32>,
        taken_service_ms: &'a mut Option<u64>,
        taken_service_position: Option<usize>,
    }

    impl<'de, V> Visitor<'de> for CaptureVisitor<'_, V>
    where
        V: Visitor<'de>,
    {
        type Value = V::Value;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            self.inner.expecting(formatter)
        }

        fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            self.inner.visit_map(CaptureMap {
                inner: map,
                version: self.version,
                taken_service_ms: self.taken_service_ms,
                field: Field::Other,
            })
        }

        fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            self.inner.visit_seq(CaptureSeq {
                inner: seq,
                version: self.version,
                taken_service_ms: self.taken_service_ms,
                taken_service_position: self.taken_service_position,
                position: 0,
            })
        }
    }

    struct CaptureSeq<'a, A> {
        inner: A,
        version: &'a mut Option<u32>,
        taken_service_ms: &'a mut Option<u64>,
        taken_service_position: Option<usize>,
        position: usize,
    }

    impl<'de, A> SeqAccess<'de> for CaptureSeq<'_, A>
    where
        A: SeqAccess<'de>,
    {
        type Error = A::Error;

        fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
        where
            T: DeserializeSeed<'de>,
        {
            let position = self.position;
            self.position = self.position.saturating_add(1);
            match position {
                0 => {
                    let Some(version) = self.inner.next_element::<u32>()? else {
                        return Ok(None);
                    };
                    *self.version = Some(version);
                    seed.deserialize(serde_json::Value::from(version))
                        .map(Some)
                        .map_err(de::Error::custom)
                }
                position if Some(position) == self.taken_service_position => {
                    let Some(time) = self.inner.next_element::<Option<u64>>()? else {
                        return Ok(None);
                    };
                    *self.taken_service_ms = time;
                    let replay = time.map_or(serde_json::Value::Null, serde_json::Value::from);
                    seed.deserialize(replay)
                        .map(Some)
                        .map_err(de::Error::custom)
                }
                _ => self.inner.next_element_seed(seed),
            }
        }

        fn size_hint(&self) -> Option<usize> {
            self.inner.size_hint()
        }
    }

    #[derive(Clone, Copy)]
    enum Field {
        Other,
        Version,
        TakenServiceMs,
    }

    struct CaptureMap<'a, A> {
        inner: A,
        version: &'a mut Option<u32>,
        taken_service_ms: &'a mut Option<u64>,
        field: Field,
    }

    impl<'de, A> MapAccess<'de> for CaptureMap<'_, A>
    where
        A: MapAccess<'de>,
    {
        type Error = A::Error;

        fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
        where
            K: DeserializeSeed<'de>,
        {
            let Some(key) = self.inner.next_key::<String>()? else {
                return Ok(None);
            };
            self.field = match key.as_str() {
                "v" => Field::Version,
                TAKEN_SERVICE_MS => Field::TakenServiceMs,
                _ => Field::Other,
            };
            seed.deserialize(de::value::StringDeserializer::new(key))
                .map(Some)
        }

        fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
        where
            V: DeserializeSeed<'de>,
        {
            match self.field {
                Field::Other => self.inner.next_value_seed(seed),
                Field::Version => {
                    let version = self.inner.next_value::<u32>()?;
                    *self.version = Some(version);
                    seed.deserialize(serde_json::Value::from(version))
                        .map_err(de::Error::custom)
                }
                Field::TakenServiceMs => {
                    let time = self.inner.next_value::<Option<u64>>()?;
                    *self.taken_service_ms = time;
                    let replay = time.map_or(serde_json::Value::Null, serde_json::Value::from);
                    seed.deserialize(replay).map_err(de::Error::custom)
                }
            }
        }

        fn size_hint(&self) -> Option<usize> {
            self.inner.size_hint()
        }
    }
}

/// The client's completed read, before the SDK's outgoing recovery work.
pub(crate) struct ReadResult {
    report: ReceiveReport,
    paused_before: std::collections::BTreeSet<[u8; 32]>,
    keys_held_before: bool,
    /// The client's first listing as it was owed before this read
    /// ([`Paykit::first_listing_owed`]).
    first_listing: Option<[u8; 32]>,
    blocks_after_read: bool,
    /// Whether the record's `accepts` wasn't brought up to date before this read, since the
    /// first edit of the record made it while its read was still owed (`crate::own_record`).
    accepts_deferred: bool,
    /// Whether the first edit of the record made this read (`Paykit::read_for_record_edit`).
    for_record_edit: bool,
}

impl std::fmt::Debug for PaykitBackup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PaykitBackup({:?})", self.app)
    }
}

impl PaykitBackup {
    /// The names of the protocols the app ran when the backup was taken, in the order they
    /// were registered: each registered protocol writes one layer (Dispatch spec 12.4). A
    /// host registers the same protocols to restore it.
    ///
    /// # Errors
    ///
    /// The client's [`AppError::InvalidData`] if a layer doesn't read or two name one
    /// protocol.
    pub fn protocol_names(&self) -> Result<Vec<String>> {
        Ok(self
            .app
            .layers()?
            .into_iter()
            .map(|layer| layer.protocol)
            .collect())
    }

    /// The backup's bytes.
    ///
    /// # Errors
    ///
    /// The client's error if it can't be written.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(self.app.to_bytes()?)
    }

    /// Read a backup's bytes.
    ///
    /// # Errors
    ///
    /// The client's error for bytes that don't read as a backup.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let (app, taken_service_ms) = backup_bytes::from_slice(bytes)?;
        Ok(Self {
            app,
            taken_service_ms,
        })
    }

    fn taken_service_ms(&self) -> Option<u64> {
        self.taken_service_ms
    }
}

/// The Paykit messages a restore held for Paykit to decide (Paykit spec 7.2, Dispatch spec
/// 12.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeldMessages {
    /// Messages released in this receive, with their original signed bytes.
    pub released: u32,
    /// Held messages and carried lists withdrawn in this receive, each told to the host as
    /// `DeliveryUnknown`, or as `MessageUndelivered` for one never tried or for a re-send of
    /// a message the counterparty already accepted, except one a cancellation of its
    /// request gave up, a re-send request and a proof in place of a removed app's, which are
    /// told of nowhere (Paykit spec 7.3, 8.1, 9).
    pub withdrawn: u32,
    /// Messages still held after this receive, to decide at a later one; `None` when the
    /// client couldn't list them now. Then the host does nothing: the next receive reports.
    pub still_held: Option<u32>,
}

/// What a [`Paykit::receive`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceiveSummary {
    /// The client's report of the feed read. Once the receive has returned, the host may
    /// acknowledge its duty events for Paykit up to the last one the report shows or the host
    /// had listed before, and app-wide only once every other protocol each is for has handled
    /// it. With as many notices of lost messages unacknowledged as the SDK keeps, it first
    /// acknowledges those and receives again ([`Paykit::receive`], "Acknowledging duty events").
    /// A received message's entry receipt identifies any invitation redeemed for that
    /// delivery. This service observation does not authorize a payment or replace the
    /// signed request and its seller-scope checks.
    ///
    /// The read is bounded. `report.more` says it stopped on one of its per-call budgets,
    /// such as its feed pages or the kept batches it sends again, or for a call that waited
    /// ([`Paykit::receive_until_called`]), with more to do now; nothing it left is lost or
    /// reordered. The host handles the summary's events, then, while `report.more` is set and
    /// `report.stopped` is not, calls [`Paykit::receive`] again without waiting. With
    /// `report.stopped` set it inspects the reported event instead: reading again does nothing
    /// until that is dealt with.
    pub report: ReceiveReport,
    /// The `msg_id`s of the messages received, each with its effect committed with the
    /// cursor move (Dispatch spec 8.2).
    pub applied: Vec<String>,
    /// Disposition of messages held at restore (Paykit spec 7.2).
    pub held_messages: HeldMessages,
    /// The `resend_request`s answered and asked.
    pub resends: u64,
    /// A recovery ask waits because its sender certificate lacks `paykit_contacts`.
    /// The host can offer to request the scope from the signer.
    pub resend_refused: Option<Refusal>,
    /// The wallet's required listing under a new certificate or after a missed feed is
    /// incomplete. The reason indicates when to call `receive` again to continue a
    /// bounded listing or why it failed. Read-only activity views wait for completion.
    pub records_unlisted: Option<String>,
    /// A certificate taken is another than the one the records were last listed under, and
    /// the app waits for its scope keys, which the signer stores when it is next
    /// online (Dispatch spec 3.5). The client asks the signer for a full bundle once, and asks
    /// again only after a later bundle part leaves a key still missing, or after a restore;
    /// it doesn't ask at every read. Until the keys come the records the certificate adds
    /// aren't listed, and the calls that act on them are refused as not now; the host tells
    /// the user the signer must come online. Set too while an entry waits for the key of a
    /// data epoch its record's value is sealed at ([`ReceiveSummary::key_epochs_awaited`]).
    pub scope_keys_awaited: bool,
    /// The data epochs whose scope keys entries stored by the client wait for, ascending, as
    /// the read's `AppEvent::AwaitingKeys` names them: such an entry's record holds a value
    /// sealed at that epoch, which the app can't open yet, or its write needs the current
    /// epoch's key. The client stores each such entry and passes it at once, and runs its
    /// step again once the key comes (Dispatch spec 8.2). One it drops past its bounds first,
    /// 21 days from its acceptance on the service time verified, was never processed: the
    /// host is told once ([`crate::NoticeKind::MessageGivenUp`]), and its sender is asked to
    /// send it again once the app holds every key such messages waited for (Paykit spec 8.1).
    pub key_epochs_awaited: Vec<u64>,
    /// The account is gone at this dispatch: the client took it as erased (Dispatch spec 12.7),
    /// a provider loss (Dispatch spec 12.6). The host tells the user. The app reads nothing
    /// more there, and the SDK acts on nothing by itself: lookups of the identity there fail
    /// closed (Dispatch spec 4.3), and the payment journal stays, for the recovery at a new
    /// Dispatch to resume from. Set from the read that takes the account as gone until the
    /// host acknowledges its `AppEvent::AccountGone`, or until the account shows again.
    pub account_gone: bool,
    /// The records this receive paused: a view showed them divergent after a provider loss
    /// (Paykit spec 6). The host shows each to the user, who confirms it
    /// ([`Paykit::confirm_divergent`]); until then nothing is paid, accepted or credited on
    /// it automatically, nor paid or accepted by hand. That confirmation lets payments and
    /// writes go on, but releases no credit (Paykit spec 8.1 step 4): these records are
    /// shown with no [`crate::DivergentRecord::may_hold_credit`]. To credit a proof, the host
    /// calls [`Paykit::confirm_payment`] again; while a record of that payer may hold a
    /// credit, it is refused [`crate::Refusal::Divergent`], each record it names shown with
    /// `may_hold_credit`. Once the user has seen that, the host confirms each of those
    /// records exactly as that refusal gives them, then calls `confirm_payment` once more;
    /// while messages kept over one of them wait to be written
    /// ([`crate::DivergentRecord::writes_waiting`]), it is refused again until a receive
    /// writes them: confirming again writes nothing, so the host runs [`Paykit::receive`]
    /// until no record the refusal names shows `writes_waiting`, and only then calls again.
    /// Every record paused, whenever, is in [`Paykit::divergent_records`].
    pub divergent: Vec<crate::DivergentRecord>,
    /// The app record couldn't be brought up to date at the latest receive that tried (Paykit
    /// spec 4), and the receive went on: why, as fixed text to show. The record stays as last
    /// signed, or its change stays owed by the client, and is tried again at the next receive,
    /// or at once by [`Paykit::update_own_record`], which returns its outcome. The receive goes
    /// on past such a failure only when every later step would take the same failure as one
    /// to try again later; any other failure ends the receive with its error.
    pub app_record_owed: Option<String>,
    /// Whether this receive tried the app record's upkeep: a summary of two reads keeps the
    /// earlier read's `app_record_owed` when the later one didn't.
    upkeep_tried: bool,
}

impl ReceiveSummary {
    /// The summary of two receives, `earlier` and then `self`, as one: the events, messages,
    /// re-sends and records paused of both, in order; the worse held cursor (ahead over
    /// unknown over clean); the data epochs either awaited, ascending and unique; an app
    /// record owed from the later read that tried its upkeep. Current state, including the
    /// cursor and certificate status, comes from the later read.
    fn after(mut self, earlier: Self) -> Self {
        let report = &mut self.report;
        report.events.splice(0..0, earlier.report.events);
        report.held_cursor = match (earlier.report.held_cursor, report.held_cursor) {
            (Some(ahead @ HeldCursor::Ahead { .. }), _)
            | (_, Some(ahead @ HeldCursor::Ahead { .. })) => Some(ahead),
            (Some(HeldCursor::Unknown), _) | (_, Some(HeldCursor::Unknown)) => {
                Some(HeldCursor::Unknown)
            }
            (earlier, later) => later.or(earlier),
        };
        self.applied.splice(0..0, earlier.applied);
        // Counts of this receive add up; `still_held` is the later one's.
        self.held_messages.released = self
            .held_messages
            .released
            .saturating_add(earlier.held_messages.released);
        self.held_messages.withdrawn = self
            .held_messages
            .withdrawn
            .saturating_add(earlier.held_messages.withdrawn);
        self.resends = self.resends.saturating_add(earlier.resends);
        self.divergent.splice(0..0, earlier.divergent);
        self.key_epochs_awaited.extend(earlier.key_epochs_awaited);
        self.key_epochs_awaited.sort_unstable();
        self.key_epochs_awaited.dedup();
        self.scope_keys_awaited |= !self.key_epochs_awaited.is_empty();
        // Only the later read's flag is ever read: a summary of two reads is the earlier one
        // of any later summary, never the later.
        if !self.upkeep_tried {
            self.app_record_owed = earlier.app_record_owed;
        }
        self
    }

    /// The summary as the host is to see it while the store can't tell whether the last
    /// write of the app record was applied (`latched`): the record is owed until the app is
    /// loaded again, also after a read that skipped the upkeep.
    fn with_record_latch(mut self, latched: bool) -> Self {
        if latched && !self.upkeep_tried {
            self.app_record_owed = Some(crate::own_record::OWED_UNTIL_LOADED.to_string());
            self.upkeep_tried = true;
        }
        self
    }
}

/// The data epochs `events` name as waited for (`AppEvent::AwaitingKeys`), ascending, each
/// once.
fn key_epochs_awaited(events: &[AppEvent]) -> Vec<u64> {
    let mut epochs: Vec<u64> = events
        .iter()
        .filter_map(|event| match event {
            AppEvent::AwaitingKeys { epochs, .. } => Some(epochs.iter().copied()),
            _ => None,
        })
        .flatten()
        .collect();
    epochs.sort_unstable();
    epochs.dedup();
    epochs
}

/// The `msg_id`s of the messages `report` tells as received.
fn applied(report: &ReceiveReport) -> Vec<String> {
    let received = |event: &AppEvent| match event {
        AppEvent::MessageReceived { msg_id, .. } => Some(msg_id.clone()),
        _ => None,
    };
    report.events.iter().filter_map(received).collect()
}

/// Whether `events` hold the client's `AccountGone` (Dispatch spec 12.7).
fn account_gone(events: &[AppEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, AppEvent::AccountGone { .. }))
}

/// Whether `error` says that the client is stopped or paused, so it takes no further call that
/// writes. An early-stopped read's report already tells the host, so the expiry pass leaves the
/// report to return instead of masking it (Paykit spec 7.2, 9). Store failures and alarms are never
/// swallowed.
pub(crate) fn client_stopped(error: &crate::PaykitError) -> bool {
    use pubky_dispatch_client::app::Refusal as ClientRefusal;
    matches!(
        error,
        crate::PaykitError::Client(client)
            if matches!(
                client.unkept(),
                AppError::Refused(
                    ClientRefusal::Stopped
                        | ClientRefusal::Left
                        | ClientRefusal::Gone
                        | ClientRefusal::RecoveryRequired { .. }
                        | ClientRefusal::Paused
                )
            )
    )
}

/// Whether `error` says that the Dispatch or the client no longer takes this app, as after a
/// removal, but also for other reasons (Dispatch wire 7.2).
pub(crate) fn refuses_app(error: &crate::PaykitError) -> bool {
    use pubky_dispatch_client::app::Refusal as ClientRefusal;
    use pubky_dispatch_core::http::ErrorCode as E;
    match error {
        crate::PaykitError::Refused(Refusal::NotCurrent(_) | Refusal::AppRemoved) => true,
        crate::PaykitError::Client(client) => {
            matches!(client.code(), Some(E::NotCurrent | E::CertExpired))
                || matches!(client.unkept(), AppError::Refused(ClientRefusal::Gone))
        }
        _ => false,
    }
}

/// One Paykit App of an identity.
///
/// The convenience constructors register Paykit alone; the `*_with_protocols` constructors
/// let the host register its other protocols under the same App ID (Paykit spec 3.2).
/// Each own scope root needs its registered owner (Dispatch wire 3.1). Other protocols'
/// scopes grant no Paykit rights, whether in the own or a counterparty's certificate.
pub struct Paykit {
    pub(crate) app: App,
    pub(crate) protocol: Arc<PaykitProtocol>,
    pub(crate) rail: Arc<dyn Rail>,
    pub(crate) clock: Arc<dyn Clock>,
    /// What the history files hold of the records looked up since the app was opened, by record
    /// key ([`crate::HistoryWork`]). In memory only.
    pub(crate) filed: BTreeMap<[u8; 32], crate::history::Filed>,
    /// What the history record, read again, says of the records that the call under way asked
    /// about ([`Paykit::read_history_again`]). In memory only.
    pub(crate) told: crate::history::Told,
    /// What was found of the records that may move since the app was opened, so that it doesn't
    /// read them and ask for their claims each time it is idle. In memory only.
    pub(crate) judged: crate::history::Judged,
    /// The host's timer, which bounds the wait for a payee's Dispatch (Dispatch spec 4.3).
    pub(crate) timer: Arc<dyn Timer>,
    /// The payees' look-ups (`crate::payees`).
    pub(crate) payees: crate::payees::Payees,
    /// The method lookups a resume made, by attempt, while it runs: each attempt is asked
    /// at most once per resume (Paykit spec 7.2). Empty outside a resume.
    pub(crate) resume_lookups: crate::executor::ResumeLookups,
    /// The last payable public records and the source observations covering their reads.
    pub(crate) last_public_read: Option<crate::app_records::PublicRead>,
    pub(crate) config: PaykitConfig,
    /// Whether a restore's hold may still lack a bound, so only a read that may set one reads
    /// the hold for it ([`Paykit::bound_holds`]). `true` until a load or a restore has read
    /// the hold, and again once a verdict leaves this restore's own in force; `false` after a
    /// join, which has none.
    pub(crate) hold_bound_owed: bool,
    /// What this load's reads showed of the feed; judged through [`Paykit::feed_reads`].
    pub(crate) feed_reads: crate::feed_reads::FeedReads,
    /// The client's report of the last read, without its events: what
    /// [`Paykit::collection_as_of_last_read`] asks the client with.
    pub(crate) last_read: Option<ReceiveReport>,
    /// A read made before a public write, to include in the host's next receive summary.
    pub(crate) first_read_summary: Option<Box<ReceiveSummary>>,
    /// Whether this handle still owes the read before the first edit of the app's own record
    /// (`crate::own_record`; Dispatch spec 4.2, Paykit spec 4): the edit reads first, and the
    /// reads `Paykit::read_before_record_edit` makes sign no record meanwhile. A restore's
    /// first read that a load resumes follows the restore's rule (Dispatch spec 12.4), and a
    /// host's receive runs the record's upkeep, whatever this holds. Set at every load,
    /// [`Paykit::attach`] included: after [`App::join`], the first edit waits until a read
    /// reaches the end of the feed, which after a fresh join includes the listing of the
    /// collections finishing, over as many reads as it takes. Cleared by a read that reaches
    /// the end of the feed (`read_to_feed_end`). A join or a restore through Paykit
    /// owes none.
    pub(crate) own_record_read_owed: bool,
    /// Whether the wallet's last answer for the payer's complete history gave one, held in
    /// memory only: `None` until the method is asked in this session. The view, which never
    /// asks the method, takes it over the declaration (`Paykit::resume_needed`).
    pub(crate) complete_history_answer: Option<bool>,
    /// Set by `Paykit::read_before_record_edit` just before each of its receives and taken at
    /// the start of that receive's read (`Paykit::read_before_effects`), so it marks only the
    /// edit's own reads, however they end.
    pub(crate) read_for_record_edit: bool,
    /// See [`Paykit::kept_to_send`].
    pub(crate) kept_to_send: bool,
    /// Whether a batch kept from an earlier call waits for the Dispatch, and its messages with it.
    /// Once the batch went, this becomes `kept_to_send` (`Paykit::kept_went`). A load doesn't look
    /// for the batches of an earlier run: a read that can't send one sets this.
    pub(crate) kept_waits: bool,
    /// Whether every read kept in `first_read_summary` was made by
    /// `Paykit::read_before_record_edit`: those receives decided the held messages already,
    /// so a flush makes no extra receive for them ([`Paykit::flush`]).
    pub(crate) kept_reads_for_record_edit_only: bool,
    /// Whether a write of the app's own record ended with the store unable to tell whether
    /// it was applied: the record this handle holds may not be the stored one, so no
    /// public endpoint edit builds on it until the app is loaded again
    /// (`crate::own_record`).
    pub(crate) own_record_unknown: bool,
    /// Whether a change of Paykit's member the client holds aside may still be untold: the
    /// gate of every signing of the app's record stays shut until it is told and cleared
    /// (`crate::own_record`, `Paykit::held_change_settled`). Shut at every construction.
    pub(crate) held_change_untold: bool,
    /// The capabilities the join checked, which its first update signs as they are
    /// (`crate::own_record`); `None` otherwise.
    pub(crate) capability_snapshot: Option<Vec<paykit_lib::PaymentEndpointIdentifier>>,
    /// The identity-wide notices this load has told the host of (`crate::notices`): each
    /// once per load while what it tells stands.
    pub(crate) identity_told: Vec<crate::NoticeKind>,
    /// What the sends apart from the calls go on with ([`Paykit::peer_step`]).
    pub(crate) sends: crate::sends::Sends,
    /// Whether a floor raise this app owes was tried and left unwritten
    /// ([`Paykit::settle_raise_waiting`]).
    pub(crate) raise_unwritten: bool,
    /// The counterparties whose list's last renewal failed since this load, numbered in the
    /// order they failed: a receive tries the others first (`Paykit::renew_lists`). Held in
    /// memory only, so a load starts again with the lists that expire first.
    pub(crate) failed_renewals: BTreeMap<[u8; 32], u64>,
    /// The counterparty whose list a receive looked at last: the next one begins after it, so
    /// where a call that waits ends each pass early, none keeps the others from their turn
    /// (`Paykit::tend_private_lists`). Held in memory only: what is due is in the store.
    pub(crate) last_list_visited: Option<[u8; 32]>,
    /// The counterparty whose list, then on its way, a receive looked for last, as
    /// `last_list_visited` (`Paykit::note_arrivals`).
    pub(crate) last_list_looked_for: Option<[u8; 32]>,
    /// The last listing of every counter of this app, which a call for many lists made, until one
    /// of them turned out to have moved (`Paykit::list_counters_for`). Held in memory only: a load
    /// lists them again.
    pub(crate) counters_listed: Option<crate::publish::Listed>,
    /// Whether the last read ended well and left more to do now ([`Paykit::reads_on`]).
    pub(crate) reads_on: bool,
    /// When, in service time, this handle last dropped the list offers it no longer keeps:
    /// once a day is enough, so a receive doesn't read them all (`publish/offers.rs`).
    pub(crate) offers_pruned_at: Option<u64>,
    /// Whether the floor may need rewriting, as the last view of it this app kept showed
    /// (`Paykit::keep_floor_view`): only then is the floor read for a rewrite, so a receive
    /// with no loss and a floor that is fine reads nothing more (Paykit wire 5.6, Rewriting the
    /// floor).
    pub(crate) floor_rewrite_due: bool,
    /// Whether the continuity copy of what this app has seen of the floor, and of the bound
    /// of the `missed` items' hold, may hold what a read told it of a commit that never
    /// applied: set before every client read, cleared once the read ends well or the copy
    /// started again from what the app keeps ([`Paykit::start_floor_seen`]). A read that
    /// failed, or whose future was dropped, leaves it set, and the next read starts the copy
    /// again first.
    pub(crate) floor_seen_unsettled: bool,
    /// Whether the lists were read since this handle's last receive or flush began: a raise
    /// owed asks for no second read before the next one ([`Paykit::raise_owed`]).
    pub(crate) lists_read_this_pass: bool,
    /// See [`Paykit::requests_give_way_to`].
    pub(crate) requests_give_way_to: Option<WaitingCalls>,
    /// See [`Paykit::calls_give_way_to`].
    pub(crate) calls_give_way_to: Option<WaitingCalls>,
    /// The reads of the call under way, while the host can end it.
    pub(crate) reading: std::sync::Weak<crate::reading::Reading>,
    /// When this handle's newest read of the lists was asked, app clock: its list shows every
    /// own block (`bk/`) the client had applied before, unless another own app lifted it since
    /// ([`Paykit::judged_deny`]).
    pub(crate) lists_asked_at: u64,
    /// Whether this handle's last receive read the feed and stopped early: what waits on a
    /// read of the lists waits for the next receive ([`Paykit::read_lists_if_behind`]).
    pub(crate) read_stopped: bool,
    /// Whether an `identity.json` the client didn't read shows that the signer removed this app
    /// ([`Paykit::app_removed`]): kept in the store (`rm`).
    pub(crate) removal_seen: bool,
    /// Whether that is known to be in the store: until it is, each refused call writes it again
    /// ([`Paykit::confirm_removed`]).
    pub(crate) removal_kept: bool,
    /// The method's answers about the waiting proofs, kept while a receive is under way
    /// ([`crate::waiting::MethodAnswers`]).
    pub(crate) method_answers: crate::waiting::AnswersCell,
    /// Whether the read of the lists in progress already left a raise unwritten: one read
    /// counts one try, however many raises it leaves unwritten ([`crate::floor::RaiseRetry`]).
    pub(crate) raise_tried_in_read: bool,
    /// The latest device time this handle's retry check saw since its last unwritten try, so
    /// a clock put back, part of the way included, ends a wait ([`crate::floor::RaiseRetry`]).
    pub(crate) raise_clock_seen: std::sync::atomic::AtomicU64,
    /// When this handle last left a raise unwritten, on its monotonic clock: none since it
    /// started means every wait is over, the time waited not being known; with it, a clock set
    /// back between checks can't hide time ([`crate::floor::RaiseRetry`]).
    pub(crate) raise_tried_at: std::sync::Mutex<Option<web_time::Instant>>,
    /// How many activity records this handle bound ([`Paykit::activity_binds`]).
    #[cfg(feature = "test-support")]
    pub(crate) activity_binds: std::sync::atomic::AtomicU64,
    /// How many journal entries this handle checked in full ([`Paykit::journal_checks`]).
    #[cfg(feature = "test-support")]
    pub(crate) journal_checks: std::sync::atomic::AtomicU64,
    /// Whether a reconciliation reads each claim by itself ([`Paykit::read_claims_singly`]).
    #[cfg(feature = "test-support")]
    pub(crate) claims_read_singly: bool,
    /// The stored messages this handle checked and the certificates it verified
    /// (`crate::records::Checked`): empty when it is built, at a load, a join or a restore, so
    /// each is checked in full the first time this handle reads it.
    pub(crate) checked: std::sync::Mutex<crate::records::Checked>,
    /// The journal entries this handle verified to show them ([`crate::state::ShownEntries`]):
    /// empty when it is built, as the checked messages are.
    pub(crate) shown_entries: std::sync::Mutex<crate::state::ShownEntries>,
}

impl std::fmt::Debug for Paykit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Paykit({:?})", self.app)
    }
}

impl Paykit {
    fn protocols<F>(
        rail: &Arc<dyn Rail>,
        config: &PaykitConfig,
        register: F,
    ) -> Result<(Arc<PaykitProtocol>, ProtocolSet)>
    where
        F: FnOnce(Arc<PaykitProtocol>) -> std::result::Result<ProtocolSet, AppError>,
    {
        let protocol = config.protocol(Arc::clone(rail));
        protocol.set_publishes_record(config.app.publishes_record);
        let protocols = register(Arc::clone(&protocol))?;
        Self::check_protocol(&protocol, &protocols)?;
        Ok((protocol, protocols))
    }

    fn check_protocol(protocol: &Arc<PaykitProtocol>, protocols: &ProtocolSet) -> Result<()> {
        let expected = Arc::clone(protocol) as Arc<dyn pubky_dispatch_client::app::Protocol>;
        if !protocols
            .get("paykit")
            .is_some_and(|p| Arc::ptr_eq(p, &expected))
        {
            return Err(
                AppError::Refused(pubky_dispatch_client::app::Refusal::Usage(
                    "the protocol set must retain the supplied Paykit protocol".into(),
                ))
                .into(),
            );
        }
        Ok(())
    }

    fn assemble(
        app: App,
        protocol: Arc<PaykitProtocol>,
        config: PaykitConfig,
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
    ) -> Self {
        let method_answers = protocol.answers.clone();
        let paykit = Self {
            clock: app.clock(),
            filed: BTreeMap::new(),
            told: Default::default(),
            judged: crate::history::Judged::default(),
            app,
            protocol,
            rail,
            timer,
            payees: Default::default(),
            resume_lookups: Default::default(),
            last_public_read: None,
            config,
            hold_bound_owed: true,
            feed_reads: Default::default(),
            last_read: None,
            first_read_summary: None,
            own_record_read_owed: false,
            complete_history_answer: None,
            read_for_record_edit: false,
            kept_to_send: false,
            kept_waits: false,
            kept_reads_for_record_edit_only: false,
            own_record_unknown: false,
            held_change_untold: true,
            capability_snapshot: None,
            identity_told: Vec::new(),
            sends: crate::sends::Sends::new(),
            raise_unwritten: false,
            failed_renewals: BTreeMap::new(),
            last_list_visited: None,
            last_list_looked_for: None,
            counters_listed: None,
            reads_on: false,
            offers_pruned_at: None,
            floor_rewrite_due: false,
            floor_seen_unsettled: false,
            lists_read_this_pass: false,
            requests_give_way_to: None,
            calls_give_way_to: None,
            reading: std::sync::Weak::new(),
            lists_asked_at: 0,
            read_stopped: false,
            removal_seen: false,
            removal_kept: false,
            method_answers,
            raise_tried_in_read: false,
            raise_clock_seen: std::sync::atomic::AtomicU64::new(0),
            raise_tried_at: std::sync::Mutex::new(None),
            #[cfg(feature = "test-support")]
            activity_binds: std::sync::atomic::AtomicU64::new(0),
            #[cfg(feature = "test-support")]
            journal_checks: std::sync::atomic::AtomicU64::new(0),
            #[cfg(feature = "test-support")]
            claims_read_singly: false,
            checked: std::sync::Mutex::default(),
            shown_entries: std::sync::Mutex::default(),
        };
        paykit.sync_continuity();
        paykit
    }

    /// How many activity records this handle has bound since it was built: each bind checks
    /// every stored message the record holds (Paykit wire 5.3). For tests that guard how
    /// often a read binds a record.
    #[cfg(feature = "test-support")]
    pub fn activity_binds(&self) -> u64 {
        self.activity_binds
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many journal entries this handle has read in full since it was built, outside a
    /// receive step: each such read verifies the signatures of every message the entry keeps
    /// (Paykit spec 7.2). For tests that guard that no action verifies the wallet's earlier
    /// payments again.
    #[cfg(feature = "test-support")]
    pub fn journal_checks(&self) -> u64 {
        self.journal_checks
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Have this handle's reconciliations read each claim by itself, at its obligation's turn,
    /// never from the list of claims. For tests that compare the two.
    #[cfg(feature = "test-support")]
    pub fn read_claims_singly(&mut self) {
        self.claims_read_singly = true;
    }

    /// Take the feed as read to its end, as after a receive that brought nothing. For tests of
    /// what else holds a repeat, which a receive before it would change.
    #[cfg(feature = "test-support")]
    pub fn take_feed_as_read(&mut self) {
        self.feed_reads = self.feed_reads();
        self.feed_reads.all_read = true;
    }

    /// Move this handle's last unwritten floor raise try `ms` back on its monotonic clock, as
    /// if that much had passed since it without a receive. For tests of the retry wait, whose
    /// monotonic count no test clock drives.
    #[cfg(feature = "test-support")]
    pub fn age_raise_try(&self, ms: u64) {
        if let Ok(mut at) = self.raise_tried_at.lock() {
            *at = at.and_then(|at| at.checked_sub(std::time::Duration::from_millis(ms)));
        }
    }

    /// Join from an approval (Dispatch spec 12.1), as a Paykit App: the client's join, with
    /// Paykit as its protocol. The approval's certificate must pass Paykit's checks (Paykit
    /// wire 3.1). Session creation, key storage and the approval's channel stay the host's.
    /// This convenience constructor registers only Paykit. Use [`Paykit::join_with_protocols`]
    /// when the own certificate also holds another protocol's scopes (Paykit spec 3.2).
    ///
    /// The join then brings the app's record to its capabilities ([`crate::own_record`]),
    /// as each receive does.
    ///
    /// # Errors
    ///
    /// Before anything is written: the client's `Certificate` refusal for a certificate Paykit
    /// refuses (Paykit wire 3.1); `Validation` for an `orphan_after_s` below the rail's floor
    /// ([`orphan_floor_s`]); the client's `Usage` refusal for a capabilities list
    /// ([`crate::Rail::endpoint_identifiers`]) the app's record can't carry. Otherwise the
    /// client's join errors, as [`pubky_dispatch_client::app::App::join`] gives them. The
    /// client may have committed state before an error finishing its join; when state was
    /// kept, [`Paykit::load`] followed by a receive resumes the pending work.
    ///
    /// Once the client's join has returned the app, nothing else fails the join: the app is
    /// joined and kept, and its handle is returned. The record update that follows remains
    /// owed if it fails. After a delivery error the client keeps the new record and sends
    /// it again; after a definite failure before the client kept it, the held record still
    /// lacks the capabilities, so the next receive or [`Paykit::update_own_record`] retries.
    /// If the store cannot tell whether its write applied, own-record edits return
    /// [`Refusal::NotNow`] and upkeep waits until [`Paykit::load`] reloads the stored state.
    /// A receive or update can then retry the pending work.
    pub async fn join(
        env: AppEnv,
        config: PaykitConfig,
        request: JoinRequest,
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
    ) -> Result<Self> {
        Self::join_with_protocols(env, config, request, rail, timer, |p| Ok(p.into())).await
    }

    /// Join with the host's complete protocol set (Paykit spec 3.2; Dispatch spec 3.3).
    /// `register` receives the Paykit implementation configured for this rail and must
    /// include that same instance in its returned set, alongside the host's protocols.
    /// The set routes approval keys and callbacks to their owners. Registration, the own
    /// certificate and the capabilities list are checked before any state is written.
    ///
    /// # Errors
    ///
    /// As [`Paykit::join`], plus the host's registration error or the client's `Usage`
    /// refusal if the set omits or replaces the supplied Paykit implementation.
    pub async fn join_with_protocols<F>(
        env: AppEnv,
        config: PaykitConfig,
        request: JoinRequest,
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
        register: F,
    ) -> Result<Self>
    where
        F: FnOnce(Arc<PaykitProtocol>) -> std::result::Result<ProtocolSet, AppError>,
    {
        // Keep the nested client future on the heap, as at `receive`.
        Box::pin(async move {
            check_orphan_window(&config, rail.as_ref())?;
            let (protocol, protocols) = Self::protocols(&rail, &config, register)?;
            // The client's join reads the approval with this same function, on these same
            // inputs, before its first commit, so this is the certificate it would keep. An
            // approval that doesn't read, or whose certificate a protocol refuses, is left to
            // the client's join, which refuses it, writing nothing.
            let mut snapshot = None;
            if let Ok(approved) = Approval::read(
                &request.approval,
                &request.request,
                &request.identity,
                &request.keys.bundle_secret(),
                &|scope| {
                    let root = scope.split_once(':').map_or(scope, |(root, _)| root);
                    protocols
                        .names()
                        .iter()
                        .find(|name| owns_root(name, root))
                        .and_then(|name| protocols.get(name))
                        .is_some_and(|owner| owner.has_keys(scope))
                },
            ) {
                // The record the client's join signs, with the capabilities the update below
                // adds: a list it can't carry refuses the join here, before anything is
                // written. Its `accepts` is the client's: each registered protocol's kinds for
                // the certificate, in registration order, each kept only when that protocol
                // owns the kind's root, its prefix before the first `.` (Dispatch wire 3.1,
                // 5.1), once. The client's set computes it privately, so its rule is applied
                // here with the same public ownership check.
                let mut accepts: Vec<String> = Vec::new();
                for name in protocols.names() {
                    let Some(owner) = protocols.get(&name) else {
                        continue;
                    };
                    for kind in owner.accepts(&approved.cert) {
                        let root = kind.split_once('.').map_or(kind.as_str(), |(root, _)| root);
                        if owns_root(&name, root) && !accepts.contains(&kind) {
                            accepts.push(kind);
                        }
                    }
                }
                // Wire timestamps have fixed width; the certificate supplies a checked one.
                let base = AppRecordBody::new(&approved.cert, accepts, approved.cert.issued_at());
                let pays = holds_capabilities(&approved.cert);
                // One reading of what the payment method pays, checked here and signed by the
                // update after the join: the method promises no two readings agree.
                let ids = capabilities_for(rail.as_ref(), pays);
                if pays {
                    check_join_capabilities(base, &ids, approved.identity.generation())?;
                }
                snapshot = Some(ids);
            }
            let app = App::join(env, protocols, config.app.clone(), request).await?;
            // No certificate is kept as listed under: the copy is empty until a listing has run
            // with the keys held, the client's at its first read or one of Paykit's, so until then
            // the records count as unlisted (Paykit spec 8.1, "Records not listed yet";
            // `Paykit::unlisted`) and a call that reads them lists first or is refused.
            protocol.set_own(app.identity(), app.cert().clone());
            let mut paykit = Self::assemble(app, protocol, config, rail, timer);
            // A join restores nothing, so it holds no request.
            paykit.hold_bound_owed = false;
            // An app added after a provider loss takes its window from the service time of
            // the first answer it verified, the join's, before any later answer raises it
            // (Paykit spec 7.3). A store failure here leaves it to the next keep, at a later
            // time, which only lengthens the window; the joined app is returned either way.
            let _kept = Box::pin(paykit.keep_added_app_loss()).await;
            // The app is joined and kept: an error here would hide it from the host, which
            // could join again or lose it. A failed update stays owed instead, for the next
            // receive or `update_own_record`, after a reload if the store result was unknown
            // (the Errors section above), and nothing is marked done for it. The update
            // signs the capabilities checked above; later upkeep reads the payment method again.
            paykit.capability_snapshot = snapshot;
            let _owed = Box::pin(paykit.tend_own_record()).await;
            paykit.capability_snapshot = None;
            Ok(paykit)
        })
        .await
    }

    /// Load a Paykit App from the store alone: nothing is sent. Payments a crash left in the
    /// journal resume at [`Paykit::resume_payments`].
    ///
    /// This convenience constructor registers only Paykit. Use [`Paykit::load_with_protocols`]
    /// for an app joined with other protocols (Paykit spec 3.2).
    ///
    /// # Errors
    ///
    /// The client's errors; [`crate::PaykitError::Lib`] `Validation` for an
    /// `orphan_after_s` below the rail's floor ([`orphan_floor_s`]). A corrupt store
    /// (`StoreError::Corrupt`) for a store holding Paykit state of another version, such
    /// as one an earlier development build or release candidate wrote: refused before
    /// Paykit interprets any record's contents or writes any of its own state, and with
    /// nothing sent. The client's load runs first, and its own load housekeeping, such as
    /// checking stored deletions or settling saved record edits,
    /// may have written to the client's own state by then. No earlier format is read.
    ///
    /// The answer doesn't tell a newer version's state from a damaged store, so don't delete
    /// the store on it: it can hold the only copy of the evidence of a payment. Make sure the
    /// newest version of the host runs, and keep the store as it is. Start anew only when the
    /// user chose that, or in a development build: from a separate empty store, with a backup
    /// this version made restored into it where there is one.
    pub async fn load(
        env: AppEnv,
        config: PaykitConfig,
        app_id: [u8; 16],
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
    ) -> Result<Self> {
        Self::load_with_protocols(env, config, app_id, rail, timer, |p| Ok(p.into())).await
    }

    /// Load with every protocol the app joined with (Paykit spec 3.2; Dispatch spec 3.3).
    /// As at [`Paykit::join_with_protocols`], `register` must retain the supplied Paykit
    /// instance. Missing or extra registered owners are refused before state is written.
    ///
    /// # Errors
    ///
    /// As [`Paykit::load`], plus the host's registration error or the client's `Usage`
    /// refusal if the set omits or replaces the supplied Paykit implementation.
    pub async fn load_with_protocols<F>(
        env: AppEnv,
        config: PaykitConfig,
        app_id: [u8; 16],
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
        register: F,
    ) -> Result<Self>
    where
        F: FnOnce(Arc<PaykitProtocol>) -> std::result::Result<ProtocolSet, AppError>,
    {
        // Keep the nested client future on the heap, as at `receive`.
        Box::pin(async move {
            check_orphan_window(&config, rail.as_ref())?;
            let (protocol, protocols) = Self::protocols(&rail, &config, register)?;
            let app = App::load(env, protocols, config.app.clone(), app_id).await?;
            Self::open_loaded(app, protocol, config, rail, timer).await
        })
        .await
    }

    /// Open the wallet on `app` as the store holds it.
    async fn open_loaded(
        app: App,
        protocol: Arc<PaykitProtocol>,
        config: PaykitConfig,
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
    ) -> Result<Self> {
        let (identity, cert) = (app.identity(), app.cert().clone());
        let paykit = Self::assemble(app, Arc::clone(&protocol), config, rail, timer);
        // State an earlier build wrote is refused before any record of it is interpreted
        // or anything of Paykit's is written, and before the protocol is bound
        // (`state::LOCAL_VERSION`).
        paykit.refuse_other_version().await?;
        protocol.set_own(identity, cert);
        paykit.finish_load().await
    }

    /// Take ownership of a host-built Dispatch app immediately after [`App::join`] or
    /// [`App::load`]. Register a fresh [`PaykitConfig::protocol`] for that app and pass
    /// the same instance here. The app supplies its clock, Homeserver reader and record
    /// publishing setting. The host supplies Paykit's other settings and its timer.
    ///
    /// Use [`Paykit::restore`] or [`Paykit::restore_with_protocols`] to open a backup so
    /// Paykit checks its layer before the first write. To reopen a store after an SDK
    /// restore that is still in reconciliation, use [`Paykit::load_with_protocols`].
    ///
    /// As after a load, the first edit of the app's own record, right after [`App::join`]
    /// too, waits for a read to the end of the feed ([`Paykit::set_public_endpoints`]).
    ///
    /// # Errors
    ///
    /// The client's `Usage` refusal if the protocol differs from the registered one,
    /// has different extension kinds, has no rail, already has an owner, or the app is in
    /// reconciliation or has an unfinished restore. As with [`Paykit::load`], returns an
    /// error for an invalid orphan window, a store holding Paykit state of another version
    /// (a corrupt store, before the protocol is bound and before Paykit interprets any
    /// record's contents or writes any of its own state; the client's own load
    /// housekeeping in the host's `App::load` may have written the client's own state) or a
    /// store failure.
    pub async fn attach(
        app: App,
        config: PaykitConfig,
        protocol: Arc<PaykitProtocol>,
        timer: Arc<dyn Timer>,
    ) -> Result<Self> {
        Box::pin(async move {
            Self::check_protocol(&protocol, app.protocols())?;
            if !protocol.has_extension_kinds(&config.extension_kinds) {
                return Err(AppError::Refused(pubky_dispatch_client::app::Refusal::Usage(
                    "the registered Paykit protocol and wallet must handle the same extension kinds"
                        .into(),
                ))
                .into());
            }
            let rail = Arc::clone(protocol.rail().ok_or_else(|| {
                AppError::Refused(pubky_dispatch_client::app::Refusal::Usage(
                    "the registered Paykit protocol must have a rail".into(),
                ))
            })?);
            check_orphan_window(&config, rail.as_ref())?;
            let wallet = Self::assemble(app, protocol, config, rail, timer);
            // State an earlier build wrote is refused before any record of it is interpreted
            // or anything of Paykit's is written, and before the protocol is bound
            // (`state::LOCAL_VERSION`).
            wallet.refuse_other_version().await?;
            if wallet.app.reconcile_mode()
                || wallet
                    .local_get::<OwnResendOwed>(key::OWN_RESEND_OWED)
                    .await?
                    .is_some_and(|owed| owed.restored_at_ms.is_none())
            {
                return Err(
                    AppError::Refused(pubky_dispatch_client::app::Refusal::Usage(
                        "use Paykit's restore and load constructors for backup recovery".into(),
                    ))
                    .into(),
                );
            }
            if !wallet
                .protocol
                .bind_for_attachment(wallet.app.identity(), wallet.app.cert().clone())
            {
                return Err(
                    AppError::Refused(pubky_dispatch_client::app::Refusal::Usage(
                        "the registered Paykit protocol already has an owner".into(),
                    ))
                    .into(),
                );
            }
            wallet
                .protocol
                .set_publishes_record(wallet.app.publishes_record());
            wallet.finish_load().await
        })
        .await
    }

    async fn finish_load(mut self) -> Result<Self> {
        self.removal_seen = self.local_get::<bool>(key::APP_REMOVED).await?.is_some();
        self.removal_kept = self.removal_seen;
        // The continuity copy starts from what the app keeps, so a read of the floor before
        // the first observation of it judges with what the app has seen (Paykit wire 5.6,
        // Seen floor and permanence).
        self.start_floor_seen().await?;
        self.sync_continuity();
        // The first edit of the record reads the feed first (`crate::own_record`).
        self.own_record_read_owed = true;
        // A divergent record pauses even when a crash came before the receive's events
        // were taken: look at each held record once (`divergent.rs`).
        on_heap(|| self.sweep_divergent()).await?;
        // A change the client held aside at this load is told before anything can sign.
        on_heap(|| self.settle_held_change_at_open()).await;
        // A crash between the restore's commit and clock clamp leaves the clamp for the
        // next load.
        self.bound_restored_cursor_time().await?;
        on_heap(|| self.recover_original_approvals()).await?;
        on_heap(|| self.take_restore_verdict()).await?;
        // Records are unlisted here until the next list read (`hold::side_unlisted`).
        Ok(self)
    }

    /// Restore from a backup (Dispatch spec 12.4): the client's restore, which installs
    /// Paykit's layer, its local state with the journal, in the commit of its own state.
    /// The journal is checked whole before anything is written, and its entries are marked
    /// restored, so their open attempts are resolved as a restore requires (Paykit spec
    /// 7.2), each request payment's claim key bound to its request under the backup's naming
    /// key. On an error, neither layer is in the store. The app is in reconcile mode until
    /// [`Paykit::finish_reconcile`] ends Paykit's part.
    ///
    /// The host may call it again with the same backup, such as after a crash before it noted
    /// that the restore was done: over an app that still runs, the wallet then opens as
    /// [`Paykit::load`] opens it, with what it did since, and nothing is held anew.
    ///
    /// This convenience constructor registers only Paykit. Use [`Paykit::restore_with_protocols`]
    /// to restore an app with other protocols (Paykit spec 3.2).
    ///
    /// # Errors
    ///
    /// [`crate::PaykitError::Lib`] `Validation` for an `orphan_after_s` below the rail's floor
    /// ([`orphan_floor_s`]), before anything is written. The client's errors, all before
    /// anything is written but a store failure: its `Certificate` refusal for a backup whose
    /// certificate Paykit refuses (Paykit wire 3.1); `InvalidData` for one without Paykit's
    /// layer or one another protocol made, or a journal with a malformed entry or two open
    /// entries for one obligation that no earlier restore left; for a restore in place, state of the installation's it keeps
    /// that doesn't verify, where a restore into an empty store, which reads none of it, is
    /// the way to recover; Paykit state of another version, such as an earlier development
    /// build or release candidate wrote, in the backup (restore from a backup this version
    /// made, or start from an empty store) or, for a restore in place, in the installation
    /// (restore into an empty store), refused before anything at all is written: the
    /// installation is as it was and opens as before, unless its own state is of another
    /// version, which its load refuses, and with nothing sent: the backup's Paykit layer is
    /// checked before the client's restore starts. A store failure, also while Paykit's
    /// layer reads the installation, as `AppError::Store`.
    pub async fn restore(
        env: AppEnv,
        config: PaykitConfig,
        backup: &PaykitBackup,
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
    ) -> Result<Self> {
        Self::restore_with_protocols(env, config, backup, rail, timer, |p| Ok(p.into())).await
    }

    /// Restore the client's state and every registered protocol layer together (Paykit
    /// spec 3.2, 7.2; Dispatch spec 12.4). As at [`Paykit::join_with_protocols`], `register`
    /// must retain the supplied Paykit instance. The client validates the named layers
    /// and each protocol validates its own state before the atomic restore commit.
    ///
    /// # Errors
    ///
    /// As [`Paykit::restore`], plus the host's registration error or the client's `Usage`
    /// refusal if the set omits or replaces the supplied Paykit implementation.
    pub async fn restore_with_protocols<F>(
        env: AppEnv,
        config: PaykitConfig,
        backup: &PaykitBackup,
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
        register: F,
    ) -> Result<Self>
    where
        F: FnOnce(Arc<PaykitProtocol>) -> std::result::Result<ProtocolSet, AppError>,
    {
        // Keep the nested client future on the heap, as at `receive`.
        Box::pin(async move {
            // The client checks its state, then Paykit's layer checks the certificate and the
            // whole journal (`PaykitProtocol::restore_layer`), before anything is written; then
            // both go in one commit: on an error, neither is in the store.
            check_orphan_window(&config, rail.as_ref())?;
            let (protocol, protocols) = Self::protocols(&rail, &config, register)?;
            if let Some(taken_service_ms) = backup.taken_service_ms() {
                protocol.set_restore_unblock_bound(
                    taken_service_ms
                        .saturating_add(pubky_dispatch_core::records::CLOCK_TOLERANCE_MS),
                );
            }
            // A backup holding Paykit state of another version is refused before the
            // client's restore, which may ask the Dispatch for the key bundle first
            // (Dispatch spec 12.4): its layer is read here as the restore would read it.
            crate::protocol::refuse_backup_of_other_version(&backup.app)?;
            let restored = App::restore(env, protocols, config.app.clone(), &backup.app).await;
            Self::open_restored(restored, protocol, config, rail, timer).await
        })
        .await
    }

    /// Go on as the same app after its store went back to an earlier state, such as a payment
    /// server's older database put back (Dispatch spec 12.4). The host calls it once, instead
    /// of [`Paykit::load`], when it knows that the store went back and that no other copy of
    /// the app runs: what this app did after that state looks to a load like another copy's
    /// work, and pauses it ([`Paykit::paused`]). It ends such a pause too.
    ///
    /// It restores the app in place from what the store holds, Paykit's part and its journal
    /// included, as [`Paykit::restore`] does from a backup, so what applies after a restore
    /// applies here: the app is in reconcile mode, and pays nothing, until
    /// [`Paykit::finish_reconcile`] found the payments made since that state on their claims.
    /// A stop before its one commit loses nothing: call it again.
    ///
    /// This convenience constructor registers only Paykit. Use
    /// [`Paykit::restore_from_store_with_protocols`] for an app with other protocols.
    ///
    /// # Errors
    ///
    /// As [`Paykit::load`] and [`Paykit::restore`]. The store loses nothing it held: a failure
    /// before the restore's one commit leaves the app as it was, but for the upkeep a load does,
    /// and one after it leaves the restored app. Call it again in both cases.
    pub async fn restore_from_store(
        env: AppEnv,
        config: PaykitConfig,
        app_id: [u8; 16],
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
    ) -> Result<Self> {
        Self::restore_from_store_with_protocols(env, config, app_id, rail, timer, |p| Ok(p.into()))
            .await
    }

    /// As [`Paykit::restore_from_store`], for an app that runs other protocols beside Paykit.
    /// As at [`Paykit::join_with_protocols`], `register` must retain the supplied Paykit
    /// instance.
    ///
    /// # Errors
    ///
    /// As [`Paykit::restore_from_store`], plus the host's registration error or the client's
    /// `Usage` refusal if the set omits or replaces the supplied Paykit implementation.
    pub async fn restore_from_store_with_protocols<F>(
        env: AppEnv,
        config: PaykitConfig,
        app_id: [u8; 16],
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
        register: F,
    ) -> Result<Self>
    where
        F: FnOnce(Arc<PaykitProtocol>) -> std::result::Result<ProtocolSet, AppError>,
    {
        // Keep the nested client future on the heap, as at `receive`.
        Box::pin(async move {
            check_orphan_window(&config, rail.as_ref())?;
            let (protocol, protocols) = Self::protocols(&rail, &config, register)?;
            // The backup is the installation's own state, so nothing in it is bounded by the
            // time a backup was taken (`PaykitProtocol::set_restore_unblock_bound`).
            let restored =
                App::restore_from_store(env, protocols, config.app.clone(), app_id).await;
            Self::open_restored(restored, protocol, config, rail, timer).await
        })
        .await
    }

    /// The wallet over the app the client's restore answered with.
    async fn open_restored(
        restored: std::result::Result<App, AppError>,
        protocol: Arc<PaykitProtocol>,
        config: PaykitConfig,
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
    ) -> Result<Self> {
        let app = layer_checked(restored, &protocol)?;
        if app.already_restored() {
            // The store holds this very backup restored and what the app did since: nothing
            // was restored now, so the wallet opens as a load opens it, with no new hold and
            // no new restore mark (Dispatch spec 12.4).
            return Self::open_loaded(app, protocol, config, rail, timer).await;
        }
        protocol.set_own(app.identity(), app.cert().clone());
        let mut paykit = Self::assemble(app, protocol, config, rail, timer);
        // The continuity copy starts from what the restore wrote.
        paykit.start_floor_seen().await?;
        paykit.sync_continuity();
        paykit.bound_restored_cursor_time().await?;
        paykit.stamp_restore_time().await?;
        // An app restored opens as one loaded does.
        paykit.settle_held_change_at_open().await;
        Ok(paykit)
    }

    /// The app's backup: the client's state and Paykit's, the payment journal in it, read in
    /// one call (Paykit spec 7.2; Dispatch spec 12.4). A backup that couldn't be restored is
    /// refused now, as the client checks it.
    ///
    /// # Errors
    ///
    /// The client's errors, such as a backup over the store's sizes (`StoreError::TooLarge`,
    /// with `AppEvent::BackupRefused` unless Paykit's state alone is over them) or a journal
    /// Paykit's layer refuses; a store failure.
    pub async fn backup(&mut self) -> Result<PaykitBackup> {
        // A divergence of the block floor the client holds or reported goes into the backup
        // as the hold (`crate::floor`), whatever the receive that met it got to: it is this
        // app's own state.
        on_heap(|| self.keep_held_floor()).await?;
        let taken_service_ms = self.app.highest_service_time();
        self.protocol
            .set_restore_unblock_bound(taken_service_ms.map_or(u64::MAX, |time| {
                time.saturating_add(pubky_dispatch_core::records::CLOCK_TOLERANCE_MS)
            }));
        let app = layer_checked(self.app.backup_layered().await, &self.protocol)?;
        Ok(PaykitBackup {
            app,
            taken_service_ms,
        })
    }

    // ---------------------------------------------------------------------------------
    // Accessors

    /// The app's pause: another copy of it, such as one restored on another device, took over
    /// (Dispatch spec 3.6). `None` while this copy goes on. It is read from the app's own
    /// state, with no request, so a host can ask right after [`Paykit::load`].
    ///
    /// While it stands, no payment is handed off, nothing is written or sent and no backup is
    /// taken: each such call is refused with the client's `Paused`, and what the app holds
    /// stays as it is and readable. A read of records the app hadn't all listed when it paused,
    /// as soon after a restore, is refused the same way rather than show a part of them. Only
    /// [`Paykit::restore`] over the same store ends it, on the user's own choice to go on with
    /// this device; there is nothing to ask them. A server whose own older store was put back
    /// goes on with [`Paykit::restore_from_store`].
    pub fn paused(&self) -> Option<crate::Pause> {
        self.app.pause()
    }

    /// The client's app, for what Paykit doesn't wrap.
    pub fn app(&self) -> &App {
        &self.app
    }

    /// The client's app, mutable, for what Paykit doesn't wrap, such as invite codes; to change
    /// contacts, [`Paykit::manage_contacts`] gives it. Calls made through it bypass Paykit's
    /// gates: a host that flushes the client's outbox itself sends what is queued in it. After a
    /// restore, the host must run [`Paykit::receive`], or [`Paykit::read_first_after_restore`],
    /// before such calls, and [`Paykit::refuse_removed`] before each one; Paykit's outgoing
    /// methods do both themselves (Dispatch spec 12.2, 12.4). Calls through it bypass Paykit's
    /// gates, the telling of a held endpoint change and the decisions on messages held at a
    /// restore included: sign or clear Paykit's member, and release or withdraw Paykit's held
    /// messages, only through Paykit. A host holds a counterparty (`hold_queued`), not one of
    /// Paykit's messages (`hold_message`): a host's hold of one of Paykit's messages does not keep
    /// it queued in every case. The host guide section "Messages held at restore" gives the rule
    /// (Paykit spec 7.2, 8.1).
    pub fn app_mut(&mut self) -> &mut App {
        &mut self.app
    }

    /// The protocol the app runs with.
    pub fn protocol(&self) -> &Arc<PaykitProtocol> {
        &self.protocol
    }

    /// The identity.
    pub fn identity(&self) -> [u8; 32] {
        self.app.identity()
    }

    /// The App ID.
    pub fn app_id(&self) -> [u8; 16] {
        self.app.app_id()
    }

    /// The device clock, for what the spec reads on the reader's clock.
    pub(crate) fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    /// The highest service time the app verified (Dispatch spec 10.1), for the deadlines the
    /// spec reads on the service's clock; `None` before any verified answer.
    pub(crate) fn service_time(&self) -> Option<u64> {
        self.app.highest_service_time()
    }

    /// The obligation of a payment without a request: its attempt ID blinded with the
    /// payer's naming key (Paykit wire 1.5).
    pub(crate) fn payment_obligation(&self, attempt_id: &paykit_lib::AttemptId) -> [u8; 32] {
        paykit_lib::derive::payment_obligation_blinded(&self.app.blind(&attempt_id.to_bytes()))
    }

    /// The obligation ID of a request, or of its Billing Period starting at
    /// `period_start_secs` (0 for a one-time request), blinded through the client with the
    /// identity's naming key (Paykit spec 7.1, Paykit wire 1.5).
    pub(crate) fn obligation(
        &self,
        payee: &[u8; 32],
        request_hash: &[u8; 32],
        period_start_secs: u64,
    ) -> [u8; 32] {
        request_obligation_blinded(
            &self.app.blind(payee),
            &self.app.blind(request_hash),
            period_start_secs,
        )
    }

    pub(crate) fn scopes(&self) -> Vec<String> {
        self.app.cert().scopes().to_vec()
    }

    pub(crate) fn holds(&self, scope: &str) -> bool {
        self.app.cert().scopes().iter().any(|s| s == scope)
    }

    pub(crate) fn require_pay(&self) -> Result<()> {
        if self.holds("paykit_pay") {
            Ok(())
        } else {
            Err(Refusal::ScopeMissing("paykit_pay".into()).into())
        }
    }

    /// Refuse a change of the contacts or the deny list in an app without
    /// `paykit_manage_contacts`, the scope that allows it (Paykit spec 3.1). `lists.manage`
    /// alone doesn't: the certificate may hold it for another protocol's scope, which
    /// authorizes nothing in Paykit (Paykit spec 3.2).
    pub(crate) fn require_manage_contacts(&self) -> Result<()> {
        if self.holds(MANAGE_CONTACTS) {
            Ok(())
        } else {
            Err(Refusal::ScopeMissing(MANAGE_CONTACTS.into()).into())
        }
    }

    pub(crate) fn require_payee(&self) -> Result<()> {
        if acts_as_payee(self.app.cert().scopes()) {
            Ok(())
        } else {
            Err(Refusal::ScopeMissing("paykit_request or paykit_request:<label>".into()).into())
        }
    }

    /// The certificate may have been renewed: the protocol follows the one the client took,
    /// which passed Paykit's check of an own certificate (Paykit wire 3.1). Every call that
    /// writes or sends runs this first. A removed app takes no action
    /// ([`Paykit::refuse_removed`]).
    pub(crate) fn refresh_own(&self) -> Result<()> {
        self.refuse_removed()?;
        self.protocol
            .set_own(self.app.identity(), self.app.cert().clone());
        self.sync_continuity();
        Ok(())
    }

    /// Whether the identity's signer removed this app (Dispatch spec 12.2): the newest own
    /// `identity.json` this app has verified no longer lists it. It holds across reloads and
    /// never ends: the App ID is never approved again, and the user goes on with a new
    /// approval. A Dispatch's refusal alone, `AppEvent::Removed` included, doesn't make it
    /// true: one that lost its data refuses a listed app too.
    pub fn app_removed(&self) -> bool {
        self.removal_seen
            || self
                .app
                .own_identity()
                .listed_cert(&self.app_id())
                .is_none()
    }

    /// Refuse a removed app ([`Paykit::app_removed`]): the one check of every call that signs,
    /// sends, pays or writes shared state. The steps those calls share run it, such as
    /// [`Paykit::read_first_after_restore`]; reads of what the wallet holds don't. A host that
    /// makes such a call through [`Paykit::app`] or [`Paykit::app_mut`] runs it first.
    ///
    /// # Errors
    ///
    /// [`Refusal::AppRemoved`].
    pub fn refuse_removed(&self) -> Result<()> {
        if self.app_removed() {
            return Err(Refusal::AppRemoved.into());
        }
        Ok(())
    }

    /// [`Paykit::app_removed`], after a read of the Homeserver where the copy held still lists
    /// this app: once the Dispatch refused the app, the client may read the document no more,
    /// and the signer publishes it only after the Dispatch took the removal (Dispatch spec
    /// 12.2). A Homeserver that can't be read, and a document that doesn't verify, lists the app
    /// or isn't newer than the copy held, show no removal.
    ///
    /// A host of this crate calls it when a call other than [`Paykit::receive`],
    /// [`Paykit::send_request`], [`Paykit::peers_turn`], [`Paykit::lists_turn`] or a payment
    /// fails with the Dispatch's `not_current` or the client's `Gone`: those calls ask it
    /// themselves.
    ///
    /// # Errors
    ///
    /// A store failure while keeping what was found. The removal is known all the same
    /// ([`Paykit::app_removed`]), and the next call of this writes it again, as does the next
    /// [`Paykit::receive`], [`Paykit::send_request`] or payment, which is refused.
    pub async fn confirm_removed(&mut self) -> Result<bool> {
        // Known from here on, whatever the store answers below.
        self.keep_removal_known();
        if !self.removal_seen {
            self.removal_seen = self.removal_published().await;
        }
        if self.removal_seen && !self.removal_kept {
            self.local_put(key::APP_REMOVED, &true).await?;
            self.removal_kept = true;
        }
        Ok(self.app_removed())
    }

    /// Hold on to a removal the copy held shows. The client takes a new version before it
    /// commits it, and goes back to the stored one after a commit that failed: the removal it
    /// proved stays known here, until [`Paykit::confirm_removed`] has kept it.
    pub(crate) fn keep_removal_known(&mut self) {
        self.removal_seen = self.app_removed();
    }

    /// Whether the Homeserver's own `identity.json` proves that the signer removed this app: it
    /// verifies as the identity's, follows the copy held and doesn't list the app.
    async fn removal_published(&self) -> bool {
        let identity = self.app.identity();
        let read = self
            .app
            .homeserver_reader()
            .get(identity, IDENTITY_PATH.into(), None)
            .await;
        let published = read
            .ok()
            .flatten()
            .and_then(|bytes| pubky_dispatch_core::json::parse_json(&bytes).ok())
            .and_then(|signed| IdentityDoc::verify(&signed, &identity).ok());
        published.is_some_and(|doc| {
            self.app.own_identity().check_successor(&doc).is_ok()
                && doc.listed_cert(&self.app_id()).is_none()
        })
    }

    /// `error` as a call returns it: [`Refusal::AppRemoved`] where the Dispatch or the client no
    /// longer takes this app and the signer removed it ([`Paykit::confirm_removed`]), else as
    /// it is.
    pub(crate) async fn told_if_removed(
        &mut self,
        error: crate::PaykitError,
    ) -> crate::PaykitError {
        if !refuses_app(&error) {
            return error;
        }
        // A mark that couldn't be kept stays owed, and the removal is told all the same.
        let _ = on_heap(|| self.confirm_removed()).await;
        self.refuse_removed().err().unwrap_or(error)
    }

    /// Tell the continuity copy what the client holds now: the loss the newest own
    /// `identity.json` names, and no floor verdict outside a read. What the app
    /// has seen of the floor has its one owner there and is left as it is
    /// ([`PaykitProtocol::keep_floor_seen`]).
    pub(crate) fn sync_continuity(&self) {
        let recovery_from = self.app.own_identity().body().recovery_from;
        self.protocol
            .sync_continuity(|kept| crate::loss::Continuity {
                recovery_from,
                floor_verdict: None,
                ..kept
            });
    }

    /// Note a counterparty with Paykit activity, for re-sends after a `missed` item or a
    /// provider loss (Paykit spec 9, Dispatch spec 12.6).
    pub(crate) fn note_peer(&self, tx: &mut Tx, pubky: &[u8; 32]) -> Result<()> {
        tx.put(&key::peer(pubky), &self.now())?;
        Ok(())
    }

    // ---------------------------------------------------------------------------------
    // Receiving and flushing (Paykit spec 9)

    /// Read the feed (Dispatch spec 8.2): each Paykit message's effect is committed with the
    /// cursor move, in the batch that carries it ([`crate::PaykitProtocol`]). Then the
    /// `resend_request`s received are answered and the re-sends the app needs are asked for
    /// (Paykit spec 9). `wait` is the long-poll wait in seconds.
    ///
    /// A message whose sender's `identity.json` was not read in the last 10 minutes waits until
    /// it is. This call waits for none of them: the host has them read with the steps it makes
    /// next ([`Paykit::work_due`]).
    ///
    /// A new version of a Private Payment List that is due, a renewal included, is signed,
    /// recorded and queued here, and [`Paykit::flush`] sends it: a receive waits for no
    /// counterparty that can't be reached to deliver one.
    ///
    /// **Acknowledging duty events.** Once this call has returned, the host may acknowledge for
    /// Paykit, with [`Paykit::acknowledge_events`], the duty events up to the last one among those
    /// its summary's report shows and those [`Paykit::unacknowledged_events`] had listed before
    /// this call. That holds whether the call returned early, as with an account gone, or not: it
    /// goes through every duty event not acknowledged yet, reported or not, and the SDK has kept
    /// what it needs of those about stored entries before it returns. An event first listed after
    /// this call began waits for the next one. One case waits for the host: with as many notices
    /// of lost messages unacknowledged as the SDK keeps, a message dropped while it waited for
    /// admission may not be counted yet, and its `AppEvent::StoredEntryDropped` is still listed.
    /// The host then acknowledges such notices ([`Paykit::acknowledge_notice`]) and calls this
    /// again before it acknowledges that event or a later one: with its event gone, the message
    /// is never counted. The app-wide [`App::ack_events`] acknowledges each event for every
    /// protocol it is for, so in an app with other protocols the host calls it only once each
    /// of those has handled the event too. The SDK itself acknowledges for Paykit each event it
    /// took, one by one ([`App::ack_event_with`]); the rest wait for the host, such as
    /// `AppEvent::ListsUnverified`, which the host shows the user, and none of them holds back
    /// an event the SDK took. An entry the client dropped while it waited
    /// (`AppEvent::StoredEntryDropped`), unverified, for a key or for admission, counts in its
    /// sender's mark, which asks that sender to send it again (`marks.rs`).
    ///
    /// An outgoing method may make the restore's first read before preparing its effects,
    /// and the first edit of the app's own record after a load reads the feed to its end
    /// before it signs (Dispatch spec 4.2, Paykit spec 4). This receive includes those reads'
    /// events and effects in its summary, then its own.
    /// After a reload, the client still holds unacknowledged duty events for the host.
    ///
    /// A receive that returns an error shows no report. When the client's read returned
    /// before the error, the client counts the duty events the read raised as handed to the
    /// host, so no later report shows them: after an error, the host takes them from
    /// [`Paykit::unacknowledged_events`], and acknowledges them, as above, only once a later
    /// receive has returned, so the SDK has taken those about stored entries first. That
    /// receive's report doesn't show them again.
    ///
    /// # Errors
    ///
    /// The client's errors; [`Refusal::DispatchUnavailable`] while the account may have been
    /// erased and the client's wait before it takes it as gone goes on, as for a Dispatch that
    /// doesn't answer (Dispatch spec 12.7). A message whose effect couldn't be written yet
    /// stays before the cursor, and the next call hands it over again. One waiting for a
    /// scope key the app doesn't hold yet is stored by the client and passed at once, not
    /// held behind the cursor, and is read again once the key comes.
    ///
    /// A `missed` item's listing is made inside the client's read, before any later entry is
    /// handed over (Dispatch spec 8.2): a listing that fails there fails the read, and this
    /// call returns its error; the next receive lists first.
    ///
    /// A change of the app's public endpoints held aside and not yet told is told before the
    /// client reads, since the read can take a renewed certificate and sign the record (Paykit
    /// spec 4, "Changes saved and not yet signed"): while it can't be told, the receive ends
    /// before it reads, on an alarm, a store failure or [`Refusal::HeldForUser`] as itself,
    /// or with [`crate::NotNowReason::EndpointChangeUntold`]. An app the client stopped, left
    /// or gone reads on, and its read reports that itself.
    ///
    /// [`Refusal::AppRemoved`] once the identity's newest `identity.json` no longer lists this
    /// app (Dispatch spec 12.2): from the first receive that finds it, and from every later one,
    /// also after a reload. While the Dispatch refuses the app and that document still lists it
    /// or can't be read, the receive ends as without it: with the Dispatch's `not_current`, or
    /// with a stopped report and `AppEvent::Removed`.
    pub async fn receive(&mut self, wait: Option<u32>) -> Result<ReceiveSummary> {
        let _delivery = self.delivery_operation();
        // The read's future goes on the heap: the client's read nests deep, and a host
        // polling it on a small stack, such as a test thread's 2 MiB, keeps room for it.
        let reads = self.reads_apart();
        let read = on_heap(|| self.receive_inner(wait, None)).await;
        let read = self.received(read).await;
        self.reading = reads;
        read
    }

    /// [`Paykit::receive`] with no wait, which ends early while a call waits in `calls`: that
    /// call waits for one message and what a receive does at its end, not for everything that
    /// came while the app was away. Each read handles one more message at least, however many
    /// calls keep coming, and nothing is lost, reordered or handled twice
    /// ([`App::receive_until_called`]).
    ///
    /// The call also goes between two counterparties whose Private Payment Lists the receive
    /// publishes, answers or renews at its end. The others stay due, and the next read goes on
    /// after the last one it looked at, so none keeps another from its turn (Paykit spec 8.4).
    ///
    /// The report of a receive that ended so says `more`, and the host reads on at once, after
    /// the calls that waited. Until a read got to the end of the feed, no automatic payment goes
    /// out ([`crate::NotNowReason::ReadAgain`]): a cancellation may be among the messages left.
    ///
    /// # Errors
    ///
    /// As [`Paykit::receive`].
    pub async fn receive_until_called(&mut self, calls: &WaitingCalls) -> Result<ReceiveSummary> {
        let _delivery = self.delivery_operation();
        let read = on_heap(|| self.receive_inner(None, Some(calls))).await;
        self.received(read).await
    }

    /// Have the first try of each new request ([`Paykit::send_request`]) give way to a call that
    /// waits in `calls`, so a stall of the own Dispatch doesn't hold that call up for the
    /// request's time limit. The request is saved already: its call then returns
    /// [`crate::MessageDelivery::Kept`], and it goes again by itself, once. Count in `calls` only
    /// calls that save their own write at once: another would wait for the Dispatch all the
    /// same, and the answer given up helps nobody ([`OpBatch::gives_way_to`]).
    ///
    /// [`OpBatch::gives_way_to`]: pubky_dispatch_client::app::OpBatch::gives_way_to
    pub fn requests_give_way_to(&mut self, calls: &WaitingCalls) {
        self.requests_give_way_to = Some(calls.clone());
    }

    /// Whether the last read left more to do now (`report.more` of its summary): the host reads
    /// on at once instead of waiting for the feed. Not after a read that failed or stopped: the
    /// host pauses before the next one.
    #[must_use]
    pub fn reads_on(&self) -> bool {
        self.reads_on
    }

    /// What a receive answers for `read`, with the summaries of the reads other calls made.
    async fn received(&mut self, read: Result<ReceiveSummary>) -> Result<ReceiveSummary> {
        let summary = match read {
            Ok(summary) => summary,
            Err(error) => return Err(self.told_if_removed(error).await),
        };
        Ok(match self.first_read_summary.take() {
            Some(earlier) => summary.after(*earlier),
            None => summary,
        })
    }

    /// The duty events kept and not acknowledged yet, as [`App::unacknowledged_events`] lists
    /// and hands them over, without those a receive leaves out of its report: the ends of
    /// deliveries the cancellation of their request gave up (Paykit spec 8.1, "Cancelled
    /// before delivery"), those of re-send requests (Paykit spec 9, "Deliveries of unknown
    /// outcome") and those of proofs sent in place of a removed app's (Paykit spec 7.3).
    ///
    /// # Errors
    ///
    /// The client's errors.
    pub async fn unacknowledged_events(&mut self) -> Result<Vec<AppEvent>> {
        let events = self.app.unacknowledged_events().await?;
        self.shown_events(events).await
    }

    /// Acknowledge for Paykit the duty event `through` and every one before it: none of them
    /// comes again. One that is for another protocol of the app too stays kept for that one
    /// ([`App::ack_events_for`]).
    ///
    /// The host first keeps what the events say. Then, once a [`Paykit::receive`] has returned,
    /// it acknowledges up to the last duty event among those of that receive's report and those
    /// it had listed before that receive, and no further.
    /// After a receive that failed it waits for a later one that returns. "Acknowledging duty
    /// events" in the docs of [`Paykit::receive`] has the whole rule, with the one event that
    /// may have to wait longer, and so has the host guide (`docs/paykit-host-guide.md`) under
    /// "Notices and errors".
    ///
    /// # Errors
    ///
    /// The client's errors, such as its refusal of an ID of another store.
    pub async fn acknowledge_events(&mut self, through: EventId) -> Result<()> {
        self.app.ack_events_for(PROTOCOL_NAME, through).await?;
        Ok(())
    }

    async fn receive_inner(
        &mut self,
        wait: Option<u32>,
        calls: Option<&WaitingCalls>,
    ) -> Result<ReceiveSummary> {
        // The method is asked once per proof in this receive, by every pass and judgement in
        // it. Its answers are forgotten when the receive ends, by the guard, even one dropped
        // midway.
        let _answers = self.begin_method_answers(true);
        self.begin_read()?;
        let read = on_heap(|| self.read_before_effects(wait, calls)).await?;
        self.refuse_removal_read(&read).await?;
        on_heap(|| self.after_read(read, calls, None)).await
    }

    /// The receive a payment the user starts makes before it is planned
    /// ([`Paykit::judge_before_payment`]). Its summary goes to the host with the next receive.
    /// Where a step after the client's read fails, what the read brought still does, since no
    /// later read brings it and the payment doesn't fail for it.
    pub(crate) async fn receive_for_payment(&mut self) -> Result<()> {
        let _answers = self.begin_method_answers(true);
        self.begin_read()?;
        let read = on_heap(|| self.read_before_effects(None, None)).await?;
        self.refuse_removal_read(&read).await?;
        let (mut report, paused_before) = (read.report.clone(), read.paused_before.clone());
        let mut shown = None;
        let error = match on_heap(|| self.after_read(read, None, Some(&mut shown))).await {
            Ok(summary) => {
                self.remember_read(summary);
                return Ok(());
            }
            Err(error) => error,
        };
        // The events as shown when the step failed: it may have come after what they are judged
        // by was gone. Before they were judged, all of that still stands. Only an event about a
        // delivery needs the store for it, and is left out where the store can't tell.
        report.events = match shown {
            Some(events) => events,
            None => {
                let mut events = Vec::new();
                for event in std::mem::take(&mut report.events) {
                    if let Ok(shown) = on_heap(|| self.shown_events(vec![event])).await {
                        events.extend(shown);
                    }
                }
                events
            }
        };
        // Where the store can't tell what paused, the host still gets the rest.
        let paused = on_heap(|| self.newly_paused(&paused_before)).await;
        self.remember_read(ReceiveSummary {
            applied: applied(&report),
            report,
            divergent: paused.unwrap_or_default(),
            ..ReceiveSummary::default()
        });
        Err(error)
    }

    /// What a receive starts its read with.
    fn begin_read(&mut self) -> Result<()> {
        self.refuse_removed()?;
        self.lists_read_this_pass = false;
        self.read_stopped = false;
        Ok(())
    }

    /// Refuse to go on after a read that shows this app removed.
    async fn refuse_removal_read(&mut self, read: &ReadResult) -> Result<()> {
        let refused = |event: &AppEvent| matches!(event, AppEvent::Removed);
        if read.report.events.iter().any(refused) {
            let _ = on_heap(|| self.confirm_removed()).await;
            self.refuse_removed()?;
        }
        Ok(())
    }

    /// Complete the client's read before a caller's already-recorded block is sent.
    /// That block must precede the outgoing recovery work in `after_read`.
    ///
    /// A restore's first read that takes a renewal reads on once: the client ends such a read
    /// before the feed, since the listing starts again under the new certificate (Dispatch
    /// spec 8.2, 12.4). The report of the read it ended is kept for the host.
    ///
    /// Not while a call waits in `calls`, when the renewal was in the app's record at the
    /// Dispatch already, as another copy of the app put it there: the client takes that one
    /// before it lists, so the read got a page further under it.
    pub(crate) async fn read_before_effects(
        &mut self,
        wait: Option<u32>,
        calls: Option<&WaitingCalls>,
    ) -> Result<ReadResult> {
        let held = self.app.cert().hash();
        let read = self.read_once(wait, calls).await?;
        // One the listing itself met is taken from the feed.
        let from_feed = |event: &AppEvent| matches!(event, AppEvent::RenewalSeen);
        let listed_under_it = !read.report.events.iter().any(from_feed);
        if !self.first_read_pending()
            || self.app.cert().hash() == held
            || !read.report.more
            || read.report.stopped
            || (listed_under_it && calls.is_some_and(WaitingCalls::any))
        {
            return Ok(read);
        }
        // Nothing goes out for it: the first read is still owed.
        Box::pin(self.finish_first_read(read)).await?;
        self.read_once(wait, calls).await
    }

    /// One read of [`Paykit::read_before_effects`], boxed as a trait object: a read nests deep,
    /// and the compiler would otherwise follow it whole through every caller.
    fn read_once<'a>(
        &'a mut self,
        wait: Option<u32>,
        calls: Option<&'a WaitingCalls>,
    ) -> BoxFuture<'a, Result<ReadResult>> {
        Box::pin(self.read_once_steps(wait, calls))
    }

    async fn read_once_steps(
        &mut self,
        wait: Option<u32>,
        calls: Option<&WaitingCalls>,
    ) -> Result<ReadResult> {
        // Each read counts its own try of a raise or a rewrite left unwritten, whichever call
        // makes it and whether or not it reads the lists ([`crate::floor::RaiseRetry`]).
        self.raise_tried_in_read = false;
        // Until this read shows the end of the feed, one that fails or is dropped included.
        self.feed_reads.at_end = false;
        self.feed_reads.all_read = false;
        self.reads_on = false;
        // Taken first, in the poll that set it, so no other read carries it.
        let for_record_edit = std::mem::take(&mut self.read_for_record_edit);
        // A held message's deadline waits for nothing Paykit reads: one too old is given up
        // and told before the read, whatever it finds (Paykit spec 7.2, Dispatch spec 12.4). A
        // stop of the wallet is left for the read, which returns it typed. The giving up is
        // local (`Paykit::give_up_expired_held`).
        if let Err(error) = on_heap(|| self.give_up_expired_held()).await {
            if !crate::pay::stops_resume(&error) {
                return Err(error);
            }
        }
        // Each step's future goes on the heap: built in this future's poll, every one of them
        // would otherwise take its size of the stack there, beside the client's read, and a
        // host thread of 2 MiB would not hold a deep read in a debug build.
        // From here the steps and the read reach the own Dispatch. The identity refresh and
        // the read can take a renewal or adopt a certificate, which signs the record, and so
        // can any answer that names a later generation, which the client follows (Dispatch
        // wire 7.1): a held change is told first
        // (`Paykit::held_change_settled_before_read`).
        on_heap(|| self.held_change_settled_before_read()).await?;
        // Confirm the newest own identity before the restore's first page. A read that
        // cannot be made leaves the first read owed (Dispatch spec 12.4, "The held cursor").
        let first_read = self.first_read_pending();
        if first_read {
            // The refresh can take a renewal into the own record.
            let refreshed = self.refresh_own_identity().await;
            // The version just taken may be the one that removes this app: nothing below signs
            // or writes for it (Dispatch spec 12.2). Asked before the result, since the client
            // takes the version first and then fails to fetch a removed app's keys.
            self.refuse_removed()?;
            match refreshed {
                Ok(IdentityRefresh::Current { .. } | IdentityRefresh::Newer { .. }) => {}
                Ok(_) | Err(AppError::Transport(_)) => {
                    return Err(Refusal::IdentityUnavailable(
                        "Dispatch spec 12.4: the restore's first read awaits the own identity"
                            .into(),
                    )
                    .into());
                }
                Err(AppError::Refused(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        // The record accepts the kinds this app handles now, extension kinds included
        // (`crate::extensions`), before the feed is read; in a read the first edit of the
        // record makes while its read is owed, or before a restore's first read completes,
        // after the read that reaches the end of the feed, so that read signs no record from
        // the copy held (`crate::own_record`, Dispatch spec 4.2, Paykit spec 4).
        let accepts_deferred =
            (for_record_edit && self.own_record_read_owed) || self.first_read_pending();
        if !accepts_deferred {
            on_heap(|| self.align_accepts()).await?;
        }
        // An app holding `paykit_contacts` reads the flagged senders again first, at most every 10
        // minutes, for the spam rule (Paykit wire 4.1), and at once after an own unblock that
        // counts no more. The steps never count an unblock: the client's copy decides there.
        on_heap(|| self.refresh_lists_when_due()).await?;
        // This app's blocks that may not reach the Dispatch otherwise are written again: one
        // whose batch the client neither keeps nor applied, a restored one among them.
        if !first_read {
            on_heap(|| self.send_own_blocks_again()).await?;
        }
        // The records paused before this read, for the summary's new ones.
        let paused_before = on_heap(|| self.paused_records()).await?;
        // Whether the client may list at this read's start ([`Paykit::records_listed`]).
        let keys_held_before = self.holds_scope_keys();
        let first_listing = self.first_listing_owed().await?;
        // A read that failed or was dropped before may have told the copy of a commit that
        // never applied: it starts again from what the app keeps before this read judges
        // with it, and this read's failure is the call's if that can't be read.
        if self.floor_seen_unsettled {
            self.start_floor_seen().await?;
        }
        self.floor_seen_unsettled = true;
        self.sync_continuity();
        let received = Box::pin(self.read_feed(wait, calls)).await;
        self.keep_removal_known();
        // A read that ends well committed every write `observe_record` told the continuity
        // copy of; one that fails may have told one its commit never applied, so the copy
        // starts again from what the app keeps, now or, if that read fails too, before the
        // next read.
        if received.is_ok() || self.start_floor_seen().await.is_ok() {
            self.floor_seen_unsettled = false;
        }
        self.sync_continuity();
        // A read that stopped before any page got no response to observe, nor did one that judged
        // the last page again or went on with its rest (Paykit spec 8.1).
        if received
            .as_ref()
            .is_ok_and(|r| (!r.stopped || r.held_cursor.is_some()) && !r.page_kept)
        {
            self.observe_service_time();
        }
        // A read can take another device's record or a renewal into the own record.
        self.note_own_record_write(&received);
        let report = match received {
            Ok(report) => report,
            // The erasure's wait: the Dispatch answers as for an account it doesn't host, and
            // nothing authenticates that, so it counts as not answering until the wait ends.
            Err(error @ AppError::NotAnsweringAsAccount { .. }) => {
                return Err(Refusal::DispatchUnavailable(error.to_string()).into());
            }
            Err(error) => return Err(error.into()),
        };
        // The client sends the kept batches before it reads the feed.
        let waits = |event: &AppEvent| matches!(event, AppEvent::KeptBatchesWaiting { .. });
        if report.events.iter().any(waits) {
            self.kept_waits = true;
        } else {
            self.kept_went();
        }
        // Keep a durable Paykit-side mark for any obligation whose claim was just observed
        // SETTLED in the feed or claim reread so a later recreated FREE claim cannot erase it
        // (Paykit spec 7.2, Kept proofs). First after the read: the client tells a claim's
        // change once, in this report, and keeps its view settled, so a step that fails before
        // this would lose the mark for good.
        for event in &report.events {
            if let AppEvent::ClaimChanged { claim_key } = event {
                self.keep_settled_mark(claim_key, None).await?;
            }
        }
        on_heap(|| self.keep_settled_marks_since_loss()).await?;
        // Taken at the generation the read ended at, which may be of a provider loss it
        // followed (Dispatch spec 12.6).
        self.feed_reads = self.feed_reads.at(report.cursor.generation);
        let mut last_read = report.clone();
        last_read.events.clear();
        self.last_read = Some(last_read);
        self.feed_reads.key_awaited = report
            .events
            .iter()
            .any(|event| matches!(event, AppEvent::ListingWaitsForKey));
        self.feed_reads.short = if report.held_cursor.is_none() || self.feed_reads.key_awaited {
            self.feed_reads.short.saturating_add(1)
        } else {
            0
        };
        let listing_owed = self.app.listing_owed().await?;
        self.feed_reads.all_read = read_to_feed_end(&report, listing_owed);
        if self.feed_reads.all_read && (self.own_record_read_owed || self.app.reconcile_mode()) {
            self.feed_reads.at_end = self.senders_all_asked();
            // Such a read took any newer record of the app's (Dispatch spec 4.2), whoever's
            // messages wait.
            self.own_record_read_owed = false;
        }
        // Taken from the read itself, before any later step of this receive can finish the
        // client's listing (`Paykit::list_records`) and with it the only mark of what the read
        // skipped (`Paykit::mark_lists_behind_if_untold`). Neither step above lists.
        Box::pin(self.mark_lists_behind_if_untold(&report, listing_owed)).await?;
        // A deny change or gap the read told takes effect before the sends that follow it.
        on_heap(|| self.take_learned_lists()).await?;
        self.feed_reads.listed |= report.held_cursor.is_some() && !listing_owed;
        // A successful call can stop while keys or a listing wait, before any page.
        // Only a page's verdict under the confirmed current identity opens outgoing work.
        if report.held_cursor.is_some() && self.app.identity_confirmed_at().is_some() {
            self.feed_reads.first_read_done = true;
        }
        Ok(ReadResult {
            report,
            paused_before,
            keys_held_before,
            first_listing,
            blocks_after_read: first_read,
            accepts_deferred,
            for_record_edit,
        })
    }

    /// Finish a first read made for an explicit block, keeping its report for the host.
    pub(crate) async fn finish_first_read(&mut self, read: ReadResult) -> Result<()> {
        let summary = on_heap(|| self.after_read(read, None, None)).await?;
        self.remember_read(summary);
        Ok(())
    }

    /// Count proposals against this completed client read before combining its events with
    /// any earlier report the host has yet to collect.
    pub(crate) async fn own_pending_count(
        &mut self,
        peer: &[u8; 32],
    ) -> Result<std::result::Result<usize, crate::Refusal>> {
        // The read and the passes after it share one answer of the method per proof, as in
        // a receive.
        let _answers = self.begin_read_answers();
        let reads = self.reads_apart();
        let read = Box::pin(async {
            let read = Box::pin(self.read_before_effects(None, None)).await?;
            Box::pin(self.after_read(read, None, None)).await
        })
        .await;
        self.reading = reads;
        let summary = read?;
        let report = summary
            .records_unlisted
            .is_none()
            .then_some(&summary.report);
        let count = Box::pin(self.pending_count(report, peer, true)).await;
        self.remember_read(summary);
        count
    }

    pub(crate) fn remember_read(&mut self, summary: ReceiveSummary) {
        self.kept_reads_for_record_edit_only = false;
        self.first_read_summary = Some(Box::new(match self.first_read_summary.take() {
            Some(earlier) => summary.after(*earlier),
            None => summary,
        }));
    }

    /// Run the SDK's recovery work after the client's read and any explicit block. `shown` is
    /// given the events the host is shown ([`Paykit::shown_events`]), also when a later step
    /// fails.
    async fn after_read(
        &mut self,
        read: ReadResult,
        calls: Option<&WaitingCalls>,
        shown: Option<&mut Option<Vec<AppEvent>>>,
    ) -> Result<ReceiveSummary> {
        // Every pass after a read asks the method once per proof and files the proofs kept
        // with no record yet, whichever call made the read: a receive, which keeps its
        // answers already, a block's first read or an Allowance proposal's count.
        let _answers = self.begin_read_answers();
        let summary = on_heap(|| self.after_read_steps(read, calls, shown)).await?;
        self.reads_on = summary.report.more && !summary.report.stopped;
        Ok(summary.with_record_latch(self.own_record_unknown))
    }

    /// Mark this app's copy of the lists behind the client's (`lf`) when the read that gave
    /// `report` may have left untold a deny list gap or change the client owes this app,
    /// which reads the lists, as after a read of the lists the host made through the client:
    /// a stored request is then judged only on the lists read again (Paykit spec 8.1, "When
    /// it is judged"; `open_requests.rs`).
    ///
    /// The client tells what it owes about the lists only on a read that goes past its
    /// listing and its owed calls: not on one that stopped (an owed call or the gap held, or
    /// the app no longer current here), nor on one whose listing is unfinished or waits for a
    /// scope key, which leaves a listing owed and the read unstopped. The client keeps no
    /// public mark of an owed gap, so these two are what is known, and only right after the
    /// read: a listing this app finishes later in the receive settles the owed listing and
    /// leaves the gap untold until the next read. A read that returned an error gives no
    /// report, and no stored request is judged on it.
    async fn mark_lists_behind_if_untold(
        &mut self,
        report: &ReceiveReport,
        listing_owed: bool,
    ) -> Result<()> {
        if crate::receive::reads_lists(self.app.cert().scopes()) && (report.stopped || listing_owed)
        {
            self.local_put(key::FLAGGED_BEHIND, &true).await?;
        }
        Ok(())
    }

    /// The steps of [`Paykit::after_read`].
    async fn after_read_steps(
        &mut self,
        read: ReadResult,
        calls: Option<&WaitingCalls>,
        shown: Option<&mut Option<Vec<AppEvent>>>,
    ) -> Result<ReceiveSummary> {
        let ReadResult {
            mut report,
            paused_before,
            keys_held_before,
            first_listing,
            blocks_after_read,
            accepts_deferred,
            for_record_edit,
        } = read;
        // The data epochs the entries the client stores for a key wait for, as its report
        // names them at every read while any waits.
        let key_epochs_awaited = key_epochs_awaited(&report.events);
        // The duty events kept, listed once, right after the read: a listing hands every
        // kept duty event to the host, so one made later in this receive would hand over,
        // in no report, those the steps below raise, such as a listing's.
        let duties = Box::pin(self.app.unacknowledged_events()).await?;
        let account_gone =
            account_gone(&report.events) || (report.stopped && account_gone(&duties));
        self.read_stopped = report.stopped;
        // The duty events about stored entries and divergent records are taken before
        // anything returns, so that once the host acknowledges what this report showed, or
        // what it had listed before, none is lost: only the SDK's own marks and notes are kept
        // here, and nothing is written at the Dispatch (`stored.rs`, `divergent.rs`).
        on_heap(|| self.take_stored_events(&duties)).await?;
        report.events = on_heap(|| self.shown_events(report.events)).await?;
        if let Some(shown) = shown {
            *shown = Some(report.events.clone());
        }
        // Again after the read, at the service time it verified, before anything decides a
        // held message and before any return below, so every receive that read gives up
        // what is past its deadline (`Paykit::give_up_expired_held`), even when the read
        // stopped early for a missing scope key or an owed call (Paykit spec 7.2, 9). A
        // stopped wallet (account gone, alarm, removal, or recovery required) gives up
        // nothing and leaves the report to tell the host.
        if !account_gone && self.app.alarm().is_none() && self.app.recovery_required().is_none() {
            if let Err(error) = on_heap(|| self.give_up_expired_held()).await {
                if !report.stopped || !client_stopped(&error) {
                    return Err(error);
                }
            }
        }
        if account_gone {
            // Nothing more is read or written there: the summary tells the host.
            let divergent = on_heap(|| self.newly_paused(&paused_before)).await?;
            return Ok(ReceiveSummary {
                report,
                account_gone,
                held_messages: on_heap(|| self.held_messages_now((0, 0))).await,
                divergent,
                ..ReceiveSummary::default()
            });
        }
        self.refresh_own()?;
        on_heap(|| self.note_service_time()).await?;
        // A recovery notice holds own writes. Return the client's report before upkeep
        // can try a held write. A restore or a kept floor batch also defers that work. A
        // paused app writes nothing more: the report of the read that found another copy of
        // it is the one that tells the host (Dispatch spec 3.6).
        if self.app.recovery_required().is_some()
            || self.app.pause().is_some()
            || self.first_read_pending()
            || self.floor_write_is_kept().await?
        {
            return Ok(ReceiveSummary {
                applied: applied(&report),
                report,
                held_messages: on_heap(|| self.held_messages_now((0, 0))).await,
                records_unlisted: self
                    .unlisted()
                    .await?
                    .map(|_| crate::hold::unlisted().to_string()),
                scope_keys_awaited: self.scope_keys_awaited().await?.is_some()
                    || !key_epochs_awaited.is_empty(),
                key_epochs_awaited,
                divergent: self.newly_paused(&paused_before).await?,
                ..ReceiveSummary::default()
            });
        }
        if on_heap(|| self.take_restore_verdict()).await? {
            on_heap(|| self.refresh_lists_when_due()).await?;
        }
        // Restore-held blocks go before the other outgoing work, after the first page.
        if blocks_after_read {
            on_heap(|| self.send_own_blocks_again()).await?;
        }
        // A restore's listing may need several reads. Clear its mark only when the client
        // finishes the listing with the required scope keys.
        let mut app_record_owed = None;
        // A read the first edit of the record makes after a load signs no record from the
        // copy held before a read has reached the end of the feed: its upkeep waits for the
        // edit's read that gets there (`crate::own_record`, Dispatch spec 4.2). A host's
        // receive runs it whenever its read didn't stop.
        let upkeep_tried = !report.stopped && !(for_record_edit && self.own_record_read_owed);
        if !report.stopped {
            on_heap(|| self.records_listed(keys_held_before, first_listing)).await?;
            // A restore's hold, and that of a `missed` item whose end isn't known, hold every
            // open request until a read completes, which sets their bound (`hold.rs`). A read
            // can end well without reaching a page, while a listing waits: the service time
            // verified may then be one from before it, so it sets none.
            if report.held_cursor.is_some() {
                on_heap(|| self.bound_holds(report.cursor.generation)).await?;
            }
        }
        if upkeep_tried {
            // The `accepts` this receive left for after its read (`Paykit::read_before_effects`),
            // whether deferred for a record edit's read or for a restore's first read.
            if accepts_deferred {
                on_heap(|| self.align_accepts()).await?;
            }
            // The app record's upkeep: none of the steps below depends on it, so a failure
            // that is the publisher's own leaves the record owed and is told in the summary
            // once they have run; a wallet-wide stop still ends the receive here (Paykit
            // spec 4, `Paykit::tend_own_record_at_receive`).
            app_record_owed = on_heap(|| self.tend_own_record_at_receive()).await?;
        }
        // A certificate the read took, any other than the one the records were listed under,
        // a narrower one included: they are listed now, or stay unlisted for the next
        // receive or write (`Paykit::list_under_new_cert`).
        let (records_unlisted, mut listing) = on_heap(|| self.list_under_new_cert()).await?;
        // A `missed` item this read took waits for its read of the lists, whether or not its
        // raise can be written and whatever the app's scopes: it is made now, its records listed,
        // before any ask (Paykit wire 5.6, Raising).
        if on_heap(|| self.missed_widening_unread()).await? {
            on_heap(|| self.refresh_lists_when_due()).await?;
        }
        let pending_read = records_unlisted.is_none().then_some(&report);
        let keys = on_heap(|| self.scope_keys_awaited()).await?;
        // A proof of a payment without a request kept over a divergent record that is gone is
        // a waiting proof from here on (`divergent.rs`), before anything opens a record below,
        // unless the payer's side waits, as for the steps that open one. With nothing kept
        // over a divergent record, the step that writes what is has nothing to do: a message
        // moved over one in between waits for the user's confirmation.
        let mut kept_over = true;
        if !on_heap(|| self.payer_waits(keys)).await? {
            kept_over = on_heap(|| self.file_proofs_of_gone_records()).await?;
        }
        // The entries the client stored for good: their messages, kept above, written into
        // their records as room frees (`stored.rs`), unless the payer's side waits for its
        // scope keys or its listing, as for the payees' cancellations below.
        if !on_heap(|| self.payer_waits(keys)).await? {
            on_heap(|| self.place_stored(pending_read)).await?;
        }
        // The Allowance answers the read kept go into their records next, in the order their
        // inbox accepted them, after the stored entries noted above, so an earlier answer
        // whose write the Dispatch refused is seen first (`allowances.rs`).
        on_heap(|| self.recover_pending_replies()).await?;
        on_heap(|| self.place_kept_allowance_responses(pending_read)).await?;
        // The payees' cancellations the read kept go into their records, as later writes of
        // this app's own (Paykit spec 8.1), unless the payer's side waits for its scope keys:
        // they build on request records the copy may lack, and stay kept meanwhile.
        if !on_heap(|| self.payer_waits(keys)).await? {
            on_heap(|| self.place_kept_cancellations()).await?;
            on_heap(|| self.record_ledger_outcomes()).await?;
        }
        // Ask for replies dropped for a bound and entries dropped unverified as soon as
        // the sender's holds and mark cadence allow. Forget the pairs a block's marks
        // counted first, so their asks may go
        // (`marks.rs`). Before them, the notices of lost messages owed on block marks the
        // receive steps dropped for the bound are settled from the outbox's answer, which
        // only this side of the read can make (`marks::LostOwed`).
        on_heap(|| self.settle_lost_owed()).await?;
        on_heap(|| self.forget_blocked_pairs()).await?;
        // The markers of batches the client no longer keeps go (`stored.rs`): a proof whose
        // opening batch the read dropped is then judged again below, as any.
        on_heap(|| self.sweep_batch_markers()).await?;
        // A higher floor or a divergence the reads showed is kept (`crate::floor`). The
        // payer's records opened before this app held the block floor they fall under carry
        // `manual_only` from now on, unless the payer's side waits.
        on_heap(|| self.update_listing(&mut listing)).await?;
        on_heap(|| self.keep_held_floor_listed(Some(&listing))).await?;
        // The records opened in this read are checked against the floor as the read left it:
        // one opened while the floor needed rewriting counts as dated before it (Paykit wire
        // 5.6, Rewriting the floor). Then a floor that needs rewriting is written again; that
        // write, as every own write over a floor that needs rewriting, settles the records
        // still waiting for their check as dated before it (`crate::floor`).
        let payer_waits = on_heap(|| self.payer_waits(keys)).await?;
        if !payer_waits {
            on_heap(|| self.sweep_floor()).await?;
        }
        on_heap(|| self.rewrite_floor()).await?;
        // The replies and period details kept for requests whose record wasn't held yet,
        // unless the payer's side waits (`Paykit::payer_waits`), as above; each record they
        // go into that is absent while its side isn't listed waits on its own. The proofs
        // of payments without a request that may open their records open first. The
        // messages kept over divergent records whose user has confirmed them, a list to its
        // held list, are placed next (`divergent.rs`).
        if !payer_waits {
            on_heap(|| self.place_kept_replies()).await?;
            if kept_over {
                on_heap(|| self.place_divergent_writes()).await?;
            }
        }
        // Only then a pool of kept replies over its bounds comes back within them, so no
        // reply that goes into its record in this receive is dropped for them, and what was
        // dropped is asked for in this receive (Paykit spec 8.1, "Replies before their
        // record").
        on_heap(|| self.keep_replies_in_bounds()).await?;
        let mut resend_refused = None;
        let marked = on_heap(|| self.ask_on_marks(&mut resend_refused)).await?;
        // Lists held over a `payment_lists` record that didn't read, once it reads.
        on_heap(|| self.place_held_lists()).await?;
        // The counterparties' Allowance ends kept as stops go into their records, with their
        // executor notices, and the consent list drops every Allowance seen ended, rejected or
        // conflicted (Paykit spec 8.3). After a `missed` item, every Allowance on it is to be confirmed
        // again, as after a restore. An executor notice's target goes once its notice has.
        on_heap(|| self.update_listing(&mut listing)).await?;
        // The user's ends not recorded yet go first, so a counterparty's end is placed over a
        // record that shows them.
        on_heap(|| self.finish_users_ends()).await?;
        on_heap(|| self.place_allowance_stops(&listing)).await?;
        on_heap(|| self.send_owed_ends()).await?;
        on_heap(|| self.send_cancellations_again()).await?;
        on_heap(|| self.confirm_consents_again()).await?;
        on_heap(|| self.sweep_consents()).await?;
        on_heap(|| self.sweep_notice_targets()).await?;
        let applied = applied(&report);
        on_heap(|| self.repair_settlement_buckets()).await?;
        let answered = on_heap(|| self.answer_kept_resends()).await?;
        // Held messages are decided once Paykit's own first read is complete, after this
        // read's stops are placed, so a counterparty's stop it brought counts (Paykit spec
        // 7.2). The gate is the one predicate every decision goes through.
        let mut decided = (0, 0);
        on_heap(|| self.update_listing(&mut listing)).await?;
        if self.held_decisions_open(&report, &listing) {
            decided = on_heap(|| self.decide_held_messages(&report)).await?;
            // By then a proof a restore held is sent or withdrawn. One that can't be signed or
            // queued now waits for the next receive.
            if let Err(error) = on_heap(|| self.send_removed_apps_proofs()).await {
                crate::pay::unless_stop(error)?;
            }
        }
        // Open records resolve re-send requests and locally held answers. After a restore,
        // signed records also identify outgoing messages whose outcome the host must check.
        on_heap(|| self.update_listing(&mut listing)).await?;
        if listing.unlisted(self.app.cert()).is_none()
            && on_heap(|| self.scope_keys_awaited()).await?.is_none()
        {
            on_heap(|| self.queue_restore_asks()).await?;
            // A stop held in the outbox past its 30 days is never sent (Paykit spec 8.1).
            on_heap(|| self.give_up_expired_stops()).await?;
            on_heap(|| self.queue_own_again()).await?;
            on_heap(|| self.note_imported_receipt_batches()).await?;
        }
        let asked = on_heap(|| self.send_asks(&mut resend_refused)).await?;
        // After every read of this receive, the last of which may have written the raise.
        on_heap(|| self.settle_raise_waiting()).await?;
        on_heap(|| self.retire_end_origins()).await?;
        // A confirmed mark goes once its record's view isn't divergent any more, after this
        // read's events were taken.
        on_heap(|| self.end_confirmed_marks()).await?;
        let divergent = on_heap(|| self.newly_paused(&paused_before)).await?;
        // Lists left for a call that waits: the host reads on at once for them, though the feed
        // may be read to its end, which `Paykit::feed_reads` says on its own.
        report.more |= on_heap(|| self.tend_private_lists(Some(&report), calls)).await?;
        on_heap(|| self.tend_contact_asks()).await;
        Ok(ReceiveSummary {
            report,
            applied,
            held_messages: on_heap(|| self.held_messages_now(decided)).await,
            resends: answered.saturating_add(asked).saturating_add(marked),
            resend_refused,
            records_unlisted,
            scope_keys_awaited: keys.is_some() || !key_epochs_awaited.is_empty(),
            key_epochs_awaited,
            account_gone: false,
            divergent,
            app_record_owed,
            upkeep_tried,
        })
    }

    /// The held messages for the summary a receive returns: what this receive released
    /// and withdrawn, best effort, and those still held now, `None` when the client can't
    /// list them (Paykit spec 7.2).
    async fn held_messages_now(&self, (released, withdrawn): (u32, u32)) -> HeldMessages {
        HeldMessages {
            released,
            withdrawn,
            still_held: self.still_held().await.ok().flatten(),
        }
    }

    /// Have every queued message tried once (Dispatch spec 11). This is what sends the Private
    /// Payment Lists a receive queued. It asks no contact's server: the messages go with the
    /// steps the host makes next ([`Paykit::work_due`]). One that can't be delivered then, as
    /// its recipient can't be reached, stays queued for a later flush, and
    /// [`Paykit::message_delivery`] says so. While a recipient's Dispatch asked for a wait
    /// (`429 rate_limited`), the messages to them stay queued without a try: the first flush or
    /// [`Paykit::receive`] after it has them sent.
    ///
    /// Call it before the app stops reading, as when it goes to the background: once nothing
    /// is left to send, the cursor move the reads deferred goes too (Dispatch spec 8.2).
    ///
    /// # Errors
    ///
    /// The client's errors.
    pub async fn flush(&mut self) -> Result<()> {
        let _delivery = self.delivery_operation();
        self.lists_read_this_pass = false;
        // A flush is a pass of its own, with or without a read.
        self.raise_tried_in_read = false;
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        on_heap(|| self.refresh_lists_when_due()).await?;
        on_heap(|| self.note_service_time()).await?;
        // A flush whose first read leaves held messages makes one more receive, so they are
        // decided as every receive decides them: through the one gate, after the read's
        // stops are placed (Paykit spec 7.2). Its summary is kept for the next receive. A
        // summary kept only from the reads before an edit of the record came from receives
        // that decided them already.
        if self.first_read_summary.is_some()
            && !self.kept_reads_for_record_edit_only
            && self.still_held().await? != Some(0)
        {
            let summary = on_heap(|| self.receive(None)).await?;
            self.remember_read(summary);
        }
        self.send_outbox().await?;
        on_heap(|| self.tend_contact_asks()).await;
        // Flushing can settle a kept deletion. Its signed reply can leave only
        // once Paykit has verified the applied operation and its service result.
        on_heap(|| self.recover_pending_replies()).await?;
        self.sends.moves_cursor = true;
        self.move_cursor().await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use paykit_lib::AttemptId;
    use pubky_dispatch_client::app::{
        AppEnv, AppEvent, EventId, HeldCursor, JoinRequest, UserConfirmed,
    };

    use super::{Paykit, PaykitBackup, PaykitConfig, ReceiveSummary};
    use crate::pay::{PayOptions, UnrequestedPayment};
    use crate::rail::Rail;
    use crate::receipts::{ReceiptDetails, ReceiptsOf};
    use crate::reconcile::Resolution;
    use crate::requests::{RequestDraft, RequestRef};
    use crate::resend::ResendSelection;
    use crate::timer::Timer;

    /// A read whose summary says `owed`, having tried the app record's upkeep or not.
    fn upkeep_read(owed: Option<&str>, tried: bool) -> ReceiveSummary {
        ReceiveSummary {
            app_record_owed: owed.map(String::from),
            upkeep_tried: tried,
            ..ReceiveSummary::default()
        }
    }

    #[test]
    fn test_receive_summary_keeps_the_app_record_owed_past_a_read_that_skipped_the_upkeep() {
        // A first read made for an outgoing call reported the record owed; the next read
        // stopped or returned early, skipping the upkeep: the host is still told.
        let both = upkeep_read(None, false).after(upkeep_read(Some("earlier"), true));
        assert_eq!(both.app_record_owed.as_deref(), Some("earlier"));
        // And a later read that skipped it too keeps it again.
        let all = upkeep_read(None, false).after(both);
        assert_eq!(all.app_record_owed.as_deref(), Some("earlier"));
    }

    #[test]
    fn test_receive_summary_reports_the_record_owed_while_its_last_write_is_unknown() {
        // A read that skipped the upkeep while the latch is set still tells the host.
        let skipped = upkeep_read(None, false).with_record_latch(true);
        assert_eq!(
            skipped.app_record_owed.as_deref(),
            Some(crate::own_record::OWED_UNTIL_LOADED)
        );
        // And it is the latest word: an earlier, older reason gives way to it.
        let both = skipped.after(upkeep_read(Some("earlier"), true));
        assert_eq!(
            both.app_record_owed.as_deref(),
            Some(crate::own_record::OWED_UNTIL_LOADED)
        );
        // A read that tried the upkeep keeps its own outcome, and without the latch nothing
        // changes.
        let tried = upkeep_read(Some("tried"), true).with_record_latch(true);
        assert_eq!(tried.app_record_owed.as_deref(), Some("tried"));
        assert_eq!(
            upkeep_read(None, false)
                .with_record_latch(false)
                .app_record_owed,
            None
        );
    }

    #[test]
    fn test_receive_summary_clears_the_app_record_owed_after_an_upkeep_that_went_through() {
        // The later read tried the upkeep: its outcome is the latest, so one that went
        // through clears the earlier reason, and one that failed gives its own.
        let both = upkeep_read(None, true).after(upkeep_read(Some("earlier"), true));
        assert_eq!(both.app_record_owed, None);
        let both = upkeep_read(Some("later"), true).after(upkeep_read(Some("earlier"), true));
        assert_eq!(both.app_record_owed.as_deref(), Some("later"));
    }

    fn assert_send<T: Send>(_: &T) {}

    fn assert_send_sync<T: Send + Sync>() {}

    /// Every public async call's future is `Send`, so a host on a multi-threaded runtime
    /// can spawn it. Only compiled: the futures are made and dropped, never polled.
    #[allow(clippy::too_many_arguments)]
    fn public_futures_are_send(
        wallet: &mut Paykit,
        env: AppEnv,
        config: PaykitConfig,
        join: JoinRequest,
        backup: &PaykitBackup,
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
        confirmed: UserConfirmed,
        attempt: AttemptId,
        resolution: Resolution,
        draft: RequestDraft,
        payment: UnrequestedPayment,
        shown: crate::DivergentRecord,
        held: crate::HeldRequest,
        role: crate::AllowanceRole,
        terms: paykit_lib::allowances::AllowanceTerms,
        details: paykit_lib::bodies::PeriodDetails,
    ) {
        let key = [0; 32];
        let request = RequestRef {
            payee: key,
            request_hash: key,
        };
        assert_send(&Paykit::join(
            env.clone(),
            config.clone(),
            join,
            Arc::clone(&rail),
            Arc::clone(&timer),
        ));
        assert_send(&Paykit::load(
            env.clone(),
            config.clone(),
            [0; 16],
            Arc::clone(&rail),
            Arc::clone(&timer),
        ));
        assert_send(&Paykit::restore(env, config, backup, rail, timer));
        assert_send(&wallet.backup());
        assert_send(&wallet.receive(None));
        assert_send(&wallet.unacknowledged_events());
        let through = EventId::from_bytes(&[0; 24]).unwrap();
        assert_send(&wallet.acknowledge_events(through));
        assert_send(&wallet.flush());
        assert_send(&wallet.public_endpoints(&key, Some(confirmed)));
        assert_send(&wallet.set_public_endpoints(std::collections::BTreeMap::new(), None));
        let endpoint = paykit_lib::PaymentEndpointIdentifier::new("btc-lightning-bolt12").unwrap();
        let payload = paykit_lib::PaymentEndpointPayload::new("lno1tips").unwrap();
        assert_send(&wallet.set_public_endpoint(endpoint.clone(), payload));
        assert_send(&wallet.remove_public_endpoint(&endpoint));
        assert_send(&wallet.update_own_record());
        assert_send(&wallet.reconcile());
        assert_send(&wallet.resolve_attempt(&key, attempt, resolution, confirmed));
        assert_send(&wallet.finish_reconcile());
        assert_send(&wallet.request_resend(key, ResendSelection::default()));
        assert_send(&wallet.held_lists());
        let held_list = crate::HeldList {
            payee: key,
            app_id: [0; 16],
            version: paykit_lib::ListVersion::new(1, 1).unwrap(),
            msg_id: String::new(),
        };
        assert_send(&wallet.confirm_held_list(&held_list, confirmed));
        assert_send(&wallet.publish_list_to(key, std::collections::BTreeMap::new()));
        assert_send(&wallet.withdraw_list_from(key));
        assert_send(&wallet.queue_list(crate::ListCall::Withdraw { recipient: key }));
        assert_send(&wallet.peers_turn(&mut crate::PeersCall::keep(&[key])));
        assert_send(&wallet.lists_turn(&mut crate::ListsCall::new([])));
        let unknown = crate::UnknownListDelivery {
            recipient: key,
            version: paykit_lib::ListVersion::new(1, 1).unwrap(),
            msg_id: String::new(),
            withdrawal: true,
            payable_until_ms: None,
        };
        assert_send(&wallet.send_list_again(&unknown, confirmed));
        assert_send(&wallet.lists_waiting_to_send_again());
        assert_send(&wallet.lists_waiting_for_endpoints());
        assert_send(&wallet.spam_count(&key));
        assert_send(&wallet.send_request(key, draft));
        assert_send(&wallet.message_delivery(""));
        assert_send(&wallet.retry_delivery(""));
        assert_send(&wallet.payee_activity());
        assert_send(&wallet.verify_payment(&key));
        assert_send(&wallet.confirm_payment(&key));
        assert_send(&wallet.confirm_payment_with(&key, ReceiptDetails::default()));
        assert_send(&wallet.cancel_sent_request(&key, None));
        assert_send(&wallet.requests());
        assert_send(&wallet.request(&request));
        assert_send(&wallet.reject_request(&request, None));
        assert_send(&wallet.cancel_request(&request, None));
        assert_send(&wallet.pay_request(&request, PayOptions::default()));
        assert_send(&wallet.request_destination_preview(&request, PayOptions::default()));
        assert_send(&wallet.period_destination_preview(
            &request,
            &details.billing_period,
            PayOptions::default(),
        ));
        assert_send(&wallet.contact_destination_preview(&payment));
        assert_send(&wallet.pay_without_request(payment));
        assert_send(&wallet.payments());
        assert_send(&wallet.payment(&attempt));
        assert_send(&wallet.repair_activity_record(&attempt));
        assert_send(&wallet.resume_payments());
        assert_send(&wallet.block(&key));
        assert_send(&wallet.unblock(&key));
        assert_send(&wallet.confirm_possibly_cancelled(&request, &held, confirmed));
        assert_send(&wallet.notices());
        assert_send(&wallet.acknowledge_notice(""));
        assert_send(&wallet.receipts(ReceiptsOf::All));
        assert_send(&wallet.divergent_records());
        assert_send(&wallet.confirm_divergent(&shown, confirmed));
        assert_send(&wallet.propose_allowance(key, role, terms));
        assert_send(&wallet.accept_allowance(&key));
        assert_send(&wallet.reject_allowance(&key));
        assert_send(&wallet.end_allowance(&key));
        assert_send(&wallet.allowances());
        assert_send(&wallet.allowance(&key));
        assert_send(&wallet.accept_subscription(&request));
        assert_send(
            &wallet.accept_subscription_with(&request, crate::requests::AcceptOptions::default()),
        );
        assert_send(&wallet.send_period_details(&key, details));
    }

    #[test]
    fn test_paykit_futures_are_send() {
        assert_send_sync::<Paykit>();
        let _ = public_futures_are_send;
    }

    #[test]
    fn test_receive_summary_keeps_the_implicit_read_before_the_later_one() {
        let mut earlier = ReceiveSummary::default();
        earlier.report.events.push(AppEvent::RenewalSeen);
        earlier.report.held_cursor = Some(HeldCursor::Clean);
        earlier.applied.push("first".into());
        earlier.resends = 2;
        earlier.key_epochs_awaited = vec![3, 5];
        let mut later = ReceiveSummary::default();
        later.report.events.push(AppEvent::FullBundleRequested);
        later.applied.push("second".into());
        later.resends = 3;
        later.key_epochs_awaited = vec![4, 5];
        let merged = later.after(earlier);
        assert_eq!(
            merged.report.events,
            [AppEvent::RenewalSeen, AppEvent::FullBundleRequested]
        );
        assert_eq!(merged.report.held_cursor, Some(HeldCursor::Clean));
        assert_eq!(merged.applied, ["first", "second"]);
        assert_eq!(merged.resends, 5);
        assert_eq!(merged.key_epochs_awaited, [3, 4, 5]);
        assert!(merged.scope_keys_awaited);
    }

    #[test]
    fn test_receive_summary_keeps_the_worse_held_cursor() {
        let ahead = HeldCursor::Ahead {
            held: 9,
            position: 4,
        };
        for (first, second, expected) in [
            (Some(HeldCursor::Clean), Some(ahead), Some(ahead)),
            (Some(ahead), Some(HeldCursor::Unknown), Some(ahead)),
            (
                Some(HeldCursor::Clean),
                Some(HeldCursor::Unknown),
                Some(HeldCursor::Unknown),
            ),
            (
                Some(HeldCursor::Unknown),
                Some(HeldCursor::Clean),
                Some(HeldCursor::Unknown),
            ),
            (None, Some(HeldCursor::Clean), Some(HeldCursor::Clean)),
            (None, None, None),
        ] {
            let mut earlier = ReceiveSummary::default();
            earlier.report.held_cursor = first;
            let mut later = ReceiveSummary::default();
            later.report.held_cursor = second;
            assert_eq!(later.after(earlier).report.held_cursor, expected);
        }
    }
}
