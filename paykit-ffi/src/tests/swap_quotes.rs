//! Swap quotes over HTTPS (`specs/swap/spec.md` Sections 3 to 5), against a provider that runs
//! on loopback.

use super::{
    swap::{provider_desk, swap_queue, wallet, Res, KEY, PAYMENT_HASH, QID},
    wallet::run,
    TestResult,
};
use crate::{NativeWallet, SwapQuote, SwapQuoteAnswer, SwapQuoteRequest, WalletError};
use pubky_dispatch_client::app::{App, DOC_CACHE_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::enc::{b64, hash, pubky_id, unb64};
use pubky_dispatch_core::keys::AppKeys;
use pubky_dispatch_core::message::{Message, Sender};
use pubky_dispatch_core::records::{app_record_path, AppCert, AppCertBody, AppRecord};
use pubky_dispatch_core::records::{
    AppRecordBody, IdentityDoc, ListedApp, RenewedCert, IDENTITY_PATH,
};
use pubky_dispatch_harness::{Backend, World};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use swap_protocol::client::check_certificate;
use swap_protocol::frame::{authenticate_frame, sign_frame, FrameDoc, Reader};
use swap_protocol::SwapProtocol;

const AMOUNT_SAT: u64 = 20_000;

/// How the provider changes the answer it would give.
#[derive(Clone, Default)]
struct Answer {
    /// Over the body of its quote.
    quote: Value,
    /// A refusal in place of the quote.
    refusal: Option<Value>,
    /// Another invite code than its own.
    invite: Option<String>,
    /// The quote's frame with `"invite": null`.
    null_invite: bool,
    /// No invite code, as for an owner its lists admit, and the frame spelled in its own way.
    admitted: bool,
    /// The hash it names as the RFQ's.
    refs: Option<[u8; 32]>,
    /// Signed for another identity.
    recipient: Option<[u8; 32]>,
    /// Another certificate, and its keys.
    signer: Option<(AppKeys, AppCert)>,
    /// Its Homeserver goes down as it answers.
    then_away: bool,
    /// How far its clock is ahead of the wallet's.
    ahead_ms: i64,
    /// The HTTP response, whole, in place of a frame.
    raw: Option<Vec<u8>>,
}

/// A provider with one app, whose record names an endpoint on loopback.
struct Provider {
    identity: pubky_dispatch_client::testing::TestIdentity,
    keys: AppKeys,
    cert: AppCert,
    url: String,
    answer: Arc<Mutex<Answer>>,
    /// The frames its endpoint got.
    asked: Arc<Mutex<Vec<Vec<u8>>>>,
    desk: App,
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut byte = [0; 1];
    while !request.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        request.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&request).to_ascii_lowercase();
    assert!(head.starts_with("post /swap/v1/quote "));
    assert!(head.contains("content-type: application/json"));
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|length| length.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    Ok(body)
}

