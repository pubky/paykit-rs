package com.synonym.paykit.tests

import com.synonym.paykit.*

// The generated Kotlin calls for the one-time payer's calls, on the wallet `driveConsumers` enrolled.
internal suspend fun checkPayer(fixture: CheckoutFixture, wallet: NativeWallet) {
    check(wallet.identity().contentEquals(fixture.identity()))
    checkPayWithoutRequest(fixture, wallet)
}

// A payment without a request to the shop's public endpoints, which it doesn't publish, is
// refused before anything is paid (Paykit spec 4, 8.4). A payment to its list is left to the
// Rust tests: with no list shared it asks the shop for one, which the later groups would see.
internal suspend fun checkPayWithoutRequest(fixture: CheckoutFixture, wallet: NativeWallet) {
    wallet.finishReceive()
    val payee = fixture.payee()
    val amount = Amount(asset = "btc", value = "0.001")
    val before = wallet.payments().size
    try {
        wallet.payWithoutRequest(ByteArray(31), amount, PaymentOptions(null, null, false, false, emptyList()))
        error("paid a malformed payee")
    } catch (error: WalletException.InvalidInput) {
        check(error.field == "payee identity")
    }
    try {
        wallet.payWithoutRequest(payee, amount, PaymentOptions(null, ByteArray(15), false, false, emptyList()))
        error("paid a malformed list app")
    } catch (error: WalletException.InvalidInput) {
        check(error.field == "list app")
    }
    check(wallet.payeePublicEndpoints(payee, false).endpoints.isEmpty())
    val chosen = PaymentOptions("btc-lightning-bolt11", null, true, false, emptyList())
    val unpublished = wallet.payWithoutRequest(payee, amount, chosen)
    ((unpublished.decision as PaymentDecision.Error).error as WalletException.NotSent).failure.use {
        check(it.code() == "no_destination")
    }
    check(wallet.payments().size == before)
}
