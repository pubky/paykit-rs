//! A host's own protocol signing under its own label with the app key (Dispatch spec 13.2).

use crate::{NativeWallet, WalletError};
use pubky_dispatch_client::{
    app::{AppError, Refusal},
    error::StoreError,
};

/// The most bytes one statement's signature input takes: what Paykit lets a stored message
/// take (Paykit spec 5).
const MAX_STATEMENT_BYTES: usize = paykit_lib::kinds::MAX_RECORDED_KIND_LEN;

/// The starts of the labels the protocols of these bindings sign their own formats under:
/// Paykit's (Paykit wire 1.5) and `swap`'s (`specs/swap/spec.md`). The Dispatch client
/// refuses its own.
const PROTOCOL_LABELS: [&str; 2] = ["paykit/", "swap/"];

/// A statement's signature, and the certificate that names the key it verifies with.
#[derive(uniffi::Record)]
pub struct SignedStatement {
    /// The 64-byte Ed25519 signature (Dispatch wire 2.1).
    pub signature: Vec<u8>,
    /// The certificate the app presents, exactly as the identity key signed it: its signed
    /// document bytes `lp(body, signature)`, that is the body after its length as 4
    /// big-endian bytes, then the 64-byte signature after its own (Dispatch wire 2.2, 3.1).
    /// The certificate hash `identity.json` lists is the BLAKE3 hash of all of these bytes.
    pub certificate: Vec<u8>,
}

#[uniffi::export]
impl NativeWallet {
    /// Sign a statement of the host's own protocol with this app's signing key (Dispatch spec
    /// 13.2). Paykit gives the statement no meaning.
    ///
    /// The signature covers `lp(label, fields...)` (Dispatch wire 1.4, 2.1): the label's UTF-8
    /// bytes and then each field in order, each after its length as 4 big-endian bytes.
    /// `label` is the host protocol's own and names one format, such as `example/v1/link`;
    /// `fields` hold what it states, with whom it is for, an expiry and a one-time value,
    /// since the signature itself never expires and says nothing of its audience.
    ///
    /// The verifier checks the certificate before the signature: that the identity it expects
    /// signed it, that it hasn't expired, that the identity's current `identity.json` lists
    /// it (Dispatch wire 3.8), and its scopes. A removed app still signs until a `receive`
    /// returns a report with `stopped` set, which can take more than one call: on `Recovery`
    /// with the code `dispatch_not_current` the host calls `receive` again.
    ///
    /// Any app of the identity can sign a statement, a hosted selling server included, so the
    /// verifier requires a scope that only the intended app holds. For a wallet that sells,
    /// that is the plain `paykit_request`, never a labelled `paykit_request:<label>` in its
    /// place: otherwise a server the user approved for one shop could speak for the user's
    /// wallet at another (Paykit spec 3.4).
    ///
    /// Fails with `InvalidInput`, and signs nothing, for a `label` that is empty or starts
    /// with `pubky-dispatch/`, `paykit/` or `swap/`, whose formats only those protocols sign,
    /// and for `fields` that make the signed bytes longer than 16 KiB. An app that stopped,
    /// left or was removed fails with `Recovery`.
    pub async fn sign_statement(
        &self,
        label: String,
        fields: Vec<Vec<u8>>,
    ) -> Result<SignedStatement, WalletError> {
        check_statement(&label, &fields)?;
        self.with_wallet(move |app| {
            Box::pin(async move {
                let fields: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
                let app = app.app();
                let certificate = app
                    .cert()
                    .signed()
                    .doc_bytes()
                    .map_err(|_| StoreError::Corrupt)?;
                let signature =
                    app.sign_protocol(&label, &fields)
                        .map_err(|error| match error {
                            // The one use it refuses: a label of the Dispatch's.
                            AppError::Refused(Refusal::Usage(_)) => WalletError::invalid("label"),
                            error => error.into(),
                        })?;
                Ok(SignedStatement {
                    signature: signature.into(),
                    certificate,
                })
            })
        })
        .await
    }
}

/// Refuse a label that isn't the host's own, and input over [`MAX_STATEMENT_BYTES`]. The
/// label comes first in the signed bytes, after its length, so no choice of fields under
/// another label gives the bytes of a format of these protocols.
fn check_statement(label: &str, fields: &[Vec<u8>]) -> Result<(), WalletError> {
    if label.is_empty() || PROTOCOL_LABELS.iter().any(|own| label.starts_with(own)) {
        return Err(WalletError::invalid("label"));
    }
    let signed = fields
        .iter()
        .map(Vec::len)
        .fold(label.len().saturating_add(4), |sum, len| {
            sum.saturating_add(4).saturating_add(len)
        });
    if signed > MAX_STATEMENT_BYTES {
        return Err(WalletError::invalid("fields"));
    }
    Ok(())
}
