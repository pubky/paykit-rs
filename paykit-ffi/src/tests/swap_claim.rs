//! A swap's claim through the bindings (`specs/swap/spec.md` Section 6, One driver).

use super::{
    method::Account,
    reconcile::finish_with_swap,
    refusal::categorized,
    swap::{
        commit_body, funded, laptop_of, lose_provider, lost_wallet, put_past_rules, record, upload,
        wallet_with, Res, QID,
    },
    wallet::{enrolled_wallet, host, run},
    TestResult,
};
use crate::{
    NativeWallet, SwapClaimClosed, SwapClaimEnd, SwapClaimState, SwapClaimTaken, SwapWrite,
    WalletError, WalletHost, WalletScopes,
};
use paykit_sdk::RequestedScopes;
use pubky_dispatch_client::app::{ClaimOp, ObligationDeadline, OpBatch};
use pubky_dispatch_core::claims::{Basis, EntryKind, Outcome};
use pubky_dispatch_core::enc::pubky_id;
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::{CertChange, Signer, UserConfirmed};
use serde_json::{json, Value};
use std::sync::Arc;
use swap_protocol::{collection, kinds::uuid_bytes};

const TIMEOUT: u64 = 1_000;
const EVIDENCE: [u8; 32] = [8; 32];

/// A funded swap with its lockup.
fn locked(record: &mut Value) {
    funded(record);
    record["lockup"] = json!({"address": "bc1qlockup", "lock_profile": "p2wsh",
        "amount_sat": "50000", "timeout_block_height": TIMEOUT});
}

/// A swap that ended with its lockup spent.
fn spent(record: &mut Value) {
    locked(record);
    record["final_at"] = json!("2026-12-18T14:00:00.000Z");
}

/// One device's calls on the swap.
struct Device {
    wallet: Arc<NativeWallet>,
    provider: [u8; 32],
}

impl Device {
    async fn change(&self, change: impl FnOnce(&mut Value)) -> TestResult {
        let read = self
            .wallet
            .swap_read_record(pubky_id(&self.provider), QID.into())
            .await?
            .ok_or("no record")?
            .json;
        let mut mine: Value = serde_json::from_str(&read)?;
        change(&mut mine);
        let written = self
            .wallet
            .swap_write_record(Some(read), mine.to_string())
            .await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        Ok(())
    }

    /// Who holds the claim, whether a claim may have been broadcast, and whether one may be lost.
    async fn read(&self) -> Res<(SwapClaimState, bool, bool)> {
        let provider = pubky_id(&self.provider);
        let read = self.wallet.swap_read_claim(provider, QID.into()).await?;
        Ok((read.state, read.maybe_broadcast, read.may_be_lost))
    }

    async fn take(&self, tip: u64, seen: bool, confirmed: bool) -> Res<SwapClaimTaken> {
        let provider = pubky_id(&self.provider);
        let taken = self
            .wallet
            .swap_take_claim(provider, QID.into(), tip, seen, confirmed)
            .await?;
        Ok(taken)
    }

    async fn close(&self, end: SwapClaimEnd, confirmed: bool) -> Res<SwapClaimClosed> {
        let provider = pubky_id(&self.provider);
        let closed = self
            .wallet
            .swap_close_claim(provider, QID.into(), end, confirmed)
            .await?;
        Ok(closed)
    }

    /// The outcome of each attempt, and the basis and evidence of each `done`.
    #[allow(clippy::type_complexity)]
    async fn entries(&self) -> Res<(Vec<Outcome>, Vec<(Basis, Option<[u8; 32]>)>)> {
        let input = collection::claim_input(&self.provider, &uuid_bytes(QID).ok_or("qid")?);
        let read = self
            .wallet
            .lend(async |app| {
                let key = app.app().blind(&input);
                app.app_mut().read_claim(&key).await
            })
            .await??
            .ok_or("no claim")?;
        let done = |kind| match kind {
            EntryKind::Done {
                basis,
                evidence_ref,
            } => Some((basis, evidence_ref)),
            _ => None,
        };
        Ok((
            read.view.attempts.iter().map(|a| a.outcome).collect(),
            read.entries
                .iter()
                .filter_map(|e| done(e.entry.kind))
                .collect(),
        ))
    }
}