fn http(status: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn quote(now_ms: u64) -> Value {
    json!({"quote_id": QID, "dir": "reverse", "from": "btc-lightning-bolt11",
        "to": "btc-regtest-p2wpkh", "amount_sat": AMOUNT_SAT.to_string(),
        "service_fee_sat": "150", "onchain_fee_sat": "558", "total_sat": "20708",
        "fee_rate_sat_vb": 2, "htlc_timeout_blocks": 144, "required_confirmations": 1,
        "fund_within_secs": 600, "lock_profiles": ["p2wsh"],
        "valid_until": now_ms / 1000 + 300})
}

fn over(mut value: Value, change: &Value) -> Value {
    for (member, new) in change.as_object().into_iter().flatten() {
        value[member] = new.clone();
    }
    value
}

/// `frame` with other whitespace than this library writes.
fn own_spelling(frame: &[u8]) -> Vec<u8> {
    let frame: Value = serde_json::from_slice(frame).unwrap();
    serde_json::to_vec_pretty(&frame).unwrap()
}

/// The provider's answer to the RFQ in `frame`, which it checks as Section 4.2 says.
fn answered(
    provider: [u8; 32],
    keys: &AppKeys,
    cert: &AppCert,
    frame: &[u8],
    now_ms: u64,
    answer: &Answer,
) -> Vec<u8> {
    let rfq = authenticate_frame(frame, &provider, Reader::Provider, now_ms)
        .unwrap()
        .admit(Ok(()))
        .unwrap();
    let owner = rfq.message.from.identity;
    assert_eq!(rfq.message.body["amount_sat"], AMOUNT_SAT.to_string());
    // Half a minute, and the clock tolerance.
    assert_eq!(rfq.message.body["respond_by"], json!(now_ms / 1000 + 330));
    let now_ms = now_ms.saturating_add_signed(answer.ahead_ms);
    if let Some(raw) = &answer.raw {
        return raw.clone();
    }
    let (keys, cert) = match &answer.signer {
        Some((keys, cert)) => (keys, cert),
        None => (keys, cert),
    };
    let (kind, body, invite) = match &answer.refusal {
        Some(refusal) => ("swap.refusal", refusal.clone(), None),
        None => (
            "swap.quote",
            over(quote(now_ms), &answer.quote),
            Some(answer.invite.clone().unwrap_or_else(|| b64(&[7; 16]))),
        ),
    };
    let from = Sender {
        identity: provider,
        app_id: cert.app_id(),
    };
    let refs = vec![answer.refs.unwrap_or_else(|| hash(&rfq.message_json))];
    let body = body.as_object().cloned().unwrap();
    let message = Message::new(kind, from, owner, now_ms, refs, body).unwrap();
    let recipient = answer.recipient.unwrap_or(owner);
    let invite = invite.filter(|_| !answer.admitted);
    let mut frame =
        sign_frame(keys, cert, &recipient, &message.to_json().unwrap(), invite).unwrap();
    if answer.admitted {
        frame = own_spelling(&frame);
    }
    if answer.null_invite {
        let mut spelled: Value = serde_json::from_slice(&frame).unwrap();
        spelled["invite"] = Value::Null;
        frame = serde_json::to_vec(&spelled).unwrap();
    }
    http("200 OK", &frame)
}

impl Provider {
    async fn start(world: &World, owner: [u8; 32]) -> Res<Self> {
        let desk = provider_desk(world, owner, Arc::new(SwapProtocol::new())).await?;
        let identity = world.identity("provider")?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let provider = Self {
            keys: world.app_keys(&identity, "desk")?,
            cert: desk.cert().clone(),
            url: format!("http://{}/swap/v1/quote", listener.local_addr()?),
            answer: Arc::default(),
            asked: Arc::default(),
            identity,
            desk,
        };
        let (public, keys, cert) = (
            provider.public(),
            provider.keys.clone(),
            provider.cert.clone(),
        );
        let (answer, asked) = (provider.answer.clone(), provider.asked.clone());
        let (clock, files) = (world.clock().clone(), world.files().clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let frame = read_request(&mut stream).unwrap();
                asked.lock().unwrap().push(frame.clone());
                let answer = answer.lock().unwrap().clone();
                let reply = answered(public, &keys, &cert, &frame, clock.now_ms(), &answer);
                files.set_down(answer.then_away);
                // The wallet stops reading an answer that is too large.
                let _ = stream.write_all(&reply);
            }
        });
        provider.publish(world, &json!({}))?;
        Ok(provider)
    }

    fn public(&self) -> [u8; 32] {
        self.identity.public()
    }

    fn id(&self) -> String {
        pubky_id(&self.public())
    }

    /// The `protocols.swap` member, with `change` over it.
    fn member(&self, change: &Value) -> Value {
        let offer = json!({"v": 1, "network": "regtest", "quote": {"https": self.url},
            "edges": [
                {"from": "btc-lightning-bolt11", "to": "btc-regtest-p2wpkh",
                    "min": "10000", "max": "50000"},
                {"from": "btc-regtest-p2wpkh", "to": "btc-lightning-bolt11",
                    "min": "10000", "max": "50000"},
                {"from": "btc-lightning-bolt11", "to": 7}],
            "features": ["p2wsh"]});
        over(offer, change)
    }

    /// A record body, later than every earlier one, as each new record is.
    fn body(&self, world: &World, change: &Value) -> Res<AppRecordBody> {
        world.advance_ms(1);
        let mut body = AppRecordBody::new(&self.cert, vec!["swap.commit".into()], world.now_ms());
        let member = self.member(change);
        body.protocols
            .insert("swap".into(), member.as_object().cloned().ok_or("member")?);
        Ok(body)
    }

    fn put(&self, world: &World, body: AppRecordBody) -> TestResult {
        let record = AppRecord::sign(&self.keys, body)?;
        world.files().put(
            self.public(),
            &app_record_path(&self.cert.app_id()),
            serde_json::to_vec(record.signed())?,
        );
        Ok(())
    }

    fn publish(&self, world: &World, change: &Value) -> TestResult {
        self.put(world, self.body(world, change)?)
    }

    fn answers(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    fn times_asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

pub(super) fn reverse() -> SwapQuoteRequest {
    SwapQuoteRequest {
        from: "btc-lightning-bolt11".into(),
        to: "btc-regtest-p2wpkh".into(),
        amount_sat: AMOUNT_SAT,
        unconfirmed_identity_confirmed: false,
    }
}

fn code(error: &WalletError) -> Option<&str> {
    match error {
        WalletError::Permanent { failure }
        | WalletError::RetryLater { failure }
        | WalletError::NeedsUser { failure } => Some(&failure.code),
        _ => None,
    }
}

async fn failure(
    wallet: &Arc<NativeWallet>,
    provider: &Provider,
    request: SwapQuoteRequest,
) -> Res<String> {
    let error = wallet
        .clone()
        .swap_quote(provider.id(), request)
        .await
        .err()
        .ok_or("quoted")?;
    Ok(code(&error).ok_or_else(|| format!("{error:?}"))?.to_owned())
}

/// The commit body and the swap record a host makes of `quote`.
fn commit_on(provider: &Provider, quote: &SwapQuote) -> (String, String) {
    let commit = json!({"quote_id": QID, "lock_profile": "p2wsh",
        "payment_hash": PAYMENT_HASH, "owner_ref": "test", "claim_pubkey": KEY});
    let record = json!({"v": 1, "provider": provider.id(), "dir": "reverse",
        "quote_id": QID, "quote": quote.frame, "quote_checked_at": quote.checked_at,
        "owner_ref": "test"});
    (commit.to_string(), record.to_string())
}

/// The wallet asks the provider its record names, and the quote it returns commits as it is.
#[test]
fn test_swap_quote_answered_over_https_commits() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;

        let offers = wallet.clone().swap_offers(provider.id()).await?;
        assert!(offers.confirmed && !offers.incomplete);
        assert_eq!(offers.offers.len(), 1);
        assert_eq!(offers.offers[0].app_id, provider.cert.app_id());
        let offer: Value = serde_json::from_str(&offers.offers[0].offer)?;
        assert_eq!(offer, provider.member(&json!({})));
        assert_eq!(provider.times_asked(), 0);

        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        let SwapQuoteAnswer::Quoted { quote: quoted } = answer else {
            return Err("refused".into());
        };
        assert!(quoted.confirmed);
        assert_eq!(quoted.invite_code, Some(b64(&[7; 16])));
        let body: Value = serde_json::from_str(&quoted.body)?;
        assert_eq!(body, quote(world.now_ms()));
        // The record and the logs keep no bearer code.
        assert!(!format!("{quoted:?}").contains(&b64(&[7; 16])));
        let frame: FrameDoc = serde_json::from_slice(&unb64(&quoted.frame)?)?;
        assert_eq!(frame.invite, None);

        let (commit, record) = commit_on(&provider, &quoted);
        wallet
            .swap_commit(provider.id(), commit, record, quoted.invite_code)
            .await?;
        assert_eq!(wallet.swap_records().await?.records.len(), 1);
        Ok(())
    });
}

