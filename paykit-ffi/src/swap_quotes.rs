//! Asking a provider for a swap quote (`specs/swap/spec.md` Sections 3 and 4): read what its
//! public app records offer, send a signed `swap.rfq` to its HTTPS quote endpoint, and check
//! the quote that comes back. Nothing here goes over the Dispatch or is kept in the store: a
//! quote binds the wallet to nothing until [`NativeWallet::swap_commit`].

use crate::error::{
    own_failure, SWAP_NOT_OFFERED, SWAP_PROVIDER_EQUIVOCATED, SWAP_QUOTE_INVALID,
    SWAP_QUOTE_UNANSWERED,
};
use crate::relay::RelayClient;
use crate::swap::{other_identity, reconciling, refuse_blocked, runs_swap};
use crate::{NativeWallet, WalletError};
use paykit_sdk::{Paykit, PaykitError, Refusal as PaykitRefusal, IDENTITY_GRACE_MS};
use pubky_dispatch_client::app::{
    AppError, DispatchCopy, HomeserverCopy, HomeserverReader, IdentityLookup, Initiator, MayAct,
    PeerAnswer, PeerAsk, PeerIdentity, Refusal as AppRefusal,
};
use pubky_dispatch_client::approval::InboxHttp;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::enc::{b64, hash};
use pubky_dispatch_core::ident::invite_code_hash;
use pubky_dispatch_core::json::parse_json;
use pubky_dispatch_core::message::{Message, Sender};
use pubky_dispatch_core::net::{check_url, UrlUse};
use pubky_dispatch_core::records::{app_record_path, AppRecord, IdentityDoc, CLOCK_TOLERANCE_MS};
use pubky_dispatch_core::sig::SignedDoc;
use pubky_dispatch_core::time::rfc3339;
use reqwest::{header::CONTENT_TYPE, Method, StatusCode, Url};
use serde_json::{Map, Value};
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Arc, PoisonError};
use std::time::Duration;
use swap_protocol::client::check_certificate;
use swap_protocol::frame::{authenticate_frame, FrameDoc, Reader, FRAME_KIND, FRAME_LABEL};
use swap_protocol::kinds::{self, Dir, Kind, Quote, Refusal, Rfq, Sats};
use swap_protocol::PROTOCOL;
use tokio::task::JoinSet;

/// How long a provider has to answer an RFQ: the request ends then. `respond_by` names it with
/// the clock tolerance added, since the provider judges it by its own clock.
const ANSWER_LIMIT: Duration = Duration::from_secs(30);

/// The longest a quote lasts, in seconds (`specs/swap/spec.md` Section 7.1 step 1), from the
/// provider's signed `created_at`: `valid_until` is a time of the provider's clock.
const QUOTE_LIFETIME_S: u64 = 300;

/// Seconds a block takes on average.
const BLOCK_S: u64 = 600;

/// The most bytes a quote frame takes (`specs/swap/spec.md` Section 4.2 step 0).
const MAX_FRAME: usize = swap_protocol::frame::MAX_FRAME;

/// Blocks a reverse swap leaves between the lockup's expected confirmation and the last height
/// a first claim is broadcast at, and those that height is before the timeout
/// (`specs/swap/spec.md` Section 5, Timeout and confirmation bounds; Section 7.1, Abort).
const REVERSE_CLAIM_BLOCKS: u64 = 36 + 6;

/// Blocks a submarine swap leaves between the lockup's expected confirmation and its timeout
/// (`specs/swap/spec.md` Section 5, Timeout and confirmation bounds).
const SUBMARINE_BLOCKS: u64 = 102;

/// The networks an offer names (`specs/swap/spec.md` Section 3).
const NETWORKS: [&str; 4] = ["bitcoin", "testnet", "signet", "regtest"];

/// What one app of a provider offers in its public app record.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SwapOffer {
    /// The provider app that published it.
    pub app_id: Vec<u8>,
    /// Its `protocols.swap` member as JSON (`specs/swap/spec.md` Section 3): `edges`, with
    /// their limits and indicative prices, `network` and `features`, as the provider wrote it:
    /// ignore an edge that is malformed or that you don't know. Prices here bind nothing.
    pub offer: String,
}

/// The swaps a provider offers, from its public app records.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SwapOffers {
    /// One per current app of the provider that takes quote requests over HTTPS, in the order
    /// of its `identity.json`. Empty when none does.
    pub offers: Vec<SwapOffer>,
    /// Whether the record of another of its apps couldn't be read, so an offer may be missing.
    pub incomplete: bool,
    /// Whether the provider's Dispatch confirmed its apps; see [`SwapQuote::confirmed`].
    pub confirmed: bool,
}

