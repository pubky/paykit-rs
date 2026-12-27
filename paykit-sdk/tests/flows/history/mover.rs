//! An own app that moves records to the Homeserver, made by hand on the scripted Dispatch and
//! Homeserver: each write of a move is a call of its own, so a test can stop after any of them,
//! put something between two, and get one wrong.
//!
//! A move writes a file of the records, an index page that names it and a root that names the
//! pages, reads all of them back, writes the history record, and deletes the records at the
//! versions it read: each only once the service's own time says it is old enough, and only while
//! the history record is still the one it wrote.

use std::sync::Arc;

use paykit_lib::bodies::PaymentRequest;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::Body;
use paykit_sdk::Paykit;
use pubky_dispatch_client::app::RecordTarget;
use pubky_dispatch_client::testing::{
    AppSpec, ScriptError, ScriptedDispatch, TestHomeserver, TestSigner,
};
use pubky_dispatch_core::chain::TransitionProof;
use pubky_dispatch_core::enc::unb64_array;
use pubky_dispatch_core::ident::NamingKey;
use pubky_dispatch_core::keys::AppKeys;
use pubky_dispatch_core::ops::{Condition, IdInputs, OpKind, RecordPut, RecordVersion};
use pubky_dispatch_core::records::{AppRecord, AppRecordBody, DAY_MS};
use pubky_dispatch_core::sealed::{RecordValue, SealedValue};
use pubky_dispatch_core::time::rfc3339;
use serde_json::Value;

use super::format::{self, InFile, Kind, Listed, Name, Root, Side};
use crate::common::World;

/// How far back a record's date, its deadlines and its last write have to be before it moves: 30
/// days, and 10 minutes for two services whose clocks differ.
pub(super) const MOVES_AFTER_MS: u64 = 30 * DAY_MS + 10 * 60_000;

/// The app that moves, with what it needs of the identity's keys.
pub(super) struct Mover {
    /// The Dispatch it writes to.
    dispatch: Arc<ScriptedDispatch>,
    homeserver: Arc<TestHomeserver>,
    keys: AppKeys,
    own: [u8; 32],
    side: Side,
    naming: NamingKey,
    epoch: u64,
    scope_key: [u8; 32],
}

/// A record to move: its key, and the later of its date and the end of its deadlines.
pub(super) type Dated = ([u8; 32], u64);

/// A record as a move read it.
#[derive(Clone)]
struct Moving {
    record: InFile,
    version: RecordVersion,
    /// The service time before which its delete is refused.
    from_ms: u64,
}

/// What a move began with: the records and the history record as they were then.
#[derive(Clone)]
pub(super) struct Begun {
    records: Vec<Moving>,
    /// The roots the new one joins: the one the history record names, and any other the test
    /// gives.
    pub(super) roots: Vec<Name>,
    history: RecordVersion,
}

/// A record as the Dispatch holds it.
struct Held {
    version: RecordVersion,
    /// Its value, `None` for a delete.
    value: Option<Vec<u8>>,
    /// The service time of the write, `None` where nothing dates it.
    written_ms: Option<u64>,
    blinded_key: [u8; 32],
}

/// A record's value as a file has it.
pub(super) fn json(value: &[u8]) -> Value {
    serde_json::from_slice(value).unwrap()
}

impl Held {
    /// The service time from which a record dated `date_ms` may be deleted at this write. The
    /// date alone counts where nothing dates the write.
    fn goes_from_ms(&self, date_ms: u64) -> u64 {
        self.written_ms.unwrap_or_default().max(date_ms) + MOVES_AFTER_MS
    }
}

impl Mover {
    /// `name` joins `signer`'s identity as an own app that moves the records of `side`. It takes
    /// the identity's keys from `reader`, an own app with the same scope.
    pub(super) fn join(
        w: &World,
        signer: &TestSigner,
        name: &str,
        side: Side,
        reader: &Paykit,
    ) -> Self {
        let keys = signer.identity().app_keys(name);
        let scope = side.scope();
        signer
            .register_app(&keys, &AppSpec::new(&[scope.as_str()]))
            .unwrap();
        let epoch = reader.app().data_epoch();
        Self {
            dispatch: Arc::clone(signer.dispatch()),
            homeserver: Arc::clone(&w.homeserver),
            keys,
            own: reader.identity(),
            naming: reader.app().naming_key().clone(),
            epoch,
            scope_key: reader.app().scope_key(epoch, &scope).unwrap(),
            side,
        }
    }

