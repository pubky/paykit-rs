//! The stored messages a reader checked before (Paykit wire 5.2).

use std::collections::HashSet;

use pubky_dispatch_core::enc::hash;
use pubky_dispatch_core::message::{Message, MessagePlaintext, VerifiedSender};

use super::ROLES;
use crate::error::Result;
use crate::kinds::OPAQUE_MEMBERS;
use crate::scopes::CertificateMemo;

/// The stored messages a reader checked, with the certificates they carry ([`CertificateMemo`]),
/// so that reading a record again, as every list does, doesn't verify the signatures of its
/// messages again (Paykit wire 5.2).
///
/// **Why a hit is the call's own result.** What it stands in for is one call,
/// [`MessagePlaintext::check`]: the signature, the message's form, and that it is from this
/// sender and app to this recipient (Dispatch wire 5.1 checks 4 to 6). The call is pure over its
/// inputs: the recipient, the sender, what the sender's verified certificate says of it, and the
/// plaintext's App ID, signature and exact JSON bytes. So a message that passed passes again for
/// the same inputs, and what the call returns then is the message its JSON holds, which is read
/// from the JSON again at every hit. A message under another key, from another sender, to another
/// recipient or with any byte changed has other inputs, and is checked in full.
///
/// The memo keeps only messages that passed, never a refusal, and of each only a hash of all the
/// inputs. Two inputs can share a hash only where BLAKE3 has a collision in its full 256 bits:
/// the hash by which the messages themselves name each other in `refs` (Dispatch wire 1.5).
///
/// Every other check of a stored message runs at every read: its certificate against
/// `accepted_at`, whether its sender may send its kind, its body, and the rules of the record
/// that holds it.
///
/// Its holder decides its lifetime; it never outlives the process.
#[derive(Debug, Default)]
pub struct MessageMemo {
    pub(super) certs: CertificateMemo,
    passed: HashSet<[u8; 32]>,
    room: usize,
    checks: u64,
}

impl MessageMemo {
    /// The messages it has room for by each record of a list: twice as many as a record has
    /// roles for (Paykit wire 5.3), so that those of the whole list stay while as many new ones
    /// come.
    const PER_RECORD: usize = 2 * ROLES.len();

    /// Make room for a list that reads `records` activity records. Without it a list longer than
    /// the memo would drop its own messages at every read. The room never shrinks; what is used
    /// of it is 32 bytes for each message read, and what the table of them takes.
    ///
    /// Once the room is used up the memo starts over, which costs one check more per message.
    /// Before any list it has room for one record.
    pub fn make_room(&mut self, records: usize) {
        self.room = self.room.max(records.saturating_mul(Self::PER_RECORD));
    }

    /// [`MessagePlaintext::check`] of `plaintext` from `sender` to `recipient`, `cert` being what
    /// the sender's verified certificate says, or its result where the message passed for those
    /// exact inputs before.
    ///
    /// # Errors
    ///
    /// As [`MessagePlaintext::check`]; a refused message is never kept, so it is checked again
    /// every time.
    pub(super) fn check(
        &mut self,
        plaintext: &MessagePlaintext,
        recipient: &[u8; 32],
        sender: &[u8; 32],
        cert: &VerifiedSender,
    ) -> Result<Message> {
        let inputs = inputs_hash(plaintext, recipient, sender, cert);
        if self.passed.contains(&inputs) {
            return Ok(Message::parse(plaintext.json(), OPAQUE_MEMBERS)?);
        }
        self.checks = self.checks.saturating_add(1);
        let message = plaintext.check(recipient, sender, cert, OPAQUE_MEMBERS)?;
        if self.passed.len() >= self.room.max(Self::PER_RECORD) {
            self.passed.clear();
        }
        self.passed.insert(inputs);
        Ok(message)
    }

    /// How many messages it checked in full, their signatures verified.
    pub fn checks(&self) -> u64 {
        self.checks
    }

    /// The certificates verified.
    pub fn certificates(&self) -> &CertificateMemo {
        &self.certs
    }

    /// Forget every message and certificate held.
    pub fn clear(&mut self) {
        self.certs.clear();
        self.passed.clear();
    }
}

