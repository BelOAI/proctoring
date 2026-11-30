// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "ProctoringMacCapture",
    platforms: [.macOS(.v13)],
    products: [
        .library(name: "ProctoringMacCapture", type: .static, targets: ["ProctoringMacCapture"]),
    ],
    targets: [
        .target(name: "ProctoringMacCapture"),
        .testTarget(name: "ProctoringMacCaptureTests", dependencies: ["ProctoringMacCapture"]),
    ]
)
