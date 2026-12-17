//! Paykit's scopes and the Dispatch permissions they need (Paykit spec 3.1, 3.2, 3.5; Paykit
//! wire 3.1).
//!
//! Paykit's scopes are names under the Dispatch's scope rule (Dispatch spec 3.3): `paykit_pay`,
//! `paykit_request`, `paykit_request:<label>`, `paykit_allowance`,
//! `paykit_allowance_execute`, `paykit_contacts`, `paykit_manage_contacts` and
//! `paykit_ext:<prefix>`. Their roots are Paykit's by the Dispatch's root rule: `paykit`, and
//! `paykit` followed by `_` or `-` and more characters (Dispatch wire 3.1 "Scope roots",
//! [`is_paykit_root`]). The Dispatch checks every certificate's scopes against its own rule;
//! Paykit's verifiers, at apps and at payers, then check Paykit's rules here and the
//! permissions Paykit's permission table derives from its scopes: exactly that list, or, for
//! a certificate that also holds another protocol's scopes, at least it (Dispatch wire 3.1
//! "Several protocols", Paykit wire 3.1).
//!
//! Security: these checks decide which app may send, receive and read what. A certificate
//! that fails them is invalid at Paykit's verifiers even though the Dispatch takes it and
//! enforces its signed `permissions` (Paykit wire 3.1).

use pubky_dispatch_core::records::{AppCert, IdentityDoc};
use pubky_dispatch_core::scopes::{self as dispatch_scopes, Permission};
use pubky_dispatch_core::sig::SignedDoc;

use crate::error::{invalid, Error, Result};

/// The most extension scopes one certificate holds (Paykit spec 3.1).
pub const MAX_EXTENSION_SCOPES: usize = 8;

/// The most labelled selling scopes one certificate holds (Paykit spec 3.1).
pub const MAX_LABELLED_SCOPES: usize = 8;

/// Paykit's protocol name, the prefix of its own kinds, `paykit.<name>`, and its first scope
/// root (Paykit wire 3.1, 4.3; Dispatch wire 3.1 "Scope roots"). An extension prefix is never
/// this name alone: it starts with `paykit-` ([`EXTENSION_PREFIX_START`]).
pub const PAYKIT_PREFIX: &str = "paykit";

/// `paykit_pay`: act as payer (Paykit spec 3.1).
pub const PAY: &str = "paykit_pay";
/// `paykit_request`: act as payee, under every label (Paykit spec 3.1).
pub const REQUEST: &str = "paykit_request";
/// `paykit_allowance`: Allowance messages and records (Paykit spec 3.1).
pub const ALLOWANCE: &str = "paykit_allowance";
/// `paykit_allowance_execute`: act as an Allowance executor (Paykit spec 3.1).
pub const ALLOWANCE_EXECUTE: &str = "paykit_allowance_execute";
/// `paykit_settlements`: read and write `settlements`, the marks of the settlements the
/// identity's payee apps have credited (Paykit spec 3.1, 6).
pub const SETTLEMENTS: &str = "paykit_settlements";
/// Read and publish reports from the apps listed at a provider loss.
pub const RECOVERY: &str = "paykit_recovery";
/// `paykit_contacts`: read the kept peers, reply grants and deny list (Paykit spec 3.1).
pub const CONTACTS: &str = "paykit_contacts";
/// `paykit_manage_contacts`: change the contacts and the deny list (Paykit spec 3.1).
pub const MANAGE_CONTACTS: &str = "paykit_manage_contacts";
/// `paykit_prune`: delete `payer_activity`, `payee_activity` and `payment_lists` records; no
/// v0.2 certificate holds it (Paykit spec 3.1, 6).
pub const PRUNE: &str = "paykit_prune";
/// `paykit_ext`, the name of the extension scopes `paykit_ext:<prefix>` (Paykit spec 3.1).
pub const EXTENSION: &str = "paykit_ext";

/// What every extension prefix starts with, so that its kinds `<prefix>.<name>` are Paykit's
/// under the Dispatch's rule (Paykit wire 3.1; Dispatch wire 3.1 "Scope roots").
pub const EXTENSION_PREFIX_START: &str = "paykit-";

/// The names of Paykit's scopes of spec 3.1, without sub-scopes: the roots the signer knows
/// for Paykit (Paykit spec 3.1, 3.2). Paykit's roots are more ([`is_paykit_root`]): a name of
/// one of them that isn't here is Paykit's and ignored.
pub const PAYKIT_SCOPE_NAMES: [&str; 9] = [
    PAY,
    REQUEST,
    SETTLEMENTS,
    RECOVERY,
    ALLOWANCE,
    ALLOWANCE_EXECUTE,
    CONTACTS,
    MANAGE_CONTACTS,
    EXTENSION,
];

/// Whether `root`, the part of a scope before any `:`, is Paykit's (Paykit spec 3.2, Paykit
/// wire 3.1; Dispatch wire 3.1 "Scope roots"): `paykit`, or `paykit` followed by `_` or `-` and
/// more characters, such as `paykit_pay` or `paykit_future`. A scope with any other root,
/// such as `chat`, `pay` or `request`, is another protocol's.
pub fn is_paykit_root(root: &str) -> bool {
    match root.strip_prefix(PAYKIT_PREFIX) {
        Some("") => true,
        Some(rest) => rest.len() > 1 && (rest.starts_with('_') || rest.starts_with('-')),
        None => false,
    }
}

/// A label of a labelled selling scope `paykit_request:<label>` (Paykit spec 3.1): 1 to 32
/// characters of `a-z`, `0-9` and `-`, starting with a letter or digit, the syntax of the
/// Dispatch's sub-scope. `paykit` is a label like any other.
///
/// Payers and the Dispatch see it, so it should be opaque, like `shop1`, never a name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Label(String);

impl Label {
    /// Read a label from a document (Paykit spec 3.1, Paykit wire 3.1).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a label outside the syntax.
    pub fn parse(text: &str) -> Result<Self> {
        if !dispatch_scopes::is_sub(text) {
            return invalid(
                "Paykit wire 3.1: a label is 1 to 32 of a-z, 0-9 and -, starting with a letter or digit",
            );
        }
        Ok(Self(text.to_owned()))
    }

    /// A label the caller supplies.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a label outside the syntax.
    pub fn new(text: &str) -> Result<Self> {
        Self::parse(text).map_err(Error::into_validation)
    }

    /// The label's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The labelled selling scope `paykit_request:<label>`.
    pub fn scope(&self) -> String {
        format!("{REQUEST}:{}", self.0)
    }
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The prefix of an extension scope `paykit_ext:<prefix>` and its kinds `<prefix>.<name>`
/// (Paykit spec 3.1, Paykit wire 3.1, 4.3): `paykit-` followed by 1 to 25 characters of
/// `a-z`, `0-9` and `-`, 32 characters at most, such as `paykit-cap`.
///
/// A kind's prefix is its protocol's name, or that name followed by `-` and more characters
/// (Dispatch wire 3.1 "Scope roots"), so every extension kind is Paykit's, and none is taken for
/// Paykit's own `paykit.<name>`, whose prefix is the name alone.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtensionPrefix(String);

impl ExtensionPrefix {
    /// Read a prefix from a document (Paykit wire 3.1).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a prefix outside the syntax, such as `paykit` or `cap`.
    pub fn parse(text: &str) -> Result<Self> {
        let rest = text
            .strip_prefix(EXTENSION_PREFIX_START)
            .unwrap_or_default();
        let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if !(1..=25).contains(&rest.len()) || !rest.bytes().all(allowed) {
            return invalid(
                "Paykit wire 3.1: an extension prefix is paykit- followed by 1 to 25 of a-z, 0-9 \
                 and -",
            );
        }
        Ok(Self(text.to_owned()))
    }