    /// It uses `next` from now on, the service after a provider loss, and brings its app record as
    /// every app does in its first call there.
    pub(super) fn goes_on_at(&mut self, next: Arc<ScriptedDispatch>, now_ms: u64) {
        let cert = self.dispatch.app(&self.app_id()).cert.unwrap();
        let body = AppRecordBody::new(&cert, Vec::new(), now_ms);
        let record = AppRecord::sign(&self.keys, body).unwrap();
        let record = record.signed().clone();
        next.app_op(&self.keys, OpKind::AppPut { record }).unwrap();
        self.dispatch = next;
    }

    /// The user's identity.
    pub(super) fn own(&self) -> [u8; 32] {
        self.own
    }

    /// The side whose records it moves.
    pub(super) fn side(&self) -> &Side {
        &self.side
    }

    /// Its App ID.
    pub(super) fn app_id(&self) -> [u8; 16] {
        self.keys.app_id_bytes()
    }

    /// The key of the history record.
    pub(super) fn history_key(&self) -> [u8; 32] {
        self.key_of(&self.side.history(&self.own))
    }

    /// The key of the activity record at `natural`.
    pub(super) fn key(&self, natural: &[u8]) -> [u8; 32] {
        self.key_of(&self.side.record(natural))
    }

    fn key_of(&self, target: &RecordTarget) -> [u8; 32] {
        let collection = self.collection(&target.collection.name);
        self.naming
            .record_key(&collection, &target.natural_key, &target.collection.policy)
            .unwrap()
    }

    fn collection(&self, name: &str) -> [u8; 32] {
        pubky_dispatch_core::ident::collection_id(&self.own, &self.naming, name)
    }

    /// The record at `key` as the Dispatch holds it.
    fn held(&self, key: &[u8; 32]) -> Option<Held> {
        let held = self.dispatch.record(key)?;
        let op: Value = serde_json::from_slice(&held.op.body_bytes().unwrap()).unwrap();
        let sealed: SealedValue = serde_json::from_value(op["value_sealed"].clone()).unwrap();
        let value = match sealed.open(&self.scope_key, &self.own, key).unwrap() {
            RecordValue::Json(json) => Some(json),
            RecordValue::Delete => None,
        };
        let written_ms = held.proof.as_ref().map(|proof| {
            let proof = TransitionProof::peek(proof).unwrap();
            proof.envelope().server_time
        });
        let blinded_key = op["id_inputs"]["blinded_key"].as_str().unwrap();
        Some(Held {
            version: held.state.version,
            value,
            written_ms,
            blinded_key: unb64_array(blinded_key).unwrap(),
        })
    }

    /// The version of the record at `key`, `NONE` where the Dispatch holds nothing.
    pub(super) fn version(&self, key: &[u8; 32]) -> RecordVersion {
        self.held(key)
            .map_or(RecordVersion::NONE, |held| held.version)
    }

    /// The value of the record at `key`, `None` where there is no record or a delete.
    pub(super) fn value(&self, key: &[u8; 32]) -> Option<Vec<u8>> {
        self.held(key)?.value
    }

    /// Whether the Dispatch holds a value at `key`.
    pub(super) fn holds(&self, key: &[u8; 32]) -> bool {
        self.value(key).is_some()
    }

    /// The root the history record names, `None` while there is no history record.
    pub(super) fn root(&self) -> Option<Name> {
        let value = self.value(&self.history_key())?;
        Some(format::read_history(&value).unwrap())
    }

    /// The service time from which `record` may be deleted, `None` when the Dispatch holds no
    /// value of it.
    pub(super) fn due_ms(&self, (key, date_ms): &Dated) -> Option<u64> {
        let held = self.held(key).filter(|held| held.value.is_some())?;
        Some(held.goes_from_ms(*date_ms))
    }

    /// Whether the record at `key` holds a payer's proof.
    pub(super) fn has_proof(&self, key: &[u8; 32]) -> bool {
        self.value(key)
            .is_some_and(|value| !json(&value)["proof"].is_null())
    }