fn spend(own: bool) -> SwapClaimEnd {
    SwapClaimEnd::Spent {
        evidence_ref: EVIDENCE.into(),
        own,
    }
}

/// Two devices of one identity, with a funded reverse swap.
async fn devices(world: &World) -> Res<[Device; 2]> {
    let scopes = || WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (wallet, owner) = wallet_with(world, "driver", scopes(), true).await?;
    let (phone, _) = wallet_with(world, "driver", scopes(), false).await?;
    let provider = world.identity("provider")?.public();
    let first = record(&wallet, provider, owner, world.now_ms()).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_body(), first, None)
        .await?;
    let [wallet, phone] = [wallet, phone].map(|wallet| Device { wallet, provider });
    wallet.change(locked).await?;
    phone.wallet.receive_and_look_up().await?;
    Ok([wallet, phone])
}

#[test]
fn test_swap_claim_has_one_driver_until_the_user_confirms_a_takeover() {
    run(Backend::Scripted, async |world: &World| {
        let [wallet, phone] = devices(world).await?;
        assert_eq!(wallet.read().await?, (SwapClaimState::Free, false, false));
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
        assert_eq!(wallet.read().await?, (SwapClaimState::Held, false, false));
        let elsewhere = SwapClaimState::HeldElsewhere;
        assert_eq!(phone.read().await?, (elsewhere, true, false));
        let refused = SwapClaimTaken::HeldElsewhere;
        assert_eq!(phone.take(900, false, true).await?, refused);

        // 94 blocks to the abort margin are more than six hours: the attempt is orphaned after
        // those.
        world.advance_ms(21_600_000 + 1_000);
        let orphaned = SwapClaimState::Orphaned;
        assert_eq!(phone.read().await?, (orphaned, true, false));
        assert_eq!(wallet.read().await?.0, SwapClaimState::Held);
        let asks = SwapClaimTaken::NeedsUser;
        assert_eq!(phone.take(940, false, false).await?, asks);
        // Inside the abort margin the earlier driver's attempt alone shows no claim, as its
        // `claim_txid` would be in the record.
        let late = SwapClaimTaken::TooLate;
        assert_eq!(phone.take(994, false, true).await?, late);
        assert_eq!(phone.take(994, true, true).await?, SwapClaimTaken::Held);
        assert_eq!(wallet.read().await?, (elsewhere, true, false));

        // The first driver may have broadcast, so the attempt ends only with a spend.
        let open = SwapClaimClosed::StaysOpen;
        let never = || SwapClaimEnd::NeverBroadcast;
        assert_eq!(phone.close(never(), false).await?, open);
        assert_eq!(wallet.close(never(), false).await?, open);
        let closed = SwapClaimClosed::Closed;
        assert_eq!(wallet.close(spend(true), false).await?, closed);
        assert_eq!(phone.close(spend(false), false).await?, closed);
        let (outcomes, done) = phone.entries().await?;
        assert_eq!(outcomes, [Outcome::Unknown, Outcome::Done]);
        assert_eq!(done, [(Basis::Evidence, Some(EVIDENCE))]);
        for device in [&wallet, &phone] {
            assert_eq!(device.read().await?.0, SwapClaimState::Settled);
            assert_eq!(device.take(900, true, true).await?, SwapClaimTaken::Ended);
        }
        Ok(())
    });
}

