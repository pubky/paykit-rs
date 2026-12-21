# Pubky Auth Companion Claims

A companion claim is an application-defined, signed, encrypted payload sent
alongside one Pubky Auth approval. In simple terms, it lets an app say “approve
this identity and also give the server this extra account data” as one
fail-closed operation.

For generic claims, Paykit implements the signing and transport rules.
The integrating application owns the claim name, capability scope, and
unsigned payload schema.
This keeps application-specific formats out of Paykit without requiring Swift
or Kotlin code to implement channel derivation, signatures, nonces, encryption,
or relay delivery.

## Inputs

The generic helper `approve_auth_with_companion_claim` accepts:

- a sign-in-grant or signup-grant `pubkyauth://` URL
- the exact expected Pubky capability text
- the approving Pubky local identity key
- a `PubkyAuthCompanionClaim` containing:
  - `query_parameter`: the URL parameter announcing the claim
  - `claim_type`: the value required for that parameter
  - `unsigned_payload`: application-serialized bytes

The two identifiers must be non-empty ASCII protocol tokens containing only
letters, digits, hyphens, underscores, and dots. The SDK does not interpret or
validate the application's payload schema.

The URL must contain exactly one query pair matching the supplied identifiers,
for example:

```text
x-example-claim=account-export-v1
```

The request capabilities must exactly match `expected_capabilities`, and its
client ID must match the stable app-owned client ID of the session bootstrap.
The URL must also contain one valid 32-byte base64url-no-pad `secret` and one
absolute HTTP(S) `relay` URL. Duplicate, missing, empty, or mismatched values
are invalid.

Pubky Dispatch app approvals and renewals delivered through a Pubky Auth
inbox use the separate signer flow below. The generic helper's unsigned
payload, capability selection and signup steps do not apply to them.

## Request-Bound Signature

Paykit appends a 64-byte Ed25519 signature from the approving Pubky identity to
the application's unsigned payload. The signature input is:

```text
UTF8(query_parameter || "|" || claim_type || "|")
|| SHA256(decoded_auth_secret)
|| unsigned_payload
```

The signed plaintext is therefore:

```text
unsigned_payload || ed25519_signature[64]
```

The recipient verifies the signature with the issuer Pubky public key from the
grant. This binds the payload to the approving identity, the claim
protocol, and the individual auth request. Learning only the auth/relay secret
does not allow a third party to substitute a different signed payload.

## Relay Channel And Encryption

The companion relay channel identifier is:

```text
base64url_no_pad(
    BLAKE3(UTF8(claim_type) || UTF8("|") || decoded_auth_secret)
)
```

The signed plaintext is encrypted with XSalsa20-Poly1305 secretbox using the
decoded auth secret as its 32-byte key and a fresh random 24-byte nonce. The
relay body is:

```text
nonce[24] || secretbox_ciphertext_and_tag
```

Paykit posts that body through Pubky's HTTP relay inbox implementation using
the claim-specific channel identifier.

## Dispatch app approvals

For enrollment or renewal through a Pubky Auth inbox, use the
[Dispatch app request][request], [signed approval][approval] and
[inbox delivery rules][inbox]. Self-enrollment and renewals over the
Dispatch feed do not use this inbox.

The Dispatch client provides the inbox operations. The host handles
consent, signer state, grant issuance, storage and retries. Never send a
signed approval through the generic helper or sign it again.

Before handoff, securely persist the complete pending auth state, including
the client's proof-of-possession key. Save the approval link separately
in protected storage so it survives grant completion and app restarts.

