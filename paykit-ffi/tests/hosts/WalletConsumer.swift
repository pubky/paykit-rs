import Foundation
import Paykit

/// The grants of a device that approves no app.
final class NoGrants: GrantApprover {
    func approveGrant(link: String, clientId: String, capabilities: String) async throws {
        preconditionFailure("granted without a signer")
    }
}

/// The signed enrollment request can be recovered by a different host handle.
final class EnrollmentStore: WalletStore, @unchecked Sendable {
    private let lock = NSLock()
    private let gate = NSCondition()
    private var holdWrite = false
    private var entered = false
    private var released = false

    func holdNextWrite() {
        gate.lock()
        holdWrite = true
        gate.unlock()
    }

    func waitForChange(_ completed: Bool) async -> Bool {
        await Task.detached { self.waitForChangeBlocking(completed) }.value
    }

    private func waitForChangeBlocking(_ completed: Bool) -> Bool {
        gate.lock()
        defer { gate.unlock() }
        let deadline = Date(timeIntervalSinceNow: 10)
        while !(completed ? released : entered) {
            if !gate.wait(until: deadline) { return false }
        }
        return true
    }

    func continueWrite() {
        gate.lock()
        holdWrite = false
        gate.broadcast()
        gate.unlock()
    }

    private let releaseGate = NSCondition()
    private var gatedNamespace: String?
    private var releasing = false

    func holdRelease(_ namespace: String) {
        releaseGate.lock()
        gatedNamespace = namespace
        releasing = false
        releaseGate.unlock()
    }

    func waitForRelease() async -> Bool {
        await Task.detached { self.waitForReleaseBlocking() }.value
    }

    private func waitForReleaseBlocking() -> Bool {
        releaseGate.lock()
        defer { releaseGate.unlock() }
        let deadline = Date(timeIntervalSinceNow: 5)
        while !releasing {
            if !releaseGate.wait(until: deadline) { return false }
        }
        return true
    }

    func finishSiblingRead(_ namespace: String) -> Bool {
        releaseGate.lock()
        defer { releaseGate.unlock() }
        let stillFenced = gatedNamespace == namespace && lock.withLock { owners[namespace] != nil }
        gatedNamespace = nil
        releaseGate.broadcast()
        return stillFenced
    }

    private func waitBeforeRelease(_ namespace: String) {
        releaseGate.lock()
        defer { releaseGate.unlock() }
        guard gatedNamespace == namespace else { return }
        releasing = true
        releaseGate.broadcast()
        let deadline = Date(timeIntervalSinceNow: 5)
        while gatedNamespace == namespace {
            if !releaseGate.wait(until: deadline) {
                gatedNamespace = nil
                break
            }
        }
    }

    private var owners: [String: Data] = [:]
    private var rows: [String: [Data: Data]] = [:]
    private var failingRead: String?

    func failNextRead(_ namespace: String) {
        lock.withLock { failingRead = namespace }
    }

    func hasWriter(_ namespace: String) -> Bool {
        lock.withLock { owners[namespace] != nil }
    }

    func reopen(namespace: String, entries: ArraySlice<String>) {
        for entry in entries {
            let fields = entry.split(separator: " ", maxSplits: 1, omittingEmptySubsequences: false)
            rows[namespace, default: [:]][Data(base64Encoded: String(fields[0]))!] = Data(base64Encoded: String(fields[1]))!
        }
    }

