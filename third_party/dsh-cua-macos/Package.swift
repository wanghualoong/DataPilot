// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "DataPilotCUA",
    platforms: [.macOS(.v14)],
    products: [.executable(name: "datapilot-cua", targets: ["CuaNative"])],
    targets: [
        .executableTarget(name: "CuaNative"),
        .testTarget(name: "CuaNativeTests", dependencies: ["CuaNative"], path: "tests/swift"),
    ],
    swiftLanguageModes: [.v6]
)