/// The provider's signed no reaches the host with its code.
#[test]
fn test_swap_quote_refused_by_the_provider() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        provider.answers(Answer {
            refusal: Some(json!({"code": "liquidity_unavailable", "reason": "Too much now"})),
            ..Default::default()
        });
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        assert_eq!(
            answer,
            SwapQuoteAnswer::Refused {
                code: "liquidity_unavailable".into(),
                reason: "Too much now".into(),
            }
        );
        Ok(())
    });
}

/// Lists `cert` in the provider's `identity.json` too, as its signer would.
fn list(world: &World, provider: &Provider, cert: &AppCert) -> TestResult {
    let doc = world
        .files()
        .identity_doc(&provider.public())
        .ok_or("no identity.json")?;
    let mut body = doc.body().clone();
    body.version += 1;
    body.apps.push(ListedApp {
        app_id: cert.app_id(),
        cert: cert.hash(),
    });
    let later = IdentityDoc::sign(provider.identity.key(), body)?;
    world.files().publish(&later)?;
    Ok(())
}

/// A certificate of the provider's for an app its `identity.json` doesn't list.
fn unlisted(world: &World, provider: &Provider) -> Res<(AppKeys, AppCert)> {
    let keys = world.app_keys(&provider.identity, "unlisted")?;
    let listed = provider.cert.body();
    let mut body = AppCertBody::new(
        provider.public(),
        keys.signing_public(),
        keys.bundle_public(),
        listed.scopes.clone(),
        &[],
        listed.issued_at,
        listed.expires_at,
    );
    body.permissions.clone_from(&listed.permissions);
    let cert = AppCert::issue(provider.identity.key(), body)?;
    Ok((keys, cert))
}

/// Each answer that fails a check of Section 4.2 or a bound of Section 5 gives no quote.
#[test]
fn test_swap_quote_answer_failing_a_check_is_refused() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        let now_s = world.now_ms() / 1000;
        let quoting = |quote: Value| Answer {
            quote,
            ..Default::default()
        };
        let answers = [
            Answer {
                refs: Some([1; 32]),
                ..Default::default()
            },
            Answer {
                recipient: Some(provider.public()),
                ..Default::default()
            },
            Answer {
                signer: Some(unlisted(world, &provider)?),
                ..Default::default()
            },
            Answer {
                invite: Some("short".into()),
                ..Default::default()
            },
            Answer {
                raw: Some(http("200 OK", b"{}")),
                ..Default::default()
            },
            Answer {
                raw: Some(http("200 OK", &[b' '; 12_289])),
                ..Default::default()
            },
            // Another amount than asked for, expired, and too few blocks to claim in.
            quoting(json!({"amount_sat": "20001", "total_sat": "20709"})),
            quoting(json!({"valid_until": now_s})),
            // Longer than a quote lasts, and no time to fund in.
            quoting(json!({"valid_until": now_s + 301})),
            quoting(json!({"fund_within_secs": 0})),
            quoting(json!({"fund_within_secs": 144 * 600 + 1})),
            // A refusal whose code isn't text.
            Answer {
                refusal: Some(json!({"code": {"busy": null}, "reason": "Later"})),
                ..Default::default()
            },
            quoting(json!({"htlc_timeout_blocks": 71})),
            quoting(json!({"htlc_timeout_blocks": 100, "required_confirmations": 59})),
            quoting(json!({"required_confirmations": 0})),
        ];
        for (nth, answer) in answers.into_iter().enumerate() {
            provider.answers(answer);
            let code = failure(&wallet, &provider, reverse()).await?;
            assert_eq!(code, "swap_quote_invalid", "answer {nth}");
        }
        // The last confirmation count that leaves the 42 blocks a claim needs.
        provider.answers(quoting(
            json!({"htlc_timeout_blocks": 100, "required_confirmations": 58}),
        ));
        wallet.clone().swap_quote(provider.id(), reverse()).await?;
        Ok(())
    });
}