    func get(namespace: String, key: Data) throws -> Data? {
        try lock.withLock {
            if failingRead == namespace {
                failingRead = nil
                throw StorageError.Unavailable
            }
            return rows[namespace]?[key]
        }
    }
    func scan(namespace: String, prefix: Data, after: Data?, limit: UInt32) throws -> [StoreEntry] {
        lock.withLock {
            (rows[namespace] ?? [:])
                .filter { key, _ in key.starts(with: prefix) && (after.map { $0.lexicographicallyPrecedes(key) } ?? true) }
                .sorted { $0.key.lexicographicallyPrecedes($1.key) }
                .prefix(Int(limit)).map { StoreEntry(key: $0.key, value: $0.value) }
        }
    }
    func acquire(namespace: String, owner: Data) throws -> Bool {
        lock.withLock {
            guard owners[namespace] == nil else { return false }
            owners[namespace] = owner
            return true
        }
    }
    func release(namespace: String, owner: Data) throws {
        waitBeforeRelease(namespace)
        lock.withLock {
            if owners[namespace] == owner { owners[namespace] = nil }
        }
        gate.lock()
        if entered && !holdWrite { released = true; gate.broadcast() }
        gate.unlock()
    }
    func commitIf(namespace: String, owner: Data, writes: [StoreWrite]) throws -> Bool {
        gate.lock()
        while holdWrite {
            entered = true
            gate.broadcast()
            gate.wait()
        }
        gate.unlock()
        return lock.withLock {
            guard owners[namespace] == owner else { return false }
            for write in writes {
                switch write {
                case let .put(key, value): rows[namespace, default: [:]][key] = value
                case let .delete(key): rows[namespace]?[key] = nil
                case let .deletePrefix(prefix):
                    rows[namespace] = rows[namespace]?.filter { !$0.key.starts(with: prefix) }
                }
            }
            return true
        }
    }
}

/// What the test method declares to `WalletHost`, once.
let testDeclaration = MethodDeclaration(idempotent: true, idempotencyRetentionMs: nil, history: true, historyRetentionMs: nil, historySurvivesRestore: true, longestCompletionMs: 3_600_000, paymentTimeToleranceMs: 0)
let testEndpoints = [EndpointSupport(identifier: "btc-lightning-bolt11", fractionDigits: 8, statesPayer: false)]

/// The failure behind a categorized wallet error; nil for the enrollment, restore and store
/// answers, which keep their own cases.
extension WalletError {
    var categorized: WalletFailure? {
        switch self {
        case let .NeedsUser(failure), let .RetryLater(failure), let .OutcomeUnknown(failure),
             let .NotSent(failure), let .Permanent(failure), let .Recovery(failure):
            return failure
        default:
            return nil
        }
    }
}

class ReceiptReader: WalletHomeserver, PaymentMethod, @unchecked Sendable {
    private let lock = NSLock()
    private var transfers = 0
    var transferCount: Int { lock.withLock { transfers } }
    func get(identity: Data, path: String, limitMs: UInt64) async throws -> Data? { nil }
    func put(identity: Data, path: String, bytes: Data) async throws { preconditionFailure("unexpected public write") }
    func delete(identity: Data, path: String) async throws { preconditionFailure("unexpected public delete") }
    func list(identity: Data, folder: String) async throws -> [String] { [] }
    func sessionIsCurrent(identity: Data) async throws -> Bool { true }
    func selectEndpoints(candidates: [EndpointCandidate], requestedAmount: Amount?) throws -> SelectedEndpoints {
        var payable: [UInt32] = []
        var undecided: [UndecidedEndpoint] = []
        for candidate in candidates.reversed() {
            if candidate.identifier == "btc-lightning-bolt12" {
                undecided.append(UndecidedEndpoint(id: candidate.id, error: .Unknown(reason: "route unavailable")))
            } else { payable.append(candidate.id) }
        }
        return SelectedEndpoints(payable: payable, undecided: undecided)
    }
    func transfer(endpoint: String, payload: String, amount: Amount) throws -> MethodTransfer {
        try! MethodTransfer(amount: amount)
    }
    func pay(payment: MethodPayment) async throws -> MethodOutcome {
        lock.withLock { transfers += 1 }
        preconditionFailure("a receipted payment cannot be handed off again")
    }
    func payment(attemptId: String) async throws -> MethodOutcome? { nil }
    func allowanceHistory(payer: Data) async throws -> [MethodHandoff]? { nil }
    func verify(proof: MethodProof) async throws -> UInt64? { nil }
    func paidBy(proof: MethodProof, sender: Data) async throws -> Bool { false }
    func settlementId(endpoint: String, proofJson: Data) throws -> Data? { nil }
}

