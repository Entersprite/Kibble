import ChatAPI
import ChatServiceStorage
import Foundation
import LocalBridgeBackend

enum NativeAccountInstallation {
    case local
    case isolated(any SecretStorage)

    var usesLocalData: Bool {
        if case .local = self { return true }
        return false
    }

    var secrets: any SecretStorage {
        switch self {
        case .local: KeychainSecretStorage(service: KeychainCredentialStore.defaultService)
        case let .isolated(secrets): secrets
        }
    }
}

extension SystemAccountHost {
    func startNativeService(in directory: URL, installation: NativeAccountInstallation) async throws
        -> NativeServiceEndpoint {
        let endpoint = try NativeServiceEndpoint(directory: directory)
        nativeService = endpoint

        let instance = endpoint.instanceID
        let deviceDirectory = installation.usesLocalData
            ? try SystemLaunchServices.supportDirectory() : directory
        deviceID = try ServiceDeviceID(FileNotificationSettingsStore(directory: deviceDirectory).deviceID())
        let custody = try LocalAccountCustody(storage: installation.secrets, instanceID: instance)
        self.custody = custody

        if installation.usesLocalData {
            let registryPath = directory.appendingPathComponent("registry.sqlite").path
            let registry = try SQLiteAccountRegistry(path: registryPath)
            defer { try? registry.close() }
            try await migrateLegacy(into: directory, instance: instance, registry: registry, custody: custody)
        }
        if let platform = makeNotificationHost(service: instance, directory: directory) {
            let notifications = NativeNotificationPump(endpoint: endpoint, platform: platform)
            nativeNotifications = notifications
            try await notifications.start()
        }
        try await endpoint.enableAccountCustody(custody)
        if installation.usesLocalData {
            let calls = NativeCallPump(
                endpoint: endpoint, custody: custody, bindings: callBindings,
                device: .init(principal: principalID, device: deviceID)
            )
            nativeCalls = calls
            try await calls.start()
        }
        try await endpoint.startGoogleProviders { target, endpoint in
            try await SystemLaunchServices.startNativeAccount(target, custody: custody, endpoint: endpoint)
        }
        return endpoint
    }
}
