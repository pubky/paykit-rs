import Foundation
import Paykit

/// A wallet with no recurring request can list its subscriptions (Paykit spec 8.2).
func checkPeriods(fixture: CheckoutFixture, wallet: NativeWallet, method: CheckoutMethod) async throws {
    // Payer reads wait for the wallet's first full read (Paykit spec 6).
    try await wallet.finishReceive()
    let requests = try await wallet.recurringRequests().entries
    precondition(requests.isEmpty)
    let key = Data(repeating: 0, count: 32)
    let missing = RequestId(payee: fixture.payee(), requestHash: key)
    let period = BillingPeriod(startsAt: 0, endsAt: fixture.nowMs())
    let details = PeriodDetails(
        billingPeriod: period,
        paymentEndpoints: [ListEndpoint(identifier: "btc-lightning-bolt11", payload: "lnbc1period")],
        rates: nil, expiresAtMs: period.endsAt
    )
    func missingRecord(_ call: () async throws -> SentMessage) async throws {
        do {
            _ = try await call()
            preconditionFailure("sent a message for a missing record")
        } catch WalletError.Permanent(let failure) {
            precondition(failure.code() == "not_found")
        }
    }
    try await missingRecord { try await wallet.sendPeriodDetails(record: key, details: details) }
    try await missingRecord { try await wallet.acceptSubscription(id: missing, options: nil) }
    try await missingRecord {
        try await wallet.acceptSubscription(
            id: missing, options: AcceptOptions(possiblyCancelledConfirmed: nil, blockedConfirmed: nil)
        )
    }
    try await missingRecord { try await wallet.acceptSubscriptionUnderAllowance(id: missing, allowance: key) }

    func refused(_ result: PaymentResult) {
        guard case let .error(.Permanent(failure)) = result.decision else {
            preconditionFailure("expected a missing request")
        }
        precondition(failure.code() == "not_found" && result.publicFailures.isEmpty)
    }
    let options = PaymentOptions(
        endpoint: nil, listApp: nil, publicEndpointsConfirmed: false,
        unconfirmedIdentityConfirmed: false, confirmedRefusals: []
    )
    refused(try await wallet.payPeriod(id: missing, period: period, options: options))
    refused(try await wallet.payPeriodAutomatically(id: missing, period: period, price: .requestedAmount))
    refused(try await wallet.payPeriodUnderAllowance(id: missing, period: period, endpoint: nil))

    // Read a restored copy before its first listing (Dispatch spec 12.4).
    let host = fixture.hostForStore(store: EnrollmentStore())
    let restored = try await host.restore(appId: wallet.appId(), bytes: wallet.backup())
    do {
        _ = try await restored.recurringRequests()
        preconditionFailure("listed recurring requests before the restored records were read")
    } catch WalletError.RetryLater(let failure) {
        precondition(failure.code() == "records_not_listed")
    }
    try await restored.shutdown()
    let remaining = try await wallet.recurringRequests().entries
    precondition(remaining.isEmpty)

    // The shop's recurring checkout is listed, accepted once, its first period paid, and cancelled
    // (Paykit spec 8.2).
    let id = try await fixture.sendRecurringCheckout()
    try await wallet.finishReceive()
    func listed() async throws -> RecurringRequest {
        guard let found = try await wallet.recurringRequests().entries.first(where: { $0.id.requestHash == id.requestHash }) else {
            preconditionFailure("missing recurring request")
        }
        return found
    }
    let open = try await listed()
    precondition(open.status == .open && open.amount == Amount(asset: "btc", value: "7"))
    precondition(open.recurrence.every == 1 && open.recurrence.unit == .day && open.periods.isEmpty)
    precondition(open.paymentReference == "checkout-7" && open.record.count == 32 && !open.manualOnly)
    // The host names the daily Billing Periods from the recurrence, anchored at its start (Paykit wire 4.4).
    let recurrence = open.recurrence
    guard let first = try billingPeriodAt(recurrence: recurrence, atMs: recurrence.startsAt) else {
        preconditionFailure("missing first period")
    }
    precondition(first.startsAt == recurrence.startsAt && first.endsAt == recurrence.startsAt + 86_400_000)
    let next = try billingPeriodAt(recurrence: recurrence, atMs: first.endsAt)
    precondition(next?.startsAt == first.endsAt)
    // The first period has no previous one; it may start at 0, so check before stepping back.
    if first.startsAt > 0 {
        let before = try billingPeriodAt(recurrence: recurrence, atMs: first.startsAt - 1)
        precondition(before == nil)
    }
    var invalid = recurrence
    invalid.every = 0
    do {
        _ = try billingPeriodAt(recurrence: invalid, atMs: recurrence.startsAt)
        preconditionFailure("named a period of an invalid recurrence")
    } catch WalletError.InvalidInput(let field) {
        precondition(field == "recurrence")
    }
    let acceptance = try await wallet.acceptSubscription(id: id, options: nil)
    precondition(acceptance.delivery == .queued(tries: 0, lastError: nil))
    let delivery = try await wallet.messageDeliveryAfterTry(msgId: acceptance.msgId)
    guard case .accepted? = delivery, UUID(uuidString: acceptance.msgId) != nil else {
        preconditionFailure("acceptance was not delivered")
    }
    let subscribed = try await listed()
    precondition(subscribed.status == .subscribed)
    do {
        _ = try await wallet.acceptSubscription(id: id, options: nil)
        preconditionFailure("accepted a subscription twice")
    } catch WalletError.Permanent(let failure) {
        precondition(failure.code() == "subscribed")
    }
    try await checkPeriodPayment(wallet: wallet, id: id, period: first, method: method)
    _ = try await wallet.cancelRequest(id: id, reason: "test subscription")
    let cancelled = try await listed()
    precondition(cancelled.status == .cancelled)
}

