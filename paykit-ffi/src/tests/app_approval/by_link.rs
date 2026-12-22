//! Approving another app from its sign-in link, over a relay on loopback, and finishing an
//! approval that was interrupted (Dispatch spec 12.1; Dispatch wire 3.10.1).

use super::*;
use crate::{
    link_approval::ask_for_grant,
    relay::{RelayClient, Relays},
    AppApprovalOutcome, GrantApprover, GrantError, ResumedAppApprovals, ReviewedApp, RuntimeTimer,
    StoreEntry, StoreWrite, WalletStore,
};
use paykit_sdk::Paykit;
use pubky_dispatch_client::{app::HomeserverReader, store::MemoryStore};
use pubky_dispatch_signer::{ApprovedRequest, GrantOutcome};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};
use tokio::sync::Semaphore;

const HOUR_MS: u64 = 60 * 60 * 1000;

/// A Pubky Auth relay inbox on loopback: it keeps one message for each channel.
pub(in crate::tests) struct Relay {
    url: String,
    messages: Mutex<HashMap<String, Vec<u8>>>,
    posts: AtomicUsize,
    /// Closes each connection without storing or answering.
    away: AtomicBool,
}

impl Relay {
    pub(in crate::tests) fn start() -> TestResult<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let relay = Arc::new(Self {
            url: format!("http://{}/inbox/", listener.local_addr()?),
            messages: Mutex::default(),
            posts: AtomicUsize::new(0),
            away: AtomicBool::new(false),
        });
        let serving = relay.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                // A caller that gave up closes the connection.
                let _ = serving.serve(stream);
            }
        });
        Ok(relay)
    }

    fn serve(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let (mut line, mut length) = (String::new(), 0);
        reader.read_line(&mut line)?;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            if header.trim().is_empty() {
                break;
            }
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        let mut words = line.split(' ');
        let (method, channel) = (words.next(), words.next().unwrap_or_default().to_owned());
        if method == Some("POST") {
            self.posts.fetch_add(1, Ordering::SeqCst);
        }
        if self.away.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut messages = self.messages.lock().unwrap();
        let (status, found) = match method {
            Some("POST") => {
                messages.insert(channel, body);
                (200, Vec::new())
            }
            Some("GET") => match messages.get(&channel) {
                Some(message) => (200, message.clone()),
                None => (408, Vec::new()),
            },
            _ => {
                messages.remove(&channel);
                (200, Vec::new())
            }
        };
        let head = format!(
            "HTTP/1.1 {status} answer\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            found.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(&found)
    }

    fn posts(&self) -> usize {
        self.posts.load(Ordering::SeqCst)
    }

    /// The sign-in link of `asking` over this relay.
    pub(in crate::tests) fn link(&self, asking: &Asking) -> TestResult<String> {
        Ok(asking_link(asking)?.replace("https://relay.example/inbox/", &self.url))
    }
}

type Answer = fn() -> Result<(), GrantError>;

/// The host's grants: what it was asked for, and what it answers.
pub(in crate::tests) struct Grants {
    /// The link, the client and the capabilities of each grant.
    asked: Mutex<Vec<(String, String, String)>>,
    answer: Mutex<Answer>,
    /// A grant is answered once it gets the permit.
    gate: Semaphore,
    answered: AtomicUsize,
}

impl Grants {
    pub(in crate::tests) fn new() -> Arc<Self> {
        Arc::new(Self {
            asked: Mutex::default(),
            answer: Mutex::new(|| Ok(())),
            gate: Semaphore::new(1),
            answered: AtomicUsize::new(0),
        })
    }