/// The hash of everything [`MessagePlaintext::check`] goes by. Each part but the last has a fixed
/// length, so no two inputs give the same bytes.
fn inputs_hash(
    plaintext: &MessagePlaintext,
    recipient: &[u8; 32],
    sender: &[u8; 32],
    cert: &VerifiedSender,
) -> [u8; 32] {
    let VerifiedSender {
        identity,
        app_id,
        signing_key,
    } = cert;
    hash(
        &[
            recipient.as_slice(),
            sender,
            identity,
            app_id,
            signing_key,
            &plaintext.sender_app_id(),
            &plaintext.signature(),
            plaintext.json(),
        ]
        .concat(),
    )
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_core::enc::{b64, pubky_id};
    use pubky_dispatch_core::keys::{AppKeys, IdentityKey};
    use pubky_dispatch_core::message::Sender;
    use pubky_dispatch_core::records::{AppCert, AppCertBody, DEFAULT_CERT_LIFETIME_MS};
    use serde_json::{json, Value};

    use super::*;
    use crate::records::StoredMessage;
    use crate::scopes::permissions_for;

    /// 2026-01-01T00:00:00Z.
    const NOW: u64 = 1_767_225_600_000;
    const PAYER: u8 = 9;

    /// The identity `seed` and an app of it that asks for payments.
    struct Shop {
        app: AppKeys,
        cert: AppCert,
    }

    impl Shop {
        fn new(seed: u8, app: u8) -> Self {
            let identity = IdentityKey::from_secret([seed; 32]);
            let app = AppKeys::from_secrets([app; 32], [app + 1; 32]);
            let scopes = ["paykit_request", "paykit_settlements", "paykit_contacts"];
            let scopes: Vec<String> = scopes.map(str::to_owned).into();
            let permissions = permissions_for(&scopes);
            let body = AppCertBody::new(
                identity.public(),
                app.signing_public(),
                app.bundle_public(),
                scopes,
                &permissions,
                NOW,
                NOW + DEFAULT_CERT_LIFETIME_MS,
            );
            let cert = AppCert::issue(&identity, body).unwrap();
            Self { app, cert }
        }

        /// A message of `kind` to the payer.
        fn message(&self, kind: &str, body: Value) -> MessagePlaintext {
            let sender = Sender::of_app(self.cert.identity(), &self.app);
            let body = body.as_object().unwrap().clone();
            Message::new(kind, sender, payer(), NOW, vec![], body)
                .unwrap()
                .sign(&self.app)
                .unwrap()
        }

        fn request(&self, reference: &str) -> MessagePlaintext {
            let body = json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": reference,
                "proposal_expires_at": null
            });
            self.message("paykit.payment_request", body)
        }

        /// `plaintext` as a record holds it, accepted at `accepted_at`.
        fn stored(&self, plaintext: &MessagePlaintext, accepted_at: Option<&str>) -> Value {
            let cert = self.cert.signed();
            json!({
                "sender": pubky_id(&self.cert.identity()),
                "cert": { "body": cert.body, "sig": cert.sig },
                "plaintext": {
                    "sender_app": b64(&plaintext.sender_app_id()),
                    "signature": b64(&plaintext.signature()),
                    "json": b64(plaintext.json()),
                },
                "accepted_at": accepted_at,
            })
        }
    }

    fn payer() -> [u8; 32] {
        IdentityKey::from_secret([PAYER; 32]).public()
    }

    #[test]
    fn test_message_memo_checks_a_message_once() {
        let shop = Shop::new(1, 11);
        let value = shop.stored(&shop.request("invoice-7"), None);
        let checked = StoredMessage::read(&value, &payer()).unwrap();
        let mut memo = MessageMemo::default();
        for _ in 0..3 {
            let read = StoredMessage::read_with(&value, &payer(), &mut memo).unwrap();
            assert_eq!(read.message(), checked.message());
            assert_eq!(read.body(), checked.body());
            assert_eq!(read.hash(), checked.hash());
        }
        assert_eq!(memo.checks(), 1);
        assert_eq!(memo.certificates().verifications(), 1);
        // Emptied, it checks both again.
        memo.clear();
        StoredMessage::read_with(&value, &payer(), &mut memo).unwrap();
        assert_eq!(memo.checks(), 2);
        assert_eq!(memo.certificates().verifications(), 2);
    }

    #[test]
    fn test_message_memo_refuses_changed_bytes_of_a_message_that_passed() {
        let shop = Shop::new(1, 11);
        let request = shop.request("invoice-7");
        let mut memo = MessageMemo::default();
        let good = shop.stored(&request, None);
        StoredMessage::read_with(&good, &payer(), &mut memo).unwrap();

        // One byte of the JSON, which stays a request in its form; one of the signature.
        let json = String::from_utf8(request.json().to_vec()).unwrap();
        let json = json.replacen("invoice-7", "invoice-8", 1).into_bytes();
        assert_ne!(json, request.json());
        let mut signature = request.signature();
        signature[40] ^= 1;
        let mut changed_json = good.clone();
        changed_json["plaintext"]["json"] = b64(&json).into();
        let mut changed_signature = good.clone();
        changed_signature["plaintext"]["signature"] = b64(&signature).into();
        let mut checks = memo.checks();
        for changed in [changed_json, changed_signature] {
            // Refused again at the next read: a refusal is never kept.
            for _ in 0..2 {
                assert!(StoredMessage::read_with(&changed, &payer(), &mut memo).is_err());
                checks += 1;
                assert_eq!(memo.checks(), checks);
            }
        }
        StoredMessage::read_with(&good, &payer(), &mut memo).unwrap();
        assert_eq!(
            memo.checks(),
            checks,
            "the message that passed still counts"
        );
    }

    #[test]
    fn test_message_memo_takes_no_input_of_a_check_for_another() {
        let shop = Shop::new(1, 11);
        let other = Shop::new(2, 21);
        let request = shop.request("invoice-7");
        let sender = shop.cert.identity();
        let cert = VerifiedSender::from_cert(&shop.cert);
        let of_other = VerifiedSender::from_cert(&other.cert);
        let app_of_other = MessagePlaintext::from_parts(
            of_other.app_id,
            request.signature(),
            request.json().to_vec(),
        );
        let mut memo = MessageMemo::default();
        memo.check(&request, &payer(), &sender, &cert).unwrap();
        // The same message to another recipient, from another sender, under a certificate of
        // another identity, app or key, or naming another app: each is checked, and refused.
        let refused = [
            (&request, sender, sender, cert),
            (&request, payer(), of_other.identity, cert),
            (
                &request,
                payer(),
                sender,
                VerifiedSender {
                    identity: of_other.identity,
                    ..cert
                },
            ),
            (
                &request,
                payer(),
                sender,
                VerifiedSender {
                    app_id: of_other.app_id,
                    ..cert
                },
            ),
            (
                &request,
                payer(),
                sender,
                VerifiedSender {
                    signing_key: of_other.signing_key,
                    ..cert
                },
            ),
            (&app_of_other.unwrap(), payer(), sender, cert),
        ];
        for (at, (message, recipient, sender, cert)) in refused.iter().enumerate() {
            assert!(
                memo.check(message, recipient, sender, cert).is_err(),
                "{at}"
            );
            assert_eq!(memo.checks(), 2 + at as u64);
        }
        memo.check(&request, &payer(), &sender, &cert).unwrap();
        assert_eq!(memo.checks(), 1 + refused.len() as u64);
    }

    #[test]
    fn test_message_memo_runs_every_other_check_at_each_read() {
        let shop = Shop::new(1, 11);
        let mut memo = MessageMemo::default();
        let request = shop.request("invoice-7");
        StoredMessage::read_with(&shop.stored(&request, None), &payer(), &mut memo).unwrap();
        // The certificate had expired when the message was accepted.
        let late = shop.stored(&request, Some("2100-01-01T00:00:00Z"));
        assert!(StoredMessage::read_with(&late, &payer(), &mut memo).is_err());
        assert_eq!(memo.checks(), 1);
        // Signed as it should be, but not its sender's kind to send, or with a body that isn't
        // one of its kind: refused also where the message itself passed before.
        for (kind, body) in [
            ("paykit.payment_proof", json!({})),
            ("paykit.payment_request", json!({ "amount": 7 })),
        ] {
            let value = shop.stored(&shop.message(kind, body), None);
            let checks = memo.checks();
            for _ in 0..2 {
                assert!(StoredMessage::read_with(&value, &payer(), &mut memo).is_err());
                assert_eq!(memo.checks(), checks + 1, "{kind}");
            }
        }
    }

    #[test]
    fn test_message_memo_has_room_for_the_list_it_was_told_of() {
        let shop = Shop::new(1, 11);
        let (sender, cert) = (shop.cert.identity(), VerifiedSender::from_cert(&shop.cert));
        let records = 3;
        let room = records * MessageMemo::PER_RECORD;
        let messages: Vec<_> = (0..=room)
            .map(|n| shop.request(&format!("invoice-{n}")))
            .collect();
        let read = |memo: &mut MessageMemo, messages: &[MessagePlaintext]| {
            let before = memo.checks();
            for message in messages {
                memo.check(message, &payer(), &sender, &cert).unwrap();
            }
            memo.checks() - before
        };
        // Told of no list, it drops a list's first messages while it reads the last ones.
        let list = &messages[..records * ROLES.len()];
        let mut memo = MessageMemo::default();
        read(&mut memo, list);
        assert!(memo.passed.len() <= MessageMemo::PER_RECORD);
        assert_eq!(read(&mut memo, list), list.len() as u64);

        let mut memo = MessageMemo::default();
        memo.make_room(records);
        assert_eq!(read(&mut memo, list), list.len() as u64);
        assert_eq!(read(&mut memo, list), 0);
        // As many new messages fit beside it, and a shorter list takes no room away.
        memo.make_room(1);
        assert_eq!(
            read(&mut memo, &messages[..room]),
            (room - list.len()) as u64
        );
        assert_eq!(read(&mut memo, list), 0);
        // One more, and it starts over.
        assert_eq!(read(&mut memo, &messages[room..]), 1);
        assert_eq!(memo.passed.len(), 1);
        assert_eq!(read(&mut memo, list), list.len() as u64);
        assert_eq!(read(&mut memo, list), 0);
    }
}