    /// Begin a move of `records`: read them and the history record.
    pub(super) fn begin(&self, records: &[Dated]) -> Begun {
        let records = records.iter().map(|(key, date_ms)| {
            let held = self.held(key).unwrap();
            Moving {
                version: held.version,
                from_ms: held.goes_from_ms(*date_ms),
                record: (*key, json(&held.value.unwrap())),
            }
        });
        Begun {
            records: records.collect(),
            roots: self.root().into_iter().collect(),
            history: self.version(&self.history_key()),
        }
    }

    /// Write the file, the page and the root of `begun`, and read them back. Returns the root's
    /// name. Nothing names it yet.
    pub(super) fn write(&self, begun: &Begun) -> Name {
        let root = self.write_index(begun, &self.write_file(begun));
        for Moving { record, .. } in &begun.records {
            assert!(self.values_in(&root, &record.0).contains(&record.1));
        }
        root
    }

    /// Write the file of `begun`'s records.
    pub(super) fn write_file(&self, begun: &Begun) -> Name {
        let records = begun.records.iter().map(|moving| moving.record.clone());
        let records: Vec<_> = records.collect();
        self.put(Kind::Records, &format::records(&self.side, &records))
    }

    /// Write the page that names `file` and a root of all pages `begun` found and that one.
    pub(super) fn write_index(&self, begun: &Begun, file: &Name) -> Name {
        let keys: Vec<_> = begun.records.iter().map(|moving| moving.record.0).collect();
        let listed = Listed::new(*file, &keys);
        let mut pages: Vec<Name> = Vec::new();
        for page in begun.roots.iter().flat_map(|root| self.pages(root)) {
            if !pages.contains(&page) {
                pages.push(page);
            }
        }
        // The last page takes the file, as every page here has room.
        let mut last = match pages.pop() {
            Some(page) => self.listed(&page),
            None => Vec::new(),
        };
        last.push(listed);
        pages.push(self.put(Kind::Page, &format::page(&last)));
        let roots = begun.roots.iter().map(|root| self.root_at(root));
        // Text of one form, whose order is that of the times.
        let lost_before = roots.filter_map(|root| root.lost_before).max();
        self.put(Kind::Root, &format::root(&Root { pages, lost_before }))
    }

    /// The page that lists the record at `key` is lost, and an app goes on without it when it
    /// moves its next record, here one of nobody's: its root names the other pages, and says
    /// since when the index is whole again.
    pub(super) fn lose_part(&self, key: &[u8; 32], now_ms: u64) {
        let begun = self.begin(&[]);
        let lists = |page: &Name| self.listed(page).iter().any(|file| file.has(key));
        let (lost, mut left): (Vec<Name>, Vec<Name>) = self
            .pages(&begun.roots[0])
            .into_iter()
            .partition(|page| lists(page));
        for page in &lost {
            self.lose(Kind::Page, page);
        }
        let next = [Listed::new([0; 32], &[[0; 32]])];
        left.push(self.put(Kind::Page, &format::page(&next)));
        let root = Root {
            pages: left,
            lost_before: Some(rfc3339(now_ms)),
        };
        let root = self.put(Kind::Root, &format::root(&root));
        self.point(&begun, &root).unwrap();
    }

    /// Write the history record so that it names `root`, over the write `begun` read. Returns
    /// the record's version.
    pub(super) fn point(&self, begun: &Begun, root: &Name) -> Result<RecordVersion, ScriptError> {
        let target = self.side.history(&self.own);
        self.submit(&target, begun.history, &format::history(root))?;
        Ok(self.version(&self.history_key()))
    }

    /// Delete the `index`th record of `begun` at the version it was read at, while the history
    /// record is at `history`, once the service's time allows it.
    pub(super) fn delete(
        &self,
        begun: &Begun,
        index: usize,
        history: RecordVersion,
    ) -> Result<(), ScriptError> {
        let moving = &begun.records[index];
        let conditions = vec![
            Condition::RecordVersion {
                key: self.history_key(),
                version: history,
            },
            Condition::ServerTimeIn {
                start: Some(moving.from_ms),
                end: None,
            },
        ];
        self.delete_if(&moving.record.0, moving.version, conditions)
    }

    /// Delete the record at `key`, at `version`, on `conditions`.
    pub(super) fn delete_if(
        &self,
        key: &[u8; 32],
        version: RecordVersion,
        conditions: Vec<Condition>,
    ) -> Result<(), ScriptError> {
        let blinded_key = self.held(key).unwrap().blinded_key;
        let put = self.activity_put(key, version, blinded_key, b"");
        self.write_record(conditions, put)
    }