/// Any status but 200 is no answer, and a redirect isn't followed.
#[test]
fn test_swap_quote_without_an_answer_can_be_asked_again() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {}\r\ncontent-length: 0\r\n\
             connection: close\r\n\r\n",
            provider.url
        );
        for raw in [http("400 Bad Request", b""), redirect.into_bytes()] {
            provider.answers(Answer {
                raw: Some(raw),
                ..Default::default()
            });
            let asked = provider.times_asked();
            let code = failure(&wallet, &provider, reverse()).await?;
            assert_eq!(code, "swap_quote_unanswered");
            assert_eq!(provider.times_asked(), asked + 1);
        }
        Ok(())
    });
}

/// A swap no usable record offers is refused before the provider hears of it.
#[test]
fn test_swap_quote_not_offered_asks_nobody() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        for change in [
            json!({"network": "bitcoin"}),
            json!({"network": "liquid"}),
            json!({"v": 2}),
            json!({"quote": {"iroh": "node"}}),
            json!({"edges": []}),
            json!({"edges": [{"from": "btc-lightning-bolt11", "to": "btc-regtest-p2wpkh",
                "min": "10000", "max": "19999"}]}),
        ] {
            provider.publish(world, &change)?;
            let code = failure(&wallet, &provider, reverse()).await?;
            assert_eq!(code, "swap_not_offered", "{change}");
        }
        // An unknown network, and an app that takes no commit, aren't listed either.
        let mut deaf = provider.body(world, &json!({}))?;
        deaf.accepts.clear();
        for body in [deaf, provider.body(world, &json!({"network": "liquid"}))?] {
            provider.put(world, body)?;
            let offers = wallet.clone().swap_offers(provider.id()).await?;
            assert!(offers.offers.is_empty());
        }
        // A record past its own expiry offers nothing.
        let mut expired = provider.body(world, &json!({}))?;
        expired.expires_at = Some(world.now_ms());
        provider.put(world, expired)?;
        assert!(wallet
            .clone()
            .swap_offers(provider.id())
            .await?
            .offers
            .is_empty());
        // Nor does one of an app at another app's path.
        let (keys, cert) = unlisted(world, &provider)?;
        let mut foreign = provider.body(world, &json!({}))?;
        foreign.app_id = cert.app_id();
        foreign.signing_key = cert.signing_key();
        foreign.cert = cert.signed().clone();
        let foreign = AppRecord::sign(&keys, foreign)?;
        world.files().put(
            provider.public(),
            &app_record_path(&provider.cert.app_id()),
            serde_json::to_vec(foreign.signed())?,
        );
        let code = failure(&wallet, &provider, reverse()).await?;
        assert_eq!(code, "swap_not_offered");
        assert_eq!(provider.times_asked(), 0);
        Ok(())
    });
}

/// A request that isn't a swap edge, the wallet's own identity, and a wallet without `swap`
/// are refused before anything is read.
#[test]
fn test_swap_quote_refuses_a_request_it_cannot_make() {
    run(Backend::Scripted, async |world: &World| {
        let (asker, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        for request in [
            SwapQuoteRequest {
                to: "btc-lightning-bolt11".into(),
                ..reverse()
            },
            SwapQuoteRequest {
                from: "btc-regtest-p2wpkh".into(),
                ..reverse()
            },
        ] {
            let refused = asker.clone().swap_quote(provider.id(), request).await;
            assert!(matches!(refused, Err(WalletError::InvalidInput { .. })));
        }
        let own = asker.clone().swap_quote(pubky_id(&owner), reverse()).await;
        assert!(matches!(own, Err(WalletError::InvalidInput { .. })));
        let (plain, _) = wallet(world, "plain", false).await?;
        assert!(plain.swap_quote(provider.id(), reverse()).await.is_err());
        assert_eq!(provider.times_asked(), 0);
        Ok(())
    });
}

/// The other direction, down to the last timeout that leaves the 102 blocks after the lockup's
/// confirmations.
#[test]
fn test_swap_quote_submarine_leaves_the_blocks_it_needs() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        let request = SwapQuoteRequest {
            from: "btc-regtest-p2wpkh".into(),
            to: "btc-lightning-bolt11".into(),
            ..reverse()
        };
        let quoting = |blocks: u64| Answer {
            quote: json!({"dir": "submarine", "from": request.from, "to": request.to,
                "required_confirmations": 2, "htlc_timeout_blocks": blocks}),
            ..Default::default()
        };
        provider.answers(quoting(104));
        let answer = wallet
            .clone()
            .swap_quote(provider.id(), request.clone())
            .await?;
        assert!(matches!(answer, SwapQuoteAnswer::Quoted { .. }));
        provider.answers(quoting(103));
        let code = failure(&wallet, &provider, request.clone()).await?;
        assert_eq!(code, "swap_quote_invalid");
        // Its on-chain side is on the provider's network.
        provider.publish(world, &json!({"network": "bitcoin"}))?;
        let code = failure(&wallet, &provider, request).await?;
        assert_eq!(code, "swap_not_offered");
        Ok(())
    });
}