/// What to ask a provider for.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SwapQuoteRequest {
    /// The Payment Endpoint Identifier the wallet pays from.
    pub from: String,
    /// The Payment Endpoint Identifier the wallet receives on. One of the two is
    /// `btc-lightning-bolt11`, and which one gives the swap's direction.
    pub to: String,
    /// The amount in satoshis: on a reverse swap the lockup, before the wallet's claim fee;
    /// on a submarine swap the invoice's amount.
    pub amount_sat: u64,
    /// The user's confirmation to ask a provider whose Dispatch couldn't confirm its apps
    /// (`identity_unconfirmed`; Dispatch spec 4.3): the request tells an app the wallet's
    /// identity and the amount.
    pub unconfirmed_identity_confirmed: bool,
}

/// A provider's quote, checked.
#[derive(uniffi::Record, Clone, PartialEq, Eq)]
pub struct SwapQuote {
    /// The quote frame without its invite code, base64url: the swap record's `quote`.
    pub frame: String,
    /// The `swap.quote` body as JSON.
    pub body: String,
    /// When it was checked: the swap record's `quote_checked_at`.
    pub checked_at: String,
    /// The provider's code for a first contact, to give [`NativeWallet::swap_commit`]. It is
    /// a bearer secret until the quote expires: never log it.
    pub invite_code: Option<String>,
    /// Whether the provider's Dispatch confirmed that its app is current (Dispatch spec 4.3,
    /// "The Dispatch's copy"). When false only its Homeserver says so: ask the user to
    /// confirm before committing to the quote, or leave it.
    pub confirmed: bool,
}

impl std::fmt::Debug for SwapQuote {
    /// Without the invite code, which is a bearer secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwapQuote")
            .field("body", &self.body)
            .field("checked_at", &self.checked_at)
            .field("invite_code", &self.invite_code.is_some())
            .field("confirmed", &self.confirmed)
            .finish_non_exhaustive()
    }
}

/// A provider's answer to a quote request.
#[derive(uniffi::Enum, Clone, Debug, PartialEq, Eq)]
pub enum SwapQuoteAnswer {
    /// It quotes the swap.
    Quoted {
        /// The quote.
        quote: SwapQuote,
    },
    /// It refuses, with a signed `swap.refusal`.
    Refused {
        /// The refusal code (`specs/swap/spec.md` Section 5), which the wallet acts on.
        code: String,
        /// The provider's text for people. Act on `code`, never on this.
        reason: String,
    },
}

/// The members of `protocols.swap` a quote request needs.
#[derive(serde::Deserialize)]
struct OfferDoc {
    v: u64,
    network: String,
    quote: QuoteAt,
    #[serde(default)]
    edges: Vec<Value>,
}

#[derive(serde::Deserialize)]
struct QuoteAt {
    https: Option<String>,
}

#[derive(serde::Deserialize)]
struct Edge {
    from: String,
    to: String,
    min: Sats,
    max: Sats,
}

/// An app's offer, read and usable.
struct Offered {
    app_id: [u8; 16],
    json: String,
    url: Url,
    doc: OfferDoc,
    record: AppRecord,
}

impl Offered {
    /// The offer in `record`, if its app takes quotes over HTTPS. `client` says which
    /// addresses it contacts.
    fn read(record: AppRecord, client: &RelayClient) -> Option<Self> {
        let member = record.body().protocol(PROTOCOL)?;
        let doc: OfferDoc = serde_json::from_value(Value::Object(member.clone())).ok()?;
        let https = doc.quote.https.as_deref()?;
        // The URL is another party's: it is checked as it is spelled (Section 3, `https`).
        if doc.v != 1
            // One that takes no commit offers nothing.
            || !record.accepts("swap.commit")
            || !NETWORKS.contains(&doc.network.as_str())
            || (client.public_only() && check_url(https, &UrlUse::Relay).is_err())
        {
            return None;
        }
        Some(Self {
            app_id: record.body().app_id,
            json: serde_json::to_string(member).ok()?,
            url: https.parse().ok()?,
            doc,
            record,
        })
    }

    /// Whether one of its edges, on its network, takes `rfq`. An edge that doesn't read is
    /// ignored, as one with an identifier this protocol doesn't know is.
    fn takes(&self, rfq: &Rfq) -> bool {
        let onchain = match rfq.dir {
            Dir::Reverse => &rfq.to,
            Dir::Submarine => &rfq.from,
        };
        onchain.starts_with(&format!("btc-{}-", self.doc.network))
            && self
                .doc
                .edges
                .iter()
                .filter_map(|edge| serde_json::from_value::<Edge>(edge.clone()).ok())
                .any(|edge| {
                    edge.from == rfq.from
                        && edge.to == rfq.to
                        && (edge.min.0..=edge.max.0).contains(&rfq.amount_sat.0)
                })
    }
}

