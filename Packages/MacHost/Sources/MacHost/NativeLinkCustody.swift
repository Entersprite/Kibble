import ChatAPI
import ChatKit
import ChatService

typealias NativePreferenceCleanup = @Sendable (Member.ID) async throws -> Void

struct NativeAccountCustody: Sendable {
    let vault: any AccountLinkCustody
    let forgetPreferences: NativePreferenceCleanup
}

struct NativeCustodyWork: Decodable, Sendable {
    private enum Kind: String, Decodable {
        case verify, drainProvider, install, discardStaging, eraseGeneration, forgetPreferences
    }

    private enum Action: Sendable {
        case verify(AccountLinkRecord), install(AccountLinkRecord), discardStaging(AccountLinkRecord)
        case drainProvider(ConnectedAccountID), eraseGeneration(ConnectedAccountID, String)
        case forgetPreferences(Member.ID)
    }

    private enum CodingKeys: String, CodingKey {
        case ticket, kind, intent, account, generation, selfID
    }

    let ticket: String
    private let action: Action

    init(from decoder: any Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        ticket = try values.decode(String.self, forKey: .ticket)
        switch try values.decode(Kind.self, forKey: .kind) {
        case .verify: action = try .verify(values.decode(AccountLinkRecord.self, forKey: .intent))
        case .install: action = try .install(values.decode(AccountLinkRecord.self, forKey: .intent))
        case .discardStaging:
            action = try .discardStaging(values.decode(AccountLinkRecord.self, forKey: .intent))
        case .drainProvider:
            action = try .drainProvider(values.decode(ConnectedAccountID.self, forKey: .account))
        case .eraseGeneration:
            action = try .eraseGeneration(values.decode(ConnectedAccountID.self, forKey: .account),
                                          values.decode(String.self, forKey: .generation))
        case .forgetPreferences:
            action = try .forgetPreferences(values.decode(Member.ID.self, forKey: .selfID))
        }
    }

    func complete(
        using custody: NativeAccountCustody,
        drain: @Sendable (ConnectedAccountID) async throws -> Void
    ) async -> NativeCustodyReport {
        do {
            let verified: NativeCustodyReport.Identity?
            switch action {
            case let .verify(intent):
                let result = try await custody.vault.verify(intent)
                guard result.selfID.rawValue.utf8.count <= 512, result.label.utf8.count <= 512 else {
                    throw ServiceFailure.invalidResponse
                }
                verified = .init(selfID: result.selfID, label: result.label)
            case let .drainProvider(account):
                try await drain(account)
                verified = nil
            case let .install(intent):
                try await custody.vault.install(intent)
                verified = nil
            case let .discardStaging(intent):
                try await custody.vault.discardStaging(intent)
                verified = nil
            case let .eraseGeneration(account, generation):
                try await custody.vault.eraseGeneration(account: account, generation: generation)
                verified = nil
            case let .forgetPreferences(selfID):
                try await custody.forgetPreferences(selfID)
                verified = nil
            }
            return NativeCustodyReport(ticket: ticket, succeeded: true, verified: verified)
        } catch {
            return NativeCustodyReport(ticket: ticket, succeeded: false, verified: nil)
        }
    }
}

struct NativeCustodyReport: Encodable, Sendable {
    struct Identity: Encodable, Sendable {
        let selfID: Member.ID
        let label: String
    }

    let ticket: String
    let succeeded: Bool
    let verified: Identity?
}
