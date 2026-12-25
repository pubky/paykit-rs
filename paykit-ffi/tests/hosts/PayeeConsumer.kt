package com.synonym.paykit.tests

import com.synonym.paykit.*
import java.util.Base64
import java.util.UUID

// Read the payee's records and check refusals on the enrolled wallet (Paykit spec 6, 8.1, 9).
internal suspend fun checkPayee(fixture: CheckoutFixture, wallet: NativeWallet) {
    // Payee reads wait for the wallet's first full read (Paykit spec 6).
    wallet.finishReceive()
    val peer = fixture.payee()
    val draft = RequestDraft(
        amount = Amount("btc", "7"),
        destination = RequestDestination.Endpoints(listOf(ListEndpoint("btc-lightning-bolt11", "lnbc1checkout"))),
        paymentReference = "checkout-7",
        metadataJson = """{"tax":1.25}""".toByteArray(),
    )
    suspend fun notSent(call: suspend () -> Unit) {
        try {
            call()
            error("invalid message was sent")
        } catch (error: WalletException.NotSent) {
            error.failure.use { check(it.code() == "invalid_input") }
        }
    }
    notSent { wallet.sendRequest(peer, draft.copy(acceptedEndpointIdentifiers = listOf("btc-onchain"))) }
    notSent { wallet.requestResend(peer, ResendSelection()) }

    suspend fun missing(call: suspend () -> Unit) {
        try {
            call()
            error("found a proof for an absent record")
        } catch (error: WalletException.Permanent) {
            error.failure.use { check(it.code() == "not_found") }
        }
    }
    val absent = ByteArray(32)
    missing { wallet.verifyPayment(absent) }
    missing { wallet.confirmPayment(absent, ReceiptDetails(storeOnly = true)) }
    val listed = wallet.payeeActivity()
    check(listed.leftOut == 0uL && listed.entries.none { it.record.contentEquals(absent) })
    check(wallet.retainedPayeeReceipts().none { it.record.contentEquals(absent) })

    // Sending and cancelling leave signed history. Give those calls their own checkout (Paykit spec 8.1).
    val store = EnrollmentStore()
    // The shop pays through this method, which settles at once and verifies its own proofs.
    val method = SettlesEach()
    val config = WalletConfig(publishesRecord = true)
    enrolledTestCheckout(store, method, testDeclaration, testEndpoints, config).use { checkout ->
        method.clock = { checkout.nowMs() }
        val reference = ByteArray(16) { 31 }
        val secret = ByteArray(32) { 9 }
        val info = WalletEnrollment(store).use { owner ->
            val scopes = WalletScopes(pay = true, request = true, contacts = true, manageContacts = true,
                extensions = listOf("paykit-cap"))
            val enrolled = owner.beginEnrollment(reference, scopes)
            val original = owner.prepareEnrollment(reference, "wallet.example", ByteArray(32) { 8 },
                enrolled.capabilities, secret, scopes)
            owner.acceptApproval(reference, checkout.identity(), checkout.approve(original.signedRequest, secret))
            enrolled
        }
        checkout.host().use { host ->
            host.completeEnrollment(reference).use { seller ->
                try {
                    seller.payeeActivity()
                    error("read activity before the first listing")
                } catch (error: WalletException.RetryLater) {
                    error.failure.use { check(it.code() == "records_not_listed") }
                }
                seller.finishReceive()
                checkSentRequest(checkout, seller, draft)
                checkPayContact(checkout, seller, method)
                seller.shutdown()
            }

            // An unreadable retained receipt fails the entire list (Paykit spec 6).
            // The store's namespace names the app as the app's record does, the first capability.
            val app = info.capabilities.substringBefore(".json").substringAfterLast('/')
            val encoder = Base64.getEncoder()
            val key = encoder.encodeToString("p/paykit/rc/unreadable".toByteArray())
            val value = encoder.encodeToString("{}".toByteArray())
            store.reopen("client/$app", listOf("$key $value"))
            host.load(info.appId).use { seller ->
                try {
                    seller.retainedPayeeReceipts()
                    error("returned a partial receipt list")
                } catch (error: WalletException.Storage) {
                    check(error.failure is StorageException.Corrupt)
                }
                seller.shutdown()
            }
        }
        checkout.finish()
    }
}