    /// Make the write `put` on `conditions`. The write it goes over is named by its application
    /// as well: one that came back after a provider loss isn't known by its version alone
    /// (Dispatch wire 6.2).
    fn write_record(
        &self,
        mut conditions: Vec<Condition>,
        put: RecordPut,
    ) -> Result<(), ScriptError> {
        let held = self.dispatch.record(&put.key);
        if let Some(held) = held.filter(|held| held.state.version == put.expected_version) {
            conditions.push(Condition::RecordCurrent {
                key: put.key,
                revision: held.revision,
                deleted: held.state.deleted,
            });
        }
        self.dispatch
            .app_op_if(&self.keys, conditions, OpKind::RecordPut(put))
            .map(|_| ())
    }

    /// A write of `value` over `version` of the activity record at `key`.
    fn activity_put(
        &self,
        key: &[u8; 32],
        version: RecordVersion,
        blinded_key: [u8; 32],
        value: &[u8],
    ) -> RecordPut {
        let activity = self.side.activity();
        RecordPut {
            key: *key,
            collection: self.collection(activity.name()),
            policy: activity.policy(self.side.label()),
            expected_version: version,
            value_sealed: self.sealed(key, value),
            id_inputs: IdInputs { blinded_key },
        }
    }

    /// A whole move of `records` in which nothing goes wrong.
    pub(super) fn run(&self, records: &[Dated]) {
        self.run_joining(records, None);
    }

    /// [`Mover::run`], with the index at `root` joined, which the history record may not name
    /// after a provider loss.
    pub(super) fn run_joining(&self, records: &[Dated], root: Option<Name>) {
        let mut begun = self.begin(records);
        begun.roots.extend(root);
        let root = self.write(&begun);
        let history = self.point(&begun, &root).unwrap();
        for index in 0..records.len() {
            self.delete(&begun, index, history).unwrap();
        }
        assert!(records.iter().all(|(key, _)| !self.holds(key)));
    }

    /// Write `value` over the record at `target`.
    pub(super) fn overwrite(&self, target: &RecordTarget, value: &[u8]) {
        let version = self.version(&self.key_of(target));
        self.submit(target, version, value).unwrap();
    }

    /// Note `paid` in the record at `natural` of the request whose Billing Periods they are, as an
    /// app does before it moves the record of one.
    pub(super) fn note(&self, natural: &[u8], paid: &[PeriodRef]) {
        let of = match self.side {
            Side::Payer => ActivitySide::Payer,
            Side::Payee(_) => ActivitySide::Payee,
        };
        let value = self.value(&self.key(natural)).unwrap();
        let mut record = ActivityRecord::read(&value, &self.own, of).unwrap();
        let request = record.request.as_ref().unwrap().body().clone();
        let Body::PaymentRequest(PaymentRequest {
            recurrence: Some(recurrence),
            ..
        }) = request
        else {
            panic!("{request:?}");
        };
        for period in paid {
            assert!(record.paid_periods.add(&recurrence, period.start_secs()));
        }
        self.overwrite(&self.side.record(natural), &record.to_json().unwrap());
    }

    /// Write the record at `key` again as it is.
    pub(super) fn write_again(&self, key: &[u8; 32]) {
        let held = self.held(key).unwrap();
        let value = held.value.unwrap();
        let put = self.activity_put(key, held.version, held.blinded_key, &value);
        self.write_record(Vec::new(), put).unwrap();
    }

    /// Write `value` as the history record, readable or not.
    pub(super) fn overwrite_history(&self, value: &[u8]) {
        self.overwrite(&self.side.history(&self.own), value);
    }

    fn submit(
        &self,
        target: &RecordTarget,
        expected_version: RecordVersion,
        value: &[u8],
    ) -> Result<(), ScriptError> {
        let key = self.key_of(target);
        let collection = self.collection(&target.collection.name);
        let blinded_key = self.naming.record_blind(&collection, &target.natural_key);
        let put = RecordPut {
            key,
            collection,
            policy: target.collection.policy.clone(),
            expected_version,
            value_sealed: self.sealed(&key, value),
            id_inputs: IdInputs { blinded_key },
        };
        self.write_record(Vec::new(), put)
    }

    /// `value` sealed for `place`; an empty one is a delete.
    fn sealed(&self, place: &[u8; 32], value: &[u8]) -> SealedValue {
        SealedValue::seal(
            &self.scope_key,
            &self.own,
            self.epoch,
            &self.side.scope(),
            place,
            value,
        )
        .unwrap()
    }

