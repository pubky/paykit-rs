package com.synonym.paykit.tests

import com.synonym.paykit.*

private const val RELAY_URL = "https://push.example/v1/hook"

// The device registers for pushes through the reference relay, which the test service answers
// itself (Dispatch spec 9; Dispatch wire 8.1, 8.3).
internal suspend fun checkPush(wallet: NativeWallet) {
    wallet.pushRelay("https://push.example", PushPlatform.Fcm).use { relay ->
        check(wallet.registerPush(relay, RELAY_URL, "fcm-token-1").handles == 1uL)
        // The same relay URL keeps the registration and its push key.
        check(wallet.registerPush(relay, RELAY_URL, "fcm-token-2").handles == 1uL)
        check(wallet.reregisterPush(relay) != null)
        check(wallet.rotatePushKey(relay).relayUrl == RELAY_URL)
        // The relay's refusal comes after the service start: the host registers again.
        try {
            wallet.registerPush(relay, RELAY_URL, "refused-fcm-token")
            error("registered a device token the relay refuses")
        } catch (error: WalletException.NeedsUser) {
            error.failure.use { check(it.code() == "push_relay_refused") }
        }
        try {
            wallet.registerPush(relay, RELAY_URL, "")
            error("registered an empty device token")
        } catch (error: WalletException.NotSent) {
            error.failure.use { check(it.code() == "client_usage") }
        }
        wallet.unregisterPush()
        check(wallet.reregisterPush(relay) == null)
    }
}