/// With the provider's Dispatch away, it is asked only once the user confirms it, and the quote
/// says that only its Homeserver vouches for it.
/// With both away, an `identity.json` over 10 minutes old vouches for nobody.
#[test]
fn test_swap_quote_judges_only_on_a_fresh_identity() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        let lookup = format!("/v1/{}/identity", provider.id());
        world.unreachable("GET", &lookup);
        assert!(!wallet.clone().swap_offers(provider.id()).await?.confirmed);
        let code = failure(&wallet, &provider, reverse()).await?;
        assert_eq!(code, "identity_unconfirmed");
        assert_eq!(provider.times_asked(), 0);
        let confirmed = SwapQuoteRequest {
            unconfirmed_identity_confirmed: true,
            ..reverse()
        };
        let answer = wallet.clone().swap_quote(provider.id(), confirmed).await?;
        let SwapQuoteAnswer::Quoted { quote } = answer else {
            return Err("refused".into());
        };
        assert!(!quote.confirmed);

        // A record that can't be read may be the one that offers the swap.
        let asked = provider.times_asked();
        world.files().set_down(true);
        let code = failure(&wallet, &provider, reverse()).await?;
        assert_eq!(code, "swap_quote_unanswered");
        world.advance_ms(11 * 60 * 1_000);
        world.unreachable("GET", &lookup);
        let code = failure(&wallet, &provider, reverse()).await?;
        assert_eq!(code, "swap_quote_unanswered");
        assert_eq!(provider.times_asked(), asked);
        Ok(())
    });
}

/// An app listed after the wallet last read `identity.json` counts at once: a check that fails
/// on the copy held is made again on a fresh one.
#[test]
fn test_swap_quote_reads_the_identity_again_after_a_failed_check() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        wallet.clone().swap_offers(provider.id()).await?;
        let (keys, cert) = unlisted(world, &provider)?;
        list(world, &provider, &cert)?;
        provider.answers(Answer {
            signer: Some((keys, cert)),
            ..Default::default()
        });
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        assert!(matches!(answer, SwapQuoteAnswer::Quoted { .. }));
        Ok(())
    });
}

/// The app IDs of the offers `wallet` finds.
async fn offering(wallet: &Arc<NativeWallet>, provider: &Provider) -> Res<Vec<Vec<u8>>> {
    let offers = wallet.clone().swap_offers(provider.id()).await?.offers;
    Ok(offers.into_iter().map(|offer| offer.app_id).collect())
}

/// An offer needs only `swap_provide` of its certificate: a scope this version doesn't know, and
/// an extra or a missing permission, neither hide it nor refuse its quote, and a certificate
/// without that scope offers nothing (Section 2).
#[test]
fn test_swap_offers_need_only_the_scope_that_provides_swaps() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let mut provider = Provider::start(world, owner).await?;
        let (keys, full) = unlisted(world, &provider)?;
        let mut body = full.body().clone();
        body.scopes.push("swap_later".into());
        body.permissions.retain(|held| held != "reply.add");
        body.permissions.insert(0, "claims.read".into());
        let cert = AppCert::issue(provider.identity.key(), body)?;
        assert!(check_certificate(&cert).is_err());
        list(world, &provider, &cert)?;
        provider.answers(Answer {
            signer: Some((
                world.app_keys(&provider.identity, "unlisted")?,
                cert.clone(),
            )),
            ..Default::default()
        });
        let listed = provider.cert.app_id().to_vec();
        (provider.keys, provider.cert) = (keys, cert);
        provider.publish(world, &json!({}))?;
        assert_eq!(offering(&wallet, &provider).await?.len(), 2);
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        assert!(matches!(answer, SwapQuoteAnswer::Quoted { .. }));

        let mut body = full.body().clone();
        body.scopes = vec!["swap".into()];
        let buyer = AppCert::issue(provider.identity.key(), body)?;
        let doc = world.files().identity_doc(&provider.public());
        let mut body = doc.ok_or("no identity.json")?.body().clone();
        body.version += 1;
        body.apps.retain(|app| app.app_id != buyer.app_id());
        body.apps.push(ListedApp {
            app_id: buyer.app_id(),
            cert: buyer.hash(),
        });
        let later = IdentityDoc::sign(provider.identity.key(), body)?;
        world.files().publish(&later)?;
        // The wallet reads the later `identity.json` once its copy is old.
        world.advance_ms(DOC_CACHE_MS);
        provider.cert = buyer;
        provider.publish(world, &json!({}))?;
        assert_eq!(offering(&wallet, &provider).await?, [listed]);
        Ok(())
    });
}

