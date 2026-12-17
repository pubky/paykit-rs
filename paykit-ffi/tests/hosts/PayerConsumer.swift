import Foundation
import Paykit

/// The generated Swift calls for the one-time payer's calls, on the wallet `driveConsumers` enrolled.
func checkPayer(fixture: CheckoutFixture, wallet: NativeWallet) async throws {
    let identity = try await wallet.identity()
    precondition(identity == fixture.identity())
    try await checkPayWithoutRequest(fixture: fixture, wallet: wallet)
}

/// A payment without a request to the shop's public endpoints, which it doesn't publish, is
/// refused before anything is paid (Paykit spec 4, 8.4). A payment to its list is left to the
/// Rust tests: with no list shared it asks the shop for one, which the later groups would see.
func checkPayWithoutRequest(fixture: CheckoutFixture, wallet: NativeWallet) async throws {
    try await wallet.finishReceive()
    let payee = fixture.payee()
    let amount = Amount(asset: "btc", value: "0.001")
    func options(endpoint: String? = nil, listApp: Data? = nil, publicEndpoints: Bool = false) -> PaymentOptions {
        PaymentOptions(endpoint: endpoint, listApp: listApp, publicEndpointsConfirmed: publicEndpoints,
                       unconfirmedIdentityConfirmed: false, confirmedRefusals: [])
    }
    let before = try await wallet.payments()
    do {
        _ = try await wallet.payWithoutRequest(payee: Data(count: 31), amount: amount, options: options())
        preconditionFailure("paid a malformed payee")
    } catch WalletError.InvalidInput(let field) {
        precondition(field == "payee identity")
    }
    do {
        _ = try await wallet.payWithoutRequest(payee: payee, amount: amount, options: options(listApp: Data(count: 15)))
        preconditionFailure("paid a malformed list app")
    } catch WalletError.InvalidInput(let field) {
        precondition(field == "list app")
    }
    let listed = try await wallet.payeePublicEndpoints(payee: payee, unconfirmedIdentityConfirmed: false)
    precondition(listed.endpoints.isEmpty)
    let chosen = options(endpoint: "btc-lightning-bolt11", publicEndpoints: true)
    let unpublished = try await wallet.payWithoutRequest(payee: payee, amount: amount, options: chosen)
    guard case let .error(.NotSent(refusal)) = unpublished.decision else {
        preconditionFailure("expected no public destination")
    }
    precondition(refusal.code() == "no_destination")
    let after = try await wallet.payments()
    precondition(after.count == before.count)
}
