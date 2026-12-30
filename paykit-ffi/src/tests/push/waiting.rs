//! A push call that waits for the relay or for the service: the wallet's other calls go on, and
//! what the wallet is told meanwhile decides what becomes of it (Dispatch spec 9).

use super::{
    delivery_events, pushing_wallet, refused, relay, run, Account, Answer, ScriptedRelay,
    TestResult, RELAY_URL,
};
use crate::{
    push::{ApnsEnv, PushPlatform},
    tests::{
        lookups::soon,
        periods::{paid, Wallets},
        wallet::enrolled_payer,
    },
    DeliveryEvent, LeaveOutcome, NativeWallet, PaymentOptions, WalletError, WalletPushRegistration,
    WalletPushRelay,
};
use pubky_dispatch_harness::{Backend, World};
use serde_json::Value;
use std::{
    future::{poll_fn, Future},
    pin::Pin,
    sync::{atomic::Ordering, Arc},
    task::Poll,
    time::Duration,
};
use tokio::{
    sync::{oneshot, Notify},
    task::JoinHandle,
};

type Call<T> = JoinHandle<Result<T, WalletError>>;

/// What a registration waits for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Wait {
    /// The service, to show the app's own entry. The start goes right after it, in the same turn.
    Look,
    /// The service, to start the registration.
    Start,
    Relay,
    /// The wallet, which another call holds, with the relay's answer.
    Turn,
    /// The service, to set the handles.
    Set,
}

const WAITS: [Wait; 5] = [Wait::Look, Wait::Start, Wait::Relay, Wait::Turn, Wait::Set];