    /// Write a file of `kind` with the plaintext `json`. Returns its name.
    pub(super) fn put(&self, kind: Kind, json: &[u8]) -> Name {
        let sealed = self.sealed(&kind.sealed_for(&self.history_key()), json);
        let bytes = serde_json::to_vec(&sealed).unwrap();
        let name = format::name_of(&bytes);
        self.keep(kind, &name, bytes);
        name
    }

    /// The file `name` as the Homeserver has it.
    pub(super) fn stored(&self, kind: Kind, name: &Name) -> Vec<u8> {
        let path = self.side.path(kind, name);
        self.homeserver.file(self.own, &path).unwrap()
    }

    /// Put `bytes` at the Homeserver as the file `name`, whether they are that file or not.
    pub(super) fn keep(&self, kind: Kind, name: &Name, bytes: Vec<u8>) {
        self.homeserver
            .put(self.own, &self.side.path(kind, name), bytes);
    }

    /// Take the file `name` away from the Homeserver.
    pub(super) fn lose(&self, kind: Kind, name: &Name) {
        self.homeserver
            .remove(self.own, &self.side.path(kind, name));
    }

    /// The Homeserver is set back to when the index was `to`, or to when there was none: what the
    /// current one has beyond it is gone.
    pub(super) fn set_back(&self, to: Option<Name>) {
        let now = self.root().unwrap();
        let (pages, files) = to.map_or_else(Default::default, |root| self.index_at(&root));
        let (pages_now, files_now) = self.index_at(&now);
        self.lose(Kind::Root, &now);
        for page in pages_now.iter().filter(|page| !pages.contains(page)) {
            self.lose(Kind::Page, page);
        }
        for file in files_now.iter().filter(|file| !files.contains(file)) {
            self.lose(Kind::Records, file);
        }
    }

    /// The pages of the index at `root`, and the files they name.
    fn index_at(&self, root: &Name) -> (Vec<Name>, Vec<Name>) {
        let pages = self.pages(root);
        let listed = pages.iter().flat_map(|page| self.listed(page));
        let files = listed.map(|listed| listed.file).collect();
        (pages, files)
    }

    /// The plaintext of the file `name`, `None` where it isn't there or isn't what it is named.
    fn read(&self, kind: Kind, name: &Name) -> Option<Vec<u8>> {
        let path = self.side.path(kind, name);
        let bytes = self.homeserver.file(self.own, &path)?;
        let sealed: SealedValue = serde_json::from_slice(&bytes).ok()?;
        let place = kind.sealed_for(&self.history_key());
        match sealed.open(&self.scope_key, &self.own, &place).ok()? {
            RecordValue::Json(json) if format::name_of(&bytes) == *name => Some(json),
            _ => None,
        }
    }

    fn root_at(&self, root: &Name) -> Root {
        format::read_root(&self.read(Kind::Root, root).unwrap()).unwrap()
    }

    fn pages(&self, root: &Name) -> Vec<Name> {
        self.root_at(root).pages
    }

    fn listed(&self, page: &Name) -> Vec<Listed> {
        format::read_page(&self.read(Kind::Page, page).unwrap()).unwrap()
    }

    /// The files the index at `root` names for the record at `key`.
    pub(super) fn files_of(&self, root: &Name, key: &[u8; 32]) -> Vec<Name> {
        let pages = self.pages(root).into_iter();
        pages
            .flat_map(|page| self.listed(&page))
            .filter(|listed| listed.has(key))
            .map(|listed| listed.file)
            .collect()
    }

    /// The values the files named at `root` hold of the record at `key`, in the index's order.
    pub(super) fn values_in(&self, root: &Name, key: &[u8; 32]) -> Vec<Value> {
        let files = self.files_of(root, key).into_iter();
        files
            .filter_map(|file| self.read(Kind::Records, &file))
            .flat_map(|bytes| format::read_records(&bytes).unwrap())
            .filter(|(at, _)| at == key)
            .map(|(_, value)| value)
            .collect()
    }

    /// The values the index the history record names has of the record at `key`.
    pub(super) fn moved(&self, key: &[u8; 32]) -> Vec<Value> {
        self.root()
            .map_or_else(Vec::new, |root| self.values_in(&root, key))
    }
}