private suspend fun checkSentRequest(fixture: CheckoutFixture, wallet: NativeWallet, draft: RequestDraft) {
    val peer = fixture.payee()
    val sent = wallet.sendRequest(peer, draft)
    val id = checkNotNull(sent.request)
    check(id.payee.contentEquals(fixture.identity()) && id.requestHash.size == 32)
    check(UUID.fromString(sent.msgId).version() == 4)
    // The call answered before the message's try, and this one waits for it.
    check(sent.delivery == MessageDelivery.Queued(tries = 0uL, lastError = null))
    val delivery = wallet.messageDeliveryAfterTry(sent.msgId)
    check(delivery is MessageDelivery.Accepted && wallet.messageDelivery(sent.msgId) == delivery)
    val row = wallet.payeeActivity().entries.single { it.requestHash?.contentEquals(id.requestHash) == true }
    check(row.record.size == 32 && row.payer.contentEquals(peer) && row.amount == draft.amount)
    check(row.status == PayeeStatus.REQUESTED && row.attemptId == null && row.label == null)
    check(!row.divergent && !row.recurring && row.periods.isEmpty())

    val cancellation = wallet.cancelSentRequest(row.record, "withdrawn")
    check(UUID.fromString(cancellation).version() == 4 && cancellation != sent.msgId)
    val stopped = wallet.payeeActivity().entries.single { it.record.contentEquals(row.record) }
    check(stopped.status == PayeeStatus.CANCELLED && stopped.stoppedBy == StoppedBy.PAYEE)
    try {
        wallet.cancelSentRequest(row.record, null)
        error("cancelled a request twice")
    } catch (error: WalletException.Permanent) {
        error.failure.use { check(it.code() == "cancelled") }
    }
    val resend = wallet.requestResend(peer, ResendSelection(
        acceptedFromMs = fixture.nowMs(), acceptedUntilMs = fixture.nowMs(), requestHashes = listOf(id.requestHash),
    ))
    check(UUID.fromString(resend).version() == 4 && resend != cancellation)
    wallet.flush()
    check(wallet.messageDelivery(resend) is MessageDelivery.Accepted)

    // The shop pays a second request; the wallet verifies the proof and issues its receipt (Paykit spec 8.1).
    wallet.allowConnect(peer)
    val second = wallet.sendRequest(peer, draft)
    val paid = checkNotNull(second.request)
    wallet.messageDeliveryAfterTry(second.msgId)
    fixture.payRequest(paid)
    wallet.finishReceive()
    val proven = wallet.payeeActivity().entries.single { it.requestHash?.contentEquals(paid.requestHash) == true }
    check(proven.status == PayeeStatus.PROOF_RECEIVED && proven.attemptId != null)
    check(wallet.verifyPayment(proven.record) != null)
    val receipt = checkNotNull(wallet.confirmPayment(proven.record, null))
    check(UUID.fromString(receipt).version() == 4)
    check(wallet.confirmPayment(proven.record, null) == receipt)
    check(wallet.payeeActivity().entries.single { it.record.contentEquals(proven.record) }.status == PayeeStatus.RECEIPTED)

    // The shop pays the first period of a recurring request. The period's own record key verifies
    // and confirms it (Paykit spec 8.2).
    val start = fixture.nowMs()
    val rule = Recurrence(every = 1uL, unit = RecurrenceUnit.DAY, anchor = start, startsAt = start, endsAt = null)
    val third = wallet.sendRequest(peer, draft.copy(recurrence = rule))
    val recurring = checkNotNull(third.request)
    wallet.messageDeliveryAfterTry(third.msgId)
    val period = BillingPeriod(startsAt = start, endsAt = start + 86_400_000uL)
    fixture.payPeriod(recurring, period)
    wallet.finishReceive()
    suspend fun subscription() = wallet.payeeActivity().entries.single { it.requestHash?.contentEquals(recurring.requestHash) == true }
    val accepted = subscription()
    check(accepted.recurring && accepted.status == PayeeStatus.ACCEPTED)
    val held = accepted.periods.single()
    check(held.paid && !held.credited && held.receipt == null && held.billingPeriod == period)
    check(held.record.size == 32 && !held.record.contentEquals(accepted.record))
    check(wallet.verifyPayment(held.record) != null)
    val periodReceipt = checkNotNull(wallet.confirmPayment(held.record, null))
    val credited = subscription().periods.single()
    check(credited.credited && credited.receipt?.messageId == periodReceipt && credited.receipt?.period == period)
}

// A payment to a contact without a request: the review lists the shop's public endpoint, and only
// the payload and amount shown are paid (Paykit spec 8.1, 8.4).
private suspend fun checkPayContact(fixture: CheckoutFixture, wallet: NativeWallet, method: SettlesEach) {
    fixture.publishCheckoutEndpoint()
    val payee = fixture.payee()
    val amount = Amount("btc", "0.001")
    val options = PaymentOptions(null, null, true, false, emptyList())
    val destination = wallet.contactDestinationPreview(payee, amount, options).single()
    check(destination.identifier == "btc-lightning-bolt11" && destination.payload == "lnbc1checkout")
    check(destination.amount == amount && destination.confirmations.isEmpty())
    val approved = options.copy(endpoint = destination.identifier, listApp = destination.appId,
        expectedPayloadHash = destination.payloadHash, expectedAmount = destination.amount)
    val handed = method.handed.size
    val other = wallet.payWithoutRequest(payee, amount, approved.copy(expectedPayloadHash = ByteArray(32)))
    ((other.decision as PaymentDecision.Error).error as WalletException.NeedsUser).failure.use {
        check(it.code() == "public_endpoint_changed")
    }
    check(method.handed.size == handed)
    val paid = wallet.payWithoutRequest(payee, amount, approved)
    check((paid.decision as PaymentDecision.Outcome).outcome is PaymentOutcome.Paid)
    check(paid.publicFailures.isEmpty())
    check(method.handed.drop(handed) == listOf(destination.payload))
}

/// A method that settles each payment at once, in memory, and verifies its own proofs.
private class SettlesEach : ReceiptReader() {
    @Volatile var clock: (() -> ULong)? = null
    private val paid = java.util.concurrent.ConcurrentHashMap<String, ULong>()
    /// The payload of each payment handed to `pay`.
    val handed = java.util.concurrent.CopyOnWriteArrayList<String>()
    private fun evidence(attempt: String) = """{"settlement":"$attempt"}""".toByteArray()
    override suspend fun pay(payment: MethodPayment): MethodOutcome {
        handed.add(payment.payload)
        paid.putIfAbsent(payment.attemptId, checkNotNull(clock)())
        return MethodOutcome.Paid(evidence(payment.attemptId), null)
    }
    override suspend fun payment(attemptId: String): MethodOutcome? =
        if (paid.containsKey(attemptId)) MethodOutcome.Paid(evidence(attemptId), null) else null
    override suspend fun verify(proof: MethodProof): ULong? =
        paid[proof.attemptId]?.takeIf { proof.proofJson.contentEquals(evidence(proof.attemptId)) }
    override fun settlementId(endpoint: String, proofJson: ByteArray): ByteArray? =
        paid.keys.firstOrNull { proofJson.contentEquals(evidence(it)) }?.toByteArray()
}
