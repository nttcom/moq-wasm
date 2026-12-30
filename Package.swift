// swift-tools-version: 6.0
import PackageDescription

// Explicit target paths keep SwiftPM and Xcode from scanning the rest of the
// repository.
let package = Package(
    name: "MoqWasm",
    platforms: [.iOS(.v16)],
    products: [
        .library(name: "MoqWasm", targets: ["MoqWasm"]),
    ],
    targets: [
        .binaryTarget(
            name: "moq_wasm_mobileFFI",
            path: "sdk/swift/build/MoqWasmFFI.xcframework"
        ),
        .target(
            name: "MoqWasm",
            dependencies: ["moq_wasm_mobileFFI"],
            path: "sdk/swift/Sources/MoqWasm",
            resources: [.process("PrivacyInfo.xcprivacy")],
            linkerSettings: [
                .linkedFramework("AVFAudio"),
                .linkedFramework("AVFoundation"),
                .linkedFramework("AudioToolbox"),
                .linkedFramework("CoreFoundation"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("Security"),
                .linkedFramework("SwiftUI"),
                .linkedFramework("UIKit"),
                .linkedFramework("VideoToolbox"),
            ]
        ),
        .testTarget(
            name: "MoqWasmTests",
            dependencies: ["MoqWasm"],
            path: "sdk/swift/Tests/MoqWasmTests"
        ),
    ]
)
