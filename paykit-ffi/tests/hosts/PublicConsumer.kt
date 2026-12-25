package com.synonym.paykit.tests

import com.synonym.paykit.*

// The payer's public Payment Endpoints and outbox (Paykit spec 4, Dispatch spec 11).
internal suspend fun checkPublic(fixture: CheckoutFixture, wallet: NativeWallet) {
    check(wallet.ownPublicEndpoints().isEmpty())
    val endpoint = PublicEndpoint(identifier = "btc-lightning-bolt11", payload = "lnbc1public")

    check(wallet.setPublicEndpoint(endpoint.identifier, endpoint.payload) is PublicationState.Published)
    check(wallet.ownPublicEndpoints() == listOf(endpoint))
    check(wallet.ownPublicEndpoints() == listOf(endpoint))
    check(wallet.removePublicEndpoint(endpoint.identifier) is PublicationState.Published)
    check(wallet.ownPublicEndpoints().isEmpty())
    check(wallet.setPublicEndpoints(emptyList(), fixture.nowMs()) is PublicationState.Published)
    check(wallet.updateOwnRecord() is PublicationState.Published)
    check(wallet.ownPublicEndpoints().isEmpty())
    wallet.flush()
    check(wallet.messageDelivery("00000000-0000-4000-8000-000000000000") == null)
    check(wallet.messageDeliveryAfterTry("00000000-0000-4000-8000-000000000000") == null)

    // A statement under the host's own label (Dispatch spec 13.2). The certificate is its signed
    // document bytes: the body and the signature, each after its length (Dispatch wire 2.2).
    val signed = wallet.signStatement("example/v1/link", listOf(ByteArray(32)))
    val certificate = java.nio.ByteBuffer.wrap(signed.certificate)
    val body = certificate.getInt()
    check(signed.signature.size == 64 && body > 0 && signed.certificate.size == body + 72)
    check(certificate.getInt(body + 4) == 64)
    try {
        wallet.signStatement("paykit/v1/link", emptyList())
        error("signed under a reserved label")
    } catch (error: WalletException.InvalidInput) {
        check(error.field == "label")
    }
}