#[test]
fn test_swap_claim_opens_no_late_first_attempt_and_fails_only_an_unsent_one() {
    run(Backend::Scripted, async |world: &World| {
        let [wallet, _] = devices(world).await?;
        let never = || SwapClaimEnd::NeverBroadcast;
        assert_eq!(
            wallet.take(989, false, false).await?,
            SwapClaimTaken::TooLate
        );
        assert_eq!(wallet.take(988, false, false).await?, SwapClaimTaken::Held);
        let closed = SwapClaimClosed::Closed;
        assert_eq!(wallet.close(never(), false).await?, closed);
        assert_eq!(wallet.close(never(), false).await?, closed);
        assert_eq!(wallet.read().await?, (SwapClaimState::Free, false, false));

        // A failed attempt leaves nothing in doubt.
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
        // One held with nothing sent goes no further inside the abort margin, unless a claim is
        // public.
        let late = SwapClaimTaken::TooLate;
        assert_eq!(wallet.take(994, false, false).await?, late);
        assert_eq!(wallet.take(994, true, false).await?, SwapClaimTaken::Held);
        wallet
            .change(|record| record["observed"]["claim_txid"] = json!("ab".repeat(32)))
            .await?;
        let open = SwapClaimClosed::StaysOpen;
        assert_eq!(wallet.close(never(), false).await?, open);
        assert_eq!(wallet.close(spend(true), false).await?, closed);
        assert_eq!(wallet.read().await?.0, SwapClaimState::Settled);
        Ok(())
    });
}

#[test]
fn test_swap_claim_records_a_spend_nobody_took_the_claim_for() {
    run(Backend::Scripted, async |world: &World| {
        let [wallet, phone] = devices(world).await?;
        let closed = SwapClaimClosed::Closed;
        assert_eq!(wallet.close(spend(false), false).await?, closed);
        assert_eq!(phone.read().await?.0, SwapClaimState::Settled);
        // The user's own identity provides no swap, so it has no claim to close.
        let own = Device {
            wallet: wallet.wallet.clone(),
            provider: world.identity("driver")?.public(),
        };
        assert!(own.read().await.is_err());
        assert!(own.close(spend(false), false).await.is_err());
        Ok(())
    });
}

#[test]
fn test_swap_claim_given_back_records_a_later_spend() {
    // The device gave the claim back, then claimed while the Dispatch was unreachable.
    run(Backend::Scripted, async |world: &World| {
        let [wallet, _] = devices(world).await?;
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
        let closed = SwapClaimClosed::Closed;
        let never = SwapClaimEnd::NeverBroadcast;
        assert_eq!(wallet.close(never, false).await?, closed);
        assert_eq!(wallet.close(spend(true), false).await?, closed);
        assert_eq!(wallet.read().await?.0, SwapClaimState::Settled);
        Ok(())
    });
}

#[test]
fn test_swap_refund_is_taken_over_and_given_back() {
    run(Backend::Scripted, async |world: &World| {
        let [wallet, phone] = devices(world).await?;
        put_past_rules(&wallet.wallet, wallet.provider, |record| {
            record["dir"] = json!("submarine");
        })
        .await?;
        // No margin holds a refund back, past the timeout.
        assert_eq!(
            wallet.take(1_001, false, false).await?,
            SwapClaimTaken::Held
        );
        world.advance_ms(86_400_000 + 1_000);
        assert_eq!(phone.take(1_200, false, true).await?, SwapClaimTaken::Held);
        // One lockup is refunded once, so this device gives back what it never sent.
        let never = SwapClaimEnd::NeverBroadcast;
        let closed = SwapClaimClosed::Closed;
        assert_eq!(phone.close(never, false).await?, closed);
        assert_eq!(phone.read().await?.0, SwapClaimState::Free);
        Ok(())
    });
}

#[test]
fn test_swap_claim_taken_without_an_answer_is_held() {
    run(Backend::Scripted, async |world: &World| {
        let [wallet, _] = devices(world).await?;
        world.lose_answer("POST", "/ops");
        assert!(wallet.take(900, false, false).await.is_err());
        assert_eq!(wallet.read().await?, (SwapClaimState::Held, false, false));
        let never = SwapClaimEnd::NeverBroadcast;
        let closed = SwapClaimClosed::Closed;
        assert_eq!(wallet.close(never, false).await?, closed);
        Ok(())
    });
}

