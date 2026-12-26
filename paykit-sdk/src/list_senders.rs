//! Whether an app of a payee's sends Private Payment Lists (Paykit spec 8.4, "No usable
//! list").
//!
//! Only an app holding plain `paykit_request` sends them (Paykit spec 3.3): a payee with only
//! a shop's labelled selling app sends none, and a payer that asked for a list would wait for
//! good. The payee's `identity.json` names each app's certificate by its hash alone, so an app
//! is judged by the verified certificate with that hash in the payee's directory, which the
//! Dispatch client holds once it sent the payee anything. While a certificate is missing, a list
//! may come.

use paykit_lib::scopes::{holds, PaykitScope};
use pubky_dispatch_client::app::Initiator;
use pubky_dispatch_core::records::{AppCert, IdentityDoc};

use crate::destination::Need;
use crate::error::{Refusal, Result};
use crate::payees::{Records, Wanted};
use crate::paykit::Paykit;

fn sends_lists(cert: &AppCert) -> bool {
    holds(cert.scopes(), &PaykitScope::Request)
}

/// The refusal when no app `doc` lists sends lists, or not the one named `app`, by those of
/// `certs` with the hash it lists: the Dispatch client also gives the earlier one while a renewal
/// is open, which may hold other scopes. An app `doc` lists as removed isn't one of them, as no
/// document lists an app as both (Dispatch wire 3.3), and one it doesn't list sends no list.
/// `None` when an app sends them, or its certificate is missing.
fn no_list_sender(doc: &IdentityDoc, certs: &[AppCert], app: Option<[u8; 16]>) -> Option<Refusal> {
    if app.is_some_and(|app| doc.lists_removed(&app)) {
        return Some(Refusal::Destination(
            "Paykit spec 6: the app named is removed from the payee's identity.json".into(),
        ));
    }
    let may_send = doc.body().apps.iter().any(|listed| {
        let cert = certs
            .iter()
            .find(|cert| cert.app_id() == listed.app_id && cert.hash() == listed.cert);
        app.is_none_or(|app| app == listed.app_id) && cert.is_none_or(sends_lists)
    });
    (!may_send).then_some(Refusal::NoPrivateLists)
}

impl Paykit {
    /// The refusal of a payment that waits for a list of `payee`, or of the app of theirs it
    /// names, when none can come (Paykit spec 8.4, "No usable list"):
    /// [`Refusal::NoPrivateLists`], or [`Refusal::Destination`] for a named app that is
    /// removed. `None` when a list may come, also while that can't be told.
    ///
    /// The payee's servers are asked only when certificates of theirs are held, of whatever age,
    /// and by these no list comes. Without any, the payment goes on: the send of its request for
    /// a list brings them. The refusal needs a copy of `identity.json` their Dispatch confirms;
    /// without it the user is asked nothing. An automatic payment waits for that answer no longer
    /// than a user's.
    pub(crate) async fn refusal_without_list_sender(
        &mut self,
        payee: &[u8; 32],
        app: Option<[u8; 16]>,
    ) -> Result<Option<Refusal>> {
        let held = self.app.peer_certificates(payee).await?;
        let mut asked = held
            .iter()
            .filter(|cert| app.is_none_or(|app| app == cert.app_id()));
        if held.is_empty() || asked.any(sends_lists) {
            return Ok(None);
        }
        let wanted = Wanted {
            payee: *payee,
            need: Need::DispatchCopy,
            by: Initiator::User,
            records: Records::None,
        };
        let Ok((identity, _)) = self.payee_identity_with(wanted, None).await? else {
            return Ok(None);
        };
        // Those that count under the copy just taken.
        let certs = self.app.peer_certificates(payee).await?;
        Ok(no_list_sender(&identity.doc, &certs, app))
    }
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_core::records::RemovedApp;

    use super::*;
    use crate::testkit::Party;

    const PLAIN: &[&str] = &["paykit_request"];
    const LABELLED: &[&str] = &["paykit_request:shop1"];

    fn judged(doc: &IdentityDoc, known: &[&Party], app: Option<&Party>) -> Option<Refusal> {
        let certs: Vec<AppCert> = known.iter().map(|party| party.cert.clone()).collect();
        no_list_sender(doc, &certs, app.map(Party::app_id))
    }

    #[test]
    fn test_no_list_sender_needs_the_plain_scope() {
        let seller = Party::new("bob", "seller", LABELLED);
        let wallet = Party::new("bob", "wallet", PLAIN);
        let both = [&seller, &wallet];
        let doc = seller.doc(&both);
        assert_eq!(judged(&doc, &both, None), None);
        assert_eq!(judged(&doc, &both, Some(&wallet)), None);
        let none = Some(Refusal::NoPrivateLists);
        assert_eq!(judged(&doc, &both, Some(&seller)), none);
        // An app the document doesn't list sends none, whatever its certificate holds.
        let doc = seller.doc(&[&seller]);
        assert_eq!(judged(&doc, &both, None), none);
        assert_eq!(judged(&doc, &both, Some(&wallet)), none);
    }

    #[test]
    fn test_no_list_sender_is_not_told_without_the_certificate_listed() {
        let seller = Party::new("bob", "seller", LABELLED);
        let wallet = Party::new("bob", "wallet", PLAIN);
        let doc = seller.doc(&[&seller, &wallet]);
        assert_eq!(judged(&doc, &[], None), None);
        assert_eq!(judged(&doc, &[&seller], None), None);
        assert_eq!(judged(&doc, &[&seller], Some(&wallet)), None);
        // Only the app named counts.
        let none = Some(Refusal::NoPrivateLists);
        assert_eq!(judged(&doc, &[&seller], Some(&seller)), none);
        // Another certificate of the same app isn't the one listed.
        let renewed = Party::new("bob", "seller", PLAIN);
        let doc = renewed.doc(&[&renewed]);
        assert_eq!(judged(&doc, &[&seller], None), None);
        // Beside the one listed it decides nothing, whichever scopes it holds.
        let doc = seller.doc(&[&seller]);
        assert_eq!(judged(&doc, &[&renewed, &seller], None), none);
    }

    #[test]
    fn test_no_list_sender_leaves_out_a_removed_app() {
        let seller = Party::new("bob", "seller", LABELLED);
        let wallet = Party::new("bob", "wallet", PLAIN);
        let both = [&seller, &wallet];
        let mut body = seller.doc(&both).body().clone();
        body.version += 1;
        body.apps.retain(|app| app.app_id != wallet.app_id());
        body.removed.push(RemovedApp {
            app_id: wallet.app_id(),
            distrust_from: crate::testkit::NOW,
        });
        let doc = IdentityDoc::sign(&seller.key, body).unwrap();
        assert_eq!(judged(&doc, &both, None), Some(Refusal::NoPrivateLists));
        let removed = judged(&doc, &both, Some(&wallet));
        assert!(
            matches!(removed, Some(Refusal::Destination(_))),
            "{removed:?}"
        );
    }
}
