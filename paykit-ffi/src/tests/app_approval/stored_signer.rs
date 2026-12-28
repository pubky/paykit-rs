//! A signer's store, its backup and the account it was at, as v0.2.0 left them
//! (`tests/stored/v0.2.0/`), which every later version keeps reading (Dispatch spec 4.3, 12.8).
//! All keys and identities are of the test world. The account is rebuilt by sending the
//! stored requests again to a scripted Dispatch.

use super::*;
use crate::{tests::method::Account, AppSummaryView};
use pubky_dispatch_client::{
    testing::{ScriptedDispatch, Seeds},
    transport::{Header, Request, Response, TimeoutClass, Transport},
};
use pubky_dispatch_core::{
    enc::{unb64, zbase32_encode},
    records::SIGNER_BACKUP_PATH,
    sig::SignedDoc,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Mutex,
};

/// Where the stored files are written, only when the ignored test below is run on purpose.
const WRITE_TO: &str = "PAYKIT_STORED_DIR";

/// The files the signer keeps on the identity's Homeserver.
const PUBLISHED: [&str; 2] = [IDENTITY_PATH, SIGNER_BACKUP_PATH];

/// The namespace of an identity's signer rows.
fn signer_namespace(identity: &[u8; 32]) -> String {
    format!("signer/{}", zbase32_encode(identity))
}

/// What the Dispatch of the stored signer is sent through: it notes what changes the account,
/// and can cut off the delivery of `identity.json`.
struct Tape {
    inner: Arc<dyn Transport>,
    sent: Mutex<Vec<Value>>,
    cut: AtomicBool,
}

impl Transport for Tape {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let delivery = request.method == "PUT" && request.path_and_query.ends_with("/identity");
            if delivery && self.cut.load(Ordering::SeqCst) {
                return Err(TransportError::Timeout);
            }
            let answer = self.inner.send(request.clone()).await?;
            if request.method != "GET" {
                let headers: Vec<_> = request
                    .headers
                    .iter()
                    .map(|header| json!([header.name, header.value]))
                    .collect();
                self.sent.lock().unwrap().push(json!({
                    "method": request.method,
                    "origin": request.origin,
                    "path": request.path_and_query,
                    "headers": headers,
                    "body": b64(&request.body),
                    "status": answer.status,
                }));
            }
            Ok(answer)
        })
    }
}

/// A device with an empty store, its host, and the Dispatch of the stored identity.
struct Rig {
    world: World,
    id: TestIdentity,
    root: tempfile::TempDir,
    host: WalletHost,
    tape: Arc<Tape>,
}

impl Rig {
    fn new() -> TestResult<Self> {
        let world = World::start(Backend::Scripted)?.ok_or("no world")?;
        let id = world.identity("stored-signer")?;
        let root = tempfile::tempdir()?;
        let account = Arc::new(Account::open(root.path(), world.clock().clone()));
        // The store ID is fixed, as the stored enrollment names it.
        let dispatch = ScriptedDispatch::unenrolled_at_in_store(
            id.key(),
            Seeds::default().seed(&format!("service/{ORIGIN}")),
            world.clock().clone(),
            ORIGIN,
            [5; 16],
        );
        let tape = Arc::new(Tape {
            inner: dispatch.holding_transport(),
            sent: Mutex::default(),
            cut: AtomicBool::new(false),
        });
        let mut host = (*host(&world, root.path(), account)).clone();
        host.transport = tape.clone();
        Ok(Self {
            world,
            id,
            root,
            host,
            tape,
        })
    }

    fn secret(&self) -> Vec<u8> {
        self.id.key().secret_bytes().into()
    }

    /// The signer's rows, as the device holds them.
    fn rows(&self) -> TestResult<Vec<Value>> {
        let store = DeviceStore::open(self.root.path());
        let ns = signer_namespace(&self.id.public());
        store
            .scan(ns, Vec::new(), None, u32::MAX)?
            .into_iter()
            .map(|row| {
                Ok(json!({
                    "key": String::from_utf8(row.key)?,
                    "value": String::from_utf8(row.value)?,
                }))
            })
            .collect()
    }

    /// Put the stored signer rows in the device's store.
    fn load_rows(&self, stored: &Value) -> TestResult {
        let store = DeviceStore::open(self.root.path());
        let ns = signer_namespace(&self.id.public());
        let writes = list(&stored["rows"])?
            .iter()
            .map(|row| {
                Ok(StoreWrite::Put {
                    key: text(&row["key"])?.into(),
                    value: text(&row["value"])?.into(),
                })
            })
            .collect::<TestResult<_>>()?;
        assert!(store.acquire(ns.clone(), vec![1; 32])?);
        assert!(store.commit_if(ns.clone(), vec![1; 32], writes)?);
        store.release(ns, vec![1; 32])?;
        Ok(())
    }