    /// A prefix the caller supplies.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a prefix outside the syntax.
    pub fn new(text: &str) -> Result<Self> {
        Self::parse(text).map_err(Error::into_validation)
    }

    /// The prefix's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The extension scope `paykit_ext:<prefix>`.
    pub fn scope(&self) -> String {
        format!("{EXTENSION}:{}", self.0)
    }
}

/// One of Paykit's scopes (Paykit spec 3.1).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PaykitScope {
    /// `paykit_pay`: act as payer; requires `paykit_contacts`, so a paying app reads the deny
    /// list.
    Pay,
    /// `paykit_request`: act as payee, under every label; requires `paykit_settlements`, so a
    /// payee app marks every settlement it credits, and `paykit_contacts`, so it reads the
    /// lists.
    Request,
    /// `paykit_request:<label>`: act as payee under one label only; requires
    /// `paykit_settlements` and `paykit_contacts`.
    RequestLabel(Label),
    /// `paykit_settlements`: read and write the identity's settlement marks; it has keys of its
    /// own and no Dispatch permission.
    Settlements,
    /// Read and publish recovery reports under a separate scope key.
    Recovery,
    /// `paykit_allowance`: Allowance messages and records.
    Allowance,
    /// `paykit_allowance_execute`: act as an Allowance executor; requires `paykit_allowance`,
    /// `paykit_pay` and `paykit_contacts`, so the executor reads the deny list.
    AllowanceExecute,
    /// `paykit_contacts`: read the kept peers, reply grants and deny list.
    Contacts,
    /// `paykit_manage_contacts`: change the contacts and the deny list; requires
    /// `paykit_contacts`.
    ManageContacts,
    /// `paykit_ext:<prefix>`: send and receive the extension kinds `<prefix>.<name>`.
    Extension(ExtensionPrefix),
}

/// What a scope name is to Paykit's verifiers (Paykit wire 3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScopeName {
    /// One of Paykit's scopes.
    Paykit(PaykitScope),
    /// A name that starts with `paykit_ext:` or `paykit_request:` but isn't a valid extension
    /// or labelled selling scope, such as `paykit_ext:paykit` or `paykit_ext:cap`, whose
    /// prefixes don't start with `paykit-`: a certificate holding one is invalid.
    Malformed,
    /// A name of one of Paykit's roots ([`is_paykit_root`]) that Paykit gives no meaning, such
    /// as `paykit_pay:x`, `paykit_contacts:x`, a plain `paykit_ext`, a plain `paykit` or
    /// `paykit_future`, or a string that isn't a scope at all: ignored, it grants no
    /// permissions and has no keys.
    Unknown,
    /// A well-formed scope of another protocol: one whose root, the part before any `:`,
    /// isn't Paykit's ([`is_paykit_root`]), such as `chat`, `pay` or `request`. It grants
    /// nothing in Paykit and has no keys here; holding one lets the certificate's
    /// `permissions` hold more than Paykit's scopes need (Dispatch wire 3.1 "Several
    /// protocols").
    OtherProtocol,
}

impl PaykitScope {
    /// The scope's name, as a certificate lists it.
    pub fn name(&self) -> String {
        match self {
            Self::Pay => PAY.into(),
            Self::Request => REQUEST.into(),
            Self::RequestLabel(label) => label.scope(),
            Self::Settlements => SETTLEMENTS.into(),
            Self::Recovery => RECOVERY.into(),
            Self::Allowance => ALLOWANCE.into(),
            Self::AllowanceExecute => ALLOWANCE_EXECUTE.into(),
            Self::Contacts => CONTACTS.into(),
            Self::ManageContacts => MANAGE_CONTACTS.into(),
            Self::Extension(prefix) => prefix.scope(),
        }
    }

    /// Classify a scope name (Paykit wire 3.1).
    pub fn classify(name: &str) -> ScopeName {
        if let Some(prefix) = name
            .strip_prefix(EXTENSION)
            .and_then(|r| r.strip_prefix(':'))
        {
            return ExtensionPrefix::parse(prefix)
                .map(|p| ScopeName::Paykit(Self::Extension(p)))
                .unwrap_or(ScopeName::Malformed);
        }
        if let Some(label) = name.strip_prefix(REQUEST).and_then(|r| r.strip_prefix(':')) {
            return Label::parse(label)
                .map(|l| ScopeName::Paykit(Self::RequestLabel(l)))
                .unwrap_or(ScopeName::Malformed);
        }
        match name {
            PAY => ScopeName::Paykit(Self::Pay),
            REQUEST => ScopeName::Paykit(Self::Request),
            SETTLEMENTS => ScopeName::Paykit(Self::Settlements),
            RECOVERY => ScopeName::Paykit(Self::Recovery),
            ALLOWANCE => ScopeName::Paykit(Self::Allowance),
            ALLOWANCE_EXECUTE => ScopeName::Paykit(Self::AllowanceExecute),
            CONTACTS => ScopeName::Paykit(Self::Contacts),
            MANAGE_CONTACTS => ScopeName::Paykit(Self::ManageContacts),
            // Any other name of Paykit's roots is Paykit's, and ignored; one of another root
            // is another protocol's (Dispatch wire 3.1 "Scope roots").
            _ => match dispatch_scopes::split(name) {
                Some((root, _)) if !is_paykit_root(root) => ScopeName::OtherProtocol,
                _ => ScopeName::Unknown,
            },
        }
    }

    /// The Dispatch permissions this scope needs, by Paykit's table (Paykit spec 3.2).
    pub fn permissions(&self) -> &'static [Permission] {
        match self {
            Self::Pay => &[
                Permission::ClaimsRead,
                Permission::ClaimsWrite,
                Permission::ReplyAdd,
            ],
            Self::Allowance => &[Permission::ClaimsRead, Permission::ReplyAdd],
            Self::Request | Self::RequestLabel(_) | Self::Extension(_) => &[Permission::ReplyAdd],
            Self::Contacts => &[Permission::ListsRead],
            Self::ManageContacts => &[Permission::ListsManage],
            Self::AllowanceExecute | Self::Settlements | Self::Recovery => &[],
        }
    }

    /// Whether the scope has scope keys (Paykit spec 3.5): Paykit's scopes and their labels
    /// do; extension scopes don't.
    pub fn has_keys(&self) -> bool {
        !matches!(self, Self::Extension(_))
    }
}

/// Paykit's scopes among a certificate's names, in order; unknown and malformed names left
/// out.
pub fn paykit_scopes(scopes: &[String]) -> Vec<PaykitScope> {
    scopes
        .iter()
        .filter_map(|s| match PaykitScope::classify(s) {
            ScopeName::Paykit(scope) => Some(scope),
            _ => None,
        })
        .collect()
}

/// Whether `scopes` hold a scope of another protocol ([`ScopeName::OtherProtocol`]).
pub fn holds_other_protocol(scopes: &[String]) -> bool {
    scopes
        .iter()
        .any(|s| PaykitScope::classify(s) == ScopeName::OtherProtocol)
}

