import Foundation
import Paykit

private func allowanceUsageRefusal(_ call: () async throws -> Void) async throws {
    do {
        try await call()
        preconditionFailure("expected an Allowance usage refusal")
    } catch WalletError.NotSent(let failure) {
        precondition(failure.code() == "usage")
    }
}

private func allowanceNotFound(_ call: () async throws -> Void) async throws {
    do {
        try await call()
        preconditionFailure("expected an absent Allowance")
    } catch WalletError.Permanent(let failure) {
        precondition(failure.code() == "not_found")
    }
}

private func allowanceNotListed(_ call: () async throws -> Void) async throws {
    do {
        try await call()
        preconditionFailure("expected the Allowance to be unlisted")
    } catch WalletError.RetryLater(let failure) {
        precondition(failure.code() == "records_not_listed")
    }
}

private func pendingProposalsFull(_ call: () async throws -> Void) async throws {
    do {
        try await call()
        preconditionFailure("expected the pending proposals to be full")
    } catch WalletError.NeedsUser(let failure) {
        precondition(failure.code() == "pending_proposals_full")
    }
}

/// Propose, inspect and withdraw the wallet's own pending Allowances (Paykit spec 8.3.1).
func checkAllowances(fixture: CheckoutFixture, wallet: NativeWallet) async throws {
    let peer = fixture.payee()
    let terms = AllowanceTerms(
        asset: "btc", perPaymentAmount: PerPaymentRange(minimum: Amount(asset: "btc", value: "0.01"),
                                                        maximum: Amount(asset: "btc", value: "2.00")),
        periodLimits: [PeriodLimit(amountLimit: nil, paymentCountLimit: 3, period: .rolling(every: 1, unit: "week"))],
        lifetimeAmountLimit: Amount(asset: "btc", value: "10.0"), activeFrom: nil, expiresAt: nil,
        allowedPaymentEndpointIdentifiers: ["btc-lightning-bolt11"]
    )

    // Read the unlisted backup in a separate store, before its first receive (Paykit spec 6).
    let host = fixture.hostForStore(store: EnrollmentStore())
    let restored = try await host.restore(appId: wallet.appId(), bytes: wallet.backup())
    do {
        let unlisted = try await restored.allowances()
        precondition(unlisted.entries.isEmpty && !unlisted.complete)
        try await allowanceNotListed { _ = try await restored.allowance(record: Data(count: 32)) }
    } catch {
        try await restored.shutdown()
        throw error
    }
    try await restored.shutdown()
    let before = try await wallet.allowances().entries.map(\.allowanceId)
    do {
        _ = try await wallet.proposeExecutableAllowance(to: peer, terms: terms, userConfirmed: false)
        preconditionFailure("proposed automatic payments without confirmation")
    } catch WalletError.InvalidInput(let field) {
        precondition(field == "user_confirmed")
    }

    var proposals: [SentAllowance] = []
    func withdraw() async throws {
        for proposal in proposals {
            let end = try await wallet.endAllowance(record: proposal.record)
            precondition(end != proposal.msgId && UUID(uuidString: end) != nil)
        }
    }
    do {
        // Eight own pending proposals to one counterparty fill its limit (Paykit spec 8.3.1).
        for index in 0..<8 {
            let role: AllowanceRole = index == 0 ? .allower : .allowee
            let sent: SentAllowance
            if role == .allowee {
                sent = try await wallet.proposeAllowance(to: peer, role: role, terms: terms)
            } else {
                sent = try await wallet.proposeExecutableAllowance(to: peer, terms: terms, userConfirmed: true)
            }
            proposals.append(sent)
            precondition(sent.record.count == 32 && UUID(uuidString: sent.allowanceId) != nil)
            precondition(UUID(uuidString: sent.msgId) != nil)
            precondition(sent.delivery == .queued(tries: 0, lastError: nil))
            let delivery = try await wallet.messageDeliveryAfterTry(msgId: sent.msgId)
            guard case .accepted? = delivery else { preconditionFailure("proposal was not delivered") }
            let view = try await wallet.allowance(record: sent.record)
            precondition(view.allowanceId == sent.allowanceId && view.record == sent.record)
            precondition(view.counterparty == peer && view.proposedHere && view.role == role)
            precondition(view.status == .proposed && view.terms == terms)
            precondition(!view.consented && !view.confirmationNeeded && view.executorAppId == nil)
            precondition(view.blocked == false && view.hold.record() == sent.record)
        }
        let listed = try await wallet.allowances().entries.map(\.allowanceId)
        precondition(Set(listed) == Set(before + proposals.map(\.allowanceId)))
        try await pendingProposalsFull { _ = try await wallet.proposeAllowance(to: peer, role: .allowee, terms: terms) }
        try await pendingProposalsFull {
            _ = try await wallet.proposeExecutableAllowance(to: peer, terms: terms, userConfirmed: true)
        }

        guard let record = proposals.first?.record else { preconditionFailure("missing proposal") }
        try await allowanceUsageRefusal { _ = try await wallet.acceptAllowance(record: record) }
        try await allowanceUsageRefusal { _ = try await wallet.acceptExecutableAllowance(record: record, userConfirmed: true) }
        do {
            _ = try await wallet.acceptExecutableAllowance(record: record, userConfirmed: false)
            preconditionFailure("accepted automatic payments without confirmation")
        } catch WalletError.InvalidInput(let field) {
            precondition(field == "user_confirmed")
        }
        try await allowanceUsageRefusal { _ = try await wallet.rejectAllowance(record: record) }
        try await allowanceUsageRefusal { try await wallet.discardPendingAllowance(record: record) }
    } catch {
        try await withdraw()
        throw error
    }
    try await withdraw()
    guard let withdrawn = proposals.first?.record else { preconditionFailure("missing withdrawal") }
    try await allowanceNotFound { _ = try await wallet.endAllowance(record: withdrawn) }
    try await allowanceNotFound { _ = try await wallet.allowance(record: withdrawn) }
    let remaining = try await wallet.allowances().entries.map(\.allowanceId)
    precondition(Set(remaining) == Set(before))

    // The shop proposes in each role. The wallet accepts each and ends it, then rejects a third
    // proposal (Paykit spec 8.3.1).
    func incoming(_ role: AllowanceRole) async throws -> Data {
        let id = try await fixture.proposeAllowance(role: role)
        try await wallet.finishReceive()
        guard let view = try await wallet.allowances().entries.first(where: { $0.allowanceId == id }) else {
            preconditionFailure("missing incoming proposal")
        }
        precondition(!view.proposedHere && view.role == role && view.status == .proposed)
        precondition(view.counterparty == peer && view.terms == terms)
        return view.record
    }
    func status(_ record: Data) async throws -> AllowanceStatus {
        try await wallet.allowance(record: record).status
    }
    for role in [AllowanceRole.allowee, .allower] {
        let record = try await incoming(role)
        let accepted = role == .allower
            ? try await wallet.acceptExecutableAllowance(record: record, userConfirmed: true)
            : try await wallet.acceptAllowance(record: record)
        let acceptedStatus = try await status(record)
        precondition(UUID(uuidString: accepted) != nil && acceptedStatus == .accepted)
        let ended = try await wallet.endAllowance(record: record)
        let endedStatus = try await status(record)
        precondition(UUID(uuidString: ended) != nil && endedStatus == .ended)
    }
    // A rejected proposal is removed; a second rejection finds nothing (Paykit spec 8.3.1).
    let declined = try await incoming(.allower)
    let rejection = try await wallet.rejectAllowance(record: declined)
    precondition(UUID(uuidString: rejection) != nil)
    try await allowanceNotFound { _ = try await wallet.allowance(record: declined) }
    try await allowanceNotFound { _ = try await wallet.rejectAllowance(record: declined) }
}
