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
/// approval at the next start (Dispatch spec 12.1; Dispatch wire 3.10.1). Both apps ask for
/// further paths on the Homeserver (Dispatch wire 3.9 step 3). The wallet's own app then leaves
/// (Dispatch spec 12.3).
func checkAppApproval(fixture: CheckoutFixture) async throws {
    let store = EnrollmentStore()
    let owned = try await fixture.appApproval(store: store)
    let host = owned.host()
    let identity = owned.identitySecret()
    let reference = Data(repeating: 33, count: 16)
    let clientKey = Data(repeating: 8, count: 32)
    let signIn = Data(repeating: 9, count: 32)
    let owner = WalletEnrollment(store: store)
    let scopes = WalletScopes(pay: true)
    let begun = try await owner.beginEnrollment(reference: reference, scopes: scopes)
    let paths = begun.capabilities + ",/pub/pubky.app/files/:rw,/priv/social/v1/_migrated.json:r"
    let request = try await owner.prepareEnrollment(
        reference: reference, clientId: "wallet.example", clientKey: clientKey, capabilities: paths,
        authSecret: signIn, scopes: scopes)
    let own = try await host.approveOwnEnrollment(
        identitySecret: identity, dispatchOrigin: owned.dispatchOrigin(), signedRequest: request.signedRequest,
        clientId: "wallet.example", clientKey: clientKey, capabilities: paths, authSecret: signIn)
    precondition(own.caps == paths)
    try await owner.acceptApproval(reference: reference, identity: own.identity, claim: own.claim)
    let wallet = try await host.completeEnrollment(reference: reference)

    let link = try owned.link()
    let grants = Grants()
    let app = try await host.reviewApp(identitySecret: identity, link: link)
    let shown = app.summary()
    precondition(shown.scopes == [.contacts] && !shown.renews)
    precondition(shown.grantPaths ==
        [GrantPathView(path: "/pub/pubky.app/profile.json", access: .readWrite, purpose: nil)])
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
    // This device signs already, so the restore changes nothing.
    let restored = try await host.restoreOwnSigner(identitySecret: identity, signerId: own.signerId)
    precondition(restored.signerId == own.signerId && restored.cutOff.isEmpty && !restored.recordsReplaced)
    // The Dispatch serves the account, so there is nothing to start again. The survey of a start
    // reads only, and no app would have to connect again.
    let loss = try await wallet.accountLoss()
    precondition(loss == nil)
    let start = try await host.surveyAccountStart(
        identitySecret: identity, signerId: own.signerId, dispatchOrigin: owned.dispatchOrigin())
    precondition(start.loss.generation == 1 && start.cutOff.isEmpty)
    let elsewhere = "http://not-https.example"
    let lost = AccountLoss(dispatchOrigin: elsewhere, generation: 1, reason: .dataLost)
    let calls: [(Data?, AccountLoss?)] = [(own.signerId, lost), (nil, nil)]
    for (saved, loss) in calls {
        do {
            _ = try await host.startAccountAgain(
                identitySecret: identity, signerId: saved, dispatchOrigin: elsewhere, loss: loss)
            preconditionFailure("an unusable origin was taken")
        } catch WalletError.InvalidInput(let field) {
            precondition(field == "dispatch origin")
        }
    }
    let left = try await wallet.leaveDispatch(limitMs: 5_000)
    precondition(left == .left)
    try await wallet.shutdown()
}