/// Check a certificate's scopes against Paykit's rules (Paykit spec 3.1, Paykit wire 3.1),
/// after the Dispatch's scope rule (Dispatch wire 3.1), which every reader applies first and
/// which already refuses a name twice, `paykit_request` beside a label, and more than 32
/// scopes in all.
///
/// Paykit refuses a malformed `paykit_ext:` or `paykit_request:` name (such as
/// `paykit_ext:paykit`), more than 8 extension scopes, more than 8 labelled selling scopes,
/// and a scope without the scopes it requires: `paykit_pay` without `paykit_contacts`,
/// `paykit_allowance_execute` without `paykit_allowance`, `paykit_pay` and `paykit_contacts`,
/// `paykit_manage_contacts` without `paykit_contacts`, and `paykit_request` or a labelled
/// selling scope without `paykit_settlements` or without `paykit_contacts`. Its bounds count only its own
/// scopes, whatever another protocol's scopes beside them (Dispatch wire 3.1 "Several
/// protocols"). It ignores other names it doesn't know.
///
/// # Errors
///
/// [`Error::Invalid`] naming the rule; the message never repeats a scope.
pub fn check_scopes(scopes: &[String]) -> Result<()> {
    let mut extensions = 0usize;
    let mut labels = 0usize;
    for name in scopes {
        // Paykit spec 3.1, 6: `paykit_prune` is held by no app in v0.2, so verifiers and the
        // signer refuse any certificate or request naming it.
        if name == PRUNE {
            return invalid("Paykit spec 3.1: no v0.2 certificate holds paykit_prune");
        }
        match PaykitScope::classify(name) {
            ScopeName::Malformed => {
                return invalid("Paykit wire 3.1: a malformed extension or labelled selling scope");
            }
            ScopeName::Paykit(PaykitScope::Extension(_)) => extensions += 1,
            ScopeName::Paykit(PaykitScope::RequestLabel(_)) => labels += 1,
            _ => {}
        }
    }
    if extensions > MAX_EXTENSION_SCOPES {
        return invalid("Paykit wire 3.1: more than 8 extension scopes");
    }
    if labels > MAX_LABELLED_SCOPES {
        return invalid("Paykit wire 3.1: more than 8 labelled selling scopes");
    }
    let has = |s: &str| scopes.iter().any(|x| x == s);
    // Paykit spec 3.1: every executor reads the deny list, so it pauses automatic payment
    // to a counterparty on it (Paykit spec 8.1).
    if has(ALLOWANCE_EXECUTE) && !(has(ALLOWANCE) && has(PAY) && has(CONTACTS)) {
        return invalid(
            "Paykit spec 3.1: paykit_allowance_execute requires paykit_allowance, paykit_pay and \
             paykit_contacts",
        );
    }
    // Paykit spec 3.1: every paying app reads the deny list, so it refuses to pay a
    // counterparty the user blocked, whichever app pays.
    if has(PAY) && !has(CONTACTS) {
        return invalid("Paykit spec 3.1: paykit_pay requires paykit_contacts");
    }
    if has(MANAGE_CONTACTS) && !has(CONTACTS) {
        return invalid("Paykit spec 3.1: paykit_manage_contacts requires paykit_contacts");
    }
    // Paykit spec 3.1: every payee app, a labelled one included, reads and writes the one
    // mark of each settlement the identity credits, so no two own apps credit it twice.
    if (has(REQUEST) || labels > 0) && !has(SETTLEMENTS) {
        return invalid(
            "Paykit spec 3.1: paykit_request and every paykit_request:<label> require \
             paykit_settlements",
        );
    }
    // Paykit spec 3.1: every app that receives as payee holds the lists, so the spam rule
    // binds it and it pauses the Private Payment Lists it sends a blocked counterparty.
    if (has(REQUEST) || labels > 0) && !has(CONTACTS) {
        return invalid(
            "Paykit spec 3.1: paykit_request and every paykit_request:<label> require \
             paykit_contacts",
        );
    }
    Ok(())
}

/// Check the scopes an app asks the signer for (Paykit spec 3.1, Dispatch wire 3.9): the
/// Dispatch's scope rule, Paykit's rules, and no name Paykit doesn't know: neither a name of
/// Paykit's roots without a meaning nor another protocol's scope.
///
/// # Errors
///
/// [`Error::Dispatch`] for the Dispatch's rule; [`Error::Invalid`] for Paykit's or an unknown
/// name.
pub fn check_requested_scopes(scopes: &[String]) -> Result<()> {
    dispatch_scopes::check_scopes(scopes)?;
    check_scopes(scopes)?;
    if scopes.iter().any(|s| {
        matches!(
            PaykitScope::classify(s),
            ScopeName::Unknown | ScopeName::OtherProtocol
        )
    }) {
        return invalid("Paykit spec 3.1: an app request names a scope Paykit doesn't know");
    }
    Ok(())
}

/// The Dispatch permissions a certificate's scopes need (Paykit spec 3.2, Paykit wire 3.1):
/// each permission one of Paykit's scopes grants, once, in the Dispatch's fixed order. Names
/// Paykit doesn't know, and malformed ones, grant nothing.
pub fn permissions_for(scopes: &[String]) -> Vec<Permission> {
    let granted: Vec<Permission> = paykit_scopes(scopes)
        .iter()
        .flat_map(|s| s.permissions().iter().copied())
        .collect();
    Permission::ALL
        .into_iter()
        .filter(|p| granted.contains(p))
        .collect()
}

/// Paykit's verifiers' checks on a certificate the Dispatch's checks took (Paykit spec 3.2,
/// Paykit wire 3.1; Dispatch wire 3.1 "Several protocols"):
///
/// - Paykit's scope rules apply in full to its own scopes ([`check_scopes`]), and its bounds
///   count only them.
/// - Without a scope of another protocol ([`ScopeName::OtherProtocol`]), `permissions` is
///   exactly the list Paykit's scopes need ([`permissions_for`]), with none missing and no
///   other.
/// - With one, such as a wallet that also chats, `permissions` holds every permission
///   Paykit's scopes need, and may hold more: the other protocol's. The Dispatch's checks have
///   already taken the list as well formed, each a Dispatch permission, once, in order.
///
/// A `paykit_pay:x` or a plain `paykit_ext` is Paykit's name with no meaning, not another
/// protocol's scope, so it doesn't widen the list. Another protocol's scopes, and the permissions
/// they bring, authorize nothing in Paykit: each of its messages and documents still needs its own
/// Paykit scope (Paykit spec 3.3).
///
/// # Errors
///
/// [`Error::Invalid`] naming the rule.
pub fn check_certificate(cert: &AppCert) -> Result<()> {
    check_scopes(cert.scopes())?;
    let needed = permissions_for(cert.scopes());
    if holds_other_protocol(cert.scopes()) {
        if !needed.iter().all(|p| cert.permissions().contains(p)) {
            return invalid("Paykit spec 3.2: permissions lack one that its Paykit scopes need");
        }
    } else if cert.permissions() != needed.as_slice() {
        return invalid("Paykit spec 3.2: permissions aren't exactly what its Paykit scopes need");
    }
    Ok(())
}

/// Whether `scopes` hold at least one of Paykit's scopes: an app with none, such as one of
/// another protocol only, isn't a Paykit App and sends or receives no Paykit kind (Paykit
/// spec 3.3).
pub fn holds_paykit_scope(scopes: &[String]) -> bool {
    !paykit_scopes(scopes).is_empty()
}

/// Verify a certificate as Paykit's verifiers do: the Dispatch's checks for `identity`
/// (Dispatch wire 3.1), then Paykit's ([`check_certificate`]).
///
/// # Errors
///
/// [`Error::Dispatch`] for the Dispatch's checks, [`Error::Invalid`] for Paykit's.
pub fn verify_certificate(signed: &SignedDoc, identity: &[u8; 32]) -> Result<AppCert> {
    let cert = AppCert::verify(signed, identity)?;
    check_certificate(&cert)?;
    Ok(cert)
}

