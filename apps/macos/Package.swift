// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "AnsiApp",
    platforms: [
        .macOS(.v14),
    ],
    products: [
        .library(name: "NineP", targets: ["NineP"]),
        .library(name: "AnsiRuntime", targets: ["AnsiRuntime"]),
        .executable(name: "AnsiApp", targets: ["AnsiApp"]),
    ],
    targets: [
        .target(
            name: "NineP",
            path: "Sources/NineP"
        ),
        .target(
            name: "AnsiRuntime",
            dependencies: ["NineP"],
            path: "Sources/AnsiRuntime"
        ),
        .executableTarget(
            name: "AnsiApp",
            dependencies: ["AnsiRuntime", "NineP"],
            path: "Sources/AnsiApp"
        ),
        .testTarget(
            name: "NinePTests",
            dependencies: ["NineP", "AnsiRuntime"],
            path: "Tests/NinePTests"
        ),
    ]
)
