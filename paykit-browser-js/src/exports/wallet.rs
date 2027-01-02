//! The calls of an open wallet ([`JsWallet`]).

use std::future::Future;
use std::sync::Arc;

use js_sys::{Function, Promise};
use pubky_dispatch_client::transport::BoxFuture;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};

use super::{argument, entries, nothing, plain, promise, pubky_id_of, with, SharedRefusals};
use crate::driver::{Driver, PeerOutcome};
use crate::error::WalletError;
use crate::feed::FeedRead;
use crate::host::{hand_over, until_aborted};
use crate::input;
use crate::refusals::Refusals;
use crate::views::delivery::MessageDeliveryView;
use crate::views::event::EventView;
use crate::views::feed::{feed_end, FeedReadView};
use crate::views::js::js_value;
use crate::views::notice::NoticeView;
use crate::views::peer::{kept_peer, pubky_ids, AllowListView, PeerAnswerView};
use crate::views::receive::ReceiveReportView;

mod payee;
mod payments;

/// An open wallet, in the worker that opened it. `completeEnrollment` and `openWallet` make one.
///
/// Its calls run one after the other, in the order they were made. After `close`, each rejects with
/// `Closed`. Wait for `close` before the store is opened again.
///
/// Hold on to the wallet while it is in use: one that nothing refers to closes once JavaScript
/// collects it. Don't count on that while `followFeed` runs: the loop holds `onRead`, and through it
/// mostly the wallet. Only `close`, the signal, an answer that isn't `true` or the app's removal
/// ends it then.
///
/// Once the identity's signer removed the app, a call rejects with the code `app_removed`, except
/// those that only read or acknowledge what the wallet holds: `keptPeer`,
/// `blockedCounterparties`, `unacknowledgedEvents`, `acknowledgeEvents`, `notices`,
/// `acknowledgeNotice`, `messageDelivery`, `messageDeliveryAfterTry`, `requests`, `request`,
/// `payments`, `payment`, `paymentOutcomes`, `acknowledgePaymentOutcome`, `receipts`,
/// `requestReceipts`, `payeeActivity` and `retainedPayeeReceipts`.
///
/// # Payments
///
/// To pay a request, the page calls `requestDestinationPreview`, shows the user what it gives, and
/// calls `payRequest` with exactly that. The docs of `payRequest` say what each answer means, and
/// when the page must not pay again.
///
/// The wallet keeps each outcome until the host acknowledged it. The host stores an outcome, then
/// acknowledges it, and takes those it missed from `resumePayments` or `paymentOutcomes`. An open
/// payment whose outcome it acknowledged is still in `payments`.
///
/// A refusal the user may confirm has a `ref`, whichever call gave it. A `ref` counts for the wallet
/// that gave it, until that wallet closes. The wallet keeps the latest 256, and apart from them
/// every `ref` of the latest `requests`. A later `requests` replaces those, and a refusal that still
/// stands keeps its `ref`.
///
/// # Asking for a payment
///
/// The page calls `sendRequest` once for an order, follows the request with `payeeActivity`, and has
/// its payment credited with `confirmPayment`: the docs of each say what the page must not do.
///
/// # Events
///
/// The wallet keeps an event with an `id` until the host acknowledged it, and acknowledges none
/// itself, also not as it closes. An acknowledgement covers every event up to its `id`, so the host
/// first stores what the events say, in their order. Then:
///
/// - after a read that succeeded, by `receive` or `followFeed`, it acknowledges up to the last
///   event with an `id` among those in that read's report and those it had listed before the read,
///   and no further. A report doesn't repeat the listed ones, and may bring none itself;
/// - after a read that failed or was missed, and each time the wallet is opened, it stores what
///   `unacknowledgedEvents` lists, and waits for the next read that succeeds before it acknowledges
///   as above. The wallet takes what it needs from the events during that read, and only from those
///   not acknowledged yet. An event first listed after that read began waits for the one after it.
///
/// The `kind` of an event says what happened. The host takes a `kind` it doesn't know like `Other`:
/// it stores the event's `id`, and acknowledges it as usual.
///
/// A `StoredEntryDropped` event of a message that waited for admission may have to wait longer. While
/// `unacknowledgedEvents` still lists one after the read, the host acknowledges only up to the event
/// before it. The host guide says what ends that, under "Notices and errors".
#[wasm_bindgen(js_name = Wallet)]
pub struct JsWallet {
    driver: Driver,
    refusals: SharedRefusals,
}

impl JsWallet {
    /// The wallet that `driver` owns.
    pub(super) fn new(driver: Driver) -> Self {
        Self {
            driver,
            refusals: Arc::default(),
        }
    }