/// An offer counts while its certificate is current and unexpired: under an open renewal until
/// it expires, and under a closed one never (Section 3).
#[test]
fn test_swap_offers_end_with_their_certificate() {
    for closed in [false, true] {
        run(Backend::Scripted, async move |world: &World| {
            let (wallet, owner) = wallet(world, "asker", true).await?;
            let mut provider = Provider::start(world, owner).await?;
            let listed = provider.cert.app_id();
            let (keys, full) = unlisted(world, &provider)?;
            let mut body = full.body().clone();
            body.expires_at = world.now_ms() + 120_000;
            let cert = AppCert::issue(provider.identity.key(), body)?;
            // The provider's `identity.json` lists the later certificate, and this one as renewed.
            list(world, &provider, &full)?;
            let doc = world.files().identity_doc(&provider.public());
            let mut body = doc.ok_or("no identity.json")?.body().clone();
            body.version += 1;
            body.renewed.push(RenewedCert {
                app_id: cert.app_id(),
                cert: cert.hash(),
                until: closed.then(|| world.now_ms()),
            });
            let later = IdentityDoc::sign(provider.identity.key(), body)?;
            world.files().publish(&later)?;
            let renewed = cert.app_id();
            (provider.keys, provider.cert) = (keys, cert);
            provider.publish(world, &json!({}))?;
            let found = offering(&wallet, &provider).await?;
            assert_eq!(found.contains(&renewed.to_vec()), !closed);
            assert!(found.contains(&listed.to_vec()));
            world.advance_ms(120_000);
            assert_eq!(offering(&wallet, &provider).await?, [listed.to_vec()]);
            Ok(())
        });
    }
}

/// A quote without an invite code is kept in the bytes it came in, which the provider returns
/// it in later.
#[test]
fn test_swap_quote_keeps_the_frame_as_it_came() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        provider.answers(Answer {
            admitted: true,
            ..Default::default()
        });
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        let SwapQuoteAnswer::Quoted { quote } = answer else {
            return Err("refused".into());
        };
        assert_eq!(quote.invite_code, None);
        let frame = unb64(&quote.frame)?;
        assert_eq!(frame, own_spelling(&frame));
        Ok(())
    });
}

/// A provider that doesn't know the wallet admits its commit by the quote's invite code.
#[test]
fn test_swap_quote_invite_code_admits_the_first_commit() {
    run(Backend::Scripted, async |world: &World| {
        let (_, known) = wallet(world, "known", true).await?;
        let mut provider = Provider::start(world, known).await?;
        let (wallet, _) = wallet(world, "asker", true).await?;
        let expires_at = world.now_ms() + 300_000;
        let code = provider.desk.register_invite_code(expires_at, 1).await?;
        provider.answers(Answer {
            invite: Some(code.code.clone()),
            ..Default::default()
        });
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        let SwapQuoteAnswer::Quoted { quote } = answer else {
            return Err("refused".into());
        };
        assert_eq!(quote.invite_code.as_ref(), Some(&code.code));
        let (commit, record) = commit_on(&provider, &quote);
        wallet
            .swap_commit(provider.id(), commit, record, quote.invite_code)
            .await?;
        wallet.flush().await?;
        assert!(swap_queue(&wallet).await?.1.is_empty());
        Ok(())
    });
}

/// While the provider's Dispatch is slow to confirm its apps, the wallet takes other calls.
#[test]
fn test_swap_quote_of_a_slow_provider_holds_up_no_other_call() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        world.hold_back("GET", &format!("/v1/{}/identity", provider.id()));
        let asking = tokio::spawn(wallet.clone().swap_quote(provider.id(), reverse()));
        while world.held_back_now() == 0 {
            tokio::task::yield_now().await;
        }
        assert!(wallet.swap_records().await?.records.is_empty());
        assert_eq!(provider.times_asked(), 0);
        world.let_go();
        assert!(matches!(asking.await??, SwapQuoteAnswer::Quoted { .. }));
        Ok(())
    });
}

/// A call on the wallet's only handle holds the wallet to its end, and brings its answer.
#[test]
fn test_swap_offers_on_the_only_handle_bring_their_answer() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        assert_eq!(Arc::strong_count(&wallet), 1);
        let offers = wallet.swap_offers(provider.id()).await?;
        assert_eq!(offers.offers.len(), 1);
        Ok(())
    });
}