/// Whether the certificate with hash `cert` makes `app_id` current in `doc` now (Section 4.2
/// step 6).
fn current(doc: &IdentityDoc, app_id: &[u8; 16], cert: &[u8; 32]) -> Result<(), String> {
    if doc.current_now(app_id, cert) {
        Ok(())
    } else {
        Err("the provider's app isn't current in its identity.json".into())
    }
}

/// The record at `app_id`'s path on `provider`'s Homeserver, if it verifies for the provider,
/// names the app of its path and isn't ahead of `now` (Dispatch spec 4.2; Dispatch wire 3.2).
fn verified(provider: &[u8; 32], app_id: &[u8; 16], bytes: &[u8], now: u64) -> Option<AppRecord> {
    let signed: SignedDoc = serde_json::from_slice(bytes).ok()?;
    let record = AppRecord::verify(&signed, provider).ok()?;
    (record.body().app_id == *app_id && !record.is_ahead(now)).then_some(record)
}

/// Whether `record` offers swaps at `now`: it is live, and its certificate provides swaps and
/// holds the permissions that takes (Section 2).
fn usable(record: &AppRecord, doc: &IdentityDoc, now: u64) -> bool {
    let cert = record.cert();
    cert.holds_scope("swap_provide") && check_certificate(cert).is_ok() && live(record, doc, now)
}

/// Whether `record` may still be acted on at `now`: its certificate is current and it is within
/// its lifetime.
fn live(record: &AppRecord, doc: &IdentityDoc, now: u64) -> bool {
    let cert = record.cert();
    current(doc, &record.body().app_id, &cert.hash()).is_ok()
        && !cert.expired_at(now)
        && !record.is_ahead(now)
        && now < record.trusted_until(doc.record_max_age_ms() / 1000)
}

/// `frame`, a JSON object, without its `invite` member and otherwise in the bytes it came in,
/// members this library doesn't know included: the provider returns its own copy in those bytes
/// (Section 6, "Kept messages"), and a swap's record holds one spelling of its quote.
fn without_invite(frame: &[u8]) -> Option<Vec<u8>> {
    let open = frame.iter().position(|byte| *byte == b'{')?;
    let close = frame.iter().rposition(|byte| *byte == b'}')?;
    let inside = frame.get(open + 1..close)?;
    // The whitespace before the closing brace stays, whichever member is the last.
    let end = inside.trim_ascii_end().len();
    let (inside, space) = inside.split_at(end);
    let (mut depth, mut text, mut escaped) = (0_usize, false, false);
    let members = inside.split(|byte| {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = text,
            b'"' => text = !text,
            b'{' | b'[' if !text => depth = depth.saturating_add(1),
            b'}' | b']' if !text => depth = depth.saturating_sub(1),
            b',' => return !text && depth == 0,
            _ => {}
        }
        false
    });
    let kept: Vec<&[u8]> = members
        .filter(|member| {
            let mut name = serde_json::Deserializer::from_slice(member).into_iter::<String>();
            !matches!(name.next(), Some(Ok(name)) if name == "invite")
        })
        .collect();
    let (before, after) = (frame.get(..=open)?, frame.get(close..)?);
    Some([before, &kept.join(&b','), space, after].concat())
}

/// The quote's bounds that need the lockup's expected confirmation, counted from the contract's
/// height (Section 5, Timeout and confirmation bounds).
fn leaves_time(quote: &Quote) -> bool {
    let after_lockup = match quote.dir {
        Dir::Reverse => REVERSE_CLAIM_BLOCKS,
        Dir::Submarine => SUBMARINE_BLOCKS,
    };
    quote
        .required_confirmations
        .checked_add(after_lockup)
        .is_some_and(|needed| needed <= quote.htlc_timeout_blocks)
}

fn now_ms(app: &Paykit) -> u64 {
    app.app().clock().now_ms()
}

fn confirmed(identity: &PeerIdentity) -> bool {
    matches!(identity.dispatch_copy, DispatchCopy::Read)
}

/// Whether `identity` is at most 10 minutes old by now (Section 4.2 step 6). One that is older and
/// couldn't be read again judges nobody: it may still list an app the provider removed.
fn fresh(identity: &PeerIdentity, clock: &dyn Clock) -> bool {
    matches!(
        identity.may_act(clock.now_ms(), Initiator::User, 0),
        MayAct::Now | MayAct::IfUserConfirms
    )
}

/// Whether the lookup of `identity` read neither copy, or still waits for the Dispatch's, so
/// that what it lacks proves nothing.
fn unread(identity: &PeerIdentity) -> bool {
    identity.dispatch_copy == DispatchCopy::Pending
        || (identity.homeserver == HomeserverCopy::Unavailable && !confirmed(identity))
}