    fn answer(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    fn count(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    /// Wait until the first grant is asked for.
    async fn begun(&self) {
        while self.count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[async_trait::async_trait]
impl GrantApprover for Grants {
    async fn approve_grant(
        &self,
        link: String,
        client_id: String,
        capabilities: String,
    ) -> Result<(), GrantError> {
        self.asked
            .lock()
            .unwrap()
            .push((link, client_id, capabilities));
        let _open = self.gate.acquire().await;
        self.answered.fetch_add(1, Ordering::SeqCst);
        let answer = *self.answer.lock().unwrap();
        answer()
    }
}

/// The wallet that is the identity's signer, the relay between it and the apps that ask, and
/// the host's grants.
struct Rig {
    root: tempfile::TempDir,
    own: OwnSigner,
    relay: Arc<Relay>,
    grants: Arc<Grants>,
}

impl Rig {
    async fn start(world: &World) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        Ok(Self {
            own: OwnSigner::start(world, root.path()).await?,
            root,
            relay: Relay::start()?,
            grants: Grants::new(),
        })
    }

    async fn reviewed(&self, link: &str) -> Result<Arc<ReviewedApp>, WalletError> {
        let secret = self.own.secret();
        self.own.host.review_app(secret, link.into()).await
    }

    async fn approve(&self, app: &ReviewedApp) -> Result<AppApprovalOutcome, WalletError> {
        app.approve(self.own.secret(), self.grants.clone()).await
    }

    async fn resume_on(&self, host: &WalletHost) -> Result<ResumedAppApprovals, WalletError> {
        let secret = self.own.secret();
        host.resume_app_approvals(secret, self.grants.clone()).await
    }

    /// What resuming answers for the app, once the periodic work is done too.
    async fn resumed(&self, app_id: [u8; 16]) -> TestResult<Vec<AppApprovalOutcome>> {
        let resumed = self.resume_on(&self.own.host).await?;
        if let Some(error) = resumed.periodic_work_error {
            return Err(error.into());
        }
        let of_app = resumed.approvals.iter().filter(|a| a.app_id == app_id);
        Ok(of_app.map(|approval| approval.outcome).collect())
    }
}

/// The app reads its approval from the relay and joins the identity with it.
async fn joins(world: &World, rig: &Rig, asking: &Asking) -> TestResult {
    let link = ApprovalLink::parse(&rig.relay.link(asking)?).map_err(|_| "the link")?;
    let relay = RelayClient::new(Relays::Loopback)?;
    let read = link.inbox().read(&relay, Duration::from_secs(5)).await;
    let delivery = read.map_err(|_| "the relay")?.ok_or("no approval")?;
    let approved = ApprovedRequest {
        request: link.request().hash(),
        app_id: asking.keys.app_id_bytes(),
        caps: asking.auth.caps.clone(),
        claim: delivery.claim,
    };
    Box::pin(Paykit::join(
        world.app_env(Arc::new(MemoryStore::new())),
        Default::default(),
        asking.join_request(rig.own.id.public(), &approved)?,
        rig.own.host.rail.clone(),
        Arc::new(RuntimeTimer),
    ))
    .await?;
    Ok(())
}

async fn approves_once(world: &World) -> TestResult {
    let rig = Rig::start(world).await?;
    let books = asking(world, &rig.own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    let link = rig.relay.link(&books)?;

    // A wallet's own host takes only a relay on public HTTPS: the user is shown nothing.
    let mut public = WalletHost::clone(&rig.own.host);
    public.relays = Relays::Public;
    assert!(matches!(
        public.review_app(rig.own.secret(), link.clone()).await,
        Err(WalletError::InvalidInput { field }) if field == "sign-in link relay"
    ));

    let app = rig.reviewed(&link).await?;
    assert_eq!(rig.relay.posts(), 0);

    // The wallet is open all along.
    assert_eq!(rig.approve(&app).await?, AppApprovalOutcome::Completed);
    rig.own.wallet.receive().await?;
    let (client_id, caps) = (books.auth.client_id.clone(), books.auth.caps.clone());
    let asked = [(link.clone(), client_id, caps)];
    assert_eq!(*rig.grants.asked.lock().unwrap(), asked);
    let listed = Some(AppStandingView::Listed);
    assert_eq!(rig.own.standing(&app_id).await?, listed);
    joins(world, &rig, &books).await?;

    // The same request again, from this review and a new one: its one approval, nothing sent.
    let posts = rig.relay.posts();
    let again = rig.reviewed(&link).await?;
    for app in [app, again] {
        assert_eq!(rig.approve(&app).await?, AppApprovalOutcome::Completed);
    }
    assert_eq!(rig.resumed(app_id).await?, []);
    assert_eq!((rig.relay.posts(), rig.grants.count()), (posts, 1));
    Ok(())
}

/// A store that stops taking the signer's commits once it took so many.
struct Interrupted {
    store: DeviceStore,
    left: Mutex<Option<usize>>,
}

impl WalletStore for Interrupted {
    fn get(&self, namespace: String, key: Vec<u8>) -> Result<Option<Vec<u8>>, StorageError> {
        self.store.get(namespace, key)
    }
    fn scan(
        &self,
        namespace: String,
        prefix: Vec<u8>,
        after: Option<Vec<u8>>,
        limit: u32,
    ) -> Result<Vec<StoreEntry>, StorageError> {
        self.store.scan(namespace, prefix, after, limit)
    }
    fn acquire(&self, namespace: String, owner: Vec<u8>) -> Result<bool, StorageError> {
        self.store.acquire(namespace, owner)
    }
    fn release(&self, namespace: String, owner: Vec<u8>) -> Result<(), StorageError> {
        self.store.release(namespace, owner)
    }
    fn commit_if(
        &self,
        namespace: String,
        owner: Vec<u8>,
        writes: Vec<StoreWrite>,
    ) -> Result<bool, StorageError> {
        if let Some(left) = self.left.lock().unwrap().as_mut() {
            *left = left.checked_sub(1).ok_or(StorageError::Unavailable)?;
        }
        self.store.commit_if(namespace, owner, writes)
    }
}

/// The signer stops after each of its commits in turn, every saved step among them, and the
/// next start finishes the approval with at most one grant.
async fn interrupted_after_each_step(world: &World) -> TestResult {
    let mut rig = Rig::start(world).await?;
    let store = Arc::new(Interrupted {
        store: DeviceStore::open(rig.root.path()),
        left: Mutex::new(None),
    });
    let mut host = WalletHost::clone(&rig.own.host);
    host.store = store.clone();
    rig.own.host = Arc::new(host);

    let mut seen = Vec::new();
    for commits in 0.. {
        let name = format!("books-{commits}");
        let books = asking(world, &rig.own.id, &name, LABELLED, 21)?;
        let app_id = books.keys.app_id_bytes();
        let link = rig.relay.link(&books)?;
        let app = rig.reviewed(&link).await?;
        *store.left.lock().unwrap() = Some(commits);
        let answer = rig.approve(&app).await;
        *store.left.lock().unwrap() = None;
        let granted = || {
            let asked = rig.grants.asked.lock().unwrap();
            asked.iter().filter(|(of, ..)| *of == link).count()
        };
        if let Ok(outcome) = answer {
            assert_eq!(outcome, AppApprovalOutcome::Completed);
            break;
        }
        assert!(matches!(
            answer,
            Err(WalletError::Storage {
                failure: StorageError::Unavailable
            })
        ));
        let before = granted();
        let outcomes = rig.resumed(app_id).await?;
        match outcomes.as_slice() {
            // The yes itself wasn't saved.
            [] => assert_eq!((before, granted()), (0, 0)),
            [AppApprovalOutcome::Completed] => assert_eq!((before, granted()), (0, 1)),
            // The grant was asked for, and its answer wasn't saved.
            [AppApprovalOutcome::Unconfirmed] => assert_eq!((before, granted()), (1, 1)),
            _ => return Err(format!("after {commits} commits: {outcomes:?}").into()),
        }
        if !outcomes.is_empty() {
            joins(world, &rig, &books).await?;
            // The same request says how it ended, and nothing more is granted.
            assert_eq!([rig.approve(&app).await?], outcomes.as_slice());
            assert_eq!(granted(), 1);
        }
        if seen.last() != Some(&outcomes) {
            seen.push(outcomes);
        }
    }
    let completed = vec![AppApprovalOutcome::Completed];
    let unconfirmed = vec![AppApprovalOutcome::Unconfirmed];
    assert_eq!(seen, [vec![], completed, unconfirmed]);
    Ok(())
}

/// An approval whose delivery or grant didn't get through waits for the next start.
async fn finished_later(world: &World) -> TestResult {
    type Arrange = fn(&World, &Rig);
    let cases: [(&str, Arrange, usize); 3] = [
        (
            "version",
            |world, _| world.unreachable("PUT", "/identity"),
            1,
        ),
        (
            "relay",
            |_, rig| rig.relay.away.store(true, Ordering::SeqCst),
            1,
        ),
        (
            "grant",
            |_, rig| rig.grants.answer(|| Err(GrantError::NotSent)),
            2,
        ),
    ];
    let rig = Rig::start(world).await?;
    for (name, arrange, grants) in cases {
        let app = asking(world, &rig.own.id, name, LABELLED, 21)?;
        let app_id = app.keys.app_id_bytes();
        let reviewed = rig.reviewed(&rig.relay.link(&app)?).await?;
        let before = rig.grants.count();
        arrange(world, &rig);
        let outcome = rig.approve(&reviewed).await?;
        assert_eq!(outcome, AppApprovalOutcome::Pending, "{name}");
        rig.relay.away.store(false, Ordering::SeqCst);
        rig.grants.answer(|| Ok(()));
        let done = [AppApprovalOutcome::Completed];
        assert_eq!(rig.resumed(app_id).await?, done, "{name}");
        assert_eq!(rig.grants.count(), before + grants, "{name}");
        joins(world, &rig, &app).await?;
    }

    // The user's yes stands for one hour.
    let films = asking(world, &rig.own.id, "films", LABELLED, 22)?;
    let app = rig.reviewed(&rig.relay.link(&films)?).await?;
    rig.grants.answer(|| Err(GrantError::NotSent));
    assert_eq!(rig.approve(&app).await?, AppApprovalOutcome::Pending);
    let asked = rig.grants.count();
    world.advance_ms(HOUR_MS);
    let app_id = films.keys.app_id_bytes();
    assert_eq!(rig.resumed(app_id).await?, [AppApprovalOutcome::Dropped]);
    assert_eq!(rig.resumed(app_id).await?, []);
    assert_eq!(rig.grants.count(), asked);
    Ok(())
}

/// A grant that may have been made is never asked for again.
async fn unknown_grant(world: &World) -> TestResult {
    let rig = Rig::start(world).await?;
    let books = asking(world, &rig.own.id, "books", LABELLED, 21)?;
    let app = rig.reviewed(&rig.relay.link(&books)?).await?;
    rig.grants.answer(|| Err(GrantError::Unknown));
    assert_eq!(rig.approve(&app).await?, AppApprovalOutcome::Unconfirmed);
    rig.grants.answer(|| Ok(()));
    let app_id = books.keys.app_id_bytes();
    for _ in 0..2 {
        let unconfirmed = [AppApprovalOutcome::Unconfirmed];
        assert_eq!(rig.resumed(app_id).await?, unconfirmed);
    }
    assert_eq!(rig.approve(&app).await?, AppApprovalOutcome::Unconfirmed);
    assert_eq!(rig.grants.count(), 1);
    joins(world, &rig, &books).await?;

    // An app revoked since the review is refused, and nothing of it is kept.
    let films = asking(world, &rig.own.id, "films", LABELLED, 22)?;
    let film_id = films.keys.app_id_bytes();
    let first = rig.reviewed(&rig.relay.link(&films)?).await?;
    rig.approve(&first).await?;
    let later = asking(world, &rig.own.id, "films", LABELLED, 23)?;
    let later = rig.reviewed(&rig.relay.link(&later)?).await?;
    let (secret, posts) = (rig.own.secret(), rig.relay.posts());
    rig.own.host.revoke_app(secret, film_id.into()).await?;
    assert!(matches!(
        rig.approve(&later).await,
        Err(WalletError::ApprovalRefused)
    ));
    assert_eq!(rig.resumed(film_id).await?, []);
    assert_eq!((rig.relay.posts(), rig.grants.count()), (posts, 2));
    Ok(())
}

/// A Homeserver's reads, counted.
struct CountedReads {
    files: Arc<dyn HomeserverReader>,
    reads: AtomicUsize,
}

impl HomeserverReader for CountedReads {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.files.get(identity, path)
    }
}

/// `host` with its Homeserver reads counted.
fn counted(host: &WalletHost) -> (WalletHost, Arc<CountedReads>) {
    let reads = Arc::new(CountedReads {
        files: host.home.clone(),
        reads: AtomicUsize::new(0),
    });
    let mut counted = host.clone();
    counted.home = reads.clone();
    (counted, reads)
}

/// A device that isn't the identity's signer sends nothing and reads nothing, at any start.
async fn only_the_signer_resumes(world: &World) -> TestResult {
    let rig = Rig::start(world).await?;
    let books = asking(world, &rig.own.id, "books", LABELLED, 21)?;
    let app = rig.reviewed(&rig.relay.link(&books)?).await?;
    rig.relay.away.store(true, Ordering::SeqCst);
    assert_eq!(rig.approve(&app).await?, AppApprovalOutcome::Pending);
    rig.relay.away.store(false, Ordering::SeqCst);

    let other_root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(other_root.path(), world.clock().clone()));
    let other = host(world, other_root.path(), account);
    let quiet = async |host: &WalletHost| -> TestResult {
        let (host, reads) = counted(host);
        let sent = world.requests_sent();
        assert!(matches!(
            rig.resume_on(&host).await,
            Err(WalletError::NotSigner)
        ));
        assert_eq!(world.requests_sent(), sent);
        assert_eq!(reads.reads.load(Ordering::SeqCst), 0);
        Ok(())
    };
    // One that never signed for the identity.
    quiet(&other).await?;

    // The first device, once the other one took over: it learns so before it acts.
    other.take_over_signing(rig.own.secret()).await?;
    let (posts, grants) = (rig.relay.posts(), rig.grants.count());
    assert!(matches!(
        rig.approve(&app).await,
        Err(WalletError::NotSigner)
    ));
    quiet(&rig.own.host).await?;
    assert!(matches!(
        rig.approve(&app).await,
        Err(WalletError::NotSigner)
    ));
    assert_eq!((rig.relay.posts(), rig.grants.count()), (posts, grants));
    Ok(())
}

async fn resuming_does_the_periodic_work(world: &World) -> TestResult {
    let rig = Rig::start(world).await?;
    let books = asking(world, &rig.own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    let (files, identity) = (world.files(), rig.own.id.public());
    let earlier = files.file(identity, IDENTITY_PATH).ok_or("no identity")?;
    let app = rig.reviewed(&rig.relay.link(&books)?).await?;
    rig.grants.answer(|| Err(GrantError::Unknown));
    assert_eq!(rig.approve(&app).await?, AppApprovalOutcome::Unconfirmed);

    // The Homeserver went back to an earlier version, which the periodic work replaces.
    let newest = files.file(identity, IDENTITY_PATH);
    files.put(identity, IDENTITY_PATH, earlier);
    assert_ne!(files.file(identity, IDENTITY_PATH), newest);
    rig.resumed(app_id).await?;
    assert_eq!(files.file(identity, IDENTITY_PATH), newest);

    // Its failure doesn't hide how the approvals stand, and the next call does the work.
    world.unreachable("GET", "/apps");
    let resumed = rig.resume_on(&rig.own.host).await?;
    assert!(matches!(
        resumed.periodic_work_error,
        Some(WalletError::RetryLater { .. })
    ));
    assert_eq!(resumed.approvals.len(), 1);
    assert_eq!(resumed.approvals[0].app_id, app_id);
    let unconfirmed = AppApprovalOutcome::Unconfirmed;
    assert_eq!(resumed.approvals[0].outcome, unconfirmed);
    assert_eq!(rig.resumed(app_id).await?, [unconfirmed]);

    // With nothing due, a call on the signer's device still makes these reads, which the host
    // guide counts.
    let (host, reads) = counted(&rig.own.host);
    let sent = world.requests_sent();
    rig.resume_on(&host).await?;
    let made = (
        world.requests_sent() - sent,
        reads.reads.load(Ordering::SeqCst),
    );
    assert!(made.0 <= 4 && made.1 <= 9, "{made:?}");
    Ok(())
}

/// The calls that use the signer take turns while the wallet stays open, and one that waited
/// for its turn too long ends.
async fn signer_calls_take_turns(world: &World) -> TestResult {
    let rig = Rig::start(world).await?;
    let books = asking(world, &rig.own.id, "books", LABELLED, 21)?;
    let app = rig.reviewed(&rig.relay.link(&books)?).await?;
    let held = rig.grants.gate.acquire().await?;
    let listed = AppStandingView::Listed;
    let app_id = books.keys.app_id_bytes();
    let (approved, resumed, standing, ()) = tokio::join!(
        rig.approve(&app),
        async {
            rig.grants.begun().await;
            rig.resume_on(&rig.own.host).await
        },
        async {
            rig.grants.begun().await;
            rig.own.standing(&app_id).await
        },
        async {
            // The grant is being made: the wallet goes on, and the other calls wait.
            rig.grants.begun().await;
            rig.own.wallet.receive().await.unwrap();
            drop(held);
        }
    );
    assert_eq!(approved?, AppApprovalOutcome::Completed);
    assert!(resumed?.approvals.is_empty());
    assert_eq!(standing?, Some(listed));
    assert_eq!(rig.grants.count(), 1);

    let held = rig.own.host.signer_turn().await?;
    tokio::time::pause();
    let busy = rig.own.host.signer_turn().await;
    tokio::time::resume();
    assert!(matches!(
        busy,
        Err(WalletError::Storage {
            failure: StorageError::InUse
        })
    ));
    drop(held);
    assert_eq!(rig.own.standing(&app_id).await?, Some(listed));
    Ok(())
}

#[test]
fn test_app_approval_by_link_approves_once() {
    run(Backend::Scripted, approves_once);
}

#[test]
fn test_app_approval_by_link_interrupted_after_each_step_is_finished_once() {
    run(Backend::Scripted, interrupted_after_each_step);
}

#[test]
fn test_app_approval_by_link_is_finished_later_within_the_hour() {
    run(Backend::Scripted, finished_later);
}

#[test]
fn test_app_approval_by_link_never_repeats_an_unknown_grant() {
    run(Backend::Scripted, unknown_grant);
}

#[test]
fn test_app_approval_by_link_does_nothing_off_the_signer() {
    run(Backend::Scripted, only_the_signer_resumes);
}

#[test]
fn test_app_approval_resume_does_the_periodic_work() {
    run(Backend::Scripted, resuming_does_the_periodic_work);
}

#[test]
fn test_app_approval_calls_take_turns_with_the_wallet_open() {
    run(Backend::Scripted, signer_calls_take_turns);
}

/// Neither the end of the wait nor a signer that stops waiting cancels the host's grant.
#[tokio::test(start_paused = true)]
async fn test_app_approval_never_cancels_the_grant_it_asked_for() -> TestResult {
    let grants = Grants::new();
    let held = grants.gate.acquire().await?;
    let ask = || ask_for_grant(grants.clone(), "link".into(), "app".into(), "caps".into());
    // A call that answers too late.
    assert_eq!(ask().await, GrantOutcome::Unknown);
    // One the signer stops waiting for.
    let stopped = tokio::time::timeout(Duration::from_secs(1), ask()).await;
    assert!(stopped.is_err());
    assert_eq!(
        (grants.count(), grants.answered.load(Ordering::SeqCst)),
        (2, 0)
    );
    drop(held);
    while grants.answered.load(Ordering::SeqCst) < 2 {
        tokio::task::yield_now().await;
    }
    assert_eq!(ask().await, GrantOutcome::Done);
    Ok(())
}

/// Whatever a host's grant throws beyond its declared failures, the grant may have been made.
#[test]
fn test_app_approval_takes_an_unexpected_grant_failure_as_unknown() {
    let thrown = uniffi::UnexpectedUniFFICallbackError::new("host failure");
    assert!(matches!(GrantError::from(thrown), GrantError::Unknown));
}