#[test]
fn test_swap_quote_on_the_only_handle_brings_its_answer() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        assert_eq!(Arc::strong_count(&wallet), 1);
        let answer = wallet.swap_quote(provider.id(), reverse()).await?;
        assert!(matches!(answer, SwapQuoteAnswer::Quoted { .. }));
        Ok(())
    });
}

/// A provider never read before whose Homeserver doesn't answer can be asked again.
#[test]
fn test_swap_quote_of_an_unread_provider_can_be_asked_again() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        world.files().set_down(true);
        let code = failure(&wallet, &provider, reverse()).await?;
        assert_eq!(code, "swap_quote_unanswered");
        world.files().set_down(false);
        // Nor does one that serves something else.
        let served = world
            .files()
            .identity_doc(&provider.public())
            .ok_or("doc")?;
        world
            .files()
            .put(provider.public(), IDENTITY_PATH, b"{}".to_vec());
        let code = failure(&wallet, &provider, reverse()).await?;
        assert_eq!(code, "swap_quote_unanswered");
        world.files().publish(&served)?;
        wallet.clone().swap_quote(provider.id(), reverse()).await?;
        Ok(())
    });
}

/// Where one app of the provider doesn't answer, the next that offers the swap is asked.
#[test]
fn test_swap_quote_asks_the_next_app_of_the_provider() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let mut provider = Provider::start(world, owner).await?;
        let (keys, cert) = unlisted(world, &provider)?;
        list(world, &provider, &cert)?;
        // The app listed first names an endpoint nobody listens on; the second one answers.
        let nobody = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let away = json!({"quote": {"https": format!("http://{nobody}/swap/v1/quote")}});
        provider.publish(world, &away)?;
        let first = (provider.keys.clone(), provider.cert.clone());
        (provider.keys, provider.cert) = (keys, cert);
        provider.publish(world, &json!({}))?;
        assert_eq!(
            wallet.clone().swap_offers(provider.id()).await?.offers[0].app_id,
            first.1.app_id()
        );
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        assert!(matches!(answer, SwapQuoteAnswer::Quoted { .. }));
        assert_eq!(provider.times_asked(), 1);
        Ok(())
    });
}

/// A copy that grows old while the app records are read is read again.
#[test]
fn test_swap_quote_reads_again_an_identity_that_grew_old_meanwhile() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        wallet.clone().swap_offers(provider.id()).await?;
        world.advance_ms(9 * 60 * 1_000);
        world
            .files()
            .slow_reads(provider.public(), world.clock().clone(), 2 * 60 * 1_000);
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        assert!(matches!(answer, SwapQuoteAnswer::Quoted { .. }));
        Ok(())
    });
}

/// An answer from an app the copy held doesn't list proves nothing while neither the Homeserver
/// nor the Dispatch can be read again.
#[test]
fn test_swap_quote_of_an_unlisted_app_can_be_asked_again_while_nothing_is_read() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        wallet.clone().swap_offers(provider.id()).await?;
        provider.answers(Answer {
            signer: Some(unlisted(world, &provider)?),
            then_away: true,
            ..Default::default()
        });
        world.unreachable("GET", &format!("/v1/{}/identity", provider.id()));
        let code = failure(&wallet, &provider, reverse()).await?;
        assert_eq!(code, "swap_quote_unanswered");
        Ok(())
    });
}

/// A frame that spells out that it has no invite code is kept without the member.
#[test]
fn test_swap_quote_drops_a_null_invite() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        provider.answers(Answer {
            admitted: true,
            null_invite: true,
            ..Default::default()
        });
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        let SwapQuoteAnswer::Quoted { quote } = answer else {
            return Err("refused".into());
        };
        let frame: Value = serde_json::from_slice(&unb64(&quote.frame)?)?;
        assert_eq!(frame.get("invite"), None);
        Ok(())
    });
}

/// A request for nothing asks nobody.
#[test]
fn test_swap_quote_refuses_a_zero_amount() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        let mut request = reverse();
        request.amount_sat = 0;
        let refused = wallet.clone().swap_quote(provider.id(), request).await;
        assert!(matches!(refused, Err(WalletError::InvalidInput { .. })));
        assert_eq!(provider.times_asked(), 0);
        Ok(())
    });
}