/// Why the client gives no copy of a provider's `identity.json`. It names both reasons `NotNow`
/// and tells them apart in its text alone: one seen equivocating stays refused (Dispatch spec
/// 4.3), and one that couldn't be read may be read later.
fn identity_refused(error: AppError) -> WalletError {
    match &error {
        AppError::Refused(AppRefusal::NotNow(reason)) if reason.contains("equivocated") => {
            own_failure(SWAP_PROVIDER_EQUIVOCATED)
        }
        AppError::Refused(AppRefusal::NotNow(reason)) if reason.contains("no identity.json") => {
            unanswered()
        }
        _ => error.into(),
    }
}

/// Run the Dispatch's half of a lookup, if there is one, until the set is dropped.
fn beside(dispatch: Option<PeerAsk>) -> JoinSet<PeerAnswer> {
    let mut running = JoinSet::new();
    if let Some(dispatch) = dispatch {
        running.spawn(dispatch.ask());
    }
    running
}

/// Refuse a quote request that the wallet couldn't commit on now.
async fn may_ask_now(app: &mut Paykit) -> Result<(), WalletError> {
    app.app_mut().pending_duty_events().await?;
    runs_swap(app)?;
    // Nor one that is paused, stopped or waiting for a recovery, which comes first.
    match app.app().may_attempt(false) {
        Ok(()) => Ok(()),
        Err(AppRefusal::NotNow(_)) if app.app().reconcile_mode() => Err(reconciling()),
        Err(refused) => Err(AppError::Refused(refused).into()),
    }
}

/// Whether `identity` wasn't read at this lookup, so that a check it fails is made again on a
/// fresh read (Dispatch spec 4.3).
fn held(identity: &PeerIdentity) -> bool {
    identity.homeserver == HomeserverCopy::Held
}

fn unanswered() -> WalletError {
    own_failure(SWAP_QUOTE_UNANSWERED)
}

fn unusable() -> WalletError {
    own_failure(SWAP_QUOTE_INVALID)
}

/// Send `frame` to `url` and return the frame it answers. The answer is another party's: it
/// is read only up to a frame's size.
async fn ask(client: &RelayClient, url: Url, frame: Vec<u8>) -> Result<Vec<u8>, WalletError> {
    let mut response = client
        .request(Method::POST, url)
        .await
        .map_err(|_| unusable())?
        .timeout(ANSWER_LIMIT)
        .header(CONTENT_TYPE, "application/json")
        .body(frame)
        .send()
        .await
        .map_err(|_| unanswered())?;
    if response.status() != StatusCode::OK {
        return Err(unanswered());
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_FRAME as u64)
    {
        return Err(unusable());
    }
    let mut answer = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unanswered())? {
        if answer.len().saturating_add(chunk.len()) > MAX_FRAME {
            return Err(unusable());
        }
        answer.extend_from_slice(&chunk);
    }
    Ok(answer)
}

/// What reads a provider's documents beside the wallet's worker.
struct Reads {
    homeserver: Arc<dyn HomeserverReader>,
    clock: Arc<dyn Clock>,
}

/// What a provider's app records offer, as read on one `identity.json`.
struct Found {
    offers: Vec<Offered>,
    /// Whether the Homeserver didn't answer for one of them.
    unread: bool,
    identity: PeerIdentity,
    clock: Arc<dyn Clock>,
}

/// The signed RFQ, and what checking its answer needs.
struct Asked {
    clock: Arc<dyn Clock>,
    frame: Vec<u8>,
    hash: [u8; 32],
    own: [u8; 32],
}

impl NativeWallet {
    /// The first half of a lookup of the provider's `identity.json`: the copy held while it is
    /// under 10 minutes old, unless `refresh`, or the Homeserver's, read beside the wallet's
    /// worker. With it the Dispatch's half, which runs there too, and what the rest reads by.
    async fn begin_lookup(
        &self,
        provider: [u8; 32],
        refresh: bool,
    ) -> Result<(PeerIdentity, JoinSet<PeerAnswer>, Reads), WalletError> {
        let (lookup, reads) = self
            .with_wallet(move |app| {
                Box::pin(async move {
                    let lookup = app
                        .app_mut()
                        .begin_identity_lookup(&provider, refresh)
                        .await;
                    let reads = Reads {
                        homeserver: app.app().homeserver_reader(),
                        clock: app.app().clock(),
                    };
                    Ok((lookup, reads))
                })
            })
            .await?;
        let mut lookup = lookup.map_err(identity_refused)?;
        loop {
            match (lookup.identity, lookup.ask) {
                (Some(identity), dispatch) => return Ok((identity, beside(dispatch), reads)),
                (None, Some(homeserver)) => {
                    lookup = self.take_answer(homeserver.ask().await).await?;
                }
                (None, None) => return Err(unanswered()),
            }
        }
    }