/// The certificates a reader verified with [`verify_certificate`], so that reading the same
/// certificate again, as every stored message from one app carries it, doesn't verify its
/// signature again (Paykit wire 5.2).
///
/// **Why a hit is the call's own result.** [`verify_certificate`] is pure over its two
/// inputs: the signed certificate's exact bytes, its `body` and `sig`, and the identity it
/// is verified for. It reads no clock, no store and no state outside them: the Dispatch's
/// signature and member checks, then Paykit's scope rules over the certificate itself. So
/// the same inputs always give the same result. The memo keeps only certificates that
/// passed, keyed by a hash of both inputs, and a hit is taken only when the entry's own
/// bytes and identity equal the inputs, so a hash collision can't stand in for a check.
/// A certificate's expiry isn't part of it: the caller judges it against the message's
/// `accepted_at`, on every read.
///
/// It holds at most [`CertificateMemo::CAP`] certificates and starts over when full: a
/// clear only costs one verification more per certificate. Its holder decides its
/// lifetime; it never outlives the process.
#[derive(Debug, Default)]
pub struct CertificateMemo {
    verified: std::collections::HashMap<[u8; 32], ([u8; 32], AppCert)>,
    verifications: u64,
}

impl CertificateMemo {
    /// The most certificates held at once.
    pub const CAP: usize = 256;

    /// [`verify_certificate`] for `signed` and `identity`, or the certificate it returned
    /// for those exact inputs before.
    ///
    /// # Errors
    ///
    /// As [`verify_certificate`]; a refused certificate is never kept, so it is checked
    /// again every time.
    pub fn verify(&mut self, signed: &SignedDoc, identity: &[u8; 32]) -> Result<AppCert> {
        let key = memo_key(signed, identity);
        if let Some((held, cert)) = self.verified.get(&key) {
            if held == identity && cert.signed() == signed {
                return Ok(cert.clone());
            }
        }
        self.verifications = self.verifications.saturating_add(1);
        let cert = verify_certificate(signed, identity)?;
        if self.verified.len() >= Self::CAP {
            self.verified.clear();
        }
        self.verified.insert(key, (*identity, cert.clone()));
        Ok(cert)
    }

    /// How many times [`verify_certificate`] ran through this memo.
    pub fn verifications(&self) -> u64 {
        self.verifications
    }

    /// Forget every certificate held.
    pub fn clear(&mut self) {
        self.verified.clear();
    }
}

/// The memo's key: a hash of the certificate's `body` and `sig` and the identity, each
/// length-prefixed so no two inputs share it.
fn memo_key(signed: &SignedDoc, identity: &[u8; 32]) -> [u8; 32] {
    let mut bytes = Vec::with_capacity(signed.body.len() + signed.sig.len() + 48);
    for part in [signed.body.as_bytes(), signed.sig.as_bytes()] {
        bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
        bytes.extend_from_slice(part);
    }
    bytes.extend_from_slice(identity);
    pubky_dispatch_core::enc::hash(&bytes)
}

/// Whether a verified certificate was in force at the service-authenticated time of a
/// record write (Dispatch wire 6.2, step 4). A removed app's certificate counts through its
/// `distrust_from` and, where `identity.json` keeps a closed `renewed` entry for that
/// certificate, only before that entry's `until` (Dispatch wire 3.3, 6.2 step 4). A closed
/// renewal of a listed app also counts only before its `until`. The standing rule is the
/// Dispatch's own.
pub fn certificate_in_force_at_write(identity: &IdentityDoc, cert: &AppCert, written: u64) -> bool {
    identity
        .standing(&cert.app_id(), &cert.hash())
        .counts_for_write_at(written)
        && cert.identity() == identity.identity()
        && cert.valid_at(written)
}

/// The scopes among `scopes` that have scope keys (Paykit spec 3.5), in order: Paykit's
/// scopes of spec 3.1 and their labels. Extension scopes have none, and a name Paykit
/// doesn't know, such as `paykit_pay:x`, isn't one of its scopes.
pub fn keyed_scopes(scopes: &[String]) -> Vec<String> {
    paykit_scopes(scopes)
        .into_iter()
        .filter(PaykitScope::has_keys)
        .map(|s| s.name())
        .collect()
}

/// Whether `scopes` hold `scope`, holding `name` covering every `name:<sub>` (Dispatch wire
/// 3.1): plain `paykit_request` holds every label.
pub fn holds(scopes: &[String], scope: &PaykitScope) -> bool {
    dispatch_scopes::holds(scopes, &scope.name())
}