    /// Bring the Dispatch and the Homeserver to where the stored signer left them.
    async fn load_service(&self) -> TestResult {
        let service = stored("service.json")?;
        self.world.clock().set_ms(
            service["now_ms"]
                .as_u64()
                .ok_or("the stored time is missing")?,
        );
        for sent in list(&service["requests"])? {
            let headers = list(&sent["headers"])?
                .iter()
                .map(|header| Ok(Header::new(text(&header[0])?, text(&header[1])?)))
                .collect::<TestResult<_>>()?;
            let answer = self
                .tape
                .inner
                .send(Request {
                    method: text(&sent["method"])?.into(),
                    origin: text(&sent["origin"])?.into(),
                    path_and_query: text(&sent["path"])?.into(),
                    headers,
                    body: unb64(text(&sent["body"])?)?,
                    timeout: TimeoutClass::Ordinary,
                })
                .await?;
            assert_eq!(json!(answer.status), sent["status"], "{}", sent["path"]);
        }
        for path in PUBLISHED {
            let file = text(&service["homeserver"][path])?;
            self.world.files().put(self.id.public(), path, file.into());
        }
        Ok(())
    }

    /// Where each of the identity's apps stands, by the signer's records.
    async fn apps(&self) -> TestResult<Vec<(Vec<u8>, AppStandingView)>> {
        let apps = self.host.apps(self.secret()).await?;
        let standing = |app: AppSummaryView| (app.app_id, app.standing);
        let mut apps: Vec<_> = apps.into_iter().map(standing).collect();
        apps.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(apps)
    }

    fn app_id(&self, name: &str) -> TestResult<Vec<u8>> {
        Ok(self.world.app_keys(&self.id, name)?.app_id_bytes().into())
    }

    fn published(&self) -> TestResult<IdentityDoc> {
        let file = self
            .world
            .files()
            .file(self.id.public(), IDENTITY_PATH)
            .ok_or("no identity.json")?;
        let signed: SignedDoc = serde_json::from_slice(&file)?;
        Ok(IdentityDoc::verify(&signed, &self.id.public())?)
    }

    /// Approve one more app, and see that the published `identity.json` lists it under a
    /// newer version while the removed one stays removed.
    async fn signs(&self, stored_version: u64) -> TestResult {
        let tools = shop(&self.world, &self.id, "tools", 24)?;
        approve(&self.world, &self.host, &self.id, &tools).await?;
        let doc = self.published()?;
        let listed = |id: Vec<u8>| doc.body().apps.iter().any(|app| app.app_id.to_vec() == id);
        assert!(doc.body().version > stored_version);
        assert!(listed(self.app_id("tools")?) && listed(self.app_id("books")?));
        assert!(!listed(self.app_id("films")?));
        Ok(())
    }
}

fn stored(name: &str) -> TestResult<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stored/v0.2.0");
    Ok(serde_json::from_slice(&std::fs::read(path.join(name))?)?)
}

fn text(value: &Value) -> TestResult<&str> {
    Ok(value.as_str().ok_or("a stored text is missing")?)
}

fn list(value: &Value) -> TestResult<&Vec<Value>> {
    Ok(value.as_array().ok_or("a stored list is missing")?)
}

/// The wallet enrolls and is the signer, approves `books`, approves and removes `films`, and
/// approves `music`, whose `identity.json` version isn't delivered yet. Answers what the device
/// holds (`store.json`) and what the service does (`service.json`).
async fn scene(rig: &Rig) -> TestResult<(Value, Value)> {
    let (world, id) = (&rig.world, &rig.id);
    let request = OwnRequest::prepare(rig.root.path()).await?;
    let approved = request.approve(&rig.host, id).await?;
    approve(world, &rig.host, id, &shop(world, id, "books", 21)?).await?;
    approve(world, &rig.host, id, &shop(world, id, "films", 22)?).await?;
    rig.host
        .revoke_app(rig.secret(), rig.app_id("films")?)
        .await?;
    rig.tape.cut.store(true, Ordering::SeqCst);
    let music = shop(world, id, "music", 23)?;
    assert!(approve(world, &rig.host, id, &music).await.is_err());

    let device = json!({
        "signer_id": b64(&approved.signer_id),
        "signed_request": String::from_utf8(request.signed.clone())?,
        "capabilities": request.auth.caps,
        "claim": b64(&approved.claim),
        "version": rig.published()?.body().version,
        "rows": rig.rows()?,
    });
    let mut homeserver = serde_json::Map::new();
    for path in PUBLISHED {
        let file = world.files().file(id.public(), path).ok_or(path)?;
        homeserver.insert(path.into(), String::from_utf8(file)?.into());
    }
    let service = json!({
        "now_ms": world.now_ms(),
        "homeserver": homeserver,
        "requests": *rig.tape.sent.lock().unwrap(),
    });
    Ok((device, service))
}

