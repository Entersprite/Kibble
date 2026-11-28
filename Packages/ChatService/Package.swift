// swift-tools-version: 6.2
import PackageDescription

#if os(macOS)
    let serviceCore: Target = .binaryTarget(
        name: "KibbleServiceFFI",
        path: "Artifacts/KibbleServiceFFI.xcframework"
    )
    let storageCore: Target = .binaryTarget(
        name: "KibbleStorageFFI",
        path: "Artifacts/Storage/KibbleStorageFFI.xcframework"
    )
#else
    let serviceCore: Target = .systemLibrary(name: "KibbleServiceFFI", pkgConfig: "kibble-service-ffi")
    let storageCore: Target = .systemLibrary(name: "KibbleStorageFFI", pkgConfig: "kibble-storage-ffi")
#endif

let package = Package(
    name: "ChatService",
    platforms: [.macOS(.v26), .iOS(.v26)],
    products: [
        .library(name: "ChatService", targets: ["ChatService"]),
        .library(name: "ChatServiceStorage", targets: ["ChatServiceStorage"])
    ],
    dependencies: [
        .package(path: "../ChatAPI"), .package(path: "../ChatKit"),
        .package(path: "../ChatRules"), .package(path: "../SyncEngine"),
        .package(path: "../FixtureBackend"),
        .package(url: "https://github.com/groue/GRDB.swift.git", from: "7.0.0")
    ],
    targets: [
        .target(name: "ChatService", dependencies: ["ChatAPI", "ChatKit", "ChatRules", "KibbleServiceFFI"]),
        serviceCore,
        storageCore,
        .target(name: "ChatServiceStorage", dependencies: [
            "ChatService", "ChatAPI", "ChatKit", "ChatRules", "KibbleStorageFFI",
            .product(name: "ChatPersistence", package: "SyncEngine"),
            .product(name: "GRDB", package: "GRDB.swift")
        ]),
        .testTarget(name: "ChatServiceTests", dependencies: [
            "ChatService", "ChatServiceStorage", "FixtureBackend",
            .product(name: "InProcessChatTransport", package: "ChatAPI"),
            .product(name: "ChatPersistence", package: "SyncEngine"),
            .product(name: "GRDB", package: "GRDB.swift")
        ])
    ]
)