// The issuer runs as a separate process, which a device test can't start.
#if !PAYKIT_DEVICE_TEST
private func walletRows(_ issuer: String, _ mode: String) throws -> [String] {
    let producer = Process()
    producer.executableURL = URL(fileURLWithPath: issuer)
    producer.arguments = [mode]
    let pipe = Pipe()
    producer.standardOutput = pipe
    try producer.run()
    let output = pipe.fileHandleForReading.readDataToEndOfFile()
    producer.waitUntilExit()
    let values = String(decoding: output, as: UTF8.self).split(separator: "\n").map(String.init)
    precondition(producer.terminationStatus == 0)
    return values
}

private func resumeRefusal(_ issuer: String, left: Bool, request: RequestId) async throws {
    let values = try walletRows(issuer, left ? "departed-wallet" : "wallet-awaiting-identity")
    let store = EnrollmentStore()
    store.reopen(namespace: values[1], entries: values.dropFirst(2))
    let method = ReceiptReader()
    let host = try WalletHost(store: store, homeserver: method, method: method, declaration: testDeclaration, endpoints: testEndpoints)
    let wallet = try await host.load(appId: Data(base64Encoded: values[0])!)
    if !left {
        let unlisted = try await wallet.requestReceipts(id: request)
        precondition(!unlisted.complete)
        do {
            _ = try await wallet.request(id: request)
            preconditionFailure("read the request before the restored records were listed")
        } catch let WalletError.RetryLater(failure) {
            guard failure.code() == "records_not_listed", case .notNow? = failure.refusal()?.kind() else { preconditionFailure("unexpected request refusal") }
        }
    }
    do {
        _ = try await wallet.resumePayments()
        preconditionFailure("resumed a held wallet")
    } catch let WalletError.RetryLater(failure) {
        precondition(!left && failure.code() == "identity_unavailable")
        guard let refusal = failure.refusal(), case .identityUnavailable = refusal.kind() else { preconditionFailure("unexpected resume refusal") }
        precondition(refusal.attemptedFailure() == nil)
    } catch let WalletError.Recovery(failure) {
        guard left, failure.code() == "left", case .left? = failure.dispatchRefusal()?.kind() else { preconditionFailure("unexpected Dispatch refusal") }
    }
    precondition(method.transferCount == 0)
    try await wallet.shutdown()
}