#[tokio::test]
async fn test_stored_signer_v020_store_opens_and_signs() -> TestResult {
    let rig = Rig::new()?;
    let device = stored("store.json")?;
    rig.load_service().await?;
    rig.load_rows(&device)?;

    let signed = text(&device["signed_request"])?;
    let document: SignedDoc = serde_json::from_str(signed)?;
    let wallet = AppRequest::verify(&document)?.body().app_id.to_vec();
    let mut expected = vec![
        (wallet, AppStandingView::Listed),
        (rig.app_id("books")?, AppStandingView::Listed),
        (rig.app_id("films")?, AppStandingView::Removed),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(rig.apps().await?, expected);

    // The wallet's own approval again: the same signer answers the claim it kept, and
    // finishes the delivery that was cut off.
    let again = rig
        .host
        .approve_own_enrollment(
            rig.secret(),
            ORIGIN.into(),
            signed.into(),
            "wallet.example".into(),
            [7; 32].into(),
            text(&device["capabilities"])?.into(),
            [13; 32].into(),
        )
        .await?;
    assert_eq!(again.identity, rig.id.public().to_vec());
    assert_eq!(b64(&again.signer_id), text(&device["signer_id"])?);
    assert_eq!(b64(&again.claim), text(&device["claim"])?);
    expected.push((rig.app_id("music")?, AppStandingView::Listed));
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(rig.apps().await?, expected);

    let version = device["version"].as_u64().ok_or("no stored version")?;
    rig.signs(version + 1).await
}

#[tokio::test]
async fn test_stored_signer_v020_backup_restores_into_an_empty_store() -> TestResult {
    let rig = Rig::new()?;
    let device = stored("store.json")?;
    rig.load_service().await?;
    let signer_id = unb64(text(&device["signer_id"])?)?;
    rig.host.restore_own_signer(rig.secret(), signer_id).await?;
    let apps = rig.apps().await?;
    assert!(apps.contains(&(rig.app_id("books")?, AppStandingView::Listed)));
    assert!(apps.contains(&(rig.app_id("films")?, AppStandingView::Removed)));
    // Its version is the one that wasn't delivered.
    assert!(apps.contains(&(rig.app_id("music")?, AppStandingView::Listed)));
    let version = device["version"].as_u64().ok_or("no stored version")?;
    rig.signs(version).await
}

/// The names of every member of `value`, with its path.
fn members(value: &Value, path: &str, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (name, value) in map {
                let path = format!("{path}.{name}");
                members(value, &path, out);
                out.insert(path);
            }
        }
        Value::Array(values) => values
            .iter()
            .for_each(|value| members(value, &format!("{path}[]"), out)),
        _ => {}
    }
}

/// The version of the signer's records, which the state row names for all of them, and each
/// row's members.
fn row_members(device: &Value) -> TestResult<(u64, BTreeMap<String, BTreeSet<String>>)> {
    let mut version = None;
    let mut rows = BTreeMap::new();
    for row in list(&device["rows"])? {
        let key = text(&row["key"])?;
        let value: Value = serde_json::from_str(text(&row["value"])?)?;
        if key == "state" {
            version = value["v"].as_u64();
        }
        let mut names = BTreeSet::new();
        members(&value, key, &mut names);
        rows.insert(key.into(), names);
    }
    Ok((version.ok_or("the state names no version")?, rows))
}

/// An optional member that a later signer renames or drops reads from the stored rows as
/// nothing, and no call fails. So each member stored is still written while the version stays
/// the same. Whether rows of an earlier version, or without a new member, still read is what
/// opening the stored ones shows.
#[tokio::test]
async fn test_stored_signer_v020_rows_keep_their_members() -> TestResult {
    let (stored_version, kept) = row_members(&stored("store.json")?)?;
    let (version, written) = row_members(&scene(&Rig::new()?).await?.0)?;
    assert!(version >= stored_version);
    if version > stored_version {
        return Ok(());
    }
    for (key, kept) in kept {
        let names = written.get(&key).ok_or("a stored row is gone")?;
        let gone: Vec<_> = kept.difference(names).collect();
        assert!(
            gone.is_empty(),
            "the signer's row {key} lost members since v0.2.0 with the same version: it must \
             raise the version or keep reading the old form. No longer written: {gone:?}"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "writes the stored files anew; run only to replace them, with PAYKIT_STORED_DIR set"]
async fn test_stored_signer_v020_files_are_written() -> TestResult {
    let dir = PathBuf::from(std::env::var_os(WRITE_TO).ok_or("PAYKIT_STORED_DIR is not set")?);
    let (device, service) = scene(&Rig::new()?).await?;
    std::fs::create_dir_all(&dir)?;
    for (name, file) in [("store.json", device), ("service.json", service)] {
        std::fs::write(dir.join(name), format!("{file:#}\n"))?;
    }
    Ok(())
}
