//! Sharing and receiving Private Payment Lists (Paykit spec 8.4.1).

use crate::wallet::Command;
use crate::{fixed, NativeWallet, PaymentRefusal, WalletError};
use paykit_lib::bodies::ListEndpoint as Offered;
use paykit_lib::records::ListPublicationRecord as Publication;
use paykit_lib::{PaymentEndpointIdentifier, PaymentEndpointPayload};
use paykit_sdk::{ListCall as SdkCall, ListsCall, PublicationConflict, Refusal};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_core::enc::b64;
use serde_json::{json, Value};
use std::sync::Arc;
use std::{collections::BTreeMap, fmt};

/// A Payment Endpoint of a request or of a Billing Period's payment details (Paykit wire 1.4).
/// A Private Payment List takes [`PrivateListEndpoint`].
#[derive(uniffi::Record)]
pub struct ListEndpoint {
    /// The Payment Endpoint Identifier (Paykit wire 1.4).
    pub identifier: String,
    /// The Payment Endpoint Payload supplied by the payee (Paykit wire 1.4).
    /// For Bitcoin: the bare address, BOLT11 invoice or LNURL, never a payment URI or a JSON
    /// object (`specs/bitcoin-payment-proofs.md`, "Payment Endpoint Payload"). Paykit carries
    /// it without reading it, so a wrong form shows only at the payer.
    pub payload: String,
}

impl fmt::Debug for ListEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListEndpoint")
            .field("payload_bytes", &self.payload.len())
            .finish()
    }
}

/// A Payment Endpoint of a Private Payment List (Paykit wire 4.13).
#[derive(uniffi::Record)]
pub struct PrivateListEndpoint {
    /// The Payment Endpoint Identifier (Paykit wire 1.4).
    pub identifier: String,
    /// The Payment Endpoint Payload supplied by the payee (Paykit wire 1.4).
    /// For Bitcoin: the bare address, BOLT11 invoice or LNURL, never a payment URI or a JSON
    /// object (`specs/bitcoin-payment-proofs.md`, "Payment Endpoint Payload"). Paykit carries
    /// it without reading it, so a wrong form shows only at the payer.
    pub payload: String,
    /// Whether the payload can be paid only once, such as an address or an invoice reserved
    /// for this counterparty. Paying it consumes the whole list, and a changed list needs a
    /// new payload for it (Paykit spec 8.4, "Reusable and single-use endpoints").
    pub single_use: bool,
}

impl fmt::Debug for PrivateListEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivateListEndpoint")
            .field("payload_bytes", &self.payload.len())
            .field("single_use", &self.single_use)
            .finish()
    }
}

/// One call of [`NativeWallet::queue_lists`].
#[derive(Debug, uniffi::Enum)]
pub enum ListCall {
    /// As [`NativeWallet::publish_list_to`].
    Publish {
        /// The counterparty that gets the list.
        recipient: Vec<u8>,
        /// The endpoints offered to it.
        endpoints: Vec<PrivateListEndpoint>,
    },
    /// As [`NativeWallet::withdraw_list_from`].
    Withdraw {
        /// The counterparty that is to have no list any longer.
        recipient: Vec<u8>,
    },
}

impl ListCall {
    fn recipient(&self) -> Vec<u8> {
        match self {
            Self::Publish { recipient, .. } | Self::Withdraw { recipient } => recipient.clone(),
        }
    }

    fn checked(self) -> Result<SdkCall, WalletError> {
        Ok(match self {
            Self::Publish {
                recipient,
                endpoints,
            } => {
                let recipient = fixed(recipient, "recipient")?;
                let endpoints = private_list_endpoints(endpoints)?;
                if endpoints.is_empty() {
                    return Err(WalletError::invalid("endpoints"));
                }
                SdkCall::Publish {
                    recipient,
                    endpoints,
                }
            }
            Self::Withdraw { recipient } => SdkCall::Withdraw {
                recipient: fixed(recipient, "recipient")?,
            },
        })
    }
}

