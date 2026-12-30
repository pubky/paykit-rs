package com.synonym.paykit.tests

import com.synonym.paykit.*

// Share Private Payment Lists and confirm another list after an unknown delivery (Paykit spec 8.4.1).
internal suspend fun checkLists(fixture: CheckoutFixture, wallet: NativeWallet) {
    val recipient = fixture.payee()
    val endpoint = PrivateListEndpoint(
        identifier = "btc-lightning-bolt11", payload = "lnbc1example", singleUse = false,
    )
    wallet.withdrawListFrom(recipient)
    // Each call gets its own answer: nothing to send for one, and a bad identity for the other.
    val answers: List<ListAnswer> = wallet.queueLists(
        listOf(ListCall.Withdraw(recipient), ListCall.Publish(byteArrayOf(), listOf(endpoint))),
    )
    check(answers.size == 2 && answers[0].msgId == null && answers[0].error == null)
    check((answers[1].error as WalletException.InvalidInput).field == "recipient")
    check(wallet.heldLists().isEmpty())
    val waiting: List<ListWaitingForEndpoints> = wallet.listsWaitingForEndpoints()
    check(waiting.isEmpty())
    check(wallet.publicationConflicts().isEmpty())

    val held = ListPublicationRecord(
        publisher = wallet.appId(), recipient = recipient, generation = 1uL, counter = 2uL,
        msgId = "3198762f-3816-4cd4-86e2-4a8dc40fc737", messageHash = ByteArray(32) { 1 },
    )
    val refused = held.copy(
        counter = 1uL, msgId = "a5dbfc07-4d85-4b39-bd47-29ff28493ce1", messageHash = ByteArray(32) { 2 },
    )
    val report = ListPublicationConflict(ByteArray(32) { 3 }, false, held, refused)
    try {
        wallet.acknowledgePublicationConflict(report.copy(refused = refused.copy(messageHash = byteArrayOf())))
        error("acknowledged a malformed message hash")
    } catch (error: WalletException.InvalidInput) {
        check(error.field == "refused.message_hash")
    }
    wallet.acknowledgePublicationConflict(report)
    check(wallet.publicationConflicts().isEmpty())

    fixture.restoredListSeller().use { seller ->
        val payer = wallet.identity()
        val original = try {
            seller.publishListTo(payer, listOf(endpoint))
            error("sent a replacement without confirmation")
        } catch (error: WalletException.NeedsUser) {
            error.failure.use { failure ->
                checkNotNull(failure.refusal()).use { refusal ->
                    val shown = refusal.kind() as RefusalKind.ListDeliveryUnknown
                    check(shown.recipient.contentEquals(payer) && !shown.withdrawal)
                    seller.sendListAgain(refusal)
                    // The list is queued, and a flush sends it.
                    seller.flush()
                    shown.msgId
                }
            }
        }
        val received = mutableListOf<String>()
        // A list can wait for a record listing, or for its sender's look-up, even after the last
        // feed page. A flush ends once the look-ups did.
        for (read in 1..8) {
            val report = wallet.receive()
            for (event in report.events) {
                val message = (event.data as? WalletEventData.Inbox)?.event as? InboxEvent.MessageReceived ?: continue
                if (message.kind == "paykit.private_payment_list" && message.sender.contentEquals(recipient)) {
                    received.add(message.msgId)
                }
            }
            if (received.size >= 2) break
            if (report.sendersAwaited > 0u) wallet.flush()
        }
        check(received.size == 2 && received.first() == original && received.last() != original)
        seller.shutdown()
    }
    // The restored copy took over: the first copy pauses at its next read (Dispatch spec 3.6).
    try {
        fixture.proposeAllowance(AllowanceRole.ALLOWEE)
        error("the shop's first copy went on after its restore")
    } catch (error: WalletException.Recovery) {
        error.failure.use { check(it.code() == "paused") }
    }
}