/// Whether `scopes` hold `paykit_request` or any labelled selling scope: a labelled selling
/// scope counts as `paykit_request` for the kinds it sends and receives (Paykit wire 4.1
/// check 8).
pub fn acts_as_payee(scopes: &[String]) -> bool {
    scopes.iter().any(|s| {
        s == REQUEST
            || matches!(
                PaykitScope::classify(s),
                ScopeName::Paykit(PaykitScope::RequestLabel(_))
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pubky_dispatch_core::keys::{AppKeys, IdentityKey};
    use pubky_dispatch_core::records::AppCertBody;

    fn owned(scopes: &[&str]) -> Vec<String> {
        scopes.iter().map(|s| (*s).to_owned()).collect()
    }

    fn names(permissions: &[Permission]) -> Vec<&'static str> {
        permissions.iter().map(|p| p.as_str()).collect()
    }

    #[test]
    fn test_scopes_classify_names() {
        assert_eq!(
            PaykitScope::classify("paykit_pay"),
            ScopeName::Paykit(PaykitScope::Pay)
        );
        assert!(matches!(
            PaykitScope::classify("paykit_request:shop1"),
            ScopeName::Paykit(PaykitScope::RequestLabel(_))
        ));
        assert!(matches!(
            PaykitScope::classify("paykit_request:paykit"),
            ScopeName::Paykit(PaykitScope::RequestLabel(_))
        ));
        assert!(matches!(
            PaykitScope::classify("paykit_ext:paykit-cap"),
            ScopeName::Paykit(PaykitScope::Extension(_))
        ));
        for malformed in [
            "paykit_ext:paykit",
            "paykit_ext:cap",
            "paykit_ext:",
            "paykit_ext:-x",
            "paykit_request:Shop1",
            "paykit_request:",
            "paykit_request:a_b",
        ] {
            assert_eq!(
                PaykitScope::classify(malformed),
                ScopeName::Malformed,
                "{malformed}"
            );
        }
        for unknown in [
            "paykit_pay:x",
            "paykit_contacts:x",
            "paykit_ext",
            "paykit",
            "paykit_future",
            "Chat",
            "chat:Room",
        ] {
            assert_eq!(
                PaykitScope::classify(unknown),
                ScopeName::Unknown,
                "{unknown}"
            );
        }
    }

    #[test]
    fn test_scopes_permission_table_rows() {
        for (scopes, want) in [
            (
                vec!["paykit_pay"],
                vec!["claims.read", "claims.write", "reply.add"],
            ),
            (vec!["paykit_request"], vec!["reply.add"]),
            (vec!["paykit_request:shop1"], vec!["reply.add"]),
            (vec!["paykit_allowance"], vec!["claims.read", "reply.add"]),
            (
                vec!["paykit_pay", "paykit_allowance", "paykit_allowance_execute"],
                vec!["claims.read", "claims.write", "reply.add"],
            ),
            (vec!["paykit_contacts"], vec!["lists.read"]),
            (
                vec!["paykit_contacts", "paykit_manage_contacts"],
                vec!["lists.read", "lists.manage"],
            ),
            (vec!["paykit_ext:paykit-x1"], vec!["reply.add"]),
            (vec!["paykit_ext:cap"], vec![]),
            (vec!["future_scope", "paykit_pay:x"], vec![]),
            (vec!["chat", "chat:room1"], vec![]),
            (vec!["paykit_ext:paykit"], vec![]),
        ] {
            assert_eq!(names(&permissions_for(&owned(&scopes))), want, "{scopes:?}");
        }
    }

    #[test]
    fn test_scopes_accept_valid_certificates() {
        check_scopes(&owned(&["paykit_pay", "paykit_contacts"])).unwrap();
        check_scopes(&owned(&[
            "paykit_pay",
            "paykit_allowance",
            "paykit_contacts",
        ]))
        .unwrap();
        check_scopes(&owned(&[
            "paykit_pay",
            "paykit_contacts",
            "paykit_manage_contacts",
        ]))
        .unwrap();
        check_scopes(&owned(&[
            "paykit_pay",
            "paykit_allowance",
            "paykit_allowance_execute",
            "paykit_contacts",
        ]))
        .unwrap();
        let mut labels: Vec<String> = (1..=8).map(|i| format!("paykit_request:shop{i}")).collect();
        labels.push(SETTLEMENTS.into());
        labels.push(CONTACTS.into());
        check_scopes(&labels).unwrap();
        check_scopes(&owned(&[
            "paykit_request",
            "paykit_settlements",
            "paykit_contacts",
        ]))
        .unwrap();
        check_scopes(&owned(&["paykit_settlements"])).unwrap();
        let exts: Vec<String> = (1..=8).map(|i| format!("paykit_ext:paykit-e{i}")).collect();
        check_scopes(&exts).unwrap();
        check_scopes(&owned(&["future_scope"])).unwrap();
    }

    #[test]
    fn test_scopes_reject_each_rule() {
        let labels: Vec<String> = (1..=9).map(|i| format!("paykit_request:shop{i}")).collect();
        let exts: Vec<String> = (1..=9).map(|i| format!("paykit_ext:paykit-e{i}")).collect();
        for (scopes, rule) in [
            (owned(&["paykit_ext:paykit"]), "malformed"),
            (owned(&["paykit_ext:cap"]), "malformed"),
            (owned(&["paykit_request:Shop1"]), "malformed"),
            (labels, "more than 8 labelled"),
            (exts, "more than 8 extension"),
            (
                owned(&["paykit_allowance_execute", "paykit_pay", "paykit_contacts"]),
                "requires paykit_allowance, paykit_pay and paykit_contacts",
            ),
            (
                owned(&[
                    "paykit_allowance_execute",
                    "paykit_allowance",
                    "paykit_contacts",
                ]),
                "requires paykit_allowance, paykit_pay and paykit_contacts",
            ),
            (
                owned(&["paykit_allowance_execute", "paykit_allowance", "paykit_pay"]),
                "requires paykit_allowance, paykit_pay and paykit_contacts",
            ),
            (
                owned(&["paykit_pay"]),
                "paykit_pay requires paykit_contacts",
            ),
            (
                owned(&["paykit_pay", "paykit_allowance"]),
                "paykit_pay requires paykit_contacts",
            ),
            (
                owned(&["paykit_pay", "paykit_request"]),
                "paykit_pay requires paykit_contacts",
            ),
            (
                owned(&["paykit_pay", "paykit_manage_contacts"]),
                "paykit_pay requires paykit_contacts",
            ),
            (
                owned(&["paykit_manage_contacts"]),
                "requires paykit_contacts",
            ),
        ] {
            let error = check_scopes(&scopes).unwrap_err().to_string();
            assert!(error.contains(rule), "{scopes:?}: {error}");
        }
    }

    #[test]
    fn test_scopes_payee_without_settlements_refused() {
        let rule = "paykit_request and every paykit_request:<label> require paykit_settlements";
        for scopes in [
            owned(&["paykit_request"]),
            owned(&["paykit_request", "paykit_allowance"]),
            owned(&["paykit_request:shop1"]),
            owned(&["paykit_request:shop1", "paykit_request:shop2"]),
            owned(&["paykit_pay", "paykit_contacts", "paykit_request"]),
            owned(&["paykit_request", "chat"]),
        ] {
            let error = check_scopes(&scopes).unwrap_err().to_string();
            assert!(error.contains(rule), "{scopes:?}: {error}");
        }
        // A malformed label requires nothing: the scope is refused for its name.
        let error = check_scopes(&owned(&["paykit_request:Shop1"]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("malformed"), "{error}");
    }

    #[test]
    fn test_scopes_payee_requirements_are_independent() {
        for payee in ["paykit_request", "paykit_request:shop1"] {
            let complete = owned(&[payee, "paykit_contacts", "paykit_settlements"]);
            check_scopes(&complete).unwrap();
            check_requested_scopes(&complete).unwrap();
            for missing in ["paykit_contacts", "paykit_settlements"] {
                let incomplete: Vec<_> = complete
                    .iter()
                    .filter(|name| *name != missing)
                    .cloned()
                    .collect();
                assert!(
                    check_scopes(&incomplete).is_err(),
                    "{payee}: missing {missing}"
                );
                assert!(
                    check_requested_scopes(&incomplete).is_err(),
                    "{payee}: missing {missing}"
                );
            }
        }
    }

    #[test]
    fn test_scopes_payee_without_contacts_refused() {
        let rule = "paykit_request and every paykit_request:<label> require paykit_contacts";
        for scopes in [
            owned(&["paykit_request", "paykit_settlements"]),
            owned(&["paykit_request", "paykit_settlements", "paykit_allowance"]),
            owned(&["paykit_request:shop1", "paykit_settlements"]),
            owned(&["paykit_request", "paykit_settlements", "chat"]),
        ] {
            let error = check_scopes(&scopes).unwrap_err().to_string();
            assert!(error.contains(rule), "{scopes:?}: {error}");
            let error = check_requested_scopes(&scopes).unwrap_err().to_string();
            assert!(error.contains(rule), "{scopes:?}: {error}");
        }
    }

    #[test]
    fn test_scopes_settlements_is_keyed_without_permissions() {
        assert_eq!(
            PaykitScope::classify("paykit_settlements"),
            ScopeName::Paykit(PaykitScope::Settlements)
        );
        assert_eq!(PaykitScope::Settlements.name(), SETTLEMENTS);
        assert!(PAYKIT_SCOPE_NAMES.contains(&SETTLEMENTS));
        assert!(PaykitScope::Settlements.has_keys());
        assert!(PaykitScope::Settlements.permissions().is_empty());
        assert_eq!(
            names(&permissions_for(&owned(&[
                "paykit_request:shop1",
                "paykit_settlements"
            ]))),
            vec!["reply.add"]
        );
        assert_eq!(
            keyed_scopes(&owned(&["paykit_request:shop1", "paykit_settlements"])),
            owned(&["paykit_request:shop1", "paykit_settlements"])
        );
        // A sub-scope of it is Paykit's name with no meaning, and no label key.
        assert_eq!(
            PaykitScope::classify("paykit_settlements:x"),
            ScopeName::Unknown
        );
        // Not a sub-scope of paykit_request: holding paykit_request doesn't hold it.
        assert!(!holds(
            &owned(&["paykit_request"]),
            &PaykitScope::Settlements
        ));
        assert!(!acts_as_payee(&owned(&["paykit_settlements"])));
    }

    #[test]
    fn test_scopes_requested_refuses_unknown_names_and_request_beside_a_label() {
        check_requested_scopes(&owned(&[
            "paykit_request:shop1",
            "paykit_settlements",
            "paykit_pay",
            "paykit_contacts",
        ]))
        .unwrap();
        assert!(check_requested_scopes(&owned(&["paykit_request:shop1"])).is_err());
        assert!(
            check_requested_scopes(&owned(&["paykit_request:shop1", "paykit_settlements"]))
                .is_err()
        );
        assert!(check_requested_scopes(&owned(&["future_scope"])).is_err());
        assert!(check_requested_scopes(&owned(&["paykit_pay:x"])).is_err());
        assert!(
            check_requested_scopes(&owned(&["paykit_request", "paykit_request:shop1"])).is_err()
        );
    }

    #[test]
    fn test_scopes_keyed_leave_out_extensions_and_unknown_names() {
        let keyed = keyed_scopes(&owned(&[
            "paykit_request",
            "paykit_ext:paykit-cap",
            "paykit_pay:x",
            "paykit_allowance",
        ]));
        assert_eq!(keyed, owned(&["paykit_request", "paykit_allowance"]));
        assert_eq!(
            keyed_scopes(&owned(&["paykit_request:shop1"])),
            owned(&["paykit_request:shop1"])
        );
    }

    #[test]
    fn test_scopes_request_holds_every_label() {
        let label = PaykitScope::RequestLabel(Label::parse("shop1").unwrap());
        assert!(holds(&owned(&["paykit_request"]), &label));
        assert!(holds(&owned(&["paykit_request:shop1"]), &label));
        assert!(!holds(&owned(&["paykit_request:shop2"]), &label));
        assert!(!holds(
            &owned(&["paykit_request:shop1"]),
            &PaykitScope::Request
        ));
        assert!(acts_as_payee(&owned(&["paykit_request:shop2"])));
        assert!(!acts_as_payee(&owned(&["paykit_pay"])));
    }

    /// A payee app's scopes: `paykit_request` and the scopes it requires.
    const PAYEE: [&str; 3] = ["paykit_request", "paykit_settlements", "paykit_contacts"];

    /// A payee app's scopes beside another protocol's.
    const PAYEE_AND_CHAT: [&str; 4] = [
        "paykit_request",
        "paykit_settlements",
        "paykit_contacts",
        "chat",
    ];

    fn cert(scopes: &[&str], permissions: &[Permission]) -> AppCert {
        let identity = IdentityKey::from_secret([6; 32]);
        let app = AppKeys::from_secrets([4; 32], [5; 32]);
        AppCert::issue(
            &identity,
            AppCertBody::new(
                identity.public(),
                app.signing_public(),
                app.bundle_public(),
                owned(scopes),
                permissions,
                1_767_225_600_000,
                1_767_225_600_000 + 86_400_000,
            ),
        )
        .unwrap()
    }

    /// A certificate Paykit accepts, of identity `[6; 32]`, for an app whose keys come from
    /// `seed`.
    fn valid(seed: u16) -> AppCert {
        let identity = IdentityKey::from_secret([6; 32]);
        let [hi, lo] = seed.to_be_bytes();
        let app = AppKeys::from_secrets(
            [
                hi, lo, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
                1, 1, 1, 1, 1,
            ],
            [
                hi, lo, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
                2, 2, 2, 2, 2,
            ],
        );
        let scopes = owned(&["paykit_pay", "paykit_contacts"]);
        AppCert::issue(
            &identity,
            AppCertBody::new(
                identity.public(),
                app.signing_public(),
                app.bundle_public(),
                scopes.clone(),
                &permissions_for(&scopes),
                1_767_225_600_000,
                1_767_225_600_000 + 86_400_000,
            ),
        )
        .unwrap()
    }

    fn certificate_identity() -> [u8; 32] {
        IdentityKey::from_secret([6; 32]).public()
    }

    /// `identity.json` of identity `[6; 32]` listing `cert`'s app in `removed` from
    /// `distrust_from`, keeping a closed `renewed` entry for `cert` up to `until` when given
    /// (Dispatch wire 3.3).
    fn removed_with_closed_renewal(
        cert: &AppCert,
        distrust_from: u64,
        until: Option<u64>,
    ) -> IdentityDoc {
        use pubky_dispatch_core::records::{IdentityBody, Inbox, RemovedApp, RenewedCert};
        let key = IdentityKey::from_secret([6; 32]);
        let mut body = IdentityBody::first(
            key.public(),
            [4; 16],
            Inbox::new("https://dispatch.example", [7; 32]),
            Default::default(),
        );
        body.version = 2;
        body.removed.push(RemovedApp {
            app_id: cert.app_id(),
            distrust_from,
        });
        if let Some(until) = until {
            body.renewed.push(RenewedCert {
                app_id: cert.app_id(),
                cert: cert.hash(),
                until: Some(until),
            });
        }
        IdentityDoc::sign(&key, body).unwrap()
    }

    #[test]
    fn test_scopes_removed_app_write_before_closed_renewal_end_in_force() {
        let cert = valid(1);
        let until = cert.issued_at() + 1_000;
        let distrust_from = until + 1_000;
        let identity = removed_with_closed_renewal(&cert, distrust_from, Some(until));
        assert!(certificate_in_force_at_write(&identity, &cert, until - 1));
        // Without the kept entry, only `distrust_from` cuts the certificate off.
        let identity = removed_with_closed_renewal(&cert, distrust_from, None);
        assert!(certificate_in_force_at_write(&identity, &cert, until));
        assert!(certificate_in_force_at_write(
            &identity,
            &cert,
            distrust_from
        ));
    }

    #[test]
    fn test_scopes_removed_app_write_at_closed_renewal_end_refused() {
        let cert = valid(1);
        let until = cert.issued_at() + 1_000;
        let distrust_from = until + 1_000;
        let identity = removed_with_closed_renewal(&cert, distrust_from, Some(until));
        assert!(!certificate_in_force_at_write(&identity, &cert, until));
        // The cutoff holds even where `until` equals `distrust_from`.
        let identity = removed_with_closed_renewal(&cert, until, Some(until));
        assert!(!certificate_in_force_at_write(&identity, &cert, until));
        assert!(certificate_in_force_at_write(&identity, &cert, until - 1));
    }

    #[test]
    fn test_scopes_certificate_memo_verifies_a_certificate_once() {
        let cert = valid(1);
        let id = certificate_identity();
        let mut memo = CertificateMemo::default();
        for _ in 0..3 {
            assert_eq!(memo.verify(cert.signed(), &id).unwrap(), cert);
        }
        assert_eq!(memo.verifications(), 1);
        // Cleared, it verifies again.
        memo.clear();
        assert_eq!(memo.verify(cert.signed(), &id).unwrap(), cert);
        assert_eq!(memo.verifications(), 2);
    }

    #[test]
    fn test_scopes_certificate_memo_verifies_changed_bytes_again() {
        let (a, b) = (valid(1), valid(2));
        let id = certificate_identity();
        let mut memo = CertificateMemo::default();
        assert_eq!(memo.verify(a.signed(), &id).unwrap(), a);
        assert_eq!(memo.verify(b.signed(), &id).unwrap(), b);
        assert_eq!(memo.verifications(), 2);
        // The first one's body under the second's signature: verified again, refused, and
        // refused again at the next read, as a refusal is never kept.
        let forged = SignedDoc {
            body: a.signed().body.clone(),
            sig: b.signed().sig.clone(),
        };
        for n in 3..5 {
            assert!(memo.verify(&forged, &id).is_err());
            assert_eq!(memo.verifications(), n);
        }
        // The same signature over another body is verified again too.
        let forged = SignedDoc {
            body: b.signed().body.clone(),
            sig: a.signed().sig.clone(),
        };
        assert!(memo.verify(&forged, &id).is_err());
        assert_eq!(memo.verifications(), 5);
    }

    #[test]
    fn test_scopes_certificate_memo_verifies_another_identity_again() {
        let cert = valid(1);
        let mut memo = CertificateMemo::default();
        memo.verify(cert.signed(), &certificate_identity()).unwrap();
        let other = IdentityKey::from_secret([7; 32]).public();
        for n in 2..4 {
            assert!(memo.verify(cert.signed(), &other).is_err());
            assert_eq!(memo.verifications(), n);
        }
    }

    #[test]
    fn test_scopes_certificate_memo_starts_over_when_full() {
        let id = certificate_identity();
        let certs: Vec<AppCert> = (0..=CertificateMemo::CAP as u16).map(valid).collect();
        let mut memo = CertificateMemo::default();
        for cert in &certs[..CertificateMemo::CAP] {
            memo.verify(cert.signed(), &id).unwrap();
        }
        memo.verify(certs[0].signed(), &id).unwrap();
        assert_eq!(memo.verifications(), CertificateMemo::CAP as u64);
        // One more, past the cap: it starts over, and the first is verified again.
        memo.verify(certs[CertificateMemo::CAP].signed(), &id)
            .unwrap();
        assert!(memo.verified.len() <= CertificateMemo::CAP);
        memo.verify(certs[0].signed(), &id).unwrap();
        assert_eq!(memo.verifications(), CertificateMemo::CAP as u64 + 2);
    }

    const LISTS_READ: Permission = Permission::ListsRead;
    const ADD: Permission = Permission::ReplyAdd;

    #[test]
    fn test_scopes_classify_another_protocols_scopes() {
        for other in [
            "chat",
            "chat:room1",
            "future_scope",
            "a-b_c",
            "pay",
            "request:shop1",
        ] {
            assert_eq!(
                PaykitScope::classify(other),
                ScopeName::OtherProtocol,
                "{other}"
            );
        }
        // Paykit's own names with no meaning, and what isn't a scope, aren't another
        // protocol's.
        for not_other in [
            "paykit_pay:x",
            "paykit_allowance:x",
            "paykit_ext",
            "Chat",
            "chat:",
            "chat:a_b",
            "paykit_pay",
        ] {
            assert_ne!(
                PaykitScope::classify(not_other),
                ScopeName::OtherProtocol,
                "{not_other}"
            );
        }
        assert!(holds_other_protocol(&owned(&["paykit_pay", "chat"])));
        assert!(!holds_other_protocol(&owned(&[
            "paykit_pay",
            "paykit_pay:x",
            "paykit_ext"
        ])));
        assert!(holds_paykit_scope(&owned(&[
            "chat",
            "paykit_ext:paykit-cap"
        ])));
        assert!(!holds_paykit_scope(&owned(&[
            "chat",
            "paykit_pay:x",
            "paykit_ext"
        ])));
    }

    #[test]
    fn test_scopes_certificate_with_another_protocol_holding_paykit_permissions_accepted() {
        // A payee that also chats: Paykit's lists.read and reply.add, and the chat's
        // lists.manage.
        check_certificate(&cert(
            &PAYEE_AND_CHAT,
            &[LISTS_READ, Permission::ListsManage, ADD],
        ))
        .unwrap();
        // Exactly Paykit's list is still enough.
        check_certificate(&cert(&PAYEE_AND_CHAT, &[LISTS_READ, ADD])).unwrap();
    }

    #[test]
    fn test_scopes_certificate_with_another_protocol_missing_a_paykit_permission_refused() {
        let error = check_certificate(&cert(&PAYEE_AND_CHAT, &[LISTS_READ]))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("lack one that its Paykit scopes need"),
            "{error}"
        );
        // `claims.write`, which `paykit_pay` needs, is missing.
        let error = check_certificate(&cert(
            &["paykit_pay", "paykit_contacts", "chat"],
            &[Permission::ClaimsRead, LISTS_READ, ADD],
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("lack one that its Paykit scopes need"),
            "{error}"
        );
    }

    #[test]
    fn test_scopes_paykit_only_certificate_with_an_extra_permission_refused() {
        let extra = [Permission::ClaimsRead, LISTS_READ, ADD];
        let error = check_certificate(&cert(&PAYEE, &extra))
            .unwrap_err()
            .to_string();
        assert!(error.contains("exactly what"), "{error}");
        // `paykit_pay:x` and a plain `paykit_ext` are Paykit's names, not another protocol's: they
        // don't let the list hold more.
        assert!(check_certificate(&cert(
            &[
                "paykit_request",
                "paykit_settlements",
                "paykit_contacts",
                "paykit_pay:x"
            ],
            &extra
        ))
        .is_err());
        assert!(check_certificate(&cert(
            &[
                "paykit_request",
                "paykit_settlements",
                "paykit_contacts",
                "paykit_ext"
            ],
            &extra,
        ))
        .is_err());
        check_certificate(&cert(
            &[
                "paykit_request",
                "paykit_settlements",
                "paykit_contacts",
                "paykit_pay:x",
                "paykit_ext",
            ],
            &[LISTS_READ, ADD],
        ))
        .unwrap();
    }

    #[test]
    fn test_scopes_other_protocol_only_certificate_valid() {
        check_certificate(&cert(&["chat"], &[LISTS_READ])).unwrap();
        check_certificate(&cert(&["chat"], &[])).unwrap();
        assert!(!holds_paykit_scope(cert(&["chat"], &[LISTS_READ]).scopes()));
    }

    #[test]
    fn test_scopes_paykit_rules_hold_beside_another_protocol() {
        let mut labels: Vec<String> = (1..=9).map(|i| format!("paykit_request:shop{i}")).collect();
        labels.push("chat".into());
        let names: Vec<&str> = labels.iter().map(String::as_str).collect();
        let error = check_certificate(&cert(&names, &[LISTS_READ, ADD]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("more than 8 labelled"), "{error}");
        for (scopes, rule) in [
            (vec!["paykit_ext:paykit", "chat"], "malformed"),
            (vec!["paykit_ext:cap", "chat"], "malformed"),
            (
                vec!["paykit_allowance_execute", "paykit_allowance", "chat"],
                "requires paykit_allowance, paykit_pay and paykit_contacts",
            ),
            (
                vec![
                    "paykit_allowance_execute",
                    "paykit_allowance",
                    "paykit_pay",
                    "chat",
                ],
                "requires paykit_allowance, paykit_pay and paykit_contacts",
            ),
            (
                vec!["paykit_pay", "chat"],
                "paykit_pay requires paykit_contacts",
            ),
            (
                vec!["paykit_pay", "paykit_allowance", "chat"],
                "paykit_pay requires paykit_contacts",
            ),
            (
                vec!["paykit_manage_contacts", "chat"],
                "requires paykit_contacts",
            ),
        ] {
            let all = [
                Permission::ClaimsRead,
                Permission::ClaimsWrite,
                LISTS_READ,
                Permission::ListsManage,
                ADD,
            ];
            let error = check_certificate(&cert(&scopes, &all))
                .unwrap_err()
                .to_string();
            assert!(error.contains(rule), "{scopes:?}: {error}");
        }
        let mut exts: Vec<String> = (1..=9).map(|i| format!("paykit_ext:paykit-e{i}")).collect();
        exts.push("chat".into());
        assert!(check_scopes(&exts).is_err());
    }

    #[test]
    fn test_scopes_certificate_pay_without_contacts_refused() {
        // A paying app reads the deny list, so it never pays a counterparty the user
        // blocked (Paykit spec 3.1). `permissions` are exactly what the scopes need, so only
        // the rule refuses it.
        for scopes in [
            &["paykit_pay"][..],
            &["paykit_pay", "paykit_allowance"],
            &["paykit_pay", "paykit_request"],
        ] {
            let permissions = permissions_for(&owned(scopes));
            let error = check_certificate(&cert(scopes, &permissions))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("paykit_pay requires paykit_contacts"),
                "{scopes:?}: {error}"
            );
        }
    }

    #[test]
    fn test_scopes_certificate_pay_with_contacts_accepted() {
        for scopes in [
            &["paykit_pay", "paykit_contacts"][..],
            &["paykit_pay", "paykit_allowance", "paykit_contacts"],
            &[
                "paykit_pay",
                "paykit_request",
                "paykit_settlements",
                "paykit_contacts",
                "paykit_manage_contacts",
            ],
        ] {
            let permissions = permissions_for(&owned(scopes));
            assert!(permissions.contains(&LISTS_READ), "{scopes:?}");
            check_certificate(&cert(scopes, &permissions)).unwrap();
        }
    }

    #[test]
    fn test_scopes_bounds_count_only_paykit_scopes() {
        // Eight labels with the scope they require, eight extension scopes and other
        // protocols' scopes beside them: within Paykit's bounds, and the Dispatch's 32 in all.
        let mut scopes: Vec<String> = (1..=8).map(|i| format!("paykit_request:shop{i}")).collect();
        scopes.push(SETTLEMENTS.into());
        scopes.push(CONTACTS.into());
        scopes.extend((1..=8).map(|i| format!("paykit_ext:paykit-e{i}")));
        scopes.extend((1..=14).map(|i| format!("chat{i}")));
        assert_eq!(scopes.len(), 32);
        let names: Vec<&str> = scopes.iter().map(String::as_str).collect();
        check_certificate(&cert(&names, &[LISTS_READ, ADD])).unwrap();
        // One more is over the Dispatch's total, whoever's it is.
        let mut over = names.clone();
        over.push("chat15");
        assert!(dispatch_scopes::check_scopes(&owned(&over)).is_err());
    }

    #[test]
    fn test_label_and_prefix_syntax() {
        assert!(Label::parse("paykit").is_ok());
        assert!(Label::parse("shop1").is_ok());
        assert!(Label::parse(&"a".repeat(32)).is_ok());
        assert!(Label::parse(&"a".repeat(33)).is_err());
        assert!(matches!(Label::new("A"), Err(Error::Validation(_))));
    }

    #[test]
    fn test_scopes_extension_prefix_starts_with_paykit() {
        for good in [
            "paykit-cap",
            "paykit-x",
            "paykit--",
            "paykit-0-a",
            &format!("paykit-{}", "b".repeat(25)),
        ] {
            assert!(ExtensionPrefix::parse(good).is_ok(), "{good}");
            assert_eq!(
                PaykitScope::classify(&format!("paykit_ext:{good}")),
                ScopeName::Paykit(PaykitScope::Extension(
                    ExtensionPrefix::parse(good).unwrap()
                )),
                "{good}"
            );
        }
    }

    #[test]
    fn test_scopes_extension_prefix_without_paykit_refused() {
        // A prefix that doesn't start with `paykit-` could be another protocol's name, or
        // Paykit's own `paykit`, whose kinds are `paykit.<name>`.
        for bad in [
            "paykit",
            "paykit-",
            "cap",
            "a-b",
            "chat-x",
            "paykit_cap",
            "Paykit-cap",
            "paykit-Cap",
            "paykit-a_b",
            &format!("paykit-{}", "b".repeat(26)),
            "",
        ] {
            assert!(ExtensionPrefix::parse(bad).is_err(), "{bad}");
            assert_eq!(
                PaykitScope::classify(&format!("paykit_ext:{bad}")),
                ScopeName::Malformed,
                "{bad}"
            );
        }
        assert!(matches!(
            ExtensionPrefix::new("cap"),
            Err(Error::Validation(_))
        ));
    }

    #[test]
    fn test_scopes_root_paykit_names_are_paykits() {
        for root in [
            "paykit",
            "paykit_pay",
            "paykit_future",
            "paykit-x",
            "paykit__",
        ] {
            assert!(is_paykit_root(root), "{root}");
        }
        // Names of Paykit's roots that aren't its scopes are ignored: no permissions, no
        // keys, and not another protocol's, so they don't widen the permissions either.
        for unknown in [
            "paykit",
            "paykit_future",
            "paykit-x",
            "paykit:x",
            "paykit_pay:x",
            "paykit_ext",
        ] {
            assert_eq!(
                PaykitScope::classify(unknown),
                ScopeName::Unknown,
                "{unknown}"
            );
        }
        let scopes = owned(&[
            "paykit_request",
            "paykit_settlements",
            "paykit_contacts",
            "paykit",
            "paykit_future",
        ]);
        check_scopes(&scopes).unwrap();
        assert_eq!(
            names(&permissions_for(&scopes)),
            ["lists.read", "reply.add"],
            "{scopes:?}"
        );
        assert!(!holds_other_protocol(&scopes));
        assert!(check_requested_scopes(&owned(&["paykit_future"])).is_err());
    }

    #[test]
    fn test_scopes_root_other_names_are_another_protocols() {
        // Only `paykit`, and `paykit` followed by `_` or `-` and more, is Paykit's: `pay` and
        // `request` are another protocol's.
        for root in [
            "pay", "request", "ext", "paykitx", "paykit_", "paykit-", "chat",
        ] {
            assert!(!is_paykit_root(root), "{root}");
        }
        for other in [
            "pay",
            "request",
            "request:shop1",
            "ext:paykit-cap",
            "paykitx",
            "paykit_",
            "paykit-",
            "paykit_:x",
            "chat",
        ] {
            assert_eq!(
                PaykitScope::classify(other),
                ScopeName::OtherProtocol,
                "{other}"
            );
        }
        // Another protocol's `pay` grants nothing in Paykit and needs no Paykit permission.
        let scopes = owned(&["pay", "contacts"]);
        check_scopes(&scopes).unwrap();
        assert!(permissions_for(&scopes).is_empty());
        assert!(!holds_paykit_scope(&scopes));
    }

    #[test]
    fn test_scopes_reject_paykit_prune_in_v02() {
        // Paykit spec 3.1, 6: no v0.2 certificate or app request holds `paykit_prune`, and it
        // adds no permissions or scope keys.
        let prune = owned(&[PRUNE]);
        assert!(check_scopes(&prune).is_err());
        assert!(check_requested_scopes(&prune).is_err());
        assert!(permissions_for(&prune).is_empty());
        assert!(keyed_scopes(&prune).is_empty());
        assert!(!holds_paykit_scope(&prune));
        assert!(!holds_other_protocol(&prune));
        let with_pay = owned(&[PAY, CONTACTS, PRUNE]);
        assert!(check_scopes(&with_pay).is_err());
        assert!(check_requested_scopes(&with_pay).is_err());
        let with_other = owned(&["chat", PRUNE]);
        assert!(check_scopes(&with_other).is_err());
    }
}