/// What [`NativeWallet::queue_lists`] came to for one of its calls.
#[derive(Debug, uniffi::Record)]
pub struct ListAnswer {
    /// The counterparty, as the call named it.
    pub recipient: Vec<u8>,
    /// The message that carries the list or the withdrawal, queued by this call or by an earlier
    /// one that asked for the same: [`NativeWallet::message_delivery`] says where it stands. None
    /// without an `error` when nothing has to be sent, as for a withdrawal from a counterparty no
    /// list ever went to.
    pub msg_id: Option<String>,
    /// None once the call is made, else why it isn't known to be, as its own method would fail.
    ///
    /// `OutcomeUnknown`, `Storage`, `Recovery` and `Closed` can mean that the list or the
    /// withdrawal is queued: its answer is missing, or the wallet stopped before it could tell.
    /// With any other error this call queued nothing for it, though a later `receive` can still
    /// bring the counterparty the list the wallet was given ([`NativeWallet::publish_list_to`]).
    /// The code `conflict` says that a later call changed what the counterparty is to have before
    /// this one was made, and the later choice stands. Calling again is safe only with the last
    /// wanted choice of each counterparty: an earlier one would replace it.
    pub error: Option<WalletError>,
}

/// Validate identifier and payload pairs, each identifier once (Paykit wire 1.4).
fn endpoint_pairs<T>(
    endpoints: impl Iterator<Item = (String, String, T)>,
) -> Result<BTreeMap<PaymentEndpointIdentifier, (PaymentEndpointPayload, T)>, WalletError> {
    let mut values = BTreeMap::new();
    for (identifier, payload, with) in endpoints {
        let identifier = PaymentEndpointIdentifier::new(&identifier)
            .map_err(|_| WalletError::invalid("identifier"))?;
        let payload =
            PaymentEndpointPayload::new(&payload).map_err(|_| WalletError::invalid("payload"))?;
        if values.insert(identifier, (payload, with)).is_some() {
            return Err(WalletError::invalid("identifier"));
        }
    }
    Ok(values)
}

/// Validate the endpoints of a request or of a Billing Period's payment details (Paykit
/// wire 1.4).
pub(crate) fn list_endpoints(
    endpoints: Vec<ListEndpoint>,
) -> Result<BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>, WalletError> {
    let pairs = endpoints.into_iter().map(|e| (e.identifier, e.payload, ()));
    Ok(endpoint_pairs(pairs)?
        .into_iter()
        .map(|(identifier, (payload, ()))| (identifier, payload))
        .collect())
}

/// Validate the endpoints of a counterparty's list (Paykit wire 1.4, 4.13).
pub(crate) fn private_list_endpoints(
    endpoints: Vec<PrivateListEndpoint>,
) -> Result<BTreeMap<PaymentEndpointIdentifier, Offered>, WalletError> {
    let pairs = endpoints
        .into_iter()
        .map(|e| (e.identifier, e.payload, e.single_use));
    Ok(endpoint_pairs(pairs)?
        .into_iter()
        .map(|(identifier, (payload, single_use))| {
            let offered = Offered {
                payload,
                single_use,
            };
            (identifier, offered)
        })
        .collect())
}

/// The ordered version of a Private Payment List (Paykit wire 4.13).
#[derive(uniffi::Record)]
pub struct ListVersion {
    /// The publishing identity's generation (Paykit wire 4.13).
    pub generation: u64,
    /// The publishing app's reservation counter for this recipient (Paykit spec 8.4.1).
    pub counter: u64,
}

/// A Private Payment List the payer holds until it can place it in its record (Paykit wire 5.4).
#[derive(uniffi::Record)]
pub struct HeldList {
    /// The payee's identity (Paykit spec 8.4).
    pub payee: Vec<u8>,
    /// The App ID that published the list (Paykit spec 8.4.1).
    pub app_id: Vec<u8>,
    /// The version reserved for the held list (Paykit wire 4.13).
    pub version: ListVersion,
    /// The held list's message ID (Paykit wire 4.13).
    pub msg_id: String,
}

impl From<paykit_sdk::HeldList> for HeldList {
    fn from(list: paykit_sdk::HeldList) -> Self {
        Self {
            payee: list.payee.into(),
            app_id: list.app_id.into(),
            version: ListVersion {
                generation: list.version.generation(),
                counter: list.version.counter(),
            },
            msg_id: list.msg_id,
        }
    }
}

