package com.synonym.paykit.tests

import com.synonym.paykit.*
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.util.Base64
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/** Ascending byte order: bytes compare unsigned, and a key comes before its extensions. */
private fun compareKeys(a: ByteArray, b: ByteArray): Int {
    for (i in 0 until minOf(a.size, b.size)) {
        val order = (a[i].toInt() and 0xff).compareTo(b[i].toInt() and 0xff)
        if (order != 0) return order
    }
    return a.size.compareTo(b.size)
}

/** Enrollment needs only the store. A Homeserver or payment call here fails the test. */
internal class EnrollmentStore : WalletStore {

    fun reopen(namespace: String, entries: List<String>) {
        for (line in entries) {
            val (key, value) = line.split(" ", limit = 2)
            rows[namespace to key] = Base64.getDecoder().decode(value)
        }
    }

    private val owners = mutableMapOf<String, ByteArray>()
    private val rows = mutableMapOf<Pair<String, String>, ByteArray>()
    private var failingRead: String? = null
    @Volatile private var slowRelease: String? = null
    val releasing = CountDownLatch(1)
    val proceed = CountDownLatch(1)

    @Synchronized fun failReadAndHoldRelease(namespace: String) {
        failingRead = namespace
        slowRelease = namespace
    }

    @Synchronized fun hasWriter(namespace: String) = owners.containsKey(namespace)
    private fun key(namespace: String, key: ByteArray) =
        namespace to Base64.getEncoder().encodeToString(key)

    @Synchronized override fun get(namespace: String, key: ByteArray): ByteArray? {
        if (failingRead == namespace) {
            failingRead = null
            throw StorageException.Unavailable()
        }
        return rows[key(namespace, key)]?.copyOf()
    }

    @Synchronized override fun scan(namespace: String, prefix: ByteArray, after: ByteArray?, limit: UInt): List<StoreEntry> =
        rows.entries.asSequence()
            .filter { it.key.first == namespace }
            .map { StoreEntry(Base64.getDecoder().decode(it.key.second), it.value.copyOf()) }
            .filter { it.key.size >= prefix.size && prefix.indices.all { i -> prefix[i] == it.key[i] } }
            .filter { after == null || compareKeys(it.key, after) > 0 }
            .sortedWith { a, b -> compareKeys(a.key, b.key) }
            .take(limit.toLong().coerceAtMost(Int.MAX_VALUE.toLong()).toInt()).toList()

    @Synchronized override fun acquire(namespace: String, owner: ByteArray): Boolean {
        return owners.putIfAbsent(namespace, owner.copyOf()) == null
    }

    override fun release(namespace: String, owner: ByteArray) {
        if (slowRelease == namespace) {
            releasing.countDown()
            check(proceed.await(10, TimeUnit.SECONDS))
            slowRelease = null
        }
        synchronized(this) {
            if (owners[namespace]?.contentEquals(owner) == true) owners.remove(namespace)
        }
    }

    @Synchronized override fun commitIf(namespace: String, owner: ByteArray, writes: List<StoreWrite>): Boolean {
        if (owners[namespace]?.contentEquals(owner) != true) return false
        for (write in writes) {
            when (write) {
                is StoreWrite.Put -> rows[key(namespace, write.key)] = write.value.copyOf()
                is StoreWrite.Delete -> rows.remove(key(namespace, write.key))
                is StoreWrite.DeletePrefix -> rows.keys.removeIf { (ns, encoded) ->
                    val k = Base64.getDecoder().decode(encoded)
                    ns == namespace && k.size >= write.prefix.size && write.prefix.indices.all { write.prefix[it] == k[it] }
                }
            }
        }
        return true
    }
}

/// The failure behind a categorized wallet error; null for the enrollment, restore and store
/// answers, which keep their own variants.
internal val WalletException.categorized: WalletFailure?
    get() = when (this) {
        is WalletException.NeedsUser -> failure
        is WalletException.RetryLater -> failure
        is WalletException.OutcomeUnknown -> failure
        is WalletException.NotSent -> failure
        is WalletException.Permanent -> failure
        is WalletException.Recovery -> failure
        else -> null
    }

/// What the test method declares to `WalletHost`, once.
internal val testDeclaration = MethodDeclaration(true, null, true, null, true, 3600000uL, 0uL)
internal val testEndpoints = listOf(EndpointSupport("btc-lightning-bolt11", 8u, false))