    fn promise<T: 'static>(
        &self,
        call: Result<impl Future<Output = Result<T, WalletError>> + 'static, WalletError>,
        view: impl FnOnce(T, &mut Refusals) -> Result<JsValue, JsValue> + 'static,
    ) -> Promise {
        promise(call, Arc::clone(&self.refusals), view)
    }

    /// What gives each read of the feed to `on_read`, whose refusals this wallet keeps, and tells
    /// whether it was taken.
    fn hand_reads(
        &self,
        on_read: Function,
    ) -> impl FnMut(FeedRead) -> BoxFuture<'static, bool> + Send {
        let refusals = Arc::clone(&self.refusals);
        move |read| {
            let view = with(&refusals, |refusals| FeedReadView::new(read, refusals));
            hand_over(&on_read, &view)
        }
    }
}

#[wasm_bindgen(js_class = Wallet)]
impl JsWallet {
    /// Close the wallet. Resolves with `undefined` once its store is released. Every call that
    /// waits rejects with `Closed`, and the one under way ends first. Nothing is acknowledged, and a
    /// message that wasn't delivered stays queued.
    pub fn close(&self) -> Promise {
        self.promise(Ok(self.driver.close()), nothing)
    }

    /// Who may write to the user, as the Dispatch says now: `{ peers, deny, flagged, inviteCodes }`.
    /// `deny` holds the blocks made here that the Dispatch hasn't yet, too.
    #[wasm_bindgen(js_name = allowList)]
    pub fn allow_list(&self) -> Promise {
        let call = self
            .driver
            .call(|wallet| Box::pin(async move { Ok(wallet.allow_list().await?) }));
        self.promise(Ok(call), plain(AllowListView::from))
    }

    /// Whether the user keeps `peer` as a contact, as this device knows it: `"Kept"`, `"Blocked"`,
    /// `"NotKept"`, or `"Unknown"` until the lists are read again, which a read of the feed does. It
    /// asks no service.
    #[wasm_bindgen(js_name = keptPeer)]
    pub fn kept_peer(&self, peer: &JsValue) -> Promise {
        let call = pubky_id_of(peer, "peer").map(|peer| {
            self.driver
                .read(move |wallet| Box::pin(async move { Ok(wallet.kept_peer(&peer).await?) }))
        });
        self.promise(call, plain(kept_peer))
    }

    /// Add `peer` as a contact. For several contacts, call `keepPeers` once.
    #[wasm_bindgen(js_name = keepPeer)]
    pub fn keep_peer(&self, peer: &JsValue) -> Promise {
        let call = pubky_id_of(peer, "peer").map(|peer| {
            self.driver
                .call(move |wallet| Box::pin(async move { Ok(wallet.keep_peer(&peer).await?) }))
        });
        self.promise(call, nothing)
    }

    /// Add each of `peers`, an array of Pubky IDs, as a contact. Resolves with an array of
    /// `{ peer, error }` in their order, where `error` is `null` once it is done for that contact.
    /// One that can't be added keeps no other from it. The other calls go on meanwhile.
    ///
    /// It rejects when it fails before any contact has its answer, and then wrote nothing.
    /// Otherwise an `error` of the kind `OutcomeUnknown`, `Storage` or `Recovery` can mean that the
    /// contact was added: see `keptPeer` after the next whole read of the feed. With any other kind
    /// it wasn't.
    #[wasm_bindgen(js_name = keepPeers)]
    pub fn keep_peers(&self, peers: &JsValue) -> Promise {
        let call = peers_of(peers).map(|peers| self.driver.keep_peers(peers));
        self.promise(call, peer_answers)
    }

    /// Remove each of `peers` for the user, as a contact and with the grant to reply. It answers as
    /// `keepPeers` does, and an `error` of the same three kinds can mean that the contact was
    /// removed. One that isn't there is removed as well, and a blocked one stays blocked.
    #[wasm_bindgen(js_name = removePeers)]
    pub fn remove_peers(&self, peers: &JsValue) -> Promise {
        let call = peers_of(peers).map(|peers| self.driver.remove_peers(peers));
        self.promise(call, peer_answers)
    }

    /// Remove `peer` as a contact. A grant to reply stays, until `removeReply`.
    #[wasm_bindgen(js_name = removeKeptPeer)]
    pub fn remove_kept_peer(&self, peer: &JsValue) -> Promise {
        let call = pubky_id_of(peer, "peer").map(|peer| {
            self.driver.call(move |wallet| {
                Box::pin(async move {
                    let contacts = wallet.manage_contacts().await?;
                    Ok(contacts.remove_kept_peer(&peer).await?)
                })
            })
        });
        self.promise(call, nothing)
    }

