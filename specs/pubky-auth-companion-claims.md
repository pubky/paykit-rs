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

`approve_auth_with_companion_claim` accepts:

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

For a Dispatch approval (Dispatch wire 3.10), sign and encrypt the whole
approval as above. Send bodies up to and including 2,048 bytes in one
message. For larger encrypted bodies, use these steps. All integers are
unsigned and big-endian. Other companion claims are unchanged.

1. Let `size` be the encrypted body's byte length, at most 1,048,576
   (the auth inbox reader's limit). Let `digest` be its 32-byte BLAKE3 hash.
   Cut the bytes into `count = ceil(size / 2048)` consecutive pieces. Only
   the last may be shorter. Each piece is the whole HTTP request body.
2. Post piece `i`, numbered from zero, on its own channel at the same relay.
   The channel ID is
   `base64url_no_pad(BLAKE3(UTF8("pubky-dispatch.v1.approval.part|") || decoded_auth_secret || digest || i[2]))`.
3. After every piece succeeds, post the index on the original companion
   channel. Encrypt `UTF8("PKA1") || size[4] || count[2] || digest` with the
   same secretbox format and a fresh nonce. These 42 plaintext bytes are
   shorter than any signed claim. Only grant access after this post succeeds.

The client decrypts the companion message. For an index, require the exact
length and tag, `2048 < size <= 1048576`, and the count implied by the size.
Fetch the pieces in parallel with bounded concurrency and one overall
deadline. Require each expected length, concatenate in order, check the
digest and decrypt the original body. Never treat a piece or index as a
claim. Verify the original signature and approval under Dispatch wire 3.10
before accepting it.

Reads leave all messages on the relay. Retry missing pieces against the
same index while available. A restart can reread them from the saved request.
Never request another grant to retrieve pieces. Missing, expired or mixed
pieces cannot complete enrollment. Only after durable acceptance, acknowledge
the pieces first and the original channel last. Retrying acknowledgment is
safe when some or all of the messages have already gone.

## Approval Ordering And Errors

The SDK performs these steps in order:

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

Auth URLs, decoded secrets, local Pubky secret keys, signed claims, and
plaintext payloads are sensitive and must not appear in normal logs or error
messages. Network deadlines remain the caller's Pubky client configuration
responsibility.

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
