//! The world a scenario runs in: identities with their own Dispatch and signer, as in the
//! journeys, and Paykit apps whose every collaborator is wrapped in a recording decorator.
//! [`Lab::measure`] brackets one action; [`Lab::finish`] checks every action measured.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use paykit_sdk::rail::FakeRail;
use paykit_sdk::{AppScopes, Paykit, PaykitBackup, PaykitConfig, RequestedScopes};
use pubky_dispatch_client::app::AppEnv;
use pubky_dispatch_client::store::MemoryStore;
use pubky_dispatch_core::enc::{hash, zbase32_encode};
use pubky_dispatch_harness::service::database_configured;
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use pubky_dispatch_signer::{ApprovedRequest, Protocols, Signer};

use crate::calls::{ActionSpan, Call, CallKind, Calls};
use crate::decorators::{Recording, RecordingRail, RecordingTimer};
use crate::observed;
use crate::report::{agree, dispatch_labels, render, Action, HarnessRequest, Names};
use crate::targets;
use crate::virtual_time::VirtualClock;
use crate::TestResult;

/// The longest a scenario may take in wall time. Virtual time costs none: a scenario that
/// reaches this waits on something other than the virtual clock.
const SCENARIO_WALL_LIMIT: Duration = Duration::from_secs(120);