/// Wait until `met`.
#[track_caller]
fn until(met: impl Fn() -> bool) -> impl Future<Output = ()> {
    soon(async move {
        while !met() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
}

fn register(wallet: &Arc<NativeWallet>, token: &str) -> Call<WalletPushRegistration> {
    register_for(wallet, PushPlatform::Fcm, token)
}

fn register_for(
    wallet: &Arc<NativeWallet>,
    platform: PushPlatform,
    token: &str,
) -> Call<WalletPushRegistration> {
    let relay = WalletPushRelay {
        platform,
        ..relay()
    };
    let call = wallet
        .clone()
        .register_push(relay, RELAY_URL.into(), token.into());
    tokio::spawn(call)
}

fn rotate(wallet: &Arc<NativeWallet>) -> Call<WalletPushRegistration> {
    tokio::spawn(wallet.clone().rotate_push_key(relay()))
}

/// Whom the registrations of a wallet wait for.
struct Others<'a> {
    world: &'a World,
    scripted: Arc<ScriptedRelay>,
    /// Ends the other call that holds the wallet ([`Wait::Turn`]).
    busy: Arc<Notify>,
}

impl<'a> Others<'a> {
    fn new(world: &'a World, scripted: &Arc<ScriptedRelay>) -> Self {
        Self {
            world,
            scripted: scripted.clone(),
            busy: Arc::default(),
        }
    }

    /// Hold the next request of this kind.
    fn hold(&self, method: &str, path: &str) {
        self.world.hold_back_next(method, path);
    }

    async fn is_held(&self) {
        until(|| self.world.held_back_now() > 0).await;
    }

    /// A registration of `wallet` that has come as far as `wait`, which lasts until
    /// [`Self::go_on`].
    async fn registering(
        &self,
        wallet: &Arc<NativeWallet>,
        wait: Wait,
    ) -> Call<WalletPushRegistration> {
        let begin = |wallet: &_| register(wallet, "device-token");
        self.waiting(wallet, wait, begin).await
    }

    /// [`Self::registering`], for the registration or rotation that `begin` makes.
    async fn waiting(
        &self,
        wallet: &Arc<NativeWallet>,
        wait: Wait,
        begin: impl Fn(&Arc<NativeWallet>) -> Call<WalletPushRegistration>,
    ) -> Call<WalletPushRegistration> {
        if matches!(wait, Wait::Look | Wait::Start) {
            match wait {
                Wait::Look => self.hold("GET", "/directory"),
                _ => self.hold("PUT", "/push"),
            }
            let call = begin(wallet);
            self.is_held().await;
            return call;
        }
        let asked = self.scripted.calls();
        self.scripted.silent.send_replace(true);
        let call = begin(wallet);
        until(|| self.scripted.calls() > asked).await;
        if wait == Wait::Turn {
            let (wallet, busy) = (wallet.clone(), self.busy.clone());
            let (holds, held) = oneshot::channel();
            tokio::task::spawn_local({
                let wallet = wallet.clone();
                async move {
                    let other = wallet.lend(async |_| {
                        let _ = holds.send(());
                        busy.notified().await;
                    });
                    other.await.unwrap();
                }
            });
            soon(held).await.unwrap();
            self.scripted.silent.send_replace(false);
            until(|| wallet.call_waits()).await;
        }
        if wait == Wait::Set {
            self.hold("PUT", "/push");
            self.scripted.silent.send_replace(false);
            self.is_held().await;
        }
        call
    }

    /// Let the relay and the service answer, and the other call end.
    fn go_on(&self) {
        self.scripted.silent.send_replace(false);
        self.world.let_go();
        self.busy.notify_one();
    }
}

/// Payments, by hand and under an Allowance, are made while the relay doesn't answer.
async fn payments_beside_a_silent_relay(world: &World) -> TestResult {
    let mut wallets = Box::pin(Wallets::open(world, true)).await?;
    let once = wallets.send_request("btc", false).await?;
    let hourly = wallets.send_request("btc", true).await?;
    let (period, allowance) = (wallets.first()?, wallets.allowance().await?);
    let accepted = wallets
        .payer
        .accept_subscription_under_allowance(hourly.clone(), allowance.into());
    accepted.await?;
    wallets.payer.shutdown().await?;
    let (host, scripted) = ScriptedRelay::on(&wallets.host);
    wallets.payer = host.load(wallets.app_id.clone()).await?;
    let wallet = &wallets.payer;
    // An automatic payment waits for the messages that came meanwhile.
    delivery_events(wallet).await?;

    let others = Others::new(world, &scripted);
    let registering = others.registering(wallet, Wait::Relay).await;
    let options = PaymentOptions::default();
    paid(soon(wallet.pay_request(once, options)).await?)?;
    paid(soon(wallet.pay_period_under_allowance(hourly, period, None)).await?)?;
    assert!(!registering.is_finished());
    assert_eq!(wallets.account.calls.load(Ordering::SeqCst), 2);

    others.go_on();
    assert_eq!(soon(registering).await??.handles, 1);
    wallets.close().await
}

#[test]
fn test_push_waiting_for_the_relay_holds_up_no_payment_on_scripted() {
    run(Backend::Scripted, payments_beside_a_silent_relay);
}
#[test]
fn test_push_waiting_for_the_relay_holds_up_no_payment_on_postgresql() {
    run(Backend::Service, payments_beside_a_silent_relay);
}

/// A call that comes while a registration is at the service waits for the step under way, and goes
/// before the next one. A payment is several such calls, and one that comes then is made while the
/// relay doesn't answer.
async fn calls_between_two_steps(world: &World) -> TestResult {
    let mut wallets = Box::pin(Wallets::open(world, false)).await?;
    let request = wallets.send_request("btc", false).await?;
    wallets.payer.shutdown().await?;
    let (host, scripted) = ScriptedRelay::on(&wallets.host);
    wallets.payer = host.load(wallets.app_id.clone()).await?;
    let wallet = &wallets.payer;

    let others = Others::new(world, &scripted);
    scripted.silent.send_replace(true);
    // The step after the start is held.
    world.hold_back_after(("PUT", "/push"), "GET", "/directory");
    // The wallet is busy until all three wait for it, the registration first.
    let (registering, paying, reading) = wallet
        .lend(async |_| {
            let registering = register(wallet, "device-token");
            until(|| wallet.call_waits()).await;
            let paying = begun(wallet.pay_request(request, PaymentOptions::default())).await;
            (registering, paying, begun(wallet.payments()).await)
        })
        .await?;
    soon(reading).await?;
    others.is_held().await;
    world.let_go();
    paid(soon(paying).await?)?;
    assert!(!registering.is_finished());
    // The start alone: no handles are set before the relay answers.
    assert_eq!(scripted.handles_written(), [0]);

    others.go_on();
    assert_eq!(soon(registering).await??.handles, 1);
    assert_eq!(wallets.account.calls.load(Ordering::SeqCst), 1);
    wallets.close().await
}

#[test]
fn test_push_waiting_for_the_service_holds_up_a_call_for_one_step() {
    run(Backend::Scripted, calls_between_two_steps);
}

/// Pushes the user turns off while a registration waits stay off, whatever is answered later.
async fn removed_while_it_waits(world: &World, wait: Wait) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    let others = Others::new(world, &scripted);
    let registering = others.registering(&wallet, wait).await;
    let removing = wallet.clone().unregister_push();
    if wait == Wait::Relay {
        soon(removing).await?;
        assert!(!registering.is_finished());
        others.go_on();
        refused(soon(registering).await?, "retry_later", "client_not_now")?;
        assert!(!delivery_events(&wallet)
            .await?
            .iter()
            .any(|e| matches!(e, DeliveryEvent::PushRegistered { .. })));
    } else {
        let removing = begun(removing).await;
        others.go_on();
        soon(removing).await?;
        // It may have been done before the removal.
        let _ = soon(registering).await?;
    }
    let handles = scripted.handles.lock().unwrap().clone();
    assert_eq!(handles.last(), Some(&vec![]), "{wait:?}");
    let calls = scripted.calls();
    assert!(wallet.clone().reregister_push(relay()).await?.is_none());
    assert_eq!(scripted.handles.lock().unwrap().len(), handles.len());
    assert_eq!(scripted.calls(), calls);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_removed_while_a_registration_waits_stays_removed_on_scripted() {
    for wait in WAITS {
        run(Backend::Scripted, async move |world| {
            removed_while_it_waits(world, wait).await
        });
    }
}
#[test]
fn test_push_removed_while_a_registration_waits_stays_removed_on_postgresql() {
    for wait in WAITS {
        run(Backend::Service, async move |world| {
            removed_while_it_waits(world, wait).await
        });
    }
}

/// A push call made while a registration waits for the relay.
#[derive(Clone, Copy, PartialEq)]
enum Later {
    Removal,
    OtherGateway,
    /// Then one for the first gateway again, which doesn't reach the service.
    OtherGatewayAndBack,
}

/// A removal, or a registration for another APNs gateway, stands from its beginning: a registration
/// that waits for the relay meanwhile sets no handle, also when the service's answer to the later
/// call is lost.
async fn later_call_loses_its_answer(world: &World, later: Later) -> TestResult {
    let removes = later == Later::Removal;
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    let others = Others::new(world, &scripted);
    let begin = |env| register_for(&wallet, PushPlatform::Apns { env }, "device-token");
    let waiting = others.waiting(&wallet, Wait::Relay, |_| begin(None)).await;
    world.lose_answer("PUT", "/push");
    let lost = if removes {
        soon(wallet.clone().unregister_push()).await.err()
    } else {
        soon(begin(Some(ApnsEnv::Sandbox))).await?.err()
    };
    assert!(
        matches!(lost, Some(WalletError::OutcomeUnknown { .. })),
        "{lost:?}"
    );
    if later == Later::OtherGatewayAndBack {
        world.unreachable("PUT", "/push");
        assert!(soon(begin(None)).await?.is_err());
    }
    others.go_on();
    refused(soon(waiting).await?, "retry_later", "client_not_now")?;
    let before = scripted.handles_written();
    assert!(before.iter().all(|handles| *handles == 0), "{before:?}");

    // The host makes the later call again.
    let handles = if removes {
        soon(wallet.clone().unregister_push()).await?;
        0
    } else {
        soon(begin(Some(ApnsEnv::Sandbox))).await??.handles
    };
    assert_eq!(handles, u64::from(!removes));
    let written = scripted.handles_written();
    assert!(written.len() > before.len());
    assert_eq!(written.last(), Some(&usize::from(!removes)));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_later_call_stands_though_its_answer_is_lost() {
    for later in [
        Later::Removal,
        Later::OtherGateway,
        Later::OtherGatewayAndBack,
    ] {
        run(Backend::Scripted, async move |world| {
            later_call_loses_its_answer(world, later).await
        });
    }
}

/// Pushes the user turns off while a registration or a rotation waits stay off when the relay then
/// fails, also once the host has removed them again, as after any call that was interrupted.
async fn removed_before_the_relay_fails(world: &World, rotates: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    let others = Others::new(world, &scripted);
    let waiting = if rotates {
        soon(register(&wallet, "device-token")).await??;
        scripted.answer(Answer::Unavailable);
        others.waiting(&wallet, Wait::Relay, rotate).await
    } else {
        scripted.answer(Answer::Unavailable);
        others.registering(&wallet, Wait::Relay).await
    };
    soon(wallet.clone().unregister_push()).await?;
    others.go_on();
    refused(
        soon(waiting).await?,
        "retry_later",
        "push_relay_unavailable",
    )?;
    scripted.answer(Answer::Accept);

    let asked = scripted.calls();
    soon(wallet.clone().unregister_push()).await?;
    assert!(wallet.clone().reregister_push(relay()).await?.is_none());
    assert_eq!(scripted.handles.lock().unwrap().last(), Some(&vec![]));
    assert_eq!(scripted.calls(), asked);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_removed_before_the_relay_fails_stays_removed_on_scripted() {
    for rotates in [false, true] {
        run(Backend::Scripted, async move |world| {
            removed_before_the_relay_fails(world, rotates).await
        });
    }
}
#[test]
fn test_push_removed_before_the_relay_fails_stays_removed_on_postgresql() {
    for rotates in [false, true] {
        run(Backend::Service, async move |world| {
            removed_before_the_relay_fails(world, rotates).await
        });
    }
}

/// How the host ends a call that waits.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Shutdown,
    SignOut,
    /// The host stops waiting for the call.
    Drop,
}

/// A registration or a rotation that waits ends with the wallet or its host's wait, and nothing of
/// it follows the turn under way: one that waits for its look still makes the start, which sets no
/// handles. The next load and a receive don't go on with it either. Only the host does, by a
/// registration with the current device token.
async fn ended_while_it_waits(world: &World, rotates: bool, wait: Wait, end: End) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, wallet, app_id, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    wallet.shutdown().await?;
    let (host, scripted) = ScriptedRelay::on(&host);
    let wallet = host.load(app_id.clone()).await?;
    let others = Others::new(world, &scripted);
    let registering = if rotates {
        soon(register(&wallet, "device-token")).await??;
        others.waiting(&wallet, wait, rotate).await
    } else {
        others.registering(&wallet, wait).await
    };
    let asked = scripted.calls();
    let written = scripted.handles_written().len();
    let made_no_other_request = || {
        let starts = usize::from(wait == Wait::Look);
        let writes = scripted.handles_written().split_off(written);
        assert_eq!(writes, vec![0; starts], "{wait:?} {end:?}");
        assert_eq!(scripted.calls(), asked);
    };
    scripted.forget_sent();

    let closing = tokio::spawn({
        let wallet = wallet.clone();
        async move {
            match end {
                End::Shutdown => wallet.shutdown().await.map(|()| None),
                End::SignOut => wallet.leave_dispatch(5_000).await.map(Some),
                End::Drop => Ok(None),
            }
        }
    });
    if end == End::Drop {
        registering.abort();
        assert!(soon(registering).await.is_err());
        // The call goes a moment later, on the bindings' own threads, and lets its place go last.
        // One that waits for the relay holds none: it has no turn queued, and once stopped it
        // isn't polled again, whatever the relay answers.
        drop(soon(wallet.push_turns.lock()).await);
    } else {
        let ended = soon(registering).await?;
        assert!(matches!(ended, Err(WalletError::Closed)));
    }
    others.go_on();
    let left = soon(closing).await??;
    if end == End::SignOut {
        made_no_other_request();
        assert_eq!(left, Some(LeaveOutcome::Left));
        return Ok(());
    }
    if end == End::Drop {
        // It takes its turn after any that was under way.
        soon(wallet.payments()).await?;
    }
    assert_eq!(scripted.first_sent("GET", "/directory"), None);

    wallet.shutdown().await?;
    drop(wallet);
    let wallet = host.load(app_id).await?;
    delivery_events(&wallet).await?;
    made_no_other_request();
    let resumed = soon(register(&wallet, "device-token")).await??;
    assert_eq!(resumed.handles, 1);
    let handles = scripted.handles.lock().unwrap().clone();
    assert_eq!(handles.last().map(Vec::len), Some(1));
    assert_eq!(scripted.calls(), asked + 1);
    // A rotation is finished under the new push key.
    let keys = scripted.push_keys();
    let rotated = keys.first() != keys.last();
    assert_eq!(rotated, rotates, "{wait:?} {end:?}");
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_ends_with_the_wallet_while_it_waits() {
    for wait in WAITS {
        for end in [End::Shutdown, End::SignOut] {
            for rotates in [false, true] {
                run(Backend::Scripted, async move |world| {
                    ended_while_it_waits(world, rotates, wait, end).await
                });
            }
        }
    }
}

#[test]
fn test_push_ends_with_the_hosts_wait_while_it_waits() {
    for wait in WAITS {
        for rotates in [false, true] {
            run(Backend::Scripted, async move |world| {
                ended_while_it_waits(world, rotates, wait, End::Drop).await
            });
        }
    }
}

/// `call`, begun as a host begins it: polled once, and waited for later.
async fn begun<T>(call: impl Future<Output = T>) -> Pin<Box<impl Future<Output = T>>> {
    let mut call = Box::pin(call);
    let first = poll_fn(|context| Poll::Ready(call.as_mut().poll(context))).await;
    assert!(first.is_pending());
    call
}

/// How often both calls are begun: their tasks start in any order on the bindings' threads.
const ROUNDS: usize = 100;

/// Of a registration and a removal that the host begins before either makes a turn, the later
/// one stands. The host waits for both, or drops a later removal at once.
async fn begun_together(world: &World, removed_last: bool, dropped: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    for round in 0..ROUNDS {
        let register = || {
            let token = format!("device-token-{round}");
            wallet
                .clone()
                .register_push(relay(), RELAY_URL.into(), token)
        };
        let remove = || wallet.clone().unregister_push();
        // The wallet is busy until both have begun.
        let (registered, removed) = wallet
            .lend(async |_| {
                if removed_last {
                    let registering = begun(register()).await;
                    (registering, begun(remove()).await)
                } else {
                    let removing = begun(remove()).await;
                    (begun(register()).await, removing)
                }
            })
            .await?;
        if dropped {
            drop(removed);
        } else {
            soon(removed).await?;
        }
        let registered = soon(registered).await;
        // It gets its turn after both.
        let kept = soon(wallet.clone().reregister_push(relay())).await?;
        let handles = scripted.handles.lock().unwrap().last().map(Vec::len);
        if removed_last {
            refused(registered, "retry_later", "client_not_now")?;
            assert!(kept.is_none(), "round {round}");
            assert_eq!(handles, Some(0), "round {round}");
        } else {
            assert_eq!(registered?.handles, 1);
            assert_eq!(kept.map(|kept| kept.handles), Some(1), "round {round}");
            assert_eq!(handles, Some(1), "round {round}");
        }
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_later_of_two_calls_begun_together_stands() {
    for (removed_last, dropped) in [(true, false), (true, true), (false, false)] {
        run(Backend::Scripted, async move |world| {
            begun_together(world, removed_last, dropped).await
        });
    }
}

/// A removal goes on to its end when the host stops waiting for it.
async fn removal_without_its_host(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    soon(register(&wallet, "device-token")).await??;
    let others = Others::new(world, &scripted);
    others.hold("GET", "/directory");
    let removing = tokio::spawn(wallet.clone().unregister_push());
    others.is_held().await;
    removing.abort();
    assert!(soon(removing).await.is_err());
    others.go_on();
    assert!(soon(wallet.clone().reregister_push(relay()))
        .await?
        .is_none());
    assert_eq!(scripted.handles.lock().unwrap().last(), Some(&vec![]));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_removal_goes_on_without_its_host() {
    run(Backend::Scripted, removal_without_its_host);
}

/// Pushes the user turns on again while a removal waits for the service stay on.
async fn registered_while_a_removal_waits(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    soon(register(&wallet, "device-token")).await??;
    let others = Others::new(world, &scripted);
    others.hold("GET", "/directory");
    let removing = tokio::spawn(wallet.clone().unregister_push());
    others.is_held().await;
    // It comes to its turn after the removal, which waits for the service.
    let again = wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into());
    let registering = begun(again).await;
    others.go_on();
    soon(removing).await??;
    assert_eq!(soon(registering).await?.handles, 1);
    let handles = scripted.handles.lock().unwrap().clone();
    assert_eq!(handles.last().map(Vec::len), Some(1));
    let kept = wallet.clone().reregister_push(relay()).await?;
    assert_eq!(kept.map(|registration| registration.handles), Some(1));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_registered_while_a_removal_waits_stays_registered() {
    run(Backend::Scripted, registered_while_a_removal_waits);
}

/// Of two registrations with different device tokens, or for different APNs gateways, the later one
/// stands.
async fn registered_twice_at_once(world: &World, other_token: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    let others = Others::new(world, &scripted);
    let begin = |wallet: &_, token, env| register_for(wallet, PushPlatform::Apns { env }, token);
    let earlier = |wallet: &_| begin(wallet, "device-token", None);
    let first = others.waiting(&wallet, Wait::Relay, earlier).await;
    let second = if other_token {
        begin(&wallet, "later-token", None)
    } else {
        begin(&wallet, "device-token", Some(ApnsEnv::Sandbox))
    };
    until(|| scripted.calls() == 2).await;
    others.go_on();
    refused(soon(first).await?, "retry_later", "client_not_now")?;
    assert_eq!(soon(second).await??.handles, 1);
    let handles = scripted.handles.lock().unwrap().clone();
    assert_eq!(handles.last(), Some(&vec![Value::from("handle-2")]));
    let kept = wallet.clone().reregister_push(relay()).await?;
    assert_eq!(kept.map(|registration| registration.handles), Some(1));
    assert_eq!(scripted.calls(), 2);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_registered_twice_at_once_keeps_the_later_one_on_scripted() {
    for other_token in [true, false] {
        run(Backend::Scripted, async move |world| {
            registered_twice_at_once(world, other_token).await
        });
    }
}
#[test]
fn test_push_registered_twice_at_once_keeps_the_later_one_on_postgresql() {
    for other_token in [true, false] {
        run(Backend::Service, async move |world| {
            registered_twice_at_once(world, other_token).await
        });
    }
}