    /// Take the Dispatch's half of a lookup, which `dispatch` runs, or `identity` as it is
    /// without one. The user waits for it a short grace only; it then runs on, and its answer
    /// counts for the next call (Dispatch spec 4.3, "No added latency", "No silent fallback").
    async fn end_lookup(
        self: &Arc<Self>,
        identity: PeerIdentity,
        mut dispatch: JoinSet<PeerAnswer>,
    ) -> Result<PeerIdentity, WalletError> {
        let grace = Duration::from_millis(IDENTITY_GRACE_MS);
        let answer = match tokio::time::timeout(grace, dispatch.join_next()).await {
            Ok(Some(answer)) => answer.map_err(|_| unanswered())?,
            Ok(None) => return Ok(identity),
            Err(_) => {
                let wallet = Arc::downgrade(self);
                crate::runtime::spawn(async move {
                    let answer = dispatch.join_next().await;
                    if let (Some(Ok(answer)), Some(wallet)) = (answer, wallet.upgrade()) {
                        // Nobody waits for it: a later lookup answers for a failure.
                        let _ = wallet.take_answer(answer).await;
                    }
                })?;
                return Ok(identity);
            }
        };
        let lookup = self.take_answer(answer).await?;
        lookup.identity.ok_or_else(unanswered)
    }