/// Why a counterparty's Private Payment List waits for new endpoints (Paykit spec 8.4,
/// "Reusable and single-use endpoints").
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ListWaitReason {
    /// The counterparty used the list up: its payment proof or its list request says so, which
    /// doesn't show that money arrived.
    Used,
    /// Less than half of the list's 30 days is left, or it has expired.
    Expiring,
    /// The counterparty asked for a list that this one doesn't answer.
    Requested,
    /// The list never reached the counterparty, or may not have. Not given while the list
    /// before it didn't arrive either.
    NotDelivered,
    /// A reason this version of the bindings doesn't name: publish a new set as for any other.
    Other,
}

impl From<paykit_sdk::ListWaitReason> for ListWaitReason {
    fn from(reason: paykit_sdk::ListWaitReason) -> Self {
        use paykit_sdk::ListWaitReason as R;
        match reason {
            R::Used => Self::Used,
            R::Expiring => Self::Expiring,
            R::Requested => Self::Requested,
            R::NotDelivered => Self::NotDelivered,
            _ => Self::Other,
        }
    }
}

/// A counterparty whose Private Payment List waits for new endpoints (Paykit spec 8.4).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ListWaitingForEndpoints {
    /// The counterparty to publish the next endpoints to.
    pub recipient: Vec<u8>,
    /// Why the list waits.
    pub reason: ListWaitReason,
}

/// A publishing app's reservation for a Private Payment List (Paykit wire 5.8).
#[derive(Clone, uniffi::Record)]
pub struct ListPublicationRecord {
    /// The publishing App ID (Paykit wire 5.8).
    pub publisher: Vec<u8>,
    /// The recipient identity (Paykit wire 5.8).
    pub recipient: Vec<u8>,
    /// The publishing identity's generation (Paykit wire 5.8).
    pub generation: u64,
    /// The counter reserved for the list (Paykit wire 5.8).
    pub counter: u64,
    /// The reserved list's message ID (Paykit wire 5.8).
    pub msg_id: String,
    /// The reserved list's message hash (Paykit wire 5.8).
    pub message_hash: Vec<u8>,
}

impl From<Publication> for ListPublicationRecord {
    fn from(record: Publication) -> Self {
        Self {
            publisher: record.publisher.into(),
            recipient: record.recipient.into(),
            generation: record.generation,
            counter: record.counter,
            msg_id: record.msg_id,
            message_hash: record.message_hash.into(),
        }
    }
}

impl ListPublicationRecord {
    fn into_wire_value(self, field: &str) -> Result<Value, WalletError> {
        let member = |name: &str| format!("{field}.{name}");
        // A reservation names a positive Dispatch integer for each part of its version
        // and a lower-case UUID v4 for its message (Paykit wire 5.8).
        for (name, value) in [("generation", self.generation), ("counter", self.counter)] {
            if !(1..=pubky_dispatch_core::json::MAX_INT).contains(&value) {
                return Err(WalletError::invalid(&member(name)));
            }
        }
        pubky_dispatch_core::json::check_uuid_v4(&self.msg_id)
            .map_err(|_| WalletError::invalid(&member("msg_id")))?;
        let record = Publication {
            publisher: fixed(self.publisher, &member("publisher"))?,
            recipient: fixed(self.recipient, &member("recipient"))?,
            generation: self.generation,
            counter: self.counter,
            msg_id: self.msg_id,
            message_hash: fixed(self.message_hash, &member("message_hash"))?,
            unknown: Default::default(),
        };
        let bytes = record.to_json().map_err(|_| WalletError::invalid(field))?;
        serde_json::from_slice(&bytes).map_err(|_| WalletError::invalid(field))
    }
}

/// Conflicting reservations observed at the same publication key (Paykit wire 5.8).
#[derive(Clone, uniffi::Record)]
pub struct ListPublicationConflict {
    /// Hash of the authenticated service application that showed the conflict (Paykit wire 5.8).
    pub application_hash: Vec<u8>,
    /// Whether another distinct conflicting application was observed at this key (Paykit wire 5.8).
    pub other_applications: bool,
    /// The reservation the publisher held (Paykit wire 5.8).
    pub held: ListPublicationRecord,
    /// The later reservation the publisher refused (Paykit wire 5.8).
    pub refused: ListPublicationRecord,
}

