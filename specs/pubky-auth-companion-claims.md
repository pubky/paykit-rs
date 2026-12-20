# Pubky Auth Companion Claims

A companion claim is an application-defined, signed, encrypted payload sent
alongside one Pubky Auth approval. In simple terms, it lets an app say “approve
this identity and also give the server this extra account data” as one
fail-closed operation.

Paykit implements the common security and transport protocol. The integrating
application owns the claim name, capability scope, and unsigned payload schema.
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

Pubky Dispatch app approvals and renewals use the separate signer flow
below. The generic helper's unsigned payload, capability selection and
signup steps do not apply to them.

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

## Dispatch approvals over a 2,048-byte inbox

Use this transport only for a shared-secret `signin_grant` with one
`secret`, one `relay` and the exact pair
`x-pubky-dispatch-claim=pubky-dispatch.v1.approval`. Require an absolute
HTTP(S) inbox URL ending in `/inbox` or `/inbox/` that stores messages on
POST, retains them across GETs and supports DELETE and acknowledgment
status. Reject synchronous `/link` endpoints before delivery.

The signer must already have a Homeserver account. Before calling
`Signer::approve` or publishing `identity.json`, validate the full Pubky
`signin_grant` URL for the selected identity. If the URL names an expected
signer (`spk`), that identity must match. Separately check the signed app
request against the sign-in ([Dispatch wire 3.9]). The signer delivers
`identity.json` to the Dispatch and publishes it on the Homeserver before
releasing the approval. Encrypt the exact signed `ApprovedRequest::claim`
bytes once as above ([Dispatch wire 3.10]). Never append another signature.

### Sending

Send an encrypted body of at most 2,048 bytes on the original companion
channel in one message. For a larger body, use the following format. All
integers are unsigned and big-endian.

1. Let `size` be the encrypted body's byte length and `digest` its 32-byte
   BLAKE3 hash. Cut it into `count = ceil(size / 2048)` consecutive pieces.
   Only the last may be shorter. Each piece is the whole HTTP request body.
2. Post pieces with bounded concurrency. Post piece `i`, numbered from
   zero, to the same relay on channel
   `base64url_no_pad(BLAKE3(UTF8("pubky-dispatch.v1.approval.part|") || decoded_auth_secret || digest || i[2]))`.
3. After every piece succeeds, post the index on the original companion
   channel. Encrypt its 42 bytes with the same secretbox format and a fresh
   nonce. The plaintext contains `UTF8("PKA1")` at offsets `0..4`, `size`
   at `4..8`, `count` at `8..10` and `digest` at `10..42` (ends exclusive).

Before posting, check the encrypted size against the format limit of
1,048,576 bytes and the configured relay limits. A single message needs
two slots. A split body needs `count + 2` for pieces, index and grant.
The default `http-relay` 0.8.1 quota of 100 unacknowledged messages per
IPv4 address or IPv6 /56 fits at most 98 pieces (200,704 bytes). The full
format needs at least 514 free slots. The relay offers no reservation.
Other senders can share this quota.

Each message expires separately. Bound the time from first POST through
grant delivery, including suspension, leaving time to fetch the earliest
piece. For example, allow 60 seconds with the default 300-second retention
and post up to six pieces at once. Check the window again before granting.

Save the encrypted body with the pending request before posting. Before
retrying, reconcile the signer and check `Signer::approved` for the request
hash. Require the same `claim` and `caps` before reusing the saved body.
If the signer withholds or replaces the approval, stop without posting or
granting, discard the saved body and follow the pre-grant cleanup below.
An error checking the signer also stops delivery.

For a retry of the same approval, repost all pieces from those exact bytes,
including the original nonce, to refresh the same channels. A different
approval requires a fresh random nonce. Never derive it from the request
secret.

Only after successful companion delivery, grant exactly
`ApprovedRequest::caps` in request order, excluding declined paths. If
signer state can change during upload, repeat the same release check before
granting. Record the attempt durably before sending. If the outcome is
uncertain, check the requesting app and never retry the grant automatically.