internal open class ReceiptReader : WalletHomeserver, PaymentMethod {
    var transfers = 0
    override suspend fun get(identity: ByteArray, path: String, limitMs: ULong): ByteArray? = null
    override suspend fun put(identity: ByteArray, path: String, bytes: ByteArray) = error("unexpected public write")
    override suspend fun delete(identity: ByteArray, path: String) = error("unexpected public delete")
    override suspend fun list(identity: ByteArray, folder: String): List<String> = emptyList()
    override suspend fun sessionIsCurrent(identity: ByteArray) = true
    override fun selectEndpoints(candidates: List<EndpointCandidate>, requestedAmount: Amount?): SelectedEndpoints {
        val (unavailable, usable) = candidates.partition { it.identifier == "btc-lightning-bolt12" }
        return SelectedEndpoints(usable.asReversed().map { it.id }, unavailable.map {
            UndecidedEndpoint(it.id, MethodException.Unknown("route unavailable"))
        })
    }
    override fun transfer(endpoint: String, payload: String, amount: Amount) = MethodTransfer(amount)
    override suspend fun pay(payment: MethodPayment): MethodOutcome {
        transfers += 1
        error("a receipted payment cannot be handed off again")
    }
    override suspend fun payment(attemptId: String): MethodOutcome? = null
    override suspend fun allowanceHistory(payer: ByteArray): List<MethodHandoff>? = null
    override suspend fun verify(proof: MethodProof): ULong? = null
    override suspend fun paidBy(proof: MethodProof, sender: ByteArray): Boolean = false
    override fun settlementId(endpoint: String, proofJson: ByteArray): ByteArray? = null
}

private fun walletRows(issuer: String, mode: String): List<String> {
    val producer = ProcessBuilder(issuer, mode).redirectError(ProcessBuilder.Redirect.INHERIT).start()
    val values = producer.inputStream.bufferedReader().readLines()
    check(producer.waitFor() == 0)
    return values
}

private suspend fun resumeRefusal(issuer: String, left: Boolean, request: RequestId) {
    val values = walletRows(issuer, if (left) "departed-wallet" else "wallet-awaiting-identity")
    val store = EnrollmentStore().apply { reopen(values[1], values.drop(2)) }
    val method = ReceiptReader()
    WalletHost(store, method, method, testDeclaration, testEndpoints).use { host ->
        host.load(Base64.getDecoder().decode(values[0])).use { wallet ->
            if (!left) {
                check(!wallet.requestReceipts(request).complete)
                try {
                    wallet.request(request)
                    error("read the request before the restored records were listed")
                } catch (error: WalletException.RetryLater) {
                    check(error.failure.code() == "records_not_listed")
                    checkNotNull(error.failure.refusal()).use { check(it.kind() is RefusalKind.NotNow) }
                }
            }
            try {
                wallet.resumePayments()
                error("resumed a held wallet")
            } catch (error: WalletException.RetryLater) {
                check(!left && error.failure.code() == "identity_unavailable")
                checkNotNull(error.failure.refusal()).use { refusal ->
                    check(refusal.kind() is RefusalKind.IdentityUnavailable)
                    check(refusal.attemptedFailure() == null)
                }
            } catch (error: WalletException.Recovery) {
                check(left && error.failure.code() == "left")
                checkNotNull(error.failure.dispatchRefusal()).use { check(it.kind() is DispatchRefusalKind.Left) }
            }
            check(method.transfers == 0)
            wallet.shutdown()
        }
    }
}