    async fn take_answer(&self, answer: PeerAnswer) -> Result<IdentityLookup, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                let lookup = app.app_mut().continue_identity_lookup(answer).await;
                lookup.map_err(identity_refused)
            })
        })
        .await
    }

    /// The offers `provider` publishes that are `wanted`. With none, or an `identity.json` held
    /// that grew old meanwhile, all is read again before the answer stands.
    async fn offers_of(
        self: &Arc<Self>,
        provider: [u8; 32],
        client: &RelayClient,
        wanted: impl Fn(&Offered) -> bool,
    ) -> Result<Found, WalletError> {
        let mut found = self.read_offers(provider, client, false).await?;
        found.offers.retain(&wanted);
        let stands = !found.offers.is_empty() && fresh(&found.identity, &*found.clock);
        if !stands && held(&found.identity) {
            found = self.read_offers(provider, client, true).await?;
            found.offers.retain(&wanted);
        }
        // With none, what couldn't be read may hold it.
        let missing = found.unread || unread(&found.identity);
        if !fresh(&found.identity, &*found.clock) || (found.offers.is_empty() && missing) {
            return Err(unanswered());
        }
        Ok(found)
    }

    /// Read the records beside the wallet's worker, and beside the Dispatch's half of the lookup
    /// (Dispatch spec 4.3, "No added latency"). They are judged once all is read, by the clock
    /// then.
    async fn read_offers(
        self: &Arc<Self>,
        provider: [u8; 32],
        client: &RelayClient,
        refresh: bool,
    ) -> Result<Found, WalletError> {
        let (identity, dispatch, Reads { homeserver, clock }) =
            self.begin_lookup(provider, refresh).await?;
        let mut read = HashMap::new();
        for listed in &identity.doc.body().apps {
            let path = app_record_path(&listed.app_id);
            read.insert(listed.app_id, homeserver.get(provider, path).await);
        }
        let identity = self.end_lookup(identity, dispatch).await?;
        // The Dispatch's copy may be newer, and list another app.
        for listed in &identity.doc.body().apps {
            if let Entry::Vacant(entry) = read.entry(listed.app_id) {
                let path = app_record_path(&listed.app_id);
                entry.insert(homeserver.get(provider, path).await);
            }
        }
        let now = clock.now_ms();
        let mut offers = Vec::new();
        let mut unread = false;
        for listed in &identity.doc.body().apps {
            match read.get(&listed.app_id) {
                Some(Ok(Some(bytes))) => {
                    match verified(&provider, &listed.app_id, bytes, now) {
                        // The newest one can't be read now.
                        Some(record) if !self.is_newest(&provider, &record) => unread = true,
                        Some(record) if usable(&record, &identity.doc, now) => {
                            offers.extend(Offered::read(record, client));
                        }
                        _ => {}
                    }
                }
                Some(Ok(None)) => {}
                Some(Err(_)) | None => unread = true,
            }
        }
        Ok(Found {
            offers,
            unread,
            identity,
            clock,
        })
    }

    /// Whether no later record of its app was read while the wallet is open, nor another one of
    /// the same time, and keep that this one was (Dispatch spec 4.2, "The later `updated_at`
    /// wins", "Two records at one time are a conflict").
    fn is_newest(&self, provider: &[u8; 32], record: &AppRecord) -> bool {
        let body = record.body();
        let mut seen = self
            .swap_records_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let this = (body.updated_at, hash(record.signed().body.as_bytes()));
        let latest = seen.entry((*provider, body.app_id)).or_insert(this);
        if latest.0 < this.0 {
            *latest = this;
        }
        *latest == this
    }

    /// Sign `rfq` for `provider` into a frame (Section 4.1), if it may still be asked: the wallet
    /// took other calls since.
    async fn sign_rfq(&self, provider: [u8; 32], mut rfq: Rfq) -> Result<Asked, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                may_ask_now(app).await?;
                refuse_blocked(app, &provider).await?;
                let now = now_ms(app);
                rfq.respond_by = (now + CLOCK_TOLERANCE_MS) / 1000 + ANSWER_LIMIT.as_secs();
                let body = match serde_json::to_value(&rfq) {
                    Ok(Value::Object(body)) => body,
                    _ => Map::new(),
                };
                let app = app.app();
                let own = app.identity();
                let from = Sender {
                    identity: own,
                    app_id: app.cert().app_id(),
                };
                let json = Message::new(Kind::Rfq.as_str(), from, provider, now, vec![], body)
                    .and_then(|message| message.to_json())
                    .map_err(|_| WalletError::invalid("request"))?;
                let sig = app.sign_protocol(FRAME_LABEL, &[&provider, &json])?;
                let frame = FrameDoc {
                    v: 1,
                    kind: FRAME_KIND.into(),
                    message: b64(&json),
                    sig: b64(&sig),
                    cert: app.cert().signed().clone(),
                    invite: None,
                };
                Ok(Asked {
                    clock: app.clock(),
                    frame: serde_json::to_vec(&frame)
                        .map_err(|_| WalletError::invalid("request"))?,
                    hash: hash(&json),
                    own,
                })
            })
        })
        .await
    }

    /// Check `answer` as Section 4.2 says, then the quote against `rfq` and the bounds of
    /// Section 5. What depends on the time is judged once nothing is left to read.
    async fn check_answer(
        self: &Arc<Self>,
        provider: [u8; 32],
        rfq: &Rfq,
        asked: &Asked,
        answer: Vec<u8>,
    ) -> Result<SwapQuoteAnswer, WalletError> {
        let clock = &*asked.clock;
        let reader = Reader::Owner {
            provider,
            rfq: asked.hash,
        };
        let frame = authenticate_frame(&answer, &asked.own, reader, clock.now_ms())
            .map_err(|_| unusable())?;
        let stands = |identity: &PeerIdentity| {
            let app_id = &frame.message().from.app_id;
            current(&identity.doc, app_id, &frame.cert().hash())
        };
        let mut identity = self.identity_of(provider, false).await?;
        let holds = |identity: &PeerIdentity| stands(identity).is_ok() && fresh(identity, clock);
        if !holds(&identity) && held(&identity) {
            identity = self.identity_of(provider, true).await?;
        }
        if !holds(&identity) && (unread(&identity) || !fresh(&identity, clock)) {
            return Err(unanswered());
        }
        let now = clock.now_ms();
        if frame.cert().expired_at(now) {
            return Err(unusable());
        }
        let standing = stands(&identity);
        let checked = frame.admit(standing).map_err(|_| unusable())?;
        let body = Value::Object(checked.message.body.clone());
        if checked.kind == Kind::Refusal {
            let refusal: Refusal = serde_json::from_value(body.clone()).map_err(|_| unusable())?;
            // The type also reads a code that isn't a string.
            let code = body.get("code").and_then(Value::as_str);
            return Ok(SwapQuoteAnswer::Refused {
                code: code.ok_or_else(unusable)?.to_owned(),
                reason: refusal.reason,
            });
        }
        let quote: Quote = serde_json::from_value(body.clone()).map_err(|_| unusable())?;
        let now_s = now / 1000;
        let created_at = checked.message.created_at_ms;
        if quote.check_answers(rfq).is_err()
            || quote.check_bounds().is_err()
            || !leaves_time(&quote)
            || quote.valid_until <= now_s
            || created_at.abs_diff(now) > CLOCK_TOLERANCE_MS
            || quote.valid_until > (created_at / 1000).saturating_add(QUOTE_LIFETIME_S)
            // Nothing can be funded within no time, nor once the contract has timed out.
            || !(1..=quote.htlc_timeout_blocks.saturating_mul(BLOCK_S))
                .contains(&quote.fund_within_secs)
        {
            return Err(unusable());
        }
        // The record keeps the frame as it came, which `swap.list` returns it as, but for its
        // bearer code (Section 6, "Kept messages"), which is outside the signed message.
        // A malformed code redeems nothing, and the commit would refuse it.
        if let Some(code) = &checked.invite {
            invite_code_hash(code).map_err(|_| unusable())?;
        }
        let spelled: Value = parse_json(&answer).map_err(|_| unusable())?;
        let frame = if spelled.get("invite").is_none() {
            answer
        } else {
            without_invite(&answer).ok_or_else(unusable)?
        };
        Ok(SwapQuoteAnswer::Quoted {
            quote: SwapQuote {
                frame: b64(&frame),
                body: body.to_string(),
                checked_at: rfc3339(now),
                invite_code: checked.invite,
                confirmed: confirmed(&identity),
            },
        })
    }

    /// The provider's `identity.json`: the copy held while it is under 10 minutes old, or read
    /// now with `refresh`.
    async fn identity_of(
        self: &Arc<Self>,
        provider: [u8; 32],
        refresh: bool,
    ) -> Result<PeerIdentity, WalletError> {
        let (identity, dispatch, _) = self.begin_lookup(provider, refresh).await?;
        self.end_lookup(identity, dispatch).await
    }

    /// Refuse a quote request the wallet couldn't commit on, and name the provider's identity.
    async fn may_ask(&self, provider: String) -> Result<[u8; 32], WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                may_ask_now(app).await?;
                let provider = other_identity(app, &provider)?;
                refuse_blocked(app, &provider).await?;
                Ok(provider)
            })
        })
        .await
    }
}