#[test]
fn test_swap_claim_given_back_by_a_write_still_to_be_sent_is_not_held() {
    run(Backend::Scripted, async |world: &World| {
        let [wallet, _] = devices(world).await?;
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
        world.unreachable("POST", "/ops");
        let never = SwapClaimEnd::NeverBroadcast;
        assert!(wallet.close(never, false).await.is_err());
        // The Dispatch still shows the claim held, but its end goes out with a later call.
        world.unreachable("POST", "/ops");
        let provider = pubky_id(&wallet.provider);
        let taken = wallet
            .wallet
            .swap_take_claim(provider, QID.into(), 900, false, false)
            .await;
        assert!(
            matches!(taken, Err(WalletError::RetryLater { .. })),
            "{taken:?}"
        );
        assert_eq!(world.faults_left(), 0);
        assert_eq!(wallet.read().await?.0, SwapClaimState::Free);
        assert_eq!(wallet.entries().await?.0, [Outcome::Failed]);
        Ok(())
    });
}

#[test]
fn test_swap_claim_is_not_held_by_a_removed_app() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, _, app_id, mut signer) = enrolled(world).await?;
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
        let id: [u8; 16] = app_id.try_into().map_err(|_| "app id")?;
        Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;
        world.advance_ms(61_000);
        assert!(wallet.take(900, false, false).await.is_err());
        assert!(wallet.take(900, false, true).await.is_err());
        Ok(())
    });
}

#[test]
fn test_swap_claim_is_not_held_once_a_renewal_takes_swap_away() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, _, app_id, mut signer) = enrolled(world).await?;
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
        let id: [u8; 16] = app_id.try_into().map_err(|_| "app id")?;
        let scopes = RequestedScopes::try_from(WalletScopes {
            pay: true,
            ..Default::default()
        })?;
        let change = CertChange {
            scopes: Some(scopes.scopes),
            expires_at: None,
        };
        Box::pin(signer.renew(id, change)).await?;
        world.advance_ms(61_000);
        // The renewal is first met by the take's own read, then by a receive.
        assert!(wallet.take(900, true, true).await.is_err());
        wallet.wallet.receive_and_look_up().await?;
        assert!(wallet.take(900, true, true).await.is_err());
        assert!(wallet.close(spend(true), true).await.is_err());
        Ok(())
    });
}

#[test]
fn test_swap_claim_waits_until_the_app_followed_a_move() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, _, _, mut signer) = enrolled(world).await?;
        let confirm = async || {
            let confirmed = wallet
                .wallet
                .lend(async |app| app.confirm_own_identity().await)
                .await?;
            Res::Ok(confirmed)
        };
        confirm().await??;
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
        lose_provider(world, &mut signer).await?;
        // The lost service answers again, so only the identity's move stands in the way.
        let owner = world.identity("buyer")?;
        let lost = "https://buyer.payments.test";
        Box::pin(world.set_account_missing(lost, &owner, false)).await?;
        world.advance_ms(61_000);
        // Asked again, the copy already read names the new generation: it is refused as well.
        for _ in 0..2 {
            let error = confirm().await?.unwrap_err();
            assert!(
                matches!(error.refusal(), Some(paykit_sdk::Refusal::NotCurrent(_))),
                "{error:?}"
            );
        }
        // A claim held already is not acted on either.
        for confirmed in [false, true] {
            let taken = wallet
                .wallet
                .swap_take_claim(
                    pubky_id(&wallet.provider),
                    QID.into(),
                    900,
                    false,
                    confirmed,
                )
                .await;
            let code = taken.err().and_then(categorized).map(|(_, f)| f.code());
            assert_eq!(code.as_deref(), Some("not_current"));
        }
        Ok(())
    });
}

#[test]
fn test_swap_claim_is_not_taken_once_the_payment_failed_back() {
    run(Backend::Scripted, async |world: &World| {
        let [wallet, _] = devices(world).await?;
        wallet
            .change(|record| record["failed_back"] = json!(true))
            .await?;
        assert_eq!(wallet.take(900, true, true).await?, SwapClaimTaken::Ended);
        Ok(())
    });
}

