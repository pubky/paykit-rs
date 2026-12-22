import Foundation
import Paykit

/// The host's Homeserver grants: its Homeserver can't be reached for the first one.
private actor Grants: GrantApprover {
    private(set) var asked: [[String]] = []

    func approveGrant(link: String, clientId: String, capabilities: String) async throws {
        asked.append([link, clientId, capabilities])
        if asked.count == 1 { throw GrantError.NotSent }
    }
}

/// Approve another app of the identity, as the wallet that holds its key, and finish the
/// approval at the next start (Dispatch spec 12.1; Dispatch wire 3.10.1).
func checkAppApproval(fixture: CheckoutFixture) async throws {
    let store = EnrollmentStore()
    let owned = try await fixture.appApproval(store: store)
    let host = owned.host()
    let identity = owned.identitySecret()
    let reference = Data(repeating: 33, count: 16)
    let clientKey = Data(repeating: 8, count: 32)
    let signIn = Data(repeating: 9, count: 32)
    let owner = WalletEnrollment(store: store)
    let paths = try await owner.beginEnrollment(reference: reference).appRecordPath + ":rw"
    let request = try await owner.prepareEnrollment(
        reference: reference, clientId: "wallet.example", clientKey: clientKey, capabilities: paths,
        authSecret: signIn, scopes: WalletScopes(pay: true))
    let own = try await host.approveOwnEnrollment(
        identitySecret: identity, dispatchOrigin: owned.dispatchOrigin(), signedRequest: request.signedRequest,
        clientId: "wallet.example", clientKey: clientKey, capabilities: paths, authSecret: signIn)
    try await owner.acceptApproval(reference: reference, identity: own.identity, claim: own.claim)
    let wallet = try await host.completeEnrollment(reference: reference)

    let link = try owned.link()
    let grants = Grants()
    let app = try await host.reviewApp(identitySecret: identity, link: link)
    let shown = app.summary()
    precondition(shown.scopes == [.contacts] && !shown.renews)
    let approved = try await app.approve(identitySecret: identity, grants: grants)
    precondition(approved == .pending)
    let resumed = try await host.resumeAppApprovals(identitySecret: identity, grants: grants)
    precondition(resumed.approvals.count == 1 && resumed.approvals[0].appId == shown.appId)
    precondition(resumed.approvals[0].outcome == .completed && resumed.periodicWorkError == nil)
    let asked = await grants.asked
    precondition(asked == Array(repeating: [link, shown.clientId, shown.capabilities], count: 2))
    try await owned.appJoins()
    let apps = try await host.apps(identitySecret: identity)
    precondition(apps.contains { $0.appId == shown.appId && $0.standing == .listed })
    try await wallet.shutdown()
}