private func recoverReceipt(_ issuer: String) async throws -> RequestId {
    let values = try walletRows(issuer, "paid-wallet")
    precondition(values.count > 7)
    func bytes(_ i: Int) -> Data { Data(base64Encoded: values[i])! }
    let app = bytes(0)
    let id = RequestId(payee: bytes(2), requestHash: bytes(3))
    let method = ReceiptReader()
    let original = EnrollmentStore()
    original.reopen(namespace: values[6], entries: values.dropFirst(7))
    let sameDevice = try WalletHost(store: original, homeserver: method, method: method, declaration: testDeclaration, endpoints: testEndpoints)
    let reopened = try await sameDevice.load(appId: app)
    let checkedId = try await reopened.appId()
    let checkedIdentity = try await reopened.identity()
    precondition(checkedId == app && checkedIdentity == bytes(1))
    // The first backup after a load reads the Dispatch, which this fixture closed.
    do {
        _ = try await reopened.backup()
        preconditionFailure("backed up without the Dispatch")
    } catch let WalletError.RetryLater(failure) { precondition(failure.code() == "transport") }
    let receipts = try await reopened.requestReceipts(id: id).entries
    let journal = try await reopened.payments()
    precondition(journal.count == 1 && journal[0].receipt?.messageId == receipts.first?.messageId)
    let entry = journal[0]
    let one = try await reopened.payment(attemptId: entry.attemptId)
    precondition(one?.attemptId == entry.attemptId)
    let lists = try await reopened.requestLists()
    let oneTime = try await reopened.requests().entries
    let recurring = try await reopened.recurringRequests().entries
    precondition(lists.oneTime.entries.count == oneTime.count && lists.recurring.entries.count == recurring.count)
    let periodUsage = AllowancePeriodUsage(amount: entry.amount.value, count: 1)
    let selection = try method.selectEndpoints(candidates: [
        EndpointCandidate(id: 6, identifier: "btc-onchain", payload: "address", source: .privatePaymentList, paidFor: .request),
        EndpointCandidate(id: 2, identifier: "btc-lightning-bolt12", payload: "offer", source: .privatePaymentList, paidFor: .request),
        EndpointCandidate(id: 9, identifier: entry.endpoint, payload: "invoice", source: .request, paidFor: .request),
    ], requestedAmount: entry.amount)
    precondition(selection.payable == [9, 6] && selection.undecided.count == 1)
    let failure = selection.undecided[0]
    guard case let .Unknown(reason) = failure.error else { preconditionFailure("wrong endpoint failure") }
    precondition(failure.id == 2 && reason == "route unavailable")
    precondition(failure.error.localizedDescription == "MethodError(<redacted>)")
    let descriptions: [(Any, String)] = [
        (entry, "PaymentEntry"), (receipts[0], "Receipt"), (id, "RequestId"), (entry.amount, "Amount"),
        (BillingPeriod(startsAt: 1, endsAt: 2), "BillingPeriod"),
        (PaymentOutcome.paid(attemptId: entry.attemptId, proofMessageId: nil), "PaymentOutcome"),
        (MethodHandoff(attemptId: entry.attemptId, amount: entry.amount, outcome: .pending), "MethodHandoff"),
        (periodUsage, "AllowancePeriodUsage"),
        (AllowanceUsage(lifetime: entry.amount.value, periods: [periodUsage], reserved: 0, spent: 1, released: 0), "AllowanceUsage"),
        (selection, "SelectedEndpoints"), (failure, "UndecidedEndpoint"), (failure.error, "MethodError"),
        (testDeclaration, "MethodDeclaration"), (testEndpoints[0], "EndpointSupport"),
        (WalletError.InvalidInput(field: "amount"), "WalletError"),
        (AppRequestView(appId: app, clientId: "wallet.example", scopes: [.pay], expectedSigner: checkedIdentity,
            requestHash: Data(repeating: 7, count: 32)), "AppRequestView"),
        (AppReviewView(appId: app, clientId: "wallet.example", scopes: [.pay], permissions: [.claimsRead, .claimsWrite],
            capabilities: "path:rw", grantPaths: [], dispatchOrigin: "https://dispatch.example", renews: false), "AppReviewView"),
        (GrantPathView(path: "/pub/path", access: .read, purpose: nil), "GrantPathView"),
        (LocalSigner(signerId: Data(repeating: 97, count: 16), cutOff: [], recordsReplaced: false), "LocalSigner"),
        (AppSummaryView(appId: app, standing: .revoking(atDispatch: true), scopes: [.pay], expiresAtMs: nil, appRecordPath: "path"), "AppSummaryView"),
        (RevokedApp(standing: .removed, appRecordPath: "path"), "RevokedApp"),
        (ResumedAppApproval(appId: app, outcome: .pending), "ResumedAppApproval"),
        (ResumedAppApprovals(signerId: Data(repeating: 97, count: 16), approvals: [], periodicWorkError: .NotSigner), "ResumedAppApprovals"),
    ]
    for (value, name) in descriptions {
        let expected = "\(name)(<redacted>)"
        precondition(String(describing: value) == expected && String(reflecting: value) == expected)
        precondition(Mirror(reflecting: value).children.isEmpty)
    }
    precondition(journal[0].amount.value == "7" && journal[0].attemptId == values[4])
    precondition(receipts.count == 1 && receipts[0].attemptId == values[4] && receipts[0].messageId == values[5])
    precondition(receipts[0].paymentReference == "checkout-7" && method.transferCount == 0)
    let seller = try walletRows(issuer, "seller-wallet")
    precondition(seller.count > 2 && seller[1] != values[6])
    original.reopen(namespace: seller[1], entries: seller.dropFirst(2))
    let sellerId = Data(base64Encoded: seller[0])!
    let second = try await sameDevice.load(appId: sellerId)
    original.holdRelease(values[6])
    let closing = Task { try await reopened.shutdown() }
    let entered = await original.waitForRelease()
    precondition(entered)
    _ = try await second.payments()
    precondition(original.finishSiblingRead(values[6]),
                 "seller wallet could not progress while payer release was gated")
    try await closing.value

    // This device holds no signer records, so it isn't the identity's signer.
    do {
        _ = try await sameDevice.apps(identitySecret: Data(repeating: 1, count: 32))
        preconditionFailure("listed apps without a signer")
    } catch WalletError.NotSigner {}
    do {
        _ = try await sameDevice.resumeAppApprovals(
            identitySecret: Data(repeating: 1, count: 32), grants: NoGrants())
        preconditionFailure("resumed approvals without a signer")
    } catch WalletError.NotSigner {}
    do {
        _ = try readAppRequest(link: "pubkyauth://signin_grant")
        preconditionFailure("read an app request from a link without one")
    } catch WalletError.InvalidInput(let field) { precondition(field == "sign-in link") }

    original.failNextRead(values[6])
    original.holdRelease(values[6])
    let failedOpen = Task {
        do { _ = try await sameDevice.load(appId: app); preconditionFailure("failed read opened a wallet") }
        catch WalletError.Storage(let error) {
            guard case .Unavailable = error else { throw error }
            precondition(!original.hasWriter(values[6]), "load returned before releasing the writer")
        }
    }
    let failureReleasing = await original.waitForRelease()
    precondition(failureReleasing)
    do { _ = try await sameDevice.load(appId: app); preconditionFailure("opened during release") }
    catch WalletError.Storage(let error) { guard case .InUse = error else { throw error } }
    _ = try await second.payments()
    precondition(original.finishSiblingRead(values[6]))
    try await failedOpen.value

    var dropped: NativeWallet? = try await sameDevice.load(appId: app)
    let reopenedId = try await dropped!.appId()
    precondition(reopenedId == app)
    original.holdRelease(values[6])
    dropped = nil
    let dropping = await original.waitForRelease()
    precondition(dropping)
    _ = try await second.payments()
    precondition(original.finishSiblingRead(values[6]),
                 "seller wallet could not progress while the last payer handle was released")
    try await second.shutdown()
    return id
}

