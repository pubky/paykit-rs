//! What each version of this app's Private Payment Lists offered its counterparty, and the
//! check of a proof that names one (Paykit spec 8.4, "Only what it offered").

use super::{target, ChosenEndpoints, ListReservation};
use crate::error::{PaykitError, Result};
use crate::publish::history::PublicationHistory;
use crate::state::{key, Tx};
use crate::Paykit;
use paykit_lib::bodies::{PaymentProof, PRIVATE_LIST_MAX_AGE_MS};
use paykit_lib::records::StoredMessage;
use paykit_lib::{ListVersion, PaymentEndpointIdentifier, PaymentEndpointPayload};
use pubky_dispatch_core::records::DAY_MS;
use serde::{Deserialize, Serialize};

/// The endpoints one version of a counterparty's list offered it (`lof/`), none for a
/// withdrawal. Written in the commit that reserves the version, so one replaced before it was
/// delivered isn't taken for one never offered, and kept until 30 days after its
/// `expires_at`. Its payloads are that counterparty's alone: it has no `Debug`.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListOffer {
    recipient: [u8; 32],
    version: ListVersion,
    expires: u64,
    endpoints: ChosenEndpoints,
}

impl ListOffer {
    pub(super) fn new(
        recipient: [u8; 32],
        version: ListVersion,
        expires: u64,
        endpoints: ChosenEndpoints,
    ) -> Self {
        Self {
            recipient,
            version,
            expires,
            endpoints,
        }
    }

    /// Whether this is what `version` offered `recipient`, its endpoints valid.
    pub(crate) fn check(&self, recipient: &[u8; 32], version: ListVersion) -> Result<()> {
        if self.recipient != *recipient || self.version != version {
            return Err(PaykitError::corrupt());
        }
        for (id, endpoint) in &self.endpoints {
            PaymentEndpointIdentifier::parse(id)?;
            PaymentEndpointPayload::parse(&endpoint.payload)?;
        }
        Ok(())
    }

    /// Whether the endpoint `id` it offered can be paid only once.
    pub(super) fn single_use(&self, id: &PaymentEndpointIdentifier) -> bool {
        self.endpoints
            .get(id.as_str())
            .is_some_and(|endpoint| endpoint.single_use)
    }

    /// Whether the app no longer keeps this offer at the service time `now`.
    fn gone(&self, now: u64) -> bool {
        now >= self.expires.saturating_add(PRIVATE_LIST_MAX_AGE_MS)
    }
}

/// What this app's own lists say of a proof ([`Paykit::list_offer_of`]).
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum OfferNamed {
    /// The proof names no version of this app's lists, or one whose offer the app no longer
    /// keeps: its payment method alone judges it.
    None,
    /// The version it names offered its sender this payload at the endpoint it names.
    Payload(PaymentEndpointPayload),
    /// The version it names wasn't reserved for its sender, or had no such endpoint: the
    /// proof is kept and not credited.
    NotOffered,
}

impl OfferNamed {
    /// The payload the payment method is handed for the proof, if the offer gives one.
    pub(crate) fn payload(&self) -> Option<PaymentEndpointPayload> {
        match self {
            Self::Payload(payload) => Some(payload.clone()),
            Self::None | Self::NotOffered => None,
        }
    }
}

impl Paykit {
    /// What `proof`, the body of the proof message `stored`, names of the lists this app sent
    /// its sender: the one rule for every credit and for the opening of a record (Paykit spec
    /// 8.4, "Only what it offered"). A list of another own app is that app's to check.
    pub(crate) async fn list_offer_of(
        &self,
        stored: &StoredMessage,
        proof: &PaymentProof,
    ) -> Result<OfferNamed> {
        let Some(version) = proof
            .list_version
            .filter(|_| proof.payment_app_id == self.app_id())
        else {
            return Ok(OfferNamed::None);
        };
        let payer = stored.sender();
        let now = self.service_time();
        let kept = self
            .local_get::<ListOffer>(&key::list_offer(&payer, version))
            .await?
            .filter(|offer| !now.is_some_and(|now| offer.gone(now)));
        if let Some(offer) = kept {
            return Ok(
                match offer
                    .endpoints
                    .get(proof.payment_endpoint_identifier.as_str())
                {
                    Some(endpoint) => {
                        OfferNamed::Payload(PaymentEndpointPayload::parse(&endpoint.payload)?)
                    }
                    None => OfferNamed::NotOffered,
                },
            );
        }
        Ok(if self.may_have_reserved(&payer, version).await? {
            OfferNamed::None
        } else {
            OfferNamed::NotOffered
        })
    }

