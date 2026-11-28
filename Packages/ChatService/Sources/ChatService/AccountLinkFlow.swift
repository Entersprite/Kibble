import ChatAPI
import Foundation
internal import KibbleServiceFFI

enum AccountLinkFlow {
    enum Restore {
        case ignore, resume, cancel
    }

    enum Advance {
        case returnSummary, finalizeCommit, finalizeDuplicate, cancel, verify, install, unsupported
    }

    enum Cleanup: UInt8 {
        case cancel = 0
        case commit = 1
        case duplicate = 2
    }

    enum CleanupStep: UInt8 {
        case saveCanceling = 1
        case discardStaging = 2
        case eraseCandidate = 3
        case erasePrevious = 4
        case saveCanceled = 5
        case saveCompleted = 6
        case saveAlreadyConnected = 7
    }

    enum InstallStep: UInt8 {
        case checkActive = 1
        case saveInstalling = 2
        case installCredentials = 3
        case validateRetirement = 4
        case resolveDuplicate = 5
        case commitBinding = 6
        case startRuntime = 7
    }

    static func restore(_ link: AccountLinkRecord, now: Date) -> Restore {
        switch Int(kibble_link_restore(phase(link), link.expiresAt <= now)) {
        case KIBBLE_LINK_RESTORE_RESUME: .resume
        case KIBBLE_LINK_RESTORE_CANCEL: .cancel
        default: .ignore
        }
    }

    static func advance(_ link: AccountLinkRecord, cancel: Bool, now: Date) -> Advance {
        switch Int(kibble_link_advance(phase(link), cancel, link.expiresAt <= now)) {
        case KIBBLE_LINK_RETURN: .returnSummary
        case KIBBLE_LINK_FINALIZE_COMMIT: .finalizeCommit
        case KIBBLE_LINK_FINALIZE_DUPLICATE: .finalizeDuplicate
        case KIBBLE_LINK_CANCEL: .cancel
        case KIBBLE_LINK_VERIFY: .verify
        case KIBBLE_LINK_INSTALL: .install
        default: .unsupported
        }
    }

    static func isTerminal(_ link: AccountLinkRecord) -> Bool {
        kibble_link_is_terminal(phase(link))
    }

    static func canCapture(_ link: AccountLinkRecord, now: Date) -> Bool {
        kibble_link_capture(phase(link), !(link.expiresAt > now))
    }

    static func expiredCapture(_ link: AccountLinkRecord, now: Date) -> Bool {
        Int(phase(link)) == KIBBLE_LINK_PENDING_CAPTURE && link.expiresAt <= now
    }

    static func cleanup(_ action: Cleanup, hasPrevious: Bool) throws -> [CleanupStep] {
        try load { kibble_link_cleanup_step(action.rawValue, hasPrevious, $0) }
    }

    static func installation() throws -> [InstallStep] {
        try load(kibble_link_install_step)
    }

    private static func load<Step: RawRepresentable>(_ at: (UInt8) -> UInt8) throws -> [Step]
        where Step.RawValue == UInt8 {
        var steps: [Step] = []
        for index in UInt8(0) ... UInt8.max {
            let code = at(index)
            if code == 0 { return steps }
            guard let step = Step(rawValue: code) else { throw ServiceFailure.internalFailure }
            steps.append(step)
        }
        throw ServiceFailure.internalFailure
    }

    private static func phase(_ link: AccountLinkRecord) -> UInt8 {
        var phase = link.phase
        return phase.withUTF8 { kibble_link_phase($0.baseAddress, $0.count) }
    }
}
