import ChatAPI
import ChatService
import ChatServiceStorage
import Foundation
import LocalBridgeBackend

extension SystemAccountHost {
    func startSwiftService(in directory: URL) async throws -> ChatService {
        let ownership = try FileServiceOwnership(file: directory.appendingPathComponent("service.lock"))
        let lease = try ownership.acquire()
        let instanceID = try LocalServiceIdentity.loadOrCreate(in: directory)
        let registryPath = directory.appendingPathComponent("registry.sqlite").path
        let registry = try SQLiteAccountRegistry(path: registryPath)
        let providers = try await makeProviders(registry, directory: directory, instanceID: instanceID)
        try Task.checkCancellation()
        let service = try makeService(
            registry: registry, providers: providers, directory: directory,
            lease: lease, instanceID: instanceID
        )
        self.service = service
        self.registry = registry
        try await service.restore()
        return service
    }

    private func makeService(
        registry: SQLiteAccountRegistry, providers: any AccountProviderFactory, directory: URL,
        lease: any ServiceOwnershipLease, instanceID: ServiceInstanceID
    ) throws -> ChatService {
        let notificationHost = makeNotificationHost(service: instanceID, directory: directory)
        let preferenceNamespace = try ServiceCodec.encode(instanceID).base64EncodedString() + "."
        return ChatService(
            registry: registry,
            storage: SQLiteServiceStorageFactory(directory: directory.appendingPathComponent("service")),
            providers: providers,
            transferFiles: DirectoryTransferStorageFactory(directory: directory
                .appendingPathComponent("transfers")),
            linkCustody: custody, ownership: GrantedFixtureOwnership(lease: lease),
            policies: NativeAccountPolicies(
                base: registry,
                namespace: preferenceNamespace,
                preferenceSuite: usesGoogleAccounts ? nil : "com.entersprite.kibble.multi-account-fixture"
            ),
            notificationHost: notificationHost,
            instanceID: instanceID
        )
    }

    private func makeProviders(
        _ registry: SQLiteAccountRegistry, directory: URL, instanceID: ServiceInstanceID
    ) async throws -> any AccountProviderFactory {
        let accountProviders: any AccountProviderFactory
        if usesGoogleAccounts {
            deviceID = try ServiceDeviceID(FileNotificationSettingsStore(
                directory: SystemLaunchServices.supportDirectory()
            ).deviceID())
            let custody = try LocalAccountCustody(
                storage: KeychainSecretStorage(service: KeychainCredentialStore.defaultService),
                instanceID: instanceID
            )
            self.custody = custody
            try await migrateLegacy(
                into: directory,
                instance: instanceID,
                registry: registry,
                custody: custody
            )
            accountProviders = NativeAccountProviders(
                custody: custody, directory: directory.appendingPathComponent("providers"),
                device: deviceID, bindings: callBindings, diagnostics: diagnostics
            )
        } else {
            try seed(registry, directory: directory)
            accountProviders = providers
        }
        return accountProviders
    }
}

private struct GrantedFixtureOwnership: ServiceOwnership {
    let lease: any ServiceOwnershipLease
    func acquire() -> any ServiceOwnershipLease {
        lease
    }
}