private suspend fun recoverReceipt(issuer: String): RequestId {
    val values = walletRows(issuer, "paid-wallet")
    check(values.size > 7)
    fun bytes(i: Int): ByteArray = Base64.getDecoder().decode(values[i])
    val app = bytes(0)
    val identity = bytes(1)
    val request = RequestId(bytes(2), bytes(3))
    val original = EnrollmentStore().apply { reopen(values[6], values.drop(7)) }
    val method = ReceiptReader()
    WalletHost(original, method, method, testDeclaration, testEndpoints).use { device ->
        device.load(app).use { wallet ->
            check(wallet.appId().contentEquals(app) && wallet.identity().contentEquals(identity))
            // The first backup after a load reads the Dispatch, which this fixture closed.
            try {
                wallet.backup()
                error("backed up without the Dispatch")
            } catch (error: WalletException.RetryLater) { check(error.failure.code() == "transport") }
            val receipt = wallet.requestReceipts(request).entries.single()
            val entry = wallet.payments().single()
            check(wallet.payment(entry.attemptId)?.attemptId == entry.attemptId)
            val lists = wallet.requestLists()
            check(lists.oneTime.entries.size == wallet.requests().entries.size)
            check(lists.recurring.entries.size == wallet.recurringRequests().entries.size)
            val periodUsage = AllowancePeriodUsage(entry.amount.value, 1uL)
            val selection = method.selectEndpoints(listOf(
                EndpointCandidate(6u, "btc-onchain", "address", EndpointSource.PRIVATE_PAYMENT_LIST, PaidFor.REQUEST),
                EndpointCandidate(2u, "btc-lightning-bolt12", "offer", EndpointSource.PRIVATE_PAYMENT_LIST, PaidFor.REQUEST),
                EndpointCandidate(9u, entry.endpoint, "invoice", EndpointSource.REQUEST, PaidFor.REQUEST),
            ), entry.amount)
            val failure = selection.undecided.single()
            val unavailable = failure.error as MethodException.Unknown
            check(selection.payable == listOf(9u, 6u) && failure.id == 2u && unavailable.reason == "route unavailable")
            check(unavailable.message == "MethodException(<redacted>)")
            val walletError: WalletException = WalletException.InvalidInput("amount")
            check(walletError.message == "WalletException(<redacted>)" && walletError.toString() == "WalletException(<redacted>)")
            val descriptions: List<Pair<Any, String>> = listOf(
                entry to "PaymentEntry", receipt to "Receipt", request to "RequestId", entry.amount to "Amount",
                BillingPeriod(1uL, 2uL) to "BillingPeriod",
                PaymentOutcome.Paid(entry.attemptId, null) to "PaymentOutcome",
                MethodHandoff(entry.attemptId, entry.amount, MethodOutcome.Pending) to "MethodHandoff",
                periodUsage to "AllowancePeriodUsage",
                AllowanceUsage(entry.amount.value, listOf(periodUsage), 0uL, 1uL, 0uL) to "AllowanceUsage",
                selection to "SelectedEndpoints", failure to "UndecidedEndpoint", unavailable to "MethodException",
                testDeclaration to "MethodDeclaration", testEndpoints.single() to "EndpointSupport",
                walletError to "WalletException",
                AppRequestView(app, "wallet.example", listOf(AppScope.Pay), identity, ByteArray(32) { 7 }) to "AppRequestView",
                AppReviewView(app, "wallet.example", listOf(AppScope.Pay), listOf(AppPermission.CLAIMS_READ, AppPermission.CLAIMS_WRITE),
                    "path:rw", listOf(), "https://dispatch.example", false) to "AppReviewView",
                GrantPathView("/pub/path", PathAccessKind.READ, null) to "GrantPathView",
                LocalSigner(ByteArray(16) { 97 }, listOf(), false) to "LocalSigner",
                AppSummaryView(app, AppStandingView.Revoking(true), listOf(AppScope.Pay), null, "path") to "AppSummaryView",
                RevokedApp(AppStandingView.Removed, "path") to "RevokedApp",
                ResumedAppApproval(app, AppApprovalOutcome.PENDING) to "ResumedAppApproval",
                ResumedAppApprovals(ByteArray(16) { 97 }, listOf(), walletError) to "ResumedAppApprovals",
            )
            for ((value, name) in descriptions) check(value.toString() == "$name(<redacted>)")
            check(entry.amount.value == "7" && entry.attemptId == values[4])
            check(entry.receipt?.messageId == receipt.messageId)
            check(receipt.attemptId == values[4] && receipt.messageId == values[5])
            check(receipt.paymentReference == "checkout-7" && method.transfers == 0)
            wallet.shutdown()
        }
        // This device holds no signer records, so it isn't the identity's signer.
        try {
            device.apps(ByteArray(32) { 1 })
            error("listed apps without a signer")
        } catch (_: WalletException.NotSigner) { }
        try {
            device.resumeAppApprovals(ByteArray(32) { 1 }, object : GrantApprover {
                override suspend fun approveGrant(link: String, clientId: String, capabilities: String) =
                    error("granted without a signer")
            })
            error("resumed approvals without a signer")
        } catch (_: WalletException.NotSigner) { }
        try {
            readAppRequest("pubkyauth://signin_grant")
            error("read an app request from a link without one")
        } catch (error: WalletException.InvalidInput) { check(error.field == "sign-in link") }
        coroutineScope {
            original.failReadAndHoldRelease(values[6])
            val failed = async {
                try {
                    device.load(app).close()
                    error("failed read opened a wallet")
                } catch (error: WalletException.Storage) {
                    check(error.failure is StorageException.Unavailable && !original.hasWriter(values[6]))
                }
            }
            check(withContext(Dispatchers.IO) { original.releasing.await(5, TimeUnit.SECONDS) })
            try {
                device.load(app).close()
                error("opened during release")
            } catch (error: WalletException.Storage) {
                check(error.failure is StorageException.InUse)
            } finally {
                original.proceed.countDown()
            }
            failed.await()
            device.load(app).use { reopened ->
                check(reopened.requestReceipts(request).entries.single().messageId == values[5])
                reopened.shutdown()
            }
        }
    }
    return request
}