private func acknowledgeRecovery(_ issuer: String, cleared: Bool) async throws {
    let producer = Process()
    producer.executableURL = URL(fileURLWithPath: issuer)
    producer.arguments = [cleared ? "cleared-wallet" : "notice-wallet"]
    let output = Pipe()
    producer.standardOutput = output
    try producer.run()
    let bytes = output.fileHandleForReading.readDataToEndOfFile()
    producer.waitUntilExit()
    let values = String(decoding: bytes, as: UTF8.self).split(separator: "\n").map(String.init)
    precondition(producer.terminationStatus == 0 && values.count > 6)
    let app = Data(base64Encoded: values[0])!
    let generation = UInt64(values[1])!
    let duty = Data(base64Encoded: values[4])!
    let store = EnrollmentStore()
    store.reopen(namespace: values[5], entries: values.dropFirst(6))
    let method = ReceiptReader()
    let host = try WalletHost(store: store, homeserver: method, method: method, declaration: testDeclaration, endpoints: testEndpoints)
    let wallet = try await host.load(appId: app)
    let matching = try await wallet.unacknowledgedEvents().filter { $0.id == duty }
    precondition(matching.count == 1 && matching[0].owners == ["paykit"])
    for (value, name) in [(matching[0] as Any, "WalletEvent"), (matching[0].data as Any, "WalletEventData")] {
        precondition(String(describing: value) == "\(name)(<redacted>)")
        precondition(String(reflecting: value) == "\(name)(<redacted>)")
        precondition(Mirror(reflecting: value).children.isEmpty)
    }
    let current = try await wallet.recoveryRequired()
    guard case let .recovery(recovery) = matching[0].data else {
        preconditionFailure("unexpected recovery duty family")
    }
    precondition(String(describing: recovery) == "RecoveryEvent(<redacted>)")
    precondition(String(reflecting: recovery) == "RecoveryEvent(<redacted>)")
    precondition(Mirror(reflecting: recovery).children.isEmpty)
    switch recovery {
    case let .recoveryNoticeCleared(original):
        precondition(cleared && current == nil && original == generation)
    case let .recoveryRequired(notice):
        precondition(!cleared && notice == current && notice.generation == generation)
        precondition(notice.reason == .behind && !notice.permanent)
        precondition(notice.firstSeenMs == UInt64(values[2]) && notice.serviceTimeMs == UInt64(values[3]))
    default:
        preconditionFailure("unexpected recovery duty")
    }
    try await wallet.acknowledgeEvents(through: duty)
    try await wallet.shutdown()
    let reopened = try await host.load(appId: app)
    let pending = try await reopened.unacknowledgedEvents()
    let held = try await reopened.recoveryRequired()
    precondition(!pending.contains { $0.id == duty } && held?.generation == (cleared ? nil : generation))
    precondition(method.transferCount == 0)
    try await reopened.shutdown()
}