    /// Remove the grant of `peer` to reply. A contact stays one, until `removeKeptPeer`.
    #[wasm_bindgen(js_name = removeReply)]
    pub fn remove_reply(&self, peer: &JsValue) -> Promise {
        let call = pubky_id_of(peer, "peer").map(|peer| {
            self.driver.call(move |wallet| {
                Box::pin(async move {
                    let contacts = wallet.manage_contacts().await?;
                    Ok(contacts.remove_reply(&peer).await?)
                })
            })
        });
        self.promise(call, nothing)
    }

    /// Block `peer`, which also holds every automatic payment to them.
    pub fn block(&self, peer: &JsValue) -> Promise {
        let call = pubky_id_of(peer, "peer").map(|peer| {
            self.driver
                .call(move |wallet| Box::pin(async move { Ok(wallet.block(&peer).await?) }))
        });
        self.promise(call, nothing)
    }

    /// Unblock `peer`.
    pub fn unblock(&self, peer: &JsValue) -> Promise {
        let call = pubky_id_of(peer, "peer").map(|peer| {
            self.driver
                .call(move |wallet| Box::pin(async move { Ok(wallet.unblock(&peer).await?) }))
        });
        self.promise(call, nothing)
    }

    /// The Pubky IDs the user blocks, sorted, as this device last read them. It asks no service.
    #[wasm_bindgen(js_name = blockedCounterparties)]
    pub fn blocked_counterparties(&self) -> Promise {
        let call = self
            .driver
            .read(|wallet| Box::pin(async move { Ok(wallet.blocked_counterparties().await?) }));
        self.promise(Ok(call), plain(|blocked: Vec<_>| pubky_ids(&blocked)))
    }

    /// Read the feed once, without a wait. Resolves with the report of the read. While another call
    /// waits it ends after the message in hand, and with `more` the next read goes on from there.
    ///
    /// Store what the events of the report say, in their order. Then acknowledge up to the last one
    /// with an `id`, or, if none has one, up to the last that was listed before this call, and no
    /// further. If it fails, acknowledge nothing until a later read succeeds: "Events" in the docs of
    /// `Wallet` has the whole rule.
    ///
    /// After a request that the user's Dispatch didn't answer, this first asks whether it answers
    /// again, and the other calls go on meanwhile. If it doesn't, this rejects with the error of a
    /// read without an answer. Call it again later all the same: if the account was started again at
    /// another Dispatch, or the app was removed, a later call finds that out without an answer. To read
    /// again and again, call `followFeed`.
    pub fn receive(&self) -> Promise {
        self.promise(Ok(self.driver.receive()), |summary, refusals| {
            js_value(&ReceiveReportView::new(summary, refusals))
        })
    }

    /// Read the feed now and each time it shows something, and give each read to `onRead` as
    /// `{ report, error }`, one of them `null`. `onRead` stores and acknowledges the events, as
    /// "Events" in the docs of `Wallet` says, and answers `true`, or a promise of it, for the next
    /// read. Any other answer and every error end the loop. It may call the wallet and wait for
    /// that, unlike the other callbacks. A failed read is tried again after a pause.
    ///
    /// After a request that the user's Dispatch didn't answer, the loop first asks whether it answers
    /// again, which holds up no other call. While it doesn't, `onRead` gets the error of a read
    /// without an answer. Answer `true` all the same: if the account was started again at another
    /// Dispatch, the loop finds that out and goes on there, and if the app was removed, it ends.
    ///
    /// `signal` is an `AbortSignal` that stops the loop, or left out. A read under way is still
    /// given to `onRead` then, but the loop doesn't wait for its answer.
    ///
    /// Resolves with how the loop ended: `"Stopped"`, `"NotTaken"` when `onRead` didn't take a
    /// read, or `"AlreadyFollowed"` when another loop follows the feed, and this one read nothing.
    /// Rejects with `Closed` once the wallet closes, and with the code `app_removed` once the
    /// signer removed the app.
    #[wasm_bindgen(js_name = followFeed)]
    pub fn follow_feed(&self, on_read: &JsValue, signal: &JsValue) -> Promise {
        let read = || {
            let on_read = on_read.dyn_ref::<Function>().cloned();
            let on_read = on_read.ok_or(WalletError::InvalidInput { field: "onRead" })?;
            Ok((on_read, until_aborted(signal)?))
        };
        let call =
            read().map(|(on_read, stop)| self.driver.follow_feed(stop, self.hand_reads(on_read)));
        self.promise(call, plain(feed_end))
    }