private suspend fun acknowledgeRecovery(issuer: String, cleared: Boolean) {
    val mode = if (cleared) "cleared-wallet" else "notice-wallet"
    val producer = ProcessBuilder(issuer, mode).redirectError(ProcessBuilder.Redirect.INHERIT).start()
    val values = producer.inputStream.bufferedReader().readLines()
    check(producer.waitFor() == 0 && values.size > 6)
    val app = Base64.getDecoder().decode(values[0])
    val generation = values[1].toULong()
    val duty = Base64.getDecoder().decode(values[4])
    val store = EnrollmentStore().apply { reopen(values[5], values.drop(6)) }
    val method = ReceiptReader()
    WalletHost(store, method, method, testDeclaration, testEndpoints).use { host ->
        host.load(app).use { wallet ->
            val event = wallet.unacknowledgedEvents().single { it.id.contentEquals(duty) }
            check(event.owners == listOf("paykit"))
            check(event.toString() == "WalletEvent(<redacted>)")
            check(event.data.toString() == "WalletEventData(<redacted>)")
            val recovery = (event.data as WalletEventData.Recovery).event
            check(recovery.toString() == "RecoveryEvent(<redacted>)")
            if (cleared) {
                check(wallet.recoveryRequired() == null)
                check((recovery as RecoveryEvent.RecoveryNoticeCleared).generation == generation)
            } else {
                val notice = checkNotNull(wallet.recoveryRequired())
                check((recovery as RecoveryEvent.RecoveryRequired).notice == notice)
                check(notice.generation == generation && notice.reason == RecoveryReason.BEHIND && !notice.permanent)
                check(notice.firstSeenMs == values[2].toULong() && notice.serviceTimeMs == values[3].toULong())
            }
            wallet.acknowledgeEvents(duty)
            wallet.shutdown()
        }
        host.load(app).use { wallet ->
            check(wallet.unacknowledgedEvents().none { it.id.contentEquals(duty) })
            check(wallet.recoveryRequired()?.generation == if (cleared) null else generation)
            check(method.transfers == 0)
            wallet.shutdown()
        }
    }
}

/** The test store scans in ascending byte order and returns only keys after `after`. */
private fun checkScanOrder() {
    val store = EnrollmentStore()
    val owner = byteArrayOf(1)
    fun key(vararg bytes: Int) = ByteArray(bytes.size) { bytes[it].toByte() }
    check(store.acquire("order", owner))
    val keys = listOf(key(0x7f), key(0xff), key(0x01, 0x00), key(0x80), key(0x01))
    check(store.commitIf("order", owner, keys.map { StoreWrite.Put(it, byteArrayOf()) }))
    fun scans(after: ByteArray?, vararg expected: ByteArray) =
        store.scan("order", byteArrayOf(), after, 10u).map { it.key }.let { found ->
            found.size == expected.size && found.zip(expected).all { (a, b) -> a.contentEquals(b) }
        }
    check(scans(null, key(0x01), key(0x01, 0x00), key(0x7f), key(0x80), key(0xff)))
    check(scans(key(0x7f), key(0x80), key(0xff)))
}