impl From<PublicationConflict> for ListPublicationConflict {
    fn from(conflict: PublicationConflict) -> Self {
        Self {
            application_hash: conflict.application_hash.into(),
            other_applications: conflict.other_applications,
            held: conflict.held.into(),
            refused: conflict.refused.into(),
        }
    }
}

impl TryFrom<ListPublicationConflict> for PublicationConflict {
    type Error = WalletError;

    fn try_from(conflict: ListPublicationConflict) -> Result<Self, Self::Error> {
        let hash = fixed::<32>(conflict.application_hash, "application_hash")?;
        // The SDK reads the exact observation back with its publication record codec.
        serde_json::from_value(json!({
            "application_hash": b64(&hash),
            "other_applications": conflict.other_applications,
            "held": conflict.held.into_wire_value("held")?,
            "refused": conflict.refused.into_wire_value("refused")?,
        }))
        .map_err(|_| WalletError::invalid("publication conflict"))
    }
}

#[uniffi::export]
impl NativeWallet {
    /// Set this recipient's Private Payment List to `endpoints` and queue it; the same
    /// endpoints again send nothing new, and no other recipient's list changes. No endpoints
    /// is `InvalidInput`: withdraw instead (Paykit spec 8.4, 8.4.1).
    ///
    /// The next [`NativeWallet::flush`] sends the list; this call makes no try, which takes
    /// seconds for a recipient that can't be reached. So call `flush` after the last list call.
    /// For several recipients, call [`NativeWallet::queue_lists`] once.
    ///
    /// While another installation with the same App ID published this recipient's newest list
    /// or withdrew it, this one neither renews the list nor answers the recipient's list
    /// requests; changed endpoints or a withdrawal still go (Paykit spec 8.4.1).
    ///
    /// A list with a single-use endpoint is signed once: a changed list needs a new payload
    /// for each of them, and one that a list this app holds now already has, or that stands
    /// twice in this one, is refused as `EndpointReused`, naming its identifier (Paykit spec
    /// 8.4, "Reusable and single-use endpoints").
    pub async fn publish_list_to(
        &self,
        recipient: Vec<u8>,
        endpoints: Vec<PrivateListEndpoint>,
    ) -> Result<(), WalletError> {
        let call = ListCall::Publish {
            recipient,
            endpoints,
        };
        self.queue_list(call.checked()?).await
    }

    /// Stop sharing the list with this recipient (Paykit spec 8.4.1). The next
    /// [`NativeWallet::flush`] sends the withdrawal, as in [`NativeWallet::publish_list_to`].
    /// Lists still queued are taken back, and there is nothing to send when the app can tell
    /// that none has ever left it.
    pub async fn withdraw_list_from(&self, recipient: Vec<u8>) -> Result<(), WalletError> {
        let call = ListCall::Withdraw { recipient };
        self.queue_list(call.checked()?).await
    }

