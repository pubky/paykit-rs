import Foundation
import Paykit

private let relayUrl = "https://push.example/v1/hook"

/// The device registers for pushes through the reference relay, which the test service answers
/// itself (Dispatch spec 9; Dispatch wire 8.1, 8.3).
func checkPush(fixture: CheckoutFixture, wallet: NativeWallet) async throws {
    let relay = try WalletPushRelay(host: fixture.host(), origin: "https://push.example", platform: .apns(env: .sandbox))
    func refused(_ token: String, _ code: String) async throws {
        do {
            _ = try await wallet.registerPush(relay: relay, relayUrl: relayUrl, deviceToken: token)
            preconditionFailure("registered a device token the relay refuses")
        } catch WalletError.NotSent(let failure) {
            precondition(failure.code() == code)
        }
    }
    let first = try await wallet.registerPush(relay: relay, relayUrl: relayUrl, deviceToken: "apns-token-1")
    // The same relay URL keeps the registration and its push key.
    let second = try await wallet.registerPush(relay: relay, relayUrl: relayUrl, deviceToken: "apns-token-2")
    precondition(first.handles == 1 && second.handles == 1)
    let kept = try await wallet.reregisterPush(relay: relay)
    precondition(kept != nil)
    let rotated = try await wallet.rotatePushKey(relay: relay)
    precondition(rotated.relayUrl == relayUrl)
    try await refused("refused-apns-token", "push_relay_refused")
    try await refused("", "client_usage")
    try await wallet.unregisterPush()
    let removed = try await wallet.reregisterPush(relay: relay)
    precondition(removed == nil)
}