@main
private enum WalletConsumer {
    static func main() async throws {
        #if PAYKIT_CHECKOUT_TEST
        try await driveCheckout()
        #endif
        let store = EnrollmentStore()
        let reference = Data(repeating: 7, count: 16)
        let key = Data(repeating: 8, count: 32)
        let secret = Data(repeating: 9, count: 32)
        func host() -> WalletEnrollment {
            WalletEnrollment(store: store)
        }
        let original: EnrollmentRequest
        do {
            let first = host()
            let entry = try await first.beginEnrollment(reference: reference, scopes: WalletScopes(pay: true))
            do {
                _ = try await first.prepareEnrollment(reference: reference, clientId: "wallet.example",
                    clientKey: key, capabilities: "/pub/another.json:rw", authSecret: secret, scopes: WalletScopes(pay: true))
                preconditionFailure("invalid app capabilities were pinned")
            } catch WalletError.InvalidInput(let field) { precondition(field == "capabilities") }
            original = try await first.prepareEnrollment(reference: reference, clientId: "wallet.example", clientKey: key, capabilities: entry.capabilities, authSecret: secret, scopes: WalletScopes(pay: true))
        }
        let next = host()
        let entry = try await next.beginEnrollment(reference: reference, scopes: WalletScopes(pay: true))
        precondition(entry.appId == original.appId)
        let caps = entry.capabilities
        let resumed = try await next.prepareEnrollment(reference: reference, clientId: "wallet.example", clientKey: key, capabilities: caps, authSecret: secret, scopes: WalletScopes(pay: true))
        precondition(resumed.requestHash == original.requestHash && resumed.signedRequest == original.signedRequest)
        precondition(String(reflecting: resumed) == "EnrollmentRequest(<redacted>)")
        precondition(Mirror(reflecting: resumed).children.isEmpty)
        // The test client key in z-base-32 (Dispatch wire 1.3). A zero wait verifies the link offline.
        let cpk = "byryonyebyryonyebyryonyebyryonyebyryonyebyryonyebyry"
        let encodedSecret = secret.base64EncodedString() // Then base64url without padding.
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        func approvalLink(_ capabilities: String, _ request: EnrollmentRequest) throws -> String {
            let grant = "pubkyauth://signin_grant?cid=wallet.example&cpk=\(cpk)&caps=\(capabilities)" +
                "&secret=\(encodedSecret)&relay=https://relay.example/inbox"
            return try dispatchAuthUrl(grantUrl: grant, signedRequest: request.signedRequest, dispatchOrigin: nil)
        }
        let link = try approvalLink(caps, resumed)
        let hash = try readAppRequest(link: link).requestHash
        let repeated = try readAppRequest(link: link).requestHash
        precondition(hash.count == 32 && hash == repeated)
        let approval = try await dispatchAwaitApproval(authUrl: link, timeoutSecs: 0)
        precondition(approval == nil)
        let damaged = DispatchApprovalReceipt(progress: Data(), retryAtMs: nil)
        precondition(String(reflecting: damaged) == "DispatchApprovalReceipt(<redacted>)")
        do {
            _ = try await dispatchAckApproval(authUrl: link, receipt: damaged)
            preconditionFailure("damaged receipt accepted")
        } catch DispatchApprovalError.InvalidReceipt {}
        do {
            _ = try await next.prepareEnrollment(reference: reference, clientId: "wallet.example", clientKey: key, capabilities: caps, authSecret: Data(repeating: 10, count: 32), scopes: WalletScopes(pay: true))
            preconditionFailure("changed secret accepted")
        } catch WalletError.EnrollmentConflict {}
        // Cancelling the Swift task does not stop the call: its commit keeps the physical
        // namespace exclusively owned until it finishes, and the task still gets its answer.
        let interrupted = Data(repeating: 13, count: 16)
        let pending = try await next.beginEnrollment(reference: interrupted, scopes: WalletScopes(pay: true))
        let interruptedCaps = pending.capabilities
        store.holdNextWrite()
        let task = Task {
            try await next.prepareEnrollment(reference: interrupted, clientId: "wallet.example",
                clientKey: key, capabilities: interruptedCaps, authSecret: secret, scopes: WalletScopes(pay: true))
        }
        let arrived = await store.waitForChange(false)
        precondition(arrived)
        task.cancel()
        do {
            _ = try await next.beginEnrollment(reference: interrupted, scopes: WalletScopes(pay: true))
            preconditionFailure("the running commit lost ownership")
        } catch WalletError.Storage(let failure) {
            guard case .InUse = failure else { throw failure }
        }
        store.continueWrite()
        let answered = try await task.value
        precondition(answered.appId == pending.appId)
        let released = await store.waitForChange(true)
        precondition(released)
        let reopened = host()
        let recovered = try await reopened.prepareEnrollment(reference: interrupted, clientId: "wallet.example",
            clientKey: key, capabilities: interruptedCaps, authSecret: secret, scopes: WalletScopes(pay: true))
        precondition(recovered.appId == pending.appId)
        let again = try await reopened.prepareEnrollment(reference: interrupted, clientId: "wallet.example",
            clientKey: key, capabilities: interruptedCaps, authSecret: secret, scopes: WalletScopes(pay: true))
        precondition(recovered.signedRequest == again.signedRequest)
        let otherLink = try approvalLink(interruptedCaps, recovered)
        let otherHash = try readAppRequest(link: otherLink).requestHash
        precondition(otherHash.count == 32 && hash != otherHash)
        guard let issuer = ProcessInfo.processInfo.environment["PAYKIT_TEST_ISSUER"] else {
            preconditionFailure("the enrolled signer is required")
        }
        let process = Process()
        let input = Pipe()
        let output = Pipe()
        process.executableURL = URL(fileURLWithPath: issuer)
        process.standardInput = input
        process.standardOutput = output
        try process.run()
        try input.fileHandleForWriting.write(contentsOf: original.signedRequest)
        try input.fileHandleForWriting.close()
        let bytes = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        let lines = String(decoding: bytes, as: UTF8.self).split(separator: "\n")
        precondition(process.terminationStatus == 0 && lines.count == 2)
        guard let identity = Data(base64Encoded: String(lines[0])),
              let claim = Data(base64Encoded: String(lines[1])) else { preconditionFailure("invalid signer reply") }
        try await next.acceptApproval(reference: reference, identity: identity, claim: claim)
        try await host().acceptApproval(reference: reference, identity: identity, claim: claim)
        do {
            try await host().acceptApproval(reference: reference, identity: identity, claim: Data([1]))
            preconditionFailure("replaced the stored approval")
        } catch WalletError.EnrollmentConflict {}
        let request = try await recoverReceipt(issuer)
        for left in [false, true] { try await resumeRefusal(issuer, left: left, request: request) }
        try await acknowledgeRecovery(issuer, cleared: false)
        try await acknowledgeRecovery(issuer, cleared: true)
    }
}
#endif