    /// Share a list with many counterparties, or end the sharing with them, in one call: as
    /// after an import, or before the user signs out. Each of `calls` does what its own method
    /// does, in the order given. Then call [`NativeWallet::flush`] once, which sends them all.
    ///
    /// Each call gets its own answer, in the order given, with the ID of its message
    /// ([`ListAnswer`]). One that can't be made, also one with invalid input, keeps no other from
    /// being made, and no counterparty is asked or waited for here. Two calls for the same
    /// counterparty follow each other as two single calls do. Calling again is safe only with the
    /// last wanted choice of each counterparty: an earlier one would replace it. A choice signed
    /// already isn't signed again. What refuses the whole call, such as `app_removed`, fails it.
    /// When the wallet can't go on, as when it is closed, each list decided before, also one with
    /// invalid input, keeps its answer, and each of the others has that error. With none decided,
    /// or closed before the first lists were begun, the whole call fails.
    ///
    /// Eight lists are a turn of their own, so every other call, such as a payment or a `receive`,
    /// waits for the ones under way and goes before the rest. A cancelled Kotlin coroutine leaves
    /// the lists after those undone. A cancelled Swift task doesn't stop the call: the rest goes
    /// on, until the wallet is closed.
    ///
    /// After the flush, [`NativeWallet::message_delivery`] with each `msg_id` says whether that
    /// counterparty has it: the host guide's "When the user signs out" tells how to read it.
    pub async fn queue_lists(&self, calls: Vec<ListCall>) -> Result<Vec<ListAnswer>, WalletError> {
        let mut answers = Vec::with_capacity(calls.len());
        let mut valid = Vec::with_capacity(calls.len());
        for call in calls {
            let recipient = call.recipient();
            let error = call.checked().map(|call| valid.push(call)).err();
            answers.push(ListAnswer {
                recipient,
                msg_id: None,
                error,
            });
        }
        let refused = answers.iter().any(|answer| answer.error.is_some());
        let (made, stopped) = self
            .in_turns(
                refused,
                ListsCall::new(valid),
                ListsCall::is_done,
                ListsCall::decided,
                |app, call| Box::pin(app.lists_turn(call)),
                Command::CanWait,
            )
            .await?;
        let mut made = made.into_iter();
        // The checked ones have the answers in their order, and each without one what ended the
        // call.
        for answer in answers.iter_mut().filter(|answer| answer.error.is_none()) {
            match made.next().flatten().map(|made| made.answer) {
                Some(Ok(msg_id)) => answer.msg_id = msg_id,
                Some(Err(error)) => answer.error = Some(error.into()),
                None => answer.error = stopped.clone(),
            }
        }
        Ok(answers)
    }

    /// The counterparties whose list has a single-use endpoint and waits for new endpoints, each
    /// with one reason: give each its next ones with `publish_list_to`, and it leaves the
    /// answer. Call it after `receive`; it makes no request and changes nothing. A blocked or
    /// withdrawn counterparty is left out, and so is one whose newest list another installation
    /// with the same App ID published. An address paid without a proof or a list request from
    /// the counterparty shows only in the host's own wallet (Paykit spec 8.4).
    pub async fn lists_waiting_for_endpoints(
        &self,
    ) -> Result<Vec<ListWaitingForEndpoints>, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                let waiting = app.lists_waiting_for_endpoints().await?;
                Ok(waiting
                    .into_iter()
                    .map(|list| ListWaitingForEndpoints {
                        recipient: list.recipient.into(),
                        reason: list.reason.into(),
                    })
                    .collect())
            })
        })
        .await
    }

    /// Read Private Payment Lists held over unreadable or deleted records (Paykit wire 5.4).
    pub async fn held_lists(&self) -> Result<Vec<HeldList>, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                Ok(app
                    .held_lists()
                    .await?
                    .into_iter()
                    .map(Into::into)
                    .collect())
            })
        })
        .await
    }

    /// Confirm a held Private Payment List over an absent or disappeared `payment_lists` key
    /// after showing the user that an earlier list from this publisher may have been used up
    /// or withdrawn across missing history (Paykit spec 6, "Missing history"). From a list from
    /// before a provider loss only a reusable endpoint is paid, by hand.
    pub async fn confirm_held_list(&self, held: HeldList) -> Result<(), WalletError> {
        let payee = fixed(held.payee, "payee")?;
        let app_id = fixed(held.app_id, "app_id")?;
        let version = paykit_lib::ListVersion::new(held.version.generation, held.version.counter)
            .map_err(|_| WalletError::invalid("version"))?;
        let shown = paykit_sdk::HeldList::new(payee, app_id, version, held.msg_id);
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.confirm_held_list(&shown, UserConfirmed::new()).await?) })
        })
        .await
    }

    /// Read the publisher's outstanding reports of conflicting reservations (Paykit wire 5.8).
    pub async fn publication_conflicts(&self) -> Result<Vec<ListPublicationConflict>, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                Ok(app
                    .publication_conflicts()
                    .await?
                    .into_iter()
                    .map(Into::into)
                    .collect())
            })
        })
        .await
    }

    /// Acknowledge the displayed conflict, retaining the counter and any newer report (Paykit wire 5.8).
    pub async fn acknowledge_publication_conflict(
        &self,
        conflict: ListPublicationConflict,
    ) -> Result<(), WalletError> {
        let report = conflict.try_into()?;
        self.read_wallet(move |app| {
            Box::pin(async move { Ok(app.acknowledge_publication_conflict(&report).await?) })
        })
        .await
    }

    /// Send another list to a counterparty whose current list was given up with an unknown
    /// outcome, once the user confirmed it (Paykit spec 8.4, 9). `refusal` is the exact
    /// `ListDeliveryUnknown` refusal a list call returned, which the host showed. Any other
    /// refusal is `InvalidInput` naming `refusal`; a list that changed since comes back as a
    /// new `ListDeliveryUnknown`, and nothing is sent. It returns once nothing of unknown
    /// outcome is left for the counterparty: the new list is queued, or the shown one was
    /// accepted, superseded or withdrawn meanwhile, or can no longer be paid, and then nothing
    /// more is sent. `NotNow` keeps the confirmation, and a later call or receive queues the
    /// list once it can. The next [`NativeWallet::flush`] sends what is queued, as in
    /// [`NativeWallet::publish_list_to`].
    pub async fn send_list_again(&self, refusal: Arc<PaymentRefusal>) -> Result<(), WalletError> {
        let Refusal::ListDeliveryUnknown(shown) = &refusal.0 else {
            return Err(WalletError::invalid("refusal"));
        };
        self.queue_list(SdkCall::SendAgain {
            shown: (**shown).clone(),
            confirmed: UserConfirmed::new(),
        })
        .await
    }
}

