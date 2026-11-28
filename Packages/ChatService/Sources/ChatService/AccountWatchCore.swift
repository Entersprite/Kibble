import ChatAPI
import Foundation
internal import KibbleServiceFFI

enum AccountWatchCore {
    static func visible(_ record: AccountRecord, to context: ServiceSessionContext) -> Bool {
        kibble_account_watch_visible(
            record.principalID == context.principalID, context.allowsAccount(record.id)
        )
    }

    static func visible(_ link: AccountLinkRecord, to context: ServiceSessionContext) -> Bool {
        kibble_account_watch_link_visible(
            context.canLinkAccounts, link.principalID == context.principalID,
            link.deviceID == context.deviceID,
            link.targetAccountID.map { context.allowsAccount($0) } ?? true, AccountLinkFlow.isTerminal(link)
        )
    }

    static func ready(_ record: AccountRecord, status: RuntimeStatusEntry?, runtimeID: UUID?) -> Bool {
        kibble_account_watch_ready(
            record.isEnabled, record.isRemoving, record.authenticationState != nil,
            status?.instanceID == runtimeID, status?.revision == record.currentRevision
        )
    }

    static func encode(accounts: [AccountSummary], pendingLinks: [AccountLinkSummary]) throws -> Data {
        guard let encodedAccounts = try? ServiceCodec.encode(accounts),
              let encodedLinks = try? ServiceCodec.encode(pendingLinks) else {
            // Use the full snapshot codec for its original diagnostic paths.
            let snapshot = AccountStateSnapshot(accounts: accounts, pendingLinks: pendingLinks)
            let bytes = try ServiceCodec.encode(snapshot)
            guard bytes.count <= 4 * 1024 * 1024 else { throw ServiceFailure.frameTooLarge }
            return bytes
        }
        let accounts = encodedAccounts as NSData
        let links = encodedLinks as NSData
        defer { withExtendedLifetime((accounts, links)) {} }
        var output = Data()
        let written = withUnsafeMutablePointer(to: &output) {
            kibble_account_watch_snapshot(
                borrowServiceWireBytes(accounts), borrowServiceWireBytes(links), $0, appendServiceWireBytes
            )
        }
        guard written else { throw ServiceFailure.frameTooLarge }
        return output
    }
}