fun main() = runBlocking {
    checkScanOrder()
    val store = EnrollmentStore()
    val reference = ByteArray(16) { 7 }
    val clientKey = ByteArray(32) { 8 }
    val secret = ByteArray(32) { 9 }
    fun host() = WalletEnrollment(store)
    val original = host().use { wallet ->
        val entry = wallet.beginEnrollment(reference, WalletScopes(pay = true))
        try {
            wallet.prepareEnrollment(reference, "wallet.example", clientKey, "/pub/another.json:rw", secret, WalletScopes(pay = true))
            error("invalid app capabilities were pinned")
        } catch (error: WalletException.InvalidInput) { check(error.field == "capabilities") }
        wallet.prepareEnrollment(reference, "wallet.example", clientKey, entry.capabilities, secret, WalletScopes(pay = true))
    }
    host().use { wallet ->
        val entry = wallet.beginEnrollment(reference, WalletScopes(pay = true))
        check(entry.appId.contentEquals(original.appId))
        val caps = entry.capabilities
        val resumed = wallet.prepareEnrollment(reference, "wallet.example", clientKey, caps, secret, WalletScopes(pay = true))
        check(resumed.requestHash.contentEquals(original.requestHash))
        check(resumed.signedRequest.contentEquals(original.signedRequest))
        check(resumed.toString() == "EnrollmentRequest(<redacted>)")
        // The test client key in z-base-32 (Dispatch wire 1.3). A zero wait verifies the link offline.
        val cpk = "byryonyebyryonyebyryonyebyryonyebyryonyebyryonyebyry"
        val encodedSecret = Base64.getUrlEncoder().withoutPadding().encodeToString(secret)
        fun approvalLink(capabilities: String, request: EnrollmentRequest): String {
            val grant = "pubkyauth://signin_grant?cid=wallet.example&cpk=$cpk&caps=$capabilities" +
                "&secret=$encodedSecret&relay=https://relay.example/inbox"
            return dispatchAuthUrl(grant, request.signedRequest, null)
        }
        val link = approvalLink(caps, resumed)
        val hash = readAppRequest(link).requestHash
        check(hash.size == 32)
        check(hash.contentEquals(readAppRequest(link).requestHash))
        val otherReference = ByteArray(16) { 13 }
        val otherCaps = wallet.beginEnrollment(otherReference, WalletScopes(pay = true)).capabilities
        val other = wallet.prepareEnrollment(otherReference, "wallet.example", clientKey, otherCaps, secret, WalletScopes(pay = true))
        val otherHash = readAppRequest(approvalLink(otherCaps, other)).requestHash
        check(otherHash.size == 32 && !hash.contentEquals(otherHash))
        check(dispatchAwaitApproval(link, 0u) == null)
        val damaged = DispatchApprovalReceipt(ByteArray(0), null)
        check(damaged.toString() == "DispatchApprovalReceipt(<redacted>)")
        try {
            dispatchAckApproval(link, damaged)
            error("damaged receipt accepted")
        } catch (_: DispatchApprovalException.InvalidReceipt) { }
        try {
            wallet.prepareEnrollment(reference, "wallet.example", clientKey, caps, ByteArray(32) { 10 }, WalletScopes(pay = true))
            error("changed secret accepted")
        } catch (_: WalletException.EnrollmentConflict) { }
    }
    check(StoreWrite.Put(byteArrayOf(1), secret).toString() == "StoreWrite(<redacted>)")
    val issuer = ProcessBuilder(checkNotNull(System.getenv("PAYKIT_TEST_ISSUER")))
        .redirectError(ProcessBuilder.Redirect.INHERIT).start()
    issuer.outputStream.use { it.write(original.signedRequest) }
    val response = issuer.inputStream.bufferedReader().readLines()
    check(issuer.waitFor() == 0 && response.size == 2)
    val identity = Base64.getDecoder().decode(response[0])
    val claim = Base64.getDecoder().decode(response[1])
    host().use { it.acceptApproval(reference, identity, claim) }
    host().use { it.acceptApproval(reference, identity, claim) }
    try {
        host().use { it.acceptApproval(reference, identity, byteArrayOf(1)) }
        error("replaced the stored approval")
    } catch (_: WalletException.EnrollmentConflict) {}
    val path = checkNotNull(System.getenv("PAYKIT_TEST_ISSUER"))
    val request = recoverReceipt(path)
    for (left in listOf(false, true)) resumeRefusal(path, left, request)
    acknowledgeRecovery(path, false)
    acknowledgeRecovery(path, true)
}
