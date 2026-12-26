package com.synonym.paykit.tests

import com.synonym.paykit.*

/** The host's Homeserver grants: its Homeserver can't be reached for the first one. */
private class Grants : GrantApprover {
    val asked = mutableListOf<Triple<String, String, String>>()
    override suspend fun approveGrant(link: String, clientId: String, capabilities: String) {
        asked.add(Triple(link, clientId, capabilities))
        if (asked.size == 1) throw GrantException.NotSent()
    }
}

// Approve another app of the identity, as the wallet that holds its key, and finish the
// approval at the next start (Dispatch spec 12.1; Dispatch wire 3.10.1). Both apps ask for
// further paths on the Homeserver (Dispatch wire 3.9 step 3). The wallet's own app then leaves
// (Dispatch spec 12.3).
internal suspend fun checkAppApproval(fixture: CheckoutFixture) {
    val store = EnrollmentStore()
    fixture.appApproval(store).use { owned ->
        owned.host().use { host ->
            val identity = owned.identitySecret()
            val reference = ByteArray(16) { 33 }
            val clientKey = ByteArray(32) { 8 }
            val signIn = ByteArray(32) { 9 }
            val signerId = WalletEnrollment(store).use { owner ->
                val scopes = WalletScopes(pay = true)
                val paths = owner.beginEnrollment(reference, scopes).capabilities +
                    ",/pub/pubky.app/files/:rw,/priv/social/v1/_migrated.json:r"
                val request = owner.prepareEnrollment(reference, "wallet.example", clientKey, paths, signIn,
                    scopes)
                val own = host.approveOwnEnrollment(identity, owned.dispatchOrigin(), request.signedRequest,
                    "wallet.example", clientKey, paths, signIn)
                check(own.caps == paths)
                owner.acceptApproval(reference, own.identity, own.claim)
                own.signerId
            }
            host.completeEnrollment(reference).use { wallet ->
                val link = owned.link()
                val grants = Grants()
                host.reviewApp(identity, link).use { app ->
                    val shown = app.summary()
                    check(shown.scopes == listOf(AppScope.Contacts) && !shown.renews)
                    check(shown.grantPaths ==
                        listOf(GrantPathView("/pub/pubky.app/profile.json", PathAccessKind.READ_WRITE, null)))
                    check(app.approve(identity, grants) == AppApprovalOutcome.PENDING)
                    val resumed = host.resumeAppApprovals(identity, grants)
                    val approval = resumed.approvals.single()
                    check(approval.appId.contentEquals(shown.appId))
                    check(approval.outcome == AppApprovalOutcome.COMPLETED && resumed.periodicWorkError == null)
                    check(grants.asked == List(2) { Triple(link, shown.clientId, shown.capabilities) })
                    owned.appJoins()
                    val listed = host.apps(identity).single { it.appId.contentEquals(shown.appId) }
                    check(listed.standing == AppStandingView.Listed)
                }
                // This device signs already, so the restore changes nothing.
                val restored = host.restoreOwnSigner(identity, signerId)
                check(restored.signerId.contentEquals(signerId))
                check(restored.cutOff.isEmpty() && !restored.recordsReplaced)
                // The Dispatch serves the account, so there is nothing to start again. The survey
                // of a start reads only, and no app would have to connect again.
                check(wallet.accountLoss() == null)
                val start = host.surveyAccountStart(identity, signerId, owned.dispatchOrigin())
                check(start.loss.generation == 1uL && start.cutOff.isEmpty())
                val elsewhere = "http://not-https.example"
                val lost = AccountLoss(elsewhere, 1uL, AccountLossReason.DATA_LOST)
                for ((saved, loss) in listOf(signerId to lost, null to null)) {
                    try {
                        host.startAccountAgain(identity, saved, elsewhere, loss)
                        error("an unusable origin was taken")
                    } catch (refused: WalletException.InvalidInput) {
                        check(refused.field == "dispatch origin")
                    }
                }
                check(wallet.leaveDispatch(5_000uL) == LeaveOutcome.LEFT)
                wallet.shutdown()
            }
        }
    }
}