/// Run `scenario` in a fresh [`Lab`] on each backend, the scripted one first, and fail with
/// every backend's failures, each named by its backend. The service backend runs only when
/// the harness finds a test database: without `PUBKY_DISPATCH_TEST_DATABASE_URL` its run is
/// skipped, unless `PUBKY_DISPATCH_REQUIRE_DB` is set, as CI sets it, and then it fails. A
/// panic, as a failed assertion raises, is that backend's failure, and the other still runs.
///
/// Writing the observed files ([`observed::writing`]) needs both backends, so that the
/// service's files are never left behind the scripted ones: without a test database it
/// refuses before running anything. And the service's run decides whether to keep a file of
/// its own by comparing its text with the shared file the scripted run just wrote, so while
/// writing it runs only after the scripted run wrote its files ([`runs_after`]). A scripted
/// run that wrote them and then missed a target still lets the service write its own.
pub async fn on_both_backends<F>(scenario: F) -> TestResult
where
    F: AsyncFn(&Lab) -> TestResult,
{
    let writing = observed::writing();
    refuse_writing_without_database()?;
    let mut failures = Vec::new();
    let mut shared_written = false;
    for backend in [Backend::Scripted, Backend::Service] {
        if !runs_after(backend, writing, shared_written) {
            failures.push(format!(
                "{backend:?}: not run: {} writes the service's files against the shared \
                 files the scripted run writes, and that run failed before writing them",
                observed::WRITE_REQUEST_COUNTS
            ));
            continue;
        }
        match Caught(Box::pin(on_backend(backend, &scenario))).await {
            Ok(ran) => {
                if backend == Backend::Scripted {
                    shared_written = ran.wrote;
                }
                if let Err(error) = ran.result {
                    failures.push(format!("{backend:?}: {error}"));
                }
            }
            Err(panic) => failures.push(format!("{backend:?}: panicked: {panic}")),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(Box::new(Failure(failures.join("\n\n"))))
    }
}

/// Run `scenario` in a fresh [`Lab`] on the scripted backend only, for a scenario that counts
/// nothing on the service (`growth.rs` says why): no test database is set up for it. Its
/// failures are named by the backend, as [`on_both_backends`] names them.
///
/// Writing the observed files refuses without a test database here too, though this run
/// doesn't use it: the writer then has one rule, that it needs the database or writes
/// nothing.
pub async fn on_scripted_backend<F>(scenario: F) -> TestResult
where
    F: AsyncFn(&Lab) -> TestResult,
{
    refuse_writing_without_database()?;
    Box::pin(on_backend(Backend::Scripted, &scenario))
        .await
        .result
        .map_err(|error| Box::new(Failure(format!("{:?}: {error}", Backend::Scripted))).into())
}

/// Fail before running anything when this run writes the observed files and no test
/// database is set: writing writes the files of both backends.
fn refuse_writing_without_database() -> TestResult {
    if observed::writing() && !database_configured()? {
        return Err(Box::new(Failure(format!(
            "{} writes the files of both backends, and the service backend needs a test \
             database: set PUBKY_DISPATCH_TEST_DATABASE_URL",
            observed::WRITE_REQUEST_COUNTS
        ))));
    }
    Ok(())
}

/// Whether `backend` runs after the backends before it, `shared_written` telling whether the
/// scripted run wrote the shared files. While `writing`, the service runs only after it did:
/// a scripted run that failed before writing them leaves the old ones, and the service would
/// then write or remove its own files against those. A scripted run that wrote them and then
/// missed a target or disagreed with the harness still lets the service run, so that its
/// files are not left behind the shared ones.
fn runs_after(backend: Backend, writing: bool, shared_written: bool) -> bool {
    !(writing && !shared_written && backend == Backend::Service)
}

/// Whether `backend` counts the action `action` ([`Lab::counts`]).
fn counted_on(backend: Backend, action: &str) -> bool {
    backend == Backend::Scripted || !targets::scripted_only(action)
}

/// What one backend's run gave: its result, and whether it wrote the observed files.
struct Ran {
    result: TestResult,
    wrote: bool,
}

/// Run `scenario` in a fresh [`Lab`] on `backend`, then check every action it measured
/// against its observed file, and close the world. Every failure is reported at once.
///
/// A scenario that fails, by an error, a panic or the wall-time limit, still has the actions
/// it measured before checked and its world closed, and its own failure comes first. Once
/// the limit is reached the scenario's future is dropped, so the [`Lab`] is free again and
/// the same holds; closing then ends the requests still running at the service.
async fn on_backend<F>(backend: Backend, scenario: &F) -> Ran
where
    F: AsyncFn(&Lab) -> TestResult,
{
    let lab = match Lab::start(backend) {
        Ok(Some(lab)) => lab,
        Ok(None) => {
            return Ran {
                result: Ok(()),
                wrote: false,
            }
        }
        Err(error) => {
            return Ran {
                result: Err(error),
                wrote: false,
            }
        }
    };
    let run = Caught(Box::pin(lab.clock.run(&lab.world, scenario(&lab))));
    let failed = match tokio::time::timeout(SCENARIO_WALL_LIMIT, run).await {
        Ok(Ok(Ok(()))) => None,
        Ok(Ok(Err(error))) => Some(error.to_string()),
        Ok(Err(panic)) => Some(format!("panicked: {panic}")),
        Err(_) => Some(format!(
            "the scenario ran {SCENARIO_WALL_LIMIT:?} of wall time: it waits on something \
             other than the virtual clock"
        )),
    };
    Box::pin(lab.finish(failed)).await
}

/// A future whose panic is caught and returned as its message.
struct Caught<F>(Pin<Box<F>>);

impl<F: Future> Future for Caught<F> {
    type Output = Result<F::Output, String>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = self.0.as_mut();
        match std::panic::catch_unwind(AssertUnwindSafe(|| inner.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(panic) => Poll::Ready(Err(panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
                .unwrap_or_else(|| "a panic without a message".to_owned()))),
        }
    }
}

/// An identity with its own Dispatch and its own signer.
pub struct Owner {
    name: String,
    signer: Signer,
}

/// An action measured: its file's text, its calls, and any disagreement with the harness.
struct Measured {
    action: Action,
    text: String,
    calls: Vec<Call>,
    disagreement: Option<String>,
}

/// One scenario's world, its virtual clock, and the record of every measured app's calls.
pub struct Lab {
    pub world: World,
    pub clock: Arc<VirtualClock>,
    /// The payment method every app pays with, behind the recording one.
    pub fake_rail: Arc<FakeRail>,
    calls: Arc<Calls>,
    rail: Arc<RecordingRail>,
    timer: Arc<RecordingTimer>,
    names: Mutex<Names>,
    /// Each identity's public key, for the Homeserver's count of `identity.json` reads.
    identities: Mutex<Vec<[u8; 32]>>,
    measured: Mutex<Vec<Measured>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Lab {
    /// A lab on a fresh world of `backend`; `None` when the backend isn't configured here.
    fn start(backend: Backend) -> TestResult<Option<Self>> {
        let Some(world) = World::start(backend)? else {
            return Ok(None);
        };
        let clock = VirtualClock::new(world.clock().clone());
        let calls = Arc::new(Calls::default());
        let fake = Arc::new(FakeRail::with_clock(world.clock().clone()));
        Ok(Some(Self {
            rail: Arc::new(RecordingRail::new(
                fake.clone(),
                calls.clone(),
                clock.clone(),
            )),
            fake_rail: fake,
            timer: Arc::new(RecordingTimer {
                calls: calls.clone(),
                clock: clock.clone(),
            }),
            world,
            clock,
            calls,
            names: Mutex::new(Names::default()),
            identities: Mutex::new(Vec::new()),
            measured: Mutex::new(Vec::new()),
        }))
    }

    /// Create `name`'s identity, its Dispatch at an origin of its own, and its signer.
    pub async fn enroll(&self, name: &str) -> TestResult<Owner> {
        Box::pin(self.enroll_with(name, false)).await
    }

    /// [`Lab::enroll`], with the signer's own calls recorded too, under the caller
    /// `<name>-signer`, for an action that counts its approval of an app.
    pub async fn enroll_with_recorded_signer(&self, name: &str) -> TestResult<Owner> {
        Box::pin(self.enroll_with(name, true)).await
    }

    async fn enroll_with(&self, name: &str, record_signer: bool) -> TestResult<Owner> {
        let origin = format!("https://{name}.counts.test");
        Box::pin(self.add_dispatch(&origin, &[name])).await?;
        Box::pin(self.signer(name, &origin, record_signer)).await
    }

    /// Create the identities `names` and their signers, all hosted by one Dispatch at an
    /// origin of its own: one service and one test database for them all.
    pub async fn enroll_on_one_dispatch(&self, names: &[&str]) -> TestResult<Vec<Owner>> {
        let origin = format!("https://{}.counts.test", names.join("-"));
        Box::pin(self.add_dispatch(&origin, names)).await?;
        let mut owners = Vec::with_capacity(names.len());
        for name in names {
            owners.push(Box::pin(self.signer(name, &origin, false)).await?);
        }
        Ok(owners)
    }

    /// Create the identities `names` and a Dispatch at `origin` hosting them.
    async fn add_dispatch(&self, origin: &str, names: &[&str]) -> TestResult {
        let mut identities = Vec::with_capacity(names.len());
        for name in names {
            let identity = self.world.identity(name)?;
            lock(&self.names).add(identity.key().id(), (*name).to_owned());
            lock(&self.identities).push(identity.public());
            identities.push(identity);
        }
        let hosted: Vec<_> = identities.iter().collect();
        Box::pin(self.world.add_dispatch(origin, &hosted)).await?;
        Ok(())
    }

    /// The signer of `name`'s identity, at its Dispatch at `origin`.
    async fn signer(&self, name: &str, origin: &str, record_signer: bool) -> TestResult<Owner> {
        let identity = self.world.identity(name)?;
        let mut env = self
            .world
            .signer_env(&identity, Arc::new(MemoryStore::new()))?;
        if record_signer {
            env = self
                .recording(name, &format!("{name}-signer"))?
                .wrap_signer(env);
        }
        env.protocols = Protocols::new(vec![Arc::new(paykit_lib::signer::PaykitProtocol)])?;
        let mut signer =
            Box::pin(Signer::create(env, self.world.keyring(&identity)?, origin)).await?;
        Box::pin(signer.resume()).await?;
        Ok(Owner {
            name: name.to_owned(),
            signer,
        })
    }

    /// The decorators' shared state for the caller `caller` of `identity`.
    fn recording(&self, identity: &str, caller: &str) -> TestResult<Recording> {
        Ok(Recording {
            calls: self.calls.clone(),
            clock: self.clock.clone(),
            caller: caller.to_owned(),
            own_id: self.world.identity(identity)?.key().id(),
        })
    }

    /// `owner`'s app `app` on `store`, every collaborator recorded.
    fn env(&self, owner: &Owner, app: &str, store: Arc<MemoryStore>) -> TestResult<AppEnv> {
        paykit_sdk::send_before_return();
        Ok(self
            .recording(&owner.name, app)?
            .wrap(self.world.app_env(store)))
    }

    /// Join `owner`'s Paykit app `app` with `scopes` on a store of its own, which it
    /// returns too: the signer approves the scopes, and the app joins and reads its feed
    /// until its first listing is done, as a joined wallet does.
    pub async fn join(
        &self,
        owner: &mut Owner,
        app: &str,
        scopes: RequestedScopes,
    ) -> TestResult<(Paykit, Arc<MemoryStore>)> {
        Box::pin(self.join_with(owner, app, scopes, PaykitConfig::default())).await
    }

    /// [`Lab::join`], the app on `config`.
    pub async fn join_with(
        &self,
        owner: &mut Owner,
        app: &str,
        scopes: RequestedScopes,
        config: PaykitConfig,
    ) -> TestResult<(Paykit, Arc<MemoryStore>)> {
        let approval = Box::pin(self.approve(owner, app, scopes)).await?;
        self.world.advance_ms(1_000);
        Box::pin(self.join_approved(owner, approval, config)).await
    }

    /// `owner`'s signer reviews and approves its app `app` with `scopes`, and notes the
    /// approval delivered, as the signer does before the app joins.
    pub async fn approve(
        &self,
        owner: &mut Owner,
        app: &str,
        scopes: RequestedScopes,
    ) -> TestResult<Approval> {
        let identity = self.world.identity(&owner.name)?;
        let keys = self.world.app_keys(&identity, app)?;
        lock(&self.names).add(
            zbase32_encode(&keys.app_id_bytes()),
            format!("{}/{app}", owner.name),
        );
        let names: Vec<&str> = scopes.scopes.iter().map(String::as_str).collect();
        let asking = Asking::for_scopes_with_paths(keys, &names, &[], hash(app.as_bytes()))?;
        let review = owner.signer.review(asking.request.signed(), &asking.auth)?;
        let approved = Box::pin(owner.signer.approve(review)).await?;
        Box::pin(owner.signer.claim_delivered(&approved.request)).await?;
        Ok(Approval {
            app: app.to_owned(),
            asking,
            approved,
        })
    }

    /// The app `approval` approved joins on `config` and a store of its own, which it
    /// returns too, and reads its feed until its first listing is done.
    pub async fn join_approved(
        &self,
        owner: &Owner,
        approval: Approval,
        config: PaykitConfig,
    ) -> TestResult<(Paykit, Arc<MemoryStore>)> {
        let Approval {
            app,
            asking,
            approved,
        } = approval;
        let identity = self.world.identity(&owner.name)?;
        let store = Arc::new(MemoryStore::new());
        let mut paykit = Box::pin(Paykit::join(
            self.env(owner, &app, store.clone())?,
            config,
            asking.join_request(identity.public(), &approved)?,
            self.rail.clone(),
            self.timer.clone(),
        ))
        .await?;
        for _ in 0..8 {
            let read = Box::pin(paykit.receive(None)).await?;
            if !read.report.more && read.records_unlisted.is_none() {
                return Ok((paykit, store));
            }
        }
        Err(format!("{app}'s first listing did not finish").into())
    }

    /// Restore `owner`'s app `app` from `backup` into a fresh store, as a host does on a new
    /// device.
    pub async fn restore(
        &self,
        owner: &Owner,
        app: &str,
        backup: &PaykitBackup,
    ) -> TestResult<Paykit> {
        Ok(Box::pin(Paykit::restore(
            self.env(owner, app, Arc::new(MemoryStore::new()))?,
            PaykitConfig::default(),
            backup,
            self.rail.clone(),
            self.timer.clone(),
        ))
        .await?)
    }

    /// Open `owner`'s app `app`, with App ID `app_id`, again from `store`.
    pub async fn load(
        &self,
        owner: &Owner,
        app: &str,
        app_id: [u8; 16],
        store: Arc<MemoryStore>,
    ) -> TestResult<Paykit> {
        Box::pin(self.load_with(owner, app, app_id, store, PaykitConfig::default())).await
    }

    /// [`Lab::load`], the app on `config`.
    pub async fn load_with(
        &self,
        owner: &Owner,
        app: &str,
        app_id: [u8; 16],
        store: Arc<MemoryStore>,
        config: PaykitConfig,
    ) -> TestResult<Paykit> {
        Ok(Box::pin(Paykit::load(
            self.env(owner, app, store)?,
            config,
            app_id,
            self.rail.clone(),
            self.timer.clone(),
        ))
        .await?)
    }

    /// A payer's wallet and a seller's shop, each of an identity of its own; with `admit`,
    /// each admits the other, as a payer and a seller do at a checkout.
    pub async fn checkout(&self, admit: bool) -> TestResult<Checkout> {
        let parties = Parties {
            admit,
            wallet: AppScopes::new().pay().manage_contacts().build()?,
            shop: AppScopes::new().request().manage_contacts().build()?,
            shop_config: PaykitConfig::default(),
        };
        Box::pin(self.checkout_with(parties)).await
    }

    /// [`Lab::checkout`], the apps' scopes and the shop's config as `parties` gives them.
    pub async fn checkout_with(&self, parties: Parties) -> TestResult<Checkout> {
        let mut payer = Box::pin(self.enroll("payer")).await?;
        let mut seller = Box::pin(self.enroll("seller")).await?;
        let (mut wallet, wallet_store) =
            Box::pin(self.join(&mut payer, "wallet", parties.wallet)).await?;
        let (mut shop, _) =
            Box::pin(self.join_with(&mut seller, "shop", parties.shop, parties.shop_config))
                .await?;
        if parties.admit {
            Box::pin(admit_each_other(&mut wallet, &mut shop)).await?;
        }
        Ok(Checkout {
            payer,
            wallet,
            wallet_store,
            shop,
        })
    }

    /// Whether this lab's backend counts `action`: the scripted backend counts every action,
    /// the service every one but those [`targets::SCRIPTED_ONLY`] lists. A scenario skips
    /// an action this refuses, and measuring it fails.
    pub fn counts(&self, action: &Action) -> bool {
        counted_on(self.world.backend(), action.name)
    }

    /// How many times the Homeserver served an `identity.json`, of any identity.
    fn identity_reads(&self) -> u64 {
        lock(&self.identities)
            .iter()
            .map(|identity| self.world.files().identity_reads(identity))
            .sum()
    }

    /// Measure `call`, one `action`: record everything the apps do from its start to its
    /// end, check the Dispatch requests against the harness's own record of them, and keep
    /// the action's text for [`Lab::finish`]. Returns what `call` returned.
    pub async fn measure<T>(
        &self,
        action: &Action,
        call: impl Future<Output = TestResult<T>>,
    ) -> TestResult<T> {
        let (output, recorded, _) = Box::pin(self.record(action, call)).await?;
        lock(&self.measured).push(recorded);
        Ok(output)
    }

    /// Measure `call` as [`Lab::measure`] does, without an observed file of its own: for a
    /// measure the caller files itself, as `growth.rs` files the cost at two history sizes
    /// in one file. A disagreement with the harness fails at once. Returns what `call`
    /// returned, and the action's span and calls.
    pub async fn measure_unfiled<T>(
        &self,
        action: &Action,
        call: impl Future<Output = TestResult<T>>,
    ) -> TestResult<(T, ActionSpan, Vec<Call>)> {
        let (output, recorded, (span, calls)) = Box::pin(self.record(action, call)).await?;
        if let Some(disagreement) = recorded.disagreement {
            return Err(format!("{}: {disagreement}", action.name).into());
        }
        Ok((output, span, calls))
    }

    /// Record everything the apps do while `call` runs, and check the Dispatch requests
    /// against the harness's own record of them. Before the action starts and after it
    /// returns, it waits for every request sent on a task of its own to be answered, at no
    /// cost in virtual time: each such request then reaches the harness within the action
    /// that sent it. Returns what `call` returned, the action measured, and its span and
    /// calls.
    async fn record<T>(
        &self,
        action: &Action,
        call: impl Future<Output = TestResult<T>>,
    ) -> TestResult<(T, Measured, (ActionSpan, Vec<Call>))> {
        if !self.counts(action) {
            return Err(format!(
                "{}: counted on the scripted backend only (SCRIPTED_ONLY in targets.rs): skip \
                 it here with Lab::counts",
                action.name
            )
            .into());
        }
        // A step before this action may have sent a request on a task of its own and not
        // waited for it. Wait for its answer before taking the starting positions, so that
        // the harness and the Homeserver see it before this action, not inside it. The wait
        // takes no virtual time.
        self.clock.detached_answered().await;
        let trace_from = self.world.trace().lines.len();
        let reads_from = self.identity_reads();
        let index = self.calls.start_action(self.clock.now_ms());
        let output = call.await;
        self.calls.end_action(self.clock.now_ms());
        // The action's calls as they stood when it returned: a request it left open stays
        // open in its record.
        let recorded = self.calls.of_action(index);
        // A request the action sent on a task of its own and didn't wait for may not have
        // reached its callee yet, as the task runs only once this one yields. Wait for its
        // answer, so that the harness and the Homeserver have seen it before they are read
        // and it isn't counted in the next action. The wait takes no virtual time.
        self.clock.detached_answered().await;
        let output = output.map_err(|error| format!("{}: {error}", action.name))?;
        let (span, calls) =
            recorded.ok_or_else(|| format!("{}: the action was not recorded", action.name))?;

        // The harness's lines of this action: its Dispatch requests, with the caller cut
        // from each label, as `METHOD path`.
        let harness: Vec<HarnessRequest> = self
            .world
            .trace()
            .lines
            .iter()
            .skip(trace_from)
            .filter(|line| !line.label.starts_with("outcome "))
            .map(|line| HarnessRequest {
                label: line
                    .label
                    .split_once(' ')
                    .map_or(line.label.clone(), |(_, rest)| rest.to_owned()),
                call: line.call,
            })
            .collect();
        let names = lock(&self.names).clone();
        let mut disagreements = Vec::new();
        if let Err(disagreement) = agree(&dispatch_labels(&calls, &names), &harness) {
            disagreements.push(disagreement);
        }
        let served = self.identity_reads().saturating_sub(reads_from);
        let read = calls
            .iter()
            .filter(|call| {
                matches!(&call.kind, CallKind::Net(net)
                    if !net.callee.is_dispatch() && net.method == "GET"
                        && net.path.ends_with("/identity.json"))
            })
            .count() as u64;
        if served != read {
            disagreements.push(format!(
                "the decorators counted {read} identity.json reads and the Homeserver served {served}"
            ));
        }
        let text = render(action, &span, &calls, &names, &harness);
        let recorded = Measured {
            action: *action,
            text,
            calls: calls.clone(),
            disagreement: (!disagreements.is_empty()).then(|| disagreements.join("\n")),
        };
        Ok((output, recorded, (span, calls)))
    }

    /// The text of the action `name` measured so far, as its observed file holds it.
    pub fn text_of(&self, name: &str) -> Option<String> {
        lock(&self.measured)
            .iter()
            .find(|measured| measured.action.name == name)
            .map(|measured| measured.text.clone())
    }

    /// The calls of the action `name` measured so far, in their order.
    pub fn calls_of(&self, name: &str) -> Option<Vec<Call>> {
        lock(&self.measured)
            .iter()
            .find(|measured| measured.action.name == name)
            .map(|measured| measured.calls.clone())
    }

    /// Check every action measured against its observed file (or write the files) and
    /// against its Paykit spec 14 target (`targets.rs`), and close the world. Fails with
    /// every mismatch, disagreement and missed target found, and with `failed`, the
    /// scenario's own failure, if it failed, first.
    ///
    /// The actions checked are those whose call returned: [`Lab::measure`] keeps an action
    /// only then, so an action the scenario's failure cut short is never checked as if it were
    /// whole. A failed scenario writes no file: while writing, its actions are not compared
    /// either. A scenario that passed writes its files before its targets are checked, so it
    /// has written them even when it then fails on a target or a disagreement; the result
    /// says so.
    async fn finish(self, failed: Option<String>) -> Ran {
        let mut failures = Vec::new();
        let files_checked = failed.is_none() || !observed::writing();
        if let Some(error) = failed {
            failures.push(format!("the scenario failed: {error}"));
            if !files_checked {
                failures.push(not_written());
            }
        }
        let mut every_check_passed = true;
        for measured in lock(&self.measured).iter() {
            if let Some(disagreement) = &measured.disagreement {
                failures.push(format!("{}: {disagreement}", measured.action.name));
            }
            if files_checked {
                if let Err(mismatch) =
                    observed::check(self.world.backend(), measured.action.name, &measured.text)
                {
                    every_check_passed = false;
                    failures.push(format!("{}: {mismatch}", measured.action.name));
                }
            }
            if let Err(miss) = targets::check(measured.action.name, &measured.text) {
                failures.push(miss);
            }
        }
        Ran {
            result: report(failures, self.world.close().await),
            wrote: wrote_files(observed::writing(), files_checked, every_check_passed),
        }
    }
}

/// Whether a run wrote its observed files: it was `writing`, its files were checked, which
/// writes them, and every write succeeded. Only then does the service run write its own
/// files against the shared ones ([`runs_after`]): after a failed write, the shared file
/// is the old one.
fn wrote_files(writing: bool, files_checked: bool, every_check_passed: bool) -> bool {
    writing && files_checked && every_check_passed
}

/// The failure that says a failed scenario wrote no observed file.
pub fn not_written() -> String {
    format!(
        "no observed file was written: {} writes only from a scenario that passed",
        observed::WRITE_REQUEST_COUNTS
    )
}

/// `failures`, with the world's failure to close, if it failed, after them, as one failure;
/// none when there are none.
fn report(mut failures: Vec<String>, closed: Result<(), impl fmt::Display>) -> TestResult {
    if let Err(error) = closed {
        failures.push(format!("closing the world: {error}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(Box::new(Failure(failures.join("\n\n"))))
    }
}

/// The failures of a scenario. The test harness prints a failed test's error with `Debug`,
/// which would quote a `String` on one line; this prints the text as written, so a diff
/// reads line by line.
struct Failure(String);

impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Failure {}

/// A payer's wallet and a seller's shop ([`Lab::checkout`]).
pub struct Checkout {
    pub payer: Owner,
    pub wallet: Paykit,
    /// The wallet's store, for opening it again.
    pub wallet_store: Arc<MemoryStore>,
    pub shop: Paykit,
}

/// What [`Lab::checkout_with`] sets up: whether the two admit each other, each app's
/// scopes, and the shop's config.
pub struct Parties {
    pub admit: bool,
    pub wallet: RequestedScopes,
    pub shop: RequestedScopes,
    pub shop_config: PaykitConfig,
}

/// An app its signer approved ([`Lab::approve`]), not joined yet.
pub struct Approval {
    app: String,
    asking: Asking,
    approved: ApprovedRequest,
}

/// `a` and `b` admit each other, each allowing the other to connect.
pub async fn admit_each_other(a: &mut Paykit, b: &mut Paykit) -> TestResult {
    let (a_id, b_id) = (a.identity(), b.identity());
    Box::pin(a.allow_connect(&b_id)).await?;
    Box::pin(b.allow_connect(&a_id)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use pubky_dispatch_client::transport::{Request, TimeoutClass};

    use super::*;

    #[test]
    fn test_request_counts_writing_runs_the_service_only_after_the_scripted_run_wrote() {
        assert!(runs_after(Backend::Scripted, true, false));
        // The scripted run wrote the shared files, whether or not it then missed a target.
        assert!(runs_after(Backend::Service, true, true));
        // The scripted run failed before writing them.
        assert!(!runs_after(Backend::Service, true, false));
        // Comparing, every backend runs and reports its own failures.
        assert!(runs_after(Backend::Service, false, false));
    }

    #[test]
    fn test_request_counts_writing_counts_as_written_only_when_every_write_succeeded() {
        assert!(wrote_files(true, true, true));
        // A write or a rename failed: the shared file may be the old one.
        assert!(!wrote_files(true, true, false));
        assert!(!runs_after(
            Backend::Service,
            true,
            wrote_files(true, true, false)
        ));
        // The scenario failed, so no file was written.
        assert!(!wrote_files(true, false, true));
        // Comparing writes nothing.
        assert!(!wrote_files(false, true, true));
    }

    #[test]
    fn test_request_counts_service_skips_the_actions_counted_on_the_scripted_backend_only() {
        assert!(counted_on(Backend::Scripted, "idle_foreground_10_minutes"));
        assert!(!counted_on(Backend::Service, "idle_foreground_10_minutes"));
        assert!(counted_on(Backend::Service, "send_request_warm"));
    }

    #[tokio::test]
    async fn test_request_counts_record_waits_for_a_request_the_action_did_not_await() -> TestResult
    {
        on_both_backends(async |lab: &Lab| {
            let owner = Box::pin(lab.enroll("payer")).await?;
            let transport = lab
                .env(&owner, "wallet", Arc::new(MemoryStore::new()))?
                .transport;
            let payer = lab.world.identity("payer")?.key().id();
            let request = Request {
                method: "GET".to_owned(),
                origin: "https://payer.counts.test".to_owned(),
                path_and_query: format!("/v1/{payer}/allow"),
                headers: Vec::new(),
                body: Vec::new(),
                timeout: TimeoutClass::Ordinary,
            };
            let before = lab.clock.now_ms();
            let (pending, sent, _) = Box::pin(lab.record(&UNFILED, async move {
                let mut send = transport.send(request);
                // The first poll records the request and starts its task; the action then
                // returns without waiting for the answer.
                let first = std::future::poll_fn(|cx| Poll::Ready(send.as_mut().poll(cx)));
                Ok(first.await.is_pending())
            }))
            .await?;
            assert!(pending, "the request was answered in its first poll");
            assert_eq!(sent.disagreement, None);
            for expected in [
                "  requests: 1\n",
                "  requests still open at the end: 1\n",
                "wallet -> own-dispatch GET /v1/{payer}/allow [get_allow] -> open at the end",
            ] {
                assert!(
                    sent.text.contains(expected),
                    "missing {expected:?} in:\n{}",
                    sent.text
                );
            }
            // The request reached the harness within its own action, not in the next one.
            let (_, next, _) = Box::pin(lab.record(&UNFILED, async { Ok(()) })).await?;
            assert_eq!(next.disagreement, None);
            assert!(next.text.contains("  requests: 0\n"), "{}", next.text);
            // Waiting for the answer moved no virtual time.
            assert_eq!(lab.clock.now_ms(), before);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn test_request_counts_record_waits_for_a_request_sent_before_the_action() -> TestResult {
        on_both_backends(async |lab: &Lab| {
            let owner = Box::pin(lab.enroll("payer")).await?;
            let transport = lab
                .env(&owner, "wallet", Arc::new(MemoryStore::new()))?
                .transport;
            let payer = lab.world.identity("payer")?.key().id();
            let request = Request {
                method: "GET".to_owned(),
                origin: "https://payer.counts.test".to_owned(),
                path_and_query: format!("/v1/{payer}/allow"),
                headers: Vec::new(),
                body: Vec::new(),
                timeout: TimeoutClass::Ordinary,
            };
            let before = lab.clock.now_ms();
            // A step no action measures sends the request and moves on without its answer.
            // The first poll records the request and starts its task, which hasn't run yet.
            let mut send = transport.send(request);
            let first = std::future::poll_fn(|cx| Poll::Ready(send.as_mut().poll(cx))).await;
            assert!(
                first.is_pending(),
                "the request was answered in its first poll"
            );
            drop(send);
            // The next action sends nothing, and the request reaches the harness before it.
            let (_, next, _) = Box::pin(lab.record(&UNFILED, async { Ok(()) })).await?;
            assert_eq!(next.disagreement, None);
            assert!(next.text.contains("  requests: 0\n"), "{}", next.text);
            // Waiting for the answer moved no virtual time.
            assert_eq!(lab.clock.now_ms(), before);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn test_request_counts_report_a_failure_on_each_backend() -> TestResult {
        let runs = AtomicUsize::new(0);
        let result = on_both_backends(async |lab: &Lab| {
            runs.fetch_add(1, Ordering::SeqCst);
            assert!(
                lab.world.backend() != Backend::Scripted,
                "a failed assertion"
            );
            Err("a failure the scenario returned".into())
        })
        .await;
        let failure = result.err().ok_or("a failing scenario passed")?.to_string();
        // Scripted fails its assertion, and the service, when it is configured, still runs
        // and reports the failure it returned.
        assert!(
            failure.contains("Scripted: the scenario failed: panicked: a failed assertion"),
            "{failure}"
        );
        match runs.load(Ordering::SeqCst) {
            1 => {}
            2 => assert!(
                failure.contains("Service: the scenario failed: a failure the scenario returned"),
                "{failure}"
            ),
            other => return Err(format!("the scenario ran {other} times").into()),
        }
        Ok(())
    }

    /// An action with no observed file and no row in the targets table.
    const UNFILED: Action = Action {
        name: "unfiled_test_action",
        what: "an action only the test of a failed scenario measures",
        window: false,
        store_bytes_vary: false,
    };

    #[tokio::test]
    async fn test_request_counts_report_the_actions_measured_before_a_failed_scenario() -> TestResult
    {
        let runs = AtomicUsize::new(0);
        let result = on_both_backends(async |lab: &Lab| {
            runs.fetch_add(1, Ordering::SeqCst);
            Box::pin(lab.measure(&UNFILED, async { Ok(()) })).await?;
            panic!("a failed assertion after the measure");
        })
        .await;
        let failure = result.err().ok_or("a failing scenario passed")?.to_string();
        // The scenario's failure first, then the checks of the action it measured.
        assert!(
            failure.starts_with(
                "Scripted: the scenario failed: panicked: a failed assertion after the measure"
            ),
            "{failure}"
        );
        assert!(
            failure.contains("unfiled_test_action has no row in the targets table"),
            "{failure}"
        );
        if observed::writing() {
            assert!(
                failure.contains("no observed file was written"),
                "{failure}"
            );
            assert!(!observed::shared_path(UNFILED.name).exists());
        } else {
            assert!(
                failure.contains(
                    "unfiled_test_action: paykit-sdk/tests/request_counts/observed/\
                     unfiled_test_action.txt: no such file"
                ),
                "{failure}"
            );
        }
        match runs.load(Ordering::SeqCst) {
            1 => {}
            2 => assert!(
                failure.contains("Service: the scenario failed: panicked"),
                "{failure}"
            ),
            other => return Err(format!("the scenario ran {other} times").into()),
        }
        Ok(())
    }

    #[test]
    fn test_request_counts_report_keeps_the_failures_when_closing_fails() {
        let failure = report(
            vec!["send_request_warm: request counts differ".to_owned()],
            Err("the database could not be dropped"),
        )
        .expect_err("a failed close passed");
        assert_eq!(
            failure.to_string(),
            "send_request_warm: request counts differ\n\n\
             closing the world: the database could not be dropped"
        );
        assert!(report(Vec::new(), Err("the database could not be dropped")).is_err());
        assert!(report(Vec::new(), Ok::<(), &str>(())).is_ok());
    }
}
