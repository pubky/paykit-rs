import Foundation
import Paykit

private let relayUrl = "https://push.example/v1/hook"

/// An APNs device token as the relay takes one: 32 bytes as 64 hex digits.
private func apnsToken(_ byte: String) -> String { String(repeating: byte, count: 32) }

/// The device registers for pushes through the reference relay, which the test service answers
/// itself (Dispatch spec 9; Dispatch wire 8.1, 8.3).
func checkPush(wallet: NativeWallet) async throws {
    let relay = WalletPushRelay(origin: "https://push.example", platform: .apns(env: .sandbox))
    let first = try await wallet.registerPush(relay: relay, relayUrl: relayUrl, deviceToken: apnsToken("a1"))
    // The same relay URL keeps the registration and its push key.
    let second = try await wallet.registerPush(relay: relay, relayUrl: relayUrl, deviceToken: apnsToken("b2"))
    precondition(first.handles == 1 && second.handles == 1)
    let kept = try await wallet.reregisterPush(relay: relay)
    precondition(kept != nil)
    let rotated = try await wallet.rotatePushKey(relay: relay)
    precondition(rotated.relayUrl == relayUrl)
    // The relay's refusal comes after the service start: the host registers again.
    do {
        _ = try await wallet.registerPush(relay: relay, relayUrl: relayUrl, deviceToken: "refused-apns-token")
        preconditionFailure("registered a device token the relay refuses")
    } catch WalletError.NeedsUser(let failure) {
        precondition(failure.code() == "push_relay_refused")
    }
    let again = try await wallet.registerPush(relay: relay, relayUrl: relayUrl, deviceToken: apnsToken("c3"))
    precondition(again.handles == 1)
    // Inputs the relay would refuse are refused before anything is sent, and the registration
    // in place stays.
    do {
        _ = try await wallet.registerPush(relay: relay, relayUrl: relayUrl, deviceToken: "")
        preconditionFailure("registered an empty device token")
    } catch WalletError.InvalidInput(let field) {
        precondition(field == "device_token")
    }
    do {
        _ = try await wallet.registerPush(
            relay: relay, relayUrl: "https://other.example/v1/hook", deviceToken: apnsToken("c3"))
        preconditionFailure("registered a relay URL on another host than the relay")
    } catch WalletError.InvalidInput(let field) {
        precondition(field == "relay_url")
    }
    let unchanged = try await wallet.reregisterPush(relay: relay)
    precondition(unchanged?.relayUrl == relayUrl)
    try await wallet.unregisterPush()
    let removed = try await wallet.reregisterPush(relay: relay)
    precondition(removed == nil)
}