The [SDK](paykit-sdk.md#pubkysessionprovider) and
[bindings](paykit-sdk-bindings.md#pubky-session-binding-shape) treat the
grant as one-shot. Save the authenticated issuer and usable session or
credential immediately. Delete pending auth state on grant completion,
expiry or abandonment. Losing a consumed grant before saving the session
or credential requires a new sign-in. Missing pieces do not. Read them
again with the saved link while the relay retains them.

For every enrollment or renewal delivered through this inbox, each app
must verify the signed claim against the authenticated issuer and original
request. Check the certificate, scopes and permissions under
[Paykit spec 3.2](v0.2/spec.md#32-dispatch-permissions). Durably accept
the approval before acknowledging it.

For initial wallet enrollment, use the signed request from
`WalletEnrollment::prepare_enrollment` with the original sign-in. Pass
the same enrollment reference, authenticated identity and signed claim
to `WalletEnrollment::accept_approval`. Renewals and other apps use their
own acceptance path.

For each inbox delivery, the host records acceptance and the Dispatch
receipt (`Delivery.receipt`) together in one protected, durable write
bound to the original request and link. Only then start acknowledgment.
If the wallet stops after `accept_approval` but before this write, it can
reread the retained message and repeat that call with the same inputs.
Losing the receipt does not undo acceptance. If an app cannot finish
joining because the inbox messages expired before acceptance, offer
revocation and use fresh app keys for a new enrollment.

After a deletion, the link alone may no longer recover the receipt. If
acknowledgment fails, save the updated receipt and earliest retry time
together. Honor that time across restarts and retry only acknowledgment.
Never repeat installation, enrollment, renewal or the grant for cleanup.
Delete the link and receipt after acknowledgment, expiry or abandonment.

[request]: https://github.com/pubky/pubky-dispatch/blob/e913b6b966f60dd1a4451e995ac10ac4df4b11ad/spec/wire-format.md#39-app-request
[approval]: https://github.com/pubky/pubky-dispatch/blob/e913b6b966f60dd1a4451e995ac10ac4df4b11ad/spec/wire-format.md#310-approval
[inbox]: https://github.com/pubky/pubky-dispatch/blob/e913b6b966f60dd1a4451e995ac10ac4df4b11ad/spec/wire-format.md#3101-delivery-over-a-pubky-auth-inbox

## Approval Ordering And Errors

For the generic helper, the SDK performs these steps in order:

1. Validate the claim identifiers, auth URL, claim type, capability, secret,
   and relay.
2. For a signup-grant URL, look up the approving identity's homeserver
   record. Refuse the request unless the record names the requested
   homeserver, or no record is found on the network or in its caches.
3. Sign the application-provided unsigned payload for this auth request.
4. Encrypt and deliver the signed claim to its derived relay channel.
5. Only after successful claim delivery, approve the Pubky grant. An identity
   for which step 2 found no record is first signed up on the requested
   homeserver.

The requester chooses the homeserver named by a signup-grant URL, so approval
never moves an identity whose homeserver record PKARR still holds. A request
refused in step 2 is reported as an invalid-auth-URL error and receives neither
the claim nor the grant. That includes a lookup that fails and a record that no
longer resolves but is still cached, both of which can succeed on a later
attempt. When the identity already publishes the requested homeserver, the
grant is approved without signing up or republishing. The approve helper
paragraph in [`paykit-sdk.md`](paykit-sdk.md) states the full rules.

The grant is never delivered when claim validation, the signup homeserver
check, encryption, or relay delivery fails. If grant authorization fails,
including a signup that the requested homeserver rejects, the companion claim
may already be present on the relay, but it is not authorization by itself.

Callers receive distinct invalid-auth-URL, invalid-claim, encryption,
relay-delivery, and grant-authorization errors. Platform adapters may also
report an invalid local identity key before entering the protocol operation.

For both flows, auth URLs, decoded secrets, local Pubky secret keys, signed
claims, plaintext payloads, derived channel IDs and full relay channel URLs
are sensitive and must stay out of logs and error messages. Suppress or
redact dependency diagnostics too, including relay URLs logged by the Pubky
SDK. Configure network deadlines on the Pubky client within the delivery
window.

## Bitkit Watch-Only Account Example

Bitkit supplies these application-owned values:

```text
query_parameter = "x-bitkit-claim"
claim_type = "watch-only-account-v1"
expected_capabilities = "/pub/paykit/:rw"
```

For version 1, Bitkit serializes `unsigned_payload` as:

| Offset | Length | Value |
| ---: | ---: | --- |
| 0 | 1 | Protocol version (`1`) |
| 1 | 4 | BIP account index, unsigned big-endian |
| 5 | 1 | Address type (`0` = BIP84 native SegWit/P2WPKH) |
| 6 | 78 | Serialized account extended public key |

Paykit treats those 84 bytes as opaque application data, appends the
request-bound signature, and performs the shared transport protocol above.
Bitkit remains responsible for its version, BIP index, address type, and xpub
validation rules.