On confirmed grant delivery, record success durably, call
`Signer::claim_delivered` for the request hash, then delete the pending
request and saved body. After a restart with confirmation recorded, finish
only that notification and cleanup. Never resend the approval or grant.

### If delivery stops

Exceeding the format limit is an invalid claim. Insufficient relay capacity
is a delivery error. If an upload fails, is cancelled or runs out of time,
stop without granting. Do not repeat an oversized POST (413) unchanged.
For quota or capacity errors (429 or 503), back off and honor `Retry-After`
when present. A retry before granting must refresh the whole companion
within a new window.

On final abandonment before any grant attempt, stop all retries. If no
other delivery can use these channels, the signer should make a bounded
best effort to DELETE the original message or index and any pieces it
attempted to post. A lost POST response can still mean a stored message.
Uncleared messages can occupy slots until expiry. Never clean up this way
when a grant may have gone out.

Relay failure leaves the published `identity.json` in place. A newly
listed app that never delivered its app record cannot renew. If delivery
is impossible, offer the user revocation of that app. Revocation retires
its App ID permanently. A new app request then needs fresh app keys.

### Reading and acknowledgment

Use one deadline for the original GET and all pieces. Limit the original
channel response to 2,048 bytes while reading. Reject bodies shorter than
40 bytes (24-byte nonce and 16-byte tag) before decrypting. Decrypt the
original message once. A signed claim is at least 64 bytes. For shorter
plaintext require the exact index length, `PKA1` prefix,
`2048 < size <= 1048576` and the count implied by the size.

Keep concurrent piece reads well below the relay's waiting limit (for
example six reads against the default 100 waits per client network).
Enforce each piece's expected length while streaming, including the
shorter last piece. Stop remaining reads on validation failure.
Concatenate in order, check the digest and decrypt the body as a signed
claim. Never interpret the result as another index.

An absent message holds a waiting slot until the long poll ends (default
25 seconds). HTTP 408 ends this read as pending. After an index arrives,
a piece that times out may be missing or expired. Back off on 429 or 503
and honor `Retry-After`. Stop at the deadline. Retrying a read can recover
stored messages after interruption but cannot recreate expired pieces.

The one-shot rules in the [SDK](paykit-sdk.md#pubkysessionprovider) and
[bindings](paykit-sdk-bindings.md#pubky-session-binding-shape) apply to
the grant. Securely save the complete pending auth state, including the
client proof-of-possession key, before handoff. The sign-in listener tries
to acknowledge the grant as soon as it reads it. Save the authenticated
session or usable credential and issuer immediately. Delete pending auth
state on completion, expiry or abandonment. Losing a consumed grant before
saving a usable session or credential requires a new auth request.

Keep the Dispatch companion link separately in protected storage. Reads
leave the single message, index and pieces available until acknowledgment
or expiry. A restart can use that link to retry the companion read or
acknowledgment. It cannot restore a consumed grant. Never request another
grant to retrieve pieces. Delete the link after acknowledgment, expiry
or abandonment.

Missing, expired or mixed pieces cannot complete the app approval or
renewal. Verify the signature with the authenticated issuer and check
the original request and approval under [Dispatch wire 3.10]. Only after
durable acceptance, acknowledge the single message or, for a split body,
the pieces first and the original channel last. DELETE returning 404 counts
as already gone. Retry a failed acknowledgment separately with a bounded
wait, without undoing acceptance or repeating installation.

[Dispatch wire 3.9]: https://github.com/pubky/pubky-dispatch/blob/9914f7c26195144c67d64940427d82adcdfcb811/spec/wire-format.md#39-app-request
[Dispatch wire 3.10]: https://github.com/pubky/pubky-dispatch/blob/9914f7c26195144c67d64940427d82adcdfcb811/spec/wire-format.md#310-approval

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
