// swift-tools-version: 5.9
import PackageDescription

// paykit-ffi/build.sh renders this at a release, with the release tag and the checksum of the
// archive attached to it, as the Package.swift at the repository root.
let tag = "v0.2.0-rc17"
let checksum = "631bd3c6ac4dcb8b88a8d145790730e2d454689d53fc1484fd3bc29588266b3a"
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
