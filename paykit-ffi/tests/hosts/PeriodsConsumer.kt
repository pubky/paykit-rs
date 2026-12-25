package com.synonym.paykit.tests

import com.synonym.paykit.*

// A wallet with no recurring request can list its subscriptions (Paykit spec 8.2).
internal suspend fun checkPeriods(fixture: CheckoutFixture, wallet: NativeWallet, method: CheckoutMethod) {
    // Payer reads wait for the wallet's first full read (Paykit spec 6).
    wallet.finishReceive()
    check(wallet.recurringRequests().entries.isEmpty())
    val key = ByteArray(32)
    val missing = RequestId(payee = fixture.payee(), requestHash = key)
    val period = BillingPeriod(startsAt = 0uL, endsAt = fixture.nowMs())
    val details = PeriodDetails(
        billingPeriod = period,
        paymentEndpoints = listOf(ListEndpoint("btc-lightning-bolt11", "lnbc1period")),
        rates = null, expiresAtMs = period.endsAt,
    )
    suspend fun missingRecord(call: suspend () -> Any) {
        try {
            call()
            error("sent a message for a missing record")
        } catch (error: WalletException.Permanent) {
            error.failure.use { check(it.code() == "not_found") }
        }
    }
    missingRecord { wallet.sendPeriodDetails(key, details) }
    missingRecord { wallet.acceptSubscription(missing, null) }
    missingRecord { wallet.acceptSubscription(missing, AcceptOptions(null, null)) }
    missingRecord { wallet.acceptSubscriptionUnderAllowance(missing, key) }

    fun refused(result: PaymentResult) {
        check(result.publicFailures.isEmpty())
        val decision = result.decision as PaymentDecision.Error
        (decision.error as WalletException.Permanent).failure.use { check(it.code() == "not_found") }
    }
    refused(wallet.payPeriod(missing, period, PaymentOptions(null, null, false, false, emptyList())))
    refused(wallet.payPeriodAutomatically(missing, period, PeriodPriceChoice.RequestedAmount))
    refused(wallet.payPeriodUnderAllowance(missing, period, null))

    // Reading a restored copy before its first listing leaves the active wallet alone (Dispatch spec 12.4).
    fixture.hostForStore(EnrollmentStore()).use { host ->
        host.restore(wallet.appId(), wallet.backup()).use { restored ->
            try {
                restored.recurringRequests()
                error("listed recurring requests before the restored records were read")
            } catch (error: WalletException.RetryLater) {
                error.failure.use { check(it.code() == "records_not_listed") }
            } finally {
                restored.shutdown()
            }
        }
    }

    // The shop's recurring checkout is listed, accepted once, its first period paid, and cancelled
    // (Paykit spec 8.2).
    val id = fixture.sendRecurringCheckout()
    wallet.finishReceive()
    val listed = wallet.recurringRequests().entries.single { it.id.requestHash.contentEquals(id.requestHash) }
    check(listed.status == RecurringRequestStatus.OPEN && listed.amount == Amount("btc", "7"))
    check(listed.recurrence.every == 1uL && listed.recurrence.unit == RecurrenceUnit.DAY && listed.periods.isEmpty())
    check(listed.paymentReference == "checkout-7" && listed.record.size == 32 && !listed.manualOnly)
    // The host names the daily Billing Periods from the recurrence, anchored at its start (Paykit wire 4.4).
    val recurrence = listed.recurrence
    val first = checkNotNull(billingPeriodAt(recurrence, recurrence.startsAt)) { "missing first period" }
    check(first.startsAt == recurrence.startsAt && first.endsAt == recurrence.startsAt + 86_400_000uL)
    check(billingPeriodAt(recurrence, first.endsAt)?.startsAt == first.endsAt)
    // The first period has no previous one; it may start at 0, so check before stepping back.
    if (first.startsAt > 0uL) check(billingPeriodAt(recurrence, first.startsAt - 1uL) == null)
    try {
        billingPeriodAt(recurrence.copy(every = 0uL), recurrence.startsAt)
        error("named a period of an invalid recurrence")
    } catch (error: WalletException.InvalidInput) {
        check(error.field == "recurrence")
    }
    val acceptance = wallet.acceptSubscription(id, null)
    check(java.util.UUID.fromString(acceptance.msgId).version() == 4)
    check(acceptance.delivery == MessageDelivery.Queued(tries = 0uL, lastError = null))
    check(wallet.messageDeliveryAfterTry(acceptance.msgId) is MessageDelivery.Accepted)
    check(wallet.recurringRequests().entries.single { it.id.requestHash.contentEquals(id.requestHash) }.status ==
        RecurringRequestStatus.SUBSCRIBED)
    try {
        wallet.acceptSubscription(id, null)
        error("accepted a subscription twice")
    } catch (error: WalletException.Permanent) {
        error.failure.use { check(it.code() == "subscribed") }
    }
    checkPeriodPayment(wallet, id, first, method)
    wallet.cancelRequest(id, "test subscription")
    check(wallet.recurringRequests().entries.single { it.id.requestHash.contentEquals(id.requestHash) }.status ==
        RecurringRequestStatus.CANCELLED)
}

// The first period's approval screen, and the payment of only what it showed (Paykit spec 8.1, 8.2).
private suspend fun checkPeriodPayment(wallet: NativeWallet, id: RequestId, period: BillingPeriod, method: CheckoutMethod) {
    wallet.finishReceive()
    val options = PaymentOptions(null, null, false, false, emptyList())
    val calls = method.calls.get()
    val destination = wallet.periodDestinationPreview(id, period, options).single()
    check(destination.identifier == "btc-lightning-bolt11" && destination.payload == "lnbc1checkout")
    check(destination.amount == Amount("btc", "7") && destination.confirmations.isEmpty())
    val approved = options.copy(endpoint = destination.identifier, listApp = destination.appId,
        expectedPayloadHash = destination.payloadHash, expectedAmount = destination.amount)
    val other = wallet.payPeriod(id, period, approved.copy(expectedPayloadHash = ByteArray(32)))
    ((other.decision as PaymentDecision.Error).error as WalletException.NeedsUser).failure.use {
        check(it.code() == "destination_changed")
    }
    check(method.calls.get() == calls)
    method.release.complete(Unit)
    val paid = wallet.payPeriod(id, period, approved)
    check((paid.decision as PaymentDecision.Outcome).outcome is PaymentOutcome.Paid)
    check(method.calls.get() == calls + 1)
    // The next period is shown before it starts only for a user who chose to pay it early.
    val next = BillingPeriod(period.endsAt, period.endsAt + 86_400_000uL)
    try {
        wallet.periodDestinationPreview(id, next, options)
        error("showed a period that hasn't started")
    } catch (error: WalletException.NeedsUser) {
        error.failure.use { check(it.code() == "period_not_started") }
    }
    val early = wallet.periodDestinationPreview(id, next, options.copy(earlyPaymentConfirmed = true)).single()
    check(early.payload == "lnbc1checkout")
}
