// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "Drive",
    platforms: [.macOS("27.0")],
    products: [
        .executable(name: "Drive", targets: ["Drive"]),
        .executable(name: "DriveFileProvider", targets: ["ProviderEntry"]),
    ],
    targets: [
        .target(name: "FinderKit", swiftSettings: [.unsafeFlags(["-application-extension"])]),
        .target(name: "DriveProvider", dependencies: ["FinderKit"], swiftSettings: [.unsafeFlags(["-application-extension"])]),
        .executableTarget(name: "ProviderEntry", dependencies: ["DriveProvider"],
                          swiftSettings: [.unsafeFlags(["-application-extension"])],
                          linkerSettings: [.unsafeFlags(["-Xlinker", "-e", "-Xlinker", "_NSExtensionMain"])]),
        .target(name: "DriveKit", dependencies: ["FinderKit"]),
        .target(name: "DriveUI", dependencies: ["DriveKit"]),
        .executableTarget(name: "Drive", dependencies: ["DriveKit", "DriveUI"]),
        .executableTarget(name: "FinderProbe", dependencies: ["DriveKit"], path: "Tests/FinderProbe"),
        .testTarget(name: "DriveKitTests", dependencies: ["DriveKit"]),
        .testTarget(name: "DriveProviderTests", dependencies: ["DriveKit", "DriveProvider", "FinderKit"]),
        .testTarget(name: "DriveUITests", dependencies: ["DriveKit", "DriveUI", "DriveProvider", "FinderKit"]),
    ],
    swiftLanguageModes: [.v5]
)