#[uniffi::export]
impl NativeWallet {
    /// Read what `provider` offers from its public app records (`specs/swap/spec.md`
    /// Section 3), to pick whom to ask. It tells the provider nothing: only its Homeserver and
    /// its Dispatch are read, as for any public app record (Dispatch spec 4.3).
    ///
    /// `RetryLater` (`swap_quote_unanswered`) when it found no offer and a record, or a current
    /// `identity.json`, couldn't be read. `Permanent` (`swap_provider_equivocated`) for a provider
    /// seen signing two versions of one `identity.json`. `Closed` once the wallet is shut down,
    /// also while it waits for the provider's servers.
    pub async fn swap_offers(self: Arc<Self>, provider: String) -> Result<SwapOffers, WalletError> {
        crate::runtime::run_while_waited(move || async move {
            let offers = async {
                let provider = self.may_ask(provider).await?;
                let client = RelayClient::new(self.relays)?;
                let found = self.offers_of(provider, &client, |_| true).await?;
                Ok(SwapOffers {
                    incomplete: found.unread,
                    confirmed: confirmed(&found.identity),
                    offers: found
                        .offers
                        .into_iter()
                        .map(|offered| SwapOffer {
                            app_id: offered.app_id.to_vec(),
                            offer: offered.json,
                        })
                        .collect(),
                })
            };
            self.until_closed(offers).await
        })
        .await
    }