    /// The events that wait for an acknowledgement, in their order, also those of earlier openings.
    ///
    /// Store what they say, but don't acknowledge them yet: the wallet needs them until the next read
    /// of the feed has succeeded. Acknowledge them then, also when its report doesn't name them.
    /// "Events" in the docs of `Wallet` has the whole rule.
    #[wasm_bindgen(js_name = unacknowledgedEvents)]
    pub fn unacknowledged_events(&self) -> Promise {
        let call = self
            .driver
            .tidy(|wallet| Box::pin(async move { Ok(wallet.unacknowledged_events().await?) }));
        let views = |events: Vec<_>| events.into_iter().map(EventView::from).collect::<Vec<_>>();
        self.promise(Ok(call), plain(views))
    }

    /// Acknowledge the event with the ID `through` and **every event before it**. They don't come
    /// again.
    ///
    /// Before this, store what all of them say. `through` is the `id` of the last event that has one
    /// among those in the report of a read that succeeded and those listed before that read, and
    /// never of a later event: "Events" in the docs of `Wallet` has the whole rule.
    #[wasm_bindgen(js_name = acknowledgeEvents)]
    pub fn acknowledge_events(&self, through: &JsValue) -> Promise {
        let through = argument(through, "through").and_then(|id| input::event_id(&id, "through"));
        let call = through.map(|through| {
            self.driver.tidy(move |wallet| {
                Box::pin(async move { Ok(wallet.acknowledge_events(through).await?) })
            })
        });
        self.promise(call, nothing)
    }

    /// What the wallet tells the user until each is acknowledged by itself.
    pub fn notices(&self) -> Promise {
        let call = self
            .driver
            .read(|wallet| Box::pin(async move { Ok(wallet.notices().await?) }));
        let views = |notices: Vec<_>| {
            notices
                .into_iter()
                .map(NoticeView::from)
                .collect::<Vec<_>>()
        };
        self.promise(Ok(call), plain(views))
    }

    /// Acknowledge the notice `id`, once the user has seen it. No other notice is.
    #[wasm_bindgen(js_name = acknowledgeNotice)]
    pub fn acknowledge_notice(&self, id: &JsValue) -> Promise {
        let call = argument(id, "id").map(|id| {
            self.driver.tidy(move |wallet| {
                Box::pin(async move { Ok(wallet.acknowledge_notice(&id).await?) })
            })
        });
        self.promise(call, nothing)
    }

    /// Have every queued message tried once, and wait for that. A message that couldn't be delivered is
    /// no error, and stays queued. "When to call `flush`" in the README says when: after some reads of
    /// the feed too, since only this sends what a read queued by itself.
    pub fn flush(&self) -> Promise {
        self.promise(Ok(self.driver.flush()), nothing)
    }

    /// Where the message `messageId` stands now, or `null` when the wallet keeps nothing of it.
    #[wasm_bindgen(js_name = messageDelivery)]
    pub fn message_delivery(&self, message_id: &JsValue) -> Promise {
        let call = argument(message_id, "messageId").map(|id| {
            self.driver.read(move |wallet| {
                Box::pin(async move { Ok(wallet.message_delivery(&id).await?) })
            })
        });
        self.promise(
            call,
            plain(|told: Option<_>| told.map(MessageDeliveryView::from)),
        )
    }

    /// As `messageDelivery`, once the try of the message has ended, or at once if none is due or
    /// under way. It has no time limit of its own.
    #[wasm_bindgen(js_name = messageDeliveryAfterTry)]
    pub fn message_delivery_after_try(&self, message_id: &JsValue) -> Promise {
        let call =
            argument(message_id, "messageId").map(|id| self.driver.message_delivery_after_try(id));
        self.promise(
            call,
            plain(|told: Option<_>| told.map(MessageDeliveryView::from)),
        )
    }
}

/// The reason the user gives with an answer, a string or left out.
fn reason_of(reason: &JsValue) -> Result<Option<String>, WalletError> {
    let given = !(reason.is_undefined() || reason.is_null());
    given.then(|| argument(reason, "reason")).transpose()
}

/// One that is no Pubky ID has an answer of its own, but the answer needs its text.
fn peers_of(peers: &JsValue) -> Result<Vec<String>, WalletError> {
    entries(peers, "peers", |peer| argument(peer, "peers"))
}

fn peer_answers(outcomes: Vec<PeerOutcome>, refusals: &mut Refusals) -> Result<JsValue, JsValue> {
    let answers = outcomes.into_iter();
    let answers = answers.map(|outcome| PeerAnswerView::new(outcome, refusals));
    js_value(&answers.collect::<Vec<_>>())
}

#[cfg(test)]
mod tests;