impl NativeWallet {
    async fn queue_list(&self, call: SdkCall) -> Result<(), WalletError> {
        self.with_wallet_behind_sends(move |app| {
            Box::pin(async move { Ok(app.queue_list(call).await?) })
        })
        .await
    }
}

/// Restore the test seller and give up its first list after the recipient's inbox accepts
/// it and the answer is lost (Paykit spec 8.4.1, 9, Dispatch spec 11, 12.4).
#[cfg(any(test, feature = "test-wallet"))]
pub(crate) async fn restored_list_seller(
    world: &pubky_dispatch_harness::World,
    host: &crate::WalletHost,
    app_id: Vec<u8>,
    backup: Vec<u8>,
    recipient: [u8; 32],
) -> Result<Arc<NativeWallet>, WalletError> {
    let seller = host.restore(app_id, backup).await?;
    // Read until the feed is done and every record the restored scopes read is listed
    // (Paykit spec 6).
    let mut listed = false;
    for _ in 0..8 {
        let report = seller.receive().await?;
        if !report.more && report.records_unlisted.is_none() {
            listed = true;
            break;
        }
    }
    if !listed {
        return Err(WalletError::invalid("restored test seller listing"));
    }
    // A restored app may list its shared records over several reads: the finish waits for them
    // (Paykit spec 6, 7.3).
    let mut reconciled = false;
    for _ in 0..8 {
        if let crate::ReconciliationFinish::Done { .. } = seller.finish_reconciliation().await? {
            reconciled = true;
            break;
        }
        seller.receive().await?;
    }
    if !reconciled {
        return Err(WalletError::invalid("restored test seller reconciliation"));
    }
    world.lose_answer("POST", "/inbox");
    seller
        .publish_list_to(
            recipient.into(),
            vec![PrivateListEndpoint {
                identifier: "btc-lightning-bolt11".into(),
                payload: "lnbc1example".into(),
                single_use: false,
            }],
        )
        .await?;
    seller.flush().await?;
    seller
        .with_wallet(move |app| {
            Box::pin(async move {
                let list = app
                    .app()
                    .queued_messages("paykit")
                    .await?
                    .into_iter()
                    .find(|message| {
                        message.to == recipient && message.kind == "paykit.private_payment_list"
                    })
                    .ok_or_else(|| WalletError::invalid("queued test list"))?;
                if !app
                    .app_mut()
                    .withdraw_message("paykit", &list.msg_id)
                    .await?
                {
                    return Err(WalletError::invalid("queued test list"));
                }
                Ok(())
            })
        })
        .await?;
    Ok(seller)
}
