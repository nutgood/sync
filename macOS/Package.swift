// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "Drive",
    platforms: [.macOS("27.0")],
    products: [.executable(name: "Drive", targets: ["Drive"])],
    targets: [
        .target(name: "DriveKit"),
        .target(name: "DriveUI", dependencies: ["DriveKit"]),
        .executableTarget(name: "Drive", dependencies: ["DriveKit", "DriveUI"]),
        .testTarget(name: "DriveKitTests", dependencies: ["DriveKit"]),
        .testTarget(name: "DriveUITests", dependencies: ["DriveKit", "DriveUI"]),
    ],
    swiftLanguageModes: [.v5]
)
