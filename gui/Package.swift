// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "EasyRNDIS",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "EasyRNDIS", targets: ["EasyRNDIS"])
    ],
    targets: [
        .executableTarget(
            name: "EasyRNDIS",
            path: "Sources/EasyRNDIS"
        )
    ]
)
