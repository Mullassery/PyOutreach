// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "PyOutreachPush",
    platforms: [.iOS(.v15), .macOS(.v12)],
    products: [.library(name: "PyOutreachPush", targets: ["PyOutreachPush"])],
    targets: [
        .target(name: "PyOutreachPush"),
        .testTarget(name: "PyOutreachPushTests", dependencies: ["PyOutreachPush"]),
    ]
)