/// The first period's approval screen, and the payment of only what it showed (Paykit spec 8.1, 8.2).
private func checkPeriodPayment(wallet: NativeWallet, id: RequestId, period: BillingPeriod,
                                method: CheckoutMethod) async throws {
    try await wallet.finishReceive()
    func options(endpoint: String? = nil, listApp: Data? = nil, hash: Data? = nil, shown: Amount? = nil,
                 early: Bool = false) -> PaymentOptions {
        PaymentOptions(endpoint: endpoint, listApp: listApp, publicEndpointsConfirmed: false,
                       unconfirmedIdentityConfirmed: false, confirmedRefusals: [],
                       expectedPayloadHash: hash, expectedAmount: shown, earlyPaymentConfirmed: early)
    }
    let calls = method.calls
    let listed = try await wallet.periodDestinationPreview(id: id, period: period, options: options())
    precondition(listed.count == 1 && listed[0].confirmations.isEmpty)
    let destination = listed[0]
    precondition(destination.identifier == "btc-lightning-bolt11" && destination.payload == "lnbc1checkout")
    precondition(destination.amount == Amount(asset: "btc", value: "7"))
    func approved(_ hash: Data) -> PaymentOptions {
        options(endpoint: destination.identifier, listApp: destination.appId, hash: hash, shown: destination.amount)
    }
    let other = try await wallet.payPeriod(id: id, period: period, options: approved(Data(count: 32)))
    guard case let .error(.NeedsUser(refusal)) = other.decision else {
        preconditionFailure("paid another payload than the one shown")
    }
    precondition(refusal.code() == "destination_changed" && method.calls == calls)
    await method.release.signal()
    let paid = try await wallet.payPeriod(id: id, period: period, options: approved(destination.payloadHash))
    guard case .outcome(.paid) = paid.decision else { preconditionFailure("the period was not paid") }
    precondition(method.calls == calls + 1)
    // The next period is shown before it starts only for a user who chose to pay it early.
    let next = BillingPeriod(startsAt: period.endsAt, endsAt: period.endsAt + 86_400_000)
    do {
        _ = try await wallet.periodDestinationPreview(id: id, period: next, options: options())
        preconditionFailure("showed a period that hasn't started")
    } catch WalletError.NeedsUser(let failure) {
        precondition(failure.code() == "period_not_started")
    }
    let early = try await wallet.periodDestinationPreview(id: id, period: next, options: options(early: true))
    precondition(early.count == 1 && early[0].payload == "lnbc1checkout")
}
