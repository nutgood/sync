// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "Drive",
    platforms: [.macOS(.v14)],
    products: [.executable(name: "Drive", targets: ["Drive"])],
    targets: [
        .target(name: "DriveKit"),
        .target(name: "DriveUI", dependencies: ["DriveKit"]),
        .executableTarget(name: "Drive", dependencies: ["DriveKit", "DriveUI"]),
        .testTarget(name: "DriveKitTests", dependencies: ["DriveKit"]),
        .testTarget(name: "DriveUITests", dependencies: ["DriveKit", "DriveUI"]),
    ]
)