#[test]
fn test_swap_claim_from_before_a_restore_may_have_been_broadcast() {
    run(Backend::Scripted, async |world: &World| {
        let [wallet, _] = devices(world).await?;
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
        let app_id = wallet.wallet.app_id().await?;
        // The backup holds the attempt, and the app may have broadcast since.
        let backup = wallet.wallet.backup().await?;
        let dir = tempfile::tempdir()?;
        let account = Arc::new(Account::open(dir.path(), world.clock().clone()));
        let restored = Device {
            wallet: host(world, dir.path(), account)
                .restore(app_id, backup)
                .await?,
            provider: wallet.provider,
        };
        restored.wallet.receive().await?;
        assert_eq!(restored.read().await?, (SwapClaimState::Held, true, false));
        // The first copy pauses once it reads that this one goes on, and holds nothing.
        assert!(wallet.wallet.receive_and_look_up().await?.stopped);
        assert!(wallet.read().await.is_err());
        assert!(wallet.take(900, true, true).await.is_err());
        let asks = SwapClaimTaken::NeedsUser;
        assert_eq!(restored.take(900, false, false).await?, asks);
        let never = SwapClaimEnd::NeverBroadcast;
        let open = SwapClaimClosed::StaysOpen;
        assert_eq!(restored.close(never, false).await?, open);
        let closed = SwapClaimClosed::Closed;
        assert_eq!(restored.close(spend(true), false).await?, closed);
        Ok(())
    });
}

/// The wallet of a swap `before` edits, at the successor of its lost provider.
async fn after_loss(world: &World, before: fn(&mut Value)) -> Res<Device> {
    let (wallet, provider, ..) = lost_wallet(world, Some(before)).await?;
    upload(&wallet).await;
    finish_with_swap(&wallet).await?;
    Ok(Device { wallet, provider })
}

#[test]
fn test_swap_claim_after_a_provider_loss_waits_for_the_user() {
    run(Backend::Scripted, async |world: &World| {
        let wallet = after_loss(world, locked).await?;
        assert_eq!(wallet.read().await?.0, SwapClaimState::Free);
        let asks = SwapClaimTaken::NeedsUser;
        assert_eq!(wallet.take(900, false, false).await?, asks);
        let asks = SwapClaimClosed::NeedsUser;
        assert_eq!(wallet.close(spend(false), false).await?, asks);
        assert_eq!(wallet.take(900, false, true).await?, SwapClaimTaken::Held);
        assert_eq!(wallet.read().await?, (SwapClaimState::Held, false, false));
        Ok(())
    });
}

#[test]
fn test_swap_claim_of_an_ended_swap_is_not_taken_after_a_provider_loss() {
    // Nothing of the claim is left: the record alone shows the end.
    run(Backend::Scripted, async |world: &World| {
        let wallet = after_loss(world, spent).await?;
        assert_eq!(wallet.read().await?.0, SwapClaimState::Free);
        assert_eq!(wallet.take(900, true, true).await?, SwapClaimTaken::Ended);
        Ok(())
    });
}

/// The wallet at the successor of a lost provider, where it held the claim itself when `own`,
/// else another device did.
async fn held_before_loss(world: &World, own: bool) -> Res<Device> {
    let (wallet, wallet_host, app_id, mut signer) = enrolled(world).await?;
    let provider = wallet.provider;
    let laptop = Device {
        wallet: laptop_of(world, &mut signer).await?,
        provider,
    };
    if own {
        assert_eq!(wallet.take(900, false, false).await?, SwapClaimTaken::Held);
    } else {
        assert_eq!(laptop.take(900, false, false).await?, SwapClaimTaken::Held);
        let elsewhere = SwapClaimState::HeldElsewhere;
        assert_eq!(wallet.read().await?, (elsewhere, true, false));
    }
    wallet.wallet.shutdown().await?;
    laptop.wallet.shutdown().await?;

    lose_provider(world, &mut signer).await?;
    let wallet = Device {
        wallet: wallet_host.load(app_id).await?,
        provider,
    };
    upload(&wallet.wallet).await;
    finish_with_swap(&wallet.wallet).await?;
    Ok(wallet)
}