    /// Whether this app may have reserved `version` for `payer`: it isn't above the counter
    /// this app knows, from its own reservations and from the shared record, which another
    /// copy of the app may have moved past a restored one. No version of an earlier
    /// generation is above it: the app reserves none there any more, and a provider loss can
    /// take the record that would show one it did.
    async fn may_have_reserved(&self, payer: &[u8; 32], version: ListVersion) -> Result<bool> {
        let generation = self.app.own_identity().generation();
        if version.generation() != generation {
            return Ok(version.generation() < generation);
        }
        let reserved = self
            .local_get::<ListReservation>(&key::list_reservation(payer))
            .await?;
        if reserved.is_some_and(|issue| {
            issue.generation == generation && issue.counter >= version.counter()
        }) {
            return Ok(true);
        }
        let record = self
            .app
            .record_key(&target(&self.app_id(), payer, generation))?;
        let seen = self
            .local_get::<PublicationHistory>(&key::publication_history(&record))
            .await?;
        Ok(seen.is_some_and(|history| history.floor.counter >= version.counter()))
    }

    /// Drop what each version offered once the app no longer keeps the offer. At most once a
    /// day, since [`Paykit::list_offer_of`] takes no offer past its time.
    pub(super) async fn prune_list_offers(&mut self) -> Result<()> {
        let Some(now) = self.service_time() else {
            return Ok(());
        };
        if self
            .offers_pruned_at
            .is_some_and(|last| now < last.saturating_add(DAY_MS))
        {
            return Ok(());
        }
        let mut tx = Tx::default();
        for (_, offer) in self.local_scan::<ListOffer>(key::LIST_OFFERS).await? {
            if offer.gone(now) {
                tx.delete(&key::list_offer(&offer.recipient, offer.version));
            }
        }
        self.local_commit(tx).await?;
        self.offers_pruned_at = Some(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::ChosenEndpoint;
    use super::*;
    use crate::state;

    #[test]
    fn test_offers_bind_to_their_key_and_hold_valid_endpoints() {
        let publisher = crate::testkit::Party::new("merchant", "publisher", &["paykit_request"]);
        let keys = state::TestKeyDerivation {
            identity: publisher.id(),
            naming: pubky_dispatch_core::ident::NamingKey::from_bytes([7; 32]),
        };
        let binder = state::Binder::with_keys(publisher.id(), &publisher.cert, &keys);
        let version = ListVersion::new(2, 7).unwrap();
        let offer = |id: &str, payload: &str| {
            let endpoint = ChosenEndpoint {
                payload: payload.to_owned(),
                single_use: true,
            };
            let endpoints = [(id.to_owned(), endpoint)].into_iter().collect();
            ListOffer::new([5; 32], version, 1000, endpoints)
        };
        let read = |offer: &ListOffer, recipient: [u8; 32], version| {
            let bytes = state::encode(offer).unwrap();
            let at = key::list_offer(&recipient, version);
            state::restored::<ListOffer>(at.as_bytes(), &bytes, &binder).is_ok()
        };
        let held = offer("btc-lightning-bolt12", "lno1one");
        assert!(read(&held, [5; 32], version));
        assert!(!read(&held, [6; 32], version));
        assert!(!read(&held, [5; 32], ListVersion::new(2, 8).unwrap()));
        assert!(!read(&held, [5; 32], ListVersion::new(1, 7).unwrap()));
        assert!(!read(&offer("private", "lno1one"), [5; 32], version));
        assert!(!read(&offer("btc-lightning-bolt12", ""), [5; 32], version));
        // No list goes to the app's own identity.
        let own = ListOffer::new(publisher.id(), version, 1000, ChosenEndpoints::new());
        assert!(!read(&own, publisher.id(), version));
    }

    #[test]
    fn test_offers_are_gone_30_days_after_the_lists_expiry() {
        let version = ListVersion::new(1, 1).unwrap();
        let offer = ListOffer::new([5; 32], version, 1000, ChosenEndpoints::new());
        assert!(!offer.gone(999 + PRIVATE_LIST_MAX_AGE_MS));
        assert!(offer.gone(1000 + PRIVATE_LIST_MAX_AGE_MS));
        let last = ListOffer::new([5; 32], version, u64::MAX, ChosenEndpoints::new());
        assert!(!last.gone(1000));
    }
}
