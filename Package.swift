// swift-tools-version: 5.9
import PackageDescription

// paykit-ffi/build.sh renders this at a release, with the release tag and the checksum of the
// archive attached to it, as the Package.swift at the repository root.
let tag = "v0.2.0-rc20"
let checksum = "f93fca520f371c2a3dcdd40b66e784d9b2e9a6bf50b037ce8a6eaa8335bbd989"
let url = "https://github.com/pubky/paykit-rs/releases/download/\(tag)/Paykit.xcframework.zip"

let package = Package(
    name: "Paykit",
    platforms: [.iOS(.v15)],
    products: [.library(name: "Paykit", targets: ["Paykit"])],
    targets: [
        .binaryTarget(name: "PaykitFFI", url: url, checksum: checksum),
        .target(
            name: "Paykit",
            dependencies: ["PaykitFFI"],
            path: "paykit-ffi/bindings/ios",
            sources: ["Paykit.swift", "WalletRedaction.swift"]
        )
    ],
    swiftLanguageVersions: [.v5]
)