/// The buyer's wallet with a funded reverse swap, its host, its App ID and the signer.
async fn enrolled(world: &World) -> Res<(Device, Arc<WalletHost>, Vec<u8>, Signer)> {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (wallet_host, wallet, app_id, signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    let owner = world.identity("buyer")?.public();
    let provider = world.identity("provider")?.public();
    let first = record(&wallet, provider, owner, world.now_ms()).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_body(), first, None)
        .await?;
    let wallet = Device { wallet, provider };
    wallet.change(locked).await?;
    // The store lives as long as the test's world.
    std::mem::forget(root);
    Ok((wallet, wallet_host, app_id, signer))
}

#[test]
fn test_swap_claim_another_device_held_at_the_lost_provider_may_be_lost() {
    run(Backend::Scripted, async |world: &World| {
        let wallet = held_before_loss(world, false).await?;
        let (state, maybe_broadcast, may_be_lost) = wallet.read().await?;
        // The other device uploaded nothing yet: what this one saw before the loss counts.
        assert_eq!(state, SwapClaimState::Free);
        assert!(maybe_broadcast && may_be_lost);
        let asks = SwapClaimTaken::NeedsUser;
        assert_eq!(wallet.take(994, false, false).await?, asks);
        // A lost claim counts inside the abort margin too.
        assert_eq!(wallet.take(994, false, true).await?, SwapClaimTaken::Held);
        Ok(())
    });
}

#[test]
fn test_swap_claim_held_at_the_lost_provider_waits_for_the_user() {
    run(Backend::Scripted, async |world: &World| {
        let wallet = held_before_loss(world, true).await?;
        // The app knows whether it broadcast itself, so nothing else is in doubt.
        let orphaned = SwapClaimState::Orphaned;
        assert_eq!(wallet.read().await?, (orphaned, false, false));
        let asks = SwapClaimTaken::NeedsUser;
        assert_eq!(wallet.take(900, false, false).await?, asks);
        assert_eq!(wallet.take(900, false, true).await?, SwapClaimTaken::Held);
        assert_eq!(wallet.read().await?.0, SwapClaimState::Held);
        Ok(())
    });
}

#[test]
fn test_swap_claim_settled_at_the_lost_provider_stays_settled() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, wallet_host, app_id, mut signer) = enrolled(world).await?;
        let provider = wallet.provider;
        let closed = SwapClaimClosed::Closed;
        assert_eq!(wallet.close(spend(true), false).await?, closed);
        wallet.wallet.shutdown().await?;
        lose_provider(world, &mut signer).await?;
        // Another device starts the claim anew before this one uploads what it kept.
        let laptop = laptop_of(world, &mut signer).await?;
        let input = collection::claim_input(&provider, &uuid_bytes(QID).ok_or("qid")?);
        laptop
            .lend(async |app| {
                let key = app.app().blind(&input);
                let attempt = ClaimOp::attempt(key, 0, [5; 16], 3_600, None);
                let batch = OpBatch::for_protocol("swap")
                    .op(attempt.kind())
                    .obligation_deadline(key, ObligationDeadline::NoDeadline);
                app.app_mut().submit_batch(batch).await
            })
            .await??;
        let wallet = Device {
            wallet: wallet_host.load(app_id).await?,
            provider,
        };
        upload(&wallet.wallet).await;
        finish_with_swap(&wallet.wallet).await?;
        assert_eq!(wallet.read().await?.0, SwapClaimState::Settled);
        let merged = [Outcome::Open, Outcome::Done];
        assert_eq!(wallet.entries().await?.0, merged);
        assert_eq!(wallet.take(900, true, true).await?, SwapClaimTaken::Ended);
        assert_eq!(wallet.close(spend(true), false).await?, closed);
        Ok(())
    });
}
