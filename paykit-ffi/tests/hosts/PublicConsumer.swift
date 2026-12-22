import Foundation
import Paykit

/// The payer's public Payment Endpoints and outbox (Paykit spec 4, Dispatch spec 11).
func checkPublic(fixture: CheckoutFixture, wallet: NativeWallet) async throws {
    let endpoints = try await wallet.ownPublicEndpoints()
    precondition(endpoints.isEmpty)
    let endpoint = PublicEndpoint(identifier: "btc-lightning-bolt11", payload: "lnbc1public")

    let published = try await wallet.setPublicEndpoint(identifier: endpoint.identifier, payload: endpoint.payload)
    let own = try await wallet.ownPublicEndpoints()
    guard case .published = published, own == [endpoint] else {
        preconditionFailure("the public Payment Endpoint was not published")
    }
    // No record base is left unread here, so the go-ahead changes nothing: the bytes are
    // checked as the `id` of an event, but no event is matched (Dispatch spec 4.2).
    try await wallet.buildOnHeldRecord(told: Data(count: 24))
    let kept = try await wallet.ownPublicEndpoints()
    precondition(kept == [endpoint])
    let removed = try await wallet.removePublicEndpoint(identifier: endpoint.identifier)
    let withdrawn = try await wallet.ownPublicEndpoints()
    precondition(withdrawn.isEmpty)
    let cleared = try await wallet.setPublicEndpoints(endpoints: [], expiresAtMs: fixture.nowMs())
    let refreshed = try await wallet.updateOwnRecord()
    guard case .published = removed, case .published = cleared, case .published = refreshed else {
        preconditionFailure("the cleared public record was not published")
    }
    let remaining = try await wallet.ownPublicEndpoints()
    precondition(remaining.isEmpty)
    try await wallet.flush()
    let delivery = try await wallet.messageDelivery(msgId: "00000000-0000-4000-8000-000000000000")
    precondition(delivery == nil)

    // A statement under the host's own label (Dispatch spec 13.2). The certificate is its signed
    // document bytes: the body and the signature, each after its length (Dispatch wire 2.2).
    let signed = try await wallet.signStatement(label: "example/v1/link", fields: [Data(count: 32)])
    let certificate = [UInt8](signed.certificate)
    let body = certificate.prefix(4).reduce(0) { $0 << 8 | Int($1) }
    precondition(signed.signature.count == 64 && body > 0 && certificate.count == body + 72)
    precondition(certificate[(body + 4)..<(body + 8)].elementsEqual([0, 0, 0, 64]))
    do {
        _ = try await wallet.signStatement(label: "paykit/v1/link", fields: [])
        preconditionFailure("signed under a reserved label")
    } catch WalletError.InvalidInput(let field) {
        precondition(field == "label")
    }
}
