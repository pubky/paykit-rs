package com.synonym.paykit.tests

import com.synonym.paykit.*

private const val RELAY_URL = "https://push.example/v1/hook"

// The device registers for pushes through the reference relay, which the test service answers
// itself (Dispatch spec 9; Dispatch wire 8.1, 8.3).
internal suspend fun checkPush(wallet: NativeWallet) {
    val relay = WalletPushRelay(origin = "https://push.example", platform = PushPlatform.Fcm)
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
    check(wallet.registerPush(relay, RELAY_URL, "fcm-token-3").handles == 1uL)
    // Inputs the relay would refuse are refused before anything is sent, and the registration
    // in place stays.
    try {
        wallet.registerPush(relay, RELAY_URL, "")
        error("registered an empty device token")
    } catch (error: WalletException.InvalidInput) {
        check(error.field == "device_token")
    }
    try {
        wallet.registerPush(relay, "https://other.example/v1/hook", "fcm-token-3")
        error("registered a relay URL on another host than the relay")
    } catch (error: WalletException.InvalidInput) {
        check(error.field == "relay_url")
    }
    check(wallet.reregisterPush(relay)?.relayUrl == RELAY_URL)
    wallet.unregisterPush()
    check(wallet.reregisterPush(relay) == null)
}
