import Foundation
import Paykit

/// Read the payee's records and check refusals on the enrolled wallet (Paykit spec 6, 8.1, 9).
func checkPayee(fixture: CheckoutFixture, wallet: NativeWallet) async throws {
    // Payee reads wait for the wallet's first full read (Paykit spec 6).
    try await wallet.finishReceive()
    let peer = fixture.payee()
    let draft = RequestDraft(
        amount: Amount(asset: "btc", value: "7"),
        destination: .endpoints(endpoints: [ListEndpoint(identifier: "btc-lightning-bolt11", payload: "lnbc1checkout")]),
        paymentReference: "checkout-7", metadataJson: Data(#"{"tax":1.25}"#.utf8)
    )
    func notSent(_ call: () async throws -> Void) async throws {
        do {
            try await call()
            preconditionFailure("invalid message was sent")
        } catch let WalletError.NotSent(failure) {
            precondition(failure.code() == "invalid_input")
        }
    }
    var inconsistent = draft
    inconsistent.acceptedEndpointIdentifiers = ["btc-onchain"]
    try await notSent { _ = try await wallet.sendRequest(to: peer, draft: inconsistent) }
    try await notSent { _ = try await wallet.requestResend(counterparty: peer, selection: ResendSelection()) }

    func missing(_ call: () async throws -> Void) async throws {
        do {
            try await call()
            preconditionFailure("found a proof for an absent record")
        } catch let WalletError.Permanent(failure) {
            precondition(failure.code() == "not_found")
        }
    }
    let absent = Data(repeating: 0, count: 32)
    try await missing { _ = try await wallet.verifyPayment(record: absent) }
    try await missing { _ = try await wallet.confirmPayment(record: absent, details: ReceiptDetails(storeOnly: true)) }
    let listed = try await wallet.payeeActivity()
    precondition(listed.leftOut == 0)
    let activity = listed.entries
    let retained = try await wallet.retainedPayeeReceipts()
    precondition(!activity.contains { $0.record == absent } && !retained.contains { $0.record == absent })

    // Sending and cancelling leave signed history. Give those calls their own checkout (Paykit spec 8.1).
    let store = EnrollmentStore()
    // The shop pays through this method, which settles at once and verifies its own proofs.
    let method = SettlesEach()
    let checkout = try await enrolledTestCheckout(store: store, method: method, declaration: testDeclaration,
                                                 endpoints: testEndpoints,
                                                 config: WalletConfig(publishesRecord: true))
    method.useClock { checkout.nowMs() }
    let reference = Data(repeating: 31, count: 16)
    let secret = Data(repeating: 9, count: 32)
    let owner = WalletEnrollment(store: store)
    let scopes = WalletScopes(pay: true, request: true, contacts: true, manageContacts: true,
                              extensions: ["paykit-cap"])
    let info = try await owner.beginEnrollment(reference: reference, scopes: scopes)
    let original = try await owner.prepareEnrollment(
        reference: reference, clientId: "wallet.example", clientKey: Data(repeating: 8, count: 32),
        capabilities: info.capabilities, authSecret: secret, scopes: scopes
    )
    let approval = try await checkout.approve(request: original.signedRequest, secret: secret)
    try await owner.acceptApproval(reference: reference, identity: checkout.identity(), claim: approval)
    let host = checkout.host()
    let seller = try await host.completeEnrollment(reference: reference)
    do {
        _ = try await seller.payeeActivity()
        preconditionFailure("read activity before the first listing")
    } catch let WalletError.RetryLater(failure) {
        precondition(failure.code() == "records_not_listed")
    }
    try await seller.finishReceive()
    try await checkSentRequest(fixture: checkout, wallet: seller, draft: draft)
    try await checkPayContact(fixture: checkout, wallet: seller, method: method)
    try await seller.shutdown()

    // An unreadable retained receipt fails the entire list (Paykit spec 6).
    // The store's namespace names the app as the app's record does, the first capability.
    let app = info.capabilities.components(separatedBy: ".json")[0].components(separatedBy: "/").last!
    let key = Data("p/paykit/rc/unreadable".utf8).base64EncodedString()
    let value = Data("{}".utf8).base64EncodedString()
    store.reopen(namespace: "client/\(app)", entries: ["\(key) \(value)"])
    let reopened = try await host.load(appId: info.appId)
    do {
        _ = try await reopened.retainedPayeeReceipts()
        preconditionFailure("returned a partial receipt list")
    } catch let WalletError.Storage(failure) {
        guard case .Corrupt = failure else { throw failure }
    }
    try await reopened.shutdown()
    try await checkout.finish()
}

private func checkSentRequest(fixture: CheckoutFixture, wallet: NativeWallet, draft: RequestDraft) async throws {
    let peer = fixture.payee()
    let sent = try await wallet.sendRequest(to: peer, draft: draft)
    guard let id = sent.request, id.payee == fixture.identity(), id.requestHash.count == 32,
          UUID(uuidString: sent.msgId) != nil else { preconditionFailure("missing signed request") }
    // The call answered before the message's try, and this one waits for it.
    precondition(sent.delivery == .queued(tries: 0, lastError: nil))
    let delivery = try await wallet.messageDeliveryAfterTry(msgId: sent.msgId)
    guard case .accepted? = delivery else { preconditionFailure("request was not delivered") }
    let recorded = try await wallet.messageDelivery(msgId: sent.msgId)
    precondition(recorded == delivery)
    let activity = try await wallet.payeeActivity().entries
    guard let row = activity.first(where: { $0.requestHash == id.requestHash }) else {
        preconditionFailure("missing payee activity")
    }
    precondition(row.record.count == 32 && row.payer == peer && row.amount == draft.amount)
    precondition(row.status == .requested && row.attemptId == nil && row.label == nil)
    precondition(!row.divergent && !row.recurring && row.periods.isEmpty)

    let cancellation = try await wallet.cancelSentRequest(record: row.record, reason: "withdrawn")
    precondition(UUID(uuidString: cancellation) != nil && cancellation != sent.msgId)
    let cancelled = try await wallet.payeeActivity().entries
    precondition(cancelled.contains { $0.record == row.record && $0.status == .cancelled && $0.stoppedBy == .payee })
    do {
        _ = try await wallet.cancelSentRequest(record: row.record, reason: nil)
        preconditionFailure("cancelled a request twice")
    } catch let WalletError.Permanent(failure) {
        precondition(failure.code() == "cancelled")
    }
    let selection = ResendSelection(acceptedFromMs: fixture.nowMs(), acceptedUntilMs: fixture.nowMs(),
                                    requestHashes: [id.requestHash])
    let resend = try await wallet.requestResend(counterparty: peer, selection: selection)
    precondition(UUID(uuidString: resend) != nil && resend != cancellation)
    try await wallet.flush()
    let resent = try await wallet.messageDelivery(msgId: resend)
    guard case .accepted? = resent else { preconditionFailure("resend request was not delivered") }

    // The shop pays a second request; the wallet verifies the proof and issues its receipt (Paykit spec 8.1).
    try await wallet.allowConnect(payee: peer)
    let second = try await wallet.sendRequest(to: peer, draft: draft)
    guard let paid = second.request else { preconditionFailure("missing second signed request") }
    _ = try await wallet.messageDeliveryAfterTry(msgId: second.msgId)
    try await fixture.payRequest(request: paid)
    try await wallet.finishReceive()
    guard let proven = try await wallet.payeeActivity().entries.first(where: { $0.requestHash == paid.requestHash }) else {
        preconditionFailure("missing paid request")
    }
    precondition(proven.status == .proofReceived && proven.attemptId != nil)
    let verified = try await wallet.verifyPayment(record: proven.record)
    precondition(verified != nil)
    guard let receipt = try await wallet.confirmPayment(record: proven.record, details: nil) else {
        preconditionFailure("missing receipt")
    }
    precondition(UUID(uuidString: receipt) != nil)
    let repeated = try await wallet.confirmPayment(record: proven.record, details: nil)
    precondition(repeated == receipt)
    let receipted = try await wallet.payeeActivity().entries
    precondition(receipted.contains { $0.record == proven.record && $0.status == .receipted })

    // The shop pays the first period of a recurring request. The period's own record key verifies
    // and confirms it (Paykit spec 8.2).
    let start = fixture.nowMs()
    var recurringDraft = draft
    recurringDraft.recurrence = Recurrence(every: 1, unit: .day, anchor: start, startsAt: start, endsAt: nil)
    let third = try await wallet.sendRequest(to: peer, draft: recurringDraft)
    guard let recurring = third.request else { preconditionFailure("missing recurring request") }
    _ = try await wallet.messageDeliveryAfterTry(msgId: third.msgId)
    let period = BillingPeriod(startsAt: start, endsAt: start + 86_400_000)
    try await fixture.payPeriod(request: recurring, period: period)
    try await wallet.finishReceive()
    func subscription() async throws -> PayeeRequest {
        guard let found = try await wallet.payeeActivity().entries.first(where: { $0.requestHash == recurring.requestHash }) else {
            preconditionFailure("missing recurring request activity")
        }
        return found
    }
    let accepted = try await subscription()
    precondition(accepted.recurring && accepted.status == .accepted && accepted.periods.count == 1)
    let held = accepted.periods[0]
    precondition(held.paid && !held.credited && held.receipt == nil && held.billingPeriod == period)
    precondition(held.record.count == 32 && held.record != accepted.record)
    let periodVerified = try await wallet.verifyPayment(record: held.record)
    precondition(periodVerified != nil)
    guard let periodReceipt = try await wallet.confirmPayment(record: held.record, details: nil) else {
        preconditionFailure("missing period receipt")
    }
    let credited = try await subscription()
    precondition(credited.periods.count == 1 && credited.periods[0].credited)
    precondition(credited.periods[0].receipt?.messageId == periodReceipt)
    precondition(credited.periods[0].receipt?.period == period)
}

/// A payment to a contact without a request: the review lists the shop's public endpoint, and only
/// the payload and amount shown are paid (Paykit spec 8.1, 8.4).
private func checkPayContact(fixture: CheckoutFixture, wallet: NativeWallet, method: SettlesEach) async throws {
    try await fixture.publishCheckoutEndpoint()
    let payee = fixture.payee()
    let amount = Amount(asset: "btc", value: "0.001")
    func options(endpoint: String? = nil, listApp: Data? = nil, hash: Data? = nil, shown: Amount? = nil) -> PaymentOptions {
        PaymentOptions(endpoint: endpoint, listApp: listApp, publicEndpointsConfirmed: true,
                       unconfirmedIdentityConfirmed: false, confirmedRefusals: [],
                       expectedPayloadHash: hash, expectedAmount: shown)
    }
    let listed = try await wallet.contactDestinationPreview(payee: payee, amount: amount, options: options())
    precondition(listed.count == 1 && listed[0].confirmations.isEmpty)
    let destination = listed[0]
    precondition(destination.identifier == "btc-lightning-bolt11" && destination.payload == "lnbc1checkout")
    precondition(destination.amount == amount)
    func approved(_ hash: Data) -> PaymentOptions {
        options(endpoint: destination.identifier, listApp: destination.appId, hash: hash, shown: destination.amount)
    }
    let handed = method.handed.count
    let other = try await wallet.payWithoutRequest(payee: payee, amount: amount, options: approved(Data(count: 32)))
    guard case let .error(.NeedsUser(refusal)) = other.decision else {
        preconditionFailure("paid another payload than the one shown")
    }
    precondition(refusal.code() == "public_endpoint_changed" && method.handed.count == handed)
    let paid = try await wallet.payWithoutRequest(payee: payee, amount: amount, options: approved(destination.payloadHash))
    guard case .outcome(.paid) = paid.decision else { preconditionFailure("the contact was not paid") }
    precondition(paid.publicFailures.isEmpty)
    precondition(Array(method.handed.dropFirst(handed)) == [destination.payload])
}

/// A method that settles each payment at once, in memory, and verifies its own proofs.
private final class SettlesEach: ReceiptReader, @unchecked Sendable {
    private let guardLock = NSLock()
    private var clock: (() -> UInt64)?
    private var paid: [String: UInt64] = [:]
    private var payloads: [String] = []
    /// The payload of each payment handed to `pay`.
    var handed: [String] { guardLock.withLock { payloads } }
    func useClock(_ now: @escaping () -> UInt64) { guardLock.withLock { clock = now } }
    private func evidence(_ attempt: String) -> Data { Data("{\"settlement\":\"\(attempt)\"}".utf8) }
    override func pay(payment: MethodPayment) async throws -> MethodOutcome {
        guardLock.withLock {
            payloads.append(payment.payload)
            if paid[payment.attemptId] == nil { paid[payment.attemptId] = clock!() }
        }
        return .paid(proofJson: evidence(payment.attemptId), paidAtMs: nil)
    }
    override func payment(attemptId: String) async throws -> MethodOutcome? {
        guardLock.withLock { paid[attemptId] == nil ? nil : .paid(proofJson: evidence(attemptId), paidAtMs: nil) }
    }
    override func verify(proof: MethodProof) async throws -> UInt64? {
        guardLock.withLock { proof.proofJson == evidence(proof.attemptId) ? paid[proof.attemptId] : nil }
    }
    override func settlementId(endpoint: String, proofJson: Data) throws -> Data? {
        guardLock.withLock { paid.keys.first { proofJson == evidence($0) }.map { Data($0.utf8) } }
    }
}