/// A provider seen signing two bodies of one version of its `identity.json` is refused, also while
/// its Homeserver is away, until it has published a newer version.
#[test]
fn test_swap_quote_refuses_an_equivocating_provider_until_its_newer_version() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        wallet.clone().swap_offers(provider.id()).await?;
        let doc = world
            .files()
            .identity_doc(&provider.public())
            .ok_or("no identity.json")?;
        let mut body = doc.body().clone();
        body.record_max_age = Some(body.record_max_age.unwrap_or(30 * 24 * 60 * 60) - 1);
        let other = IdentityDoc::sign(provider.identity.key(), body.clone())?;
        world.files().put(
            provider.public(),
            IDENTITY_PATH,
            serde_json::to_vec(other.signed())?,
        );
        world.advance_ms(DOC_CACHE_MS + 60_000);
        for down in [false, true] {
            world.files().set_down(down);
            let refused = wallet.clone().swap_quote(provider.id(), reverse()).await;
            let Err(error @ WalletError::RetryLater { .. }) = refused else {
                return Err(format!("{refused:?}").into());
            };
            assert_eq!(code(&error), Some("swap_provider_equivocated"));
        }
        assert_eq!(provider.times_asked(), 0);

        world.files().set_down(false);
        body.version += 1;
        let newer = IdentityDoc::sign(provider.identity.key(), body)?;
        world.files().publish(&newer)?;
        world.advance_ms(DOC_CACHE_MS + 60_000);
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        assert!(matches!(answer, SwapQuoteAnswer::Quoted { .. }));
        assert_eq!(provider.times_asked(), 1);
        Ok(())
    });
}

/// A quote lasts from the time its provider signed it, by a clock within the tolerance of the
/// wallet's.
#[test]
fn test_swap_quote_allows_for_the_providers_clock() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        let ahead = |ahead_ms| Answer {
            ahead_ms,
            ..Default::default()
        };
        for ahead_ms in [2_000, -2_000, 300_000] {
            provider.answers(ahead(ahead_ms));
            let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
            assert!(matches!(answer, SwapQuoteAnswer::Quoted { .. }));
        }
        provider.answers(ahead(300_001));
        let code = failure(&wallet, &provider, reverse()).await?;
        assert_eq!(code, "swap_quote_invalid");
        Ok(())
    });
}

/// An app whose record expires while the one before it is asked isn't asked any more.
#[test]
fn test_swap_quote_skips_a_record_that_expired_meanwhile() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let mut provider = Provider::start(world, owner).await?;
        let (keys, cert) = unlisted(world, &provider)?;
        list(world, &provider, &cert)?;
        // The app listed first takes a minute and answers nothing.
        let slow = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/swap/v1/quote", slow.local_addr()?);
        provider.publish(world, &json!({"quote": {"https": url}}))?;
        let clock = world.clock().clone();
        std::thread::spawn(move || {
            for stream in slow.incoming() {
                let mut stream = stream.unwrap();
                read_request(&mut stream).unwrap();
                clock.advance_ms(60_000);
                let _ = stream.write_all(&http("503 Service Unavailable", b""));
            }
        });
        (provider.keys, provider.cert) = (keys, cert);
        for (lasts_ms, expected) in [(60_000, 0), (600_000, 1)] {
            let mut body = provider.body(world, &json!({}))?;
            body.expires_at = Some(world.now_ms() + lasts_ms);
            provider.put(world, body)?;
            let answer = wallet.clone().swap_quote(provider.id(), reverse()).await;
            assert_eq!(answer.is_ok(), expected == 1);
            if let Err(error) = &answer {
                assert_eq!(code(error), Some("swap_quote_unanswered"));
            }
            assert_eq!(provider.times_asked(), expected);
        }
        Ok(())
    });
}

/// Discovery waits a short grace for the provider's Dispatch, and nobody is asked on what it
/// didn't confirm by then.
#[test]
fn test_swap_offers_wait_a_short_grace_for_the_dispatch() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        world.hold_back("GET", &format!("/v1/{}/identity", provider.id()));
        let offers = wallet.clone().swap_offers(provider.id()).await?;
        assert_eq!(offers.offers.len(), 1);
        assert!(!offers.confirmed);
        let code = failure(&wallet, &provider, reverse()).await?;
        assert_eq!(code, "identity_unconfirmed");
        assert_eq!(provider.times_asked(), 0);
        world.let_go();
        let answer = wallet.clone().swap_quote(provider.id(), reverse()).await?;
        assert!(matches!(answer, SwapQuoteAnswer::Quoted { quote } if quote.confirmed));
        Ok(())
    });
}

/// A record no later than another the wallet read before isn't used: it may name an endpoint the
/// provider withdrew.
#[test]
fn test_swap_quote_skips_a_record_older_than_one_seen() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let provider = Provider::start(world, owner).await?;
        let older = provider.body(world, &json!({}))?;
        // A later one counts also when it can't be used itself, here as it has expired.
        let mut later = provider.body(world, &json!({"edges": []}))?;
        later.expires_at = Some(world.now_ms());
        let mut same_time = provider.body(world, &json!({}))?;
        same_time.updated_at = later.updated_at;
        provider.put(world, later)?;
        let offers = wallet.clone().swap_offers(provider.id()).await?;
        assert!(offers.offers.is_empty() && !offers.incomplete);
        // Nor is another record of the same time used.
        for body in [older, same_time] {
            provider.put(world, body)?;
            let code = failure(&wallet, &provider, reverse()).await?;
            assert_eq!(code, "swap_quote_unanswered");
        }
        assert_eq!(provider.times_asked(), 0);
        provider.publish(world, &json!({}))?;
        wallet.clone().swap_quote(provider.id(), reverse()).await?;
        Ok(())
    });
}