    /// Ask `provider` for a quote (`specs/swap/spec.md` Section 4). The wallet reads the
    /// provider's quote endpoint from its public app record, sends it a signed `swap.rfq` over
    /// HTTPS, and checks the answer: its signature, certificate and standing, that it answers
    /// this request, and the bounds a wallet holds a quote to. The provider learns the wallet's
    /// identity, the amount and the direction. Nothing is reserved, kept or owed on either
    /// side.
    ///
    /// Several providers can be asked at once: the wallet takes other calls while it waits for a
    /// provider's quote, its Homeserver and its Dispatch. An app of the provider has 30 seconds to
    /// answer, then the next one that offers the swap is asked. A caller that stops waiting ends
    /// the request, though the provider may have got it, and so does
    /// [`NativeWallet::shutdown`], with [`WalletError::Closed`].
    ///
    /// Refused as invalid input for a request that isn't a swap edge or has no amount; with
    /// `swap_provider_equivocated` for a provider seen signing two versions of one
    /// `identity.json`; with `swap_not_offered`
    /// when no app of the provider offers it over HTTPS; with `RetryLater`
    /// (`swap_quote_unanswered`) when the provider couldn't be reached or gave no answer; with
    /// `NeedsUser` (`identity_unconfirmed`), before anything is sent, when its Dispatch didn't
    /// confirm its apps and the user hasn't confirmed asking it either; and
    /// with `swap_quote_invalid` for an answer that fails a check. The provider's own no is
    /// [`SwapQuoteAnswer::Refused`].
    pub async fn swap_quote(
        self: Arc<Self>,
        provider: String,
        request: SwapQuoteRequest,
    ) -> Result<SwapQuoteAnswer, WalletError> {
        crate::runtime::run_while_waited(move || async move {
            let quote = async {
                let rfq = Rfq {
                    dir: if request.from == kinds::LIGHTNING {
                        Dir::Reverse
                    } else {
                        Dir::Submarine
                    },
                    from: request.from,
                    to: request.to,
                    amount_sat: Sats(request.amount_sat),
                    respond_by: 0,
                };
                rfq.check().map_err(|_| WalletError::invalid("request"))?;
                if rfq.amount_sat.0 == 0 {
                    return Err(WalletError::invalid("request"));
                }
                let provider = self.may_ask(provider).await?;
                let client = RelayClient::new(self.relays)?;
                let takes = |offered: &Offered| offered.takes(&rfq);
                let found = self.offers_of(provider, &client, takes).await?;
                let mut answer = Err(own_failure(SWAP_NOT_OFFERED));
                if !found.offers.is_empty()
                    && !confirmed(&found.identity)
                    && !request.unconfirmed_identity_confirmed
                {
                    return Err(PaykitError::Refused(PaykitRefusal::IdentityUnconfirmed).into());
                }
                for offered in found.offers {
                    let asked = self.sign_rfq(provider, rfq.clone()).await?;
                    // Asking the app before it took its time.
                    if !fresh(&found.identity, &*found.clock) {
                        return Err(unanswered());
                    }
                    if !live(&offered.record, &found.identity.doc, found.clock.now_ms()) {
                        continue;
                    }
                    answer = ask(&client, offered.url, asked.frame.clone()).await;
                    // Another of its apps may answer where this one doesn't.
                    match answer {
                        Err(WalletError::RetryLater { .. }) => {}
                        answer => return self.check_answer(provider, &rfq, &asked, answer?).await,
                    }
                }
                answer.and(Err(unanswered()))
            };
            self.until_closed(quote).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::Relays;
    use pubky_dispatch_core::keys::{AppKeys, IdentityKey};
    use pubky_dispatch_core::records::{AppCert, AppCertBody, AppRecordBody};
    use serde_json::json;

    /// Only the invite code leaves the frame: the rest keeps its bytes, also members this library
    /// doesn't know, wherever the code stands.
    #[test]
    fn test_swap_quote_frame_without_its_invite_keeps_its_bytes() {
        for (frame, kept) in [
            (r#"{"v":1,"invite":"a","sig":"b"}"#, r#"{"v":1,"sig":"b"}"#),
            (r#"{"invite":"a","v":1}"#, r#"{"v":1}"#),
            (r#"{"v":1,"invite":null}"#, r#"{"v":1}"#),
            (r#"{"v":1,"in\u0076ite":"a"}"#, r#"{"v":1}"#),
            ("{\n  \"v\": 1,\n  \"invite\": \"a\"\n}", "{\n  \"v\": 1\n}"),
            (
                r#"{"x":{"invite":[",\"}",{}]},"invite":"a,\\","y":"invite"}"#,
                r#"{"x":{"invite":[",\"}",{}]},"y":"invite"}"#,
            ),
            (r#"{"v":1}"#, r#"{"v":1}"#),
        ] {
            let left = without_invite(frame.as_bytes()).unwrap();
            assert_eq!(String::from_utf8(left).unwrap(), kept, "{frame}");
        }
    }

    /// A provider whose endpoint isn't public HTTPS on port 443 is skipped (Section 3).
    #[test]
    fn test_swap_offer_takes_a_public_https_endpoint_only() {
        let client = RelayClient::new(Relays::Public).unwrap();
        let identity = IdentityKey::from_secret([1; 32]);
        let keys = AppKeys::from_secrets([2; 32], [3; 32]);
        let cert = AppCertBody::new(
            identity.public(),
            keys.signing_public(),
            keys.bundle_public(),
            vec!["swap_provide".into()],
            &[],
            0,
            1000,
        );
        let cert = AppCert::issue(&identity, cert).unwrap();
        let offered = |https: &str| {
            let mut body = AppRecordBody::new(&cert, vec!["swap.commit".into()], 0);
            let member = json!({"v": 1, "network": "regtest", "quote": {"https": https}});
            body.protocols
                .insert(PROTOCOL.into(), member.as_object().cloned().unwrap());
            Offered::read(AppRecord::sign(&keys, body).unwrap(), &client).is_some()
        };
        assert!(offered("https://swap.example.com/swap/v1/quote"));
        for refused in [
            "http://swap.example.com/swap/v1/quote",
            "https://swap.example.com:8443/swap/v1/quote",
            "https://127.0.0.1/swap/v1/quote",
            "https://10.0.0.7/swap/v1/quote",
            "swap.example.com",
        ] {
            assert!(!offered(refused), "{refused}");
        }
    }
}
