import ChatAPI
import Foundation
import KibbleHostFFI

final class NativeServiceFrame {
    private var data: Data?
    private var body: Data?

    func capture(_ invoke: (KibbleHostOutput, UnsafeMutableRawPointer) -> Int32) -> Int32 {
        invoke({ user, bytes in
            guard let user else { return }
            let frame = Unmanaged<NativeServiceFrame>.fromOpaque(user).takeUnretainedValue()
            frame.data = NativeServiceFrame.copy(bytes)
        }, Unmanaged.passUnretained(self).toOpaque())
    }

    func captureBinary(_ invoke: (KibbleHostBinaryOutput, UnsafeMutableRawPointer) -> Int32) -> Int32 {
        invoke({ user, header, body in
            guard let user else { return }
            let frame = Unmanaged<NativeServiceFrame>.fromOpaque(user).takeUnretainedValue()
            frame.data = NativeServiceFrame.copy(header)
            frame.body = NativeServiceFrame.copy(body)
        }, Unmanaged.passUnretained(self).toOpaque())
    }

    private static func copy(_ bytes: KibbleHostBytes) -> Data? {
        if bytes.size == 0 {
            return Data()
        }
        guard let data = bytes.data else { return nil }
        return Data(bytes: data, count: bytes.size)
    }

    func frame(_ status: Int32) throws -> Data {
        guard status == KIBBLE_HOST_OK else { throw failure(status) }
        guard let data else { throw ServiceFailure.invalidResponse }
        return data
    }

    func binaryFrame(_ status: Int32) throws -> ServiceBinaryFrame {
        let header = try frame(status)
        guard let body else { throw ServiceFailure.invalidResponse }
        return ServiceBinaryFrame(header: header, body: body)
    }

    func failure(_ status: Int32) -> ServiceFailure {
        if let data, let code = String(data: data, encoding: .utf8) {
            return ServiceFailure(code: code)
        }
        return hostFailure(status)
    }
}

func hostFailure(_ status: Int32) -> ServiceFailure {
    switch Int(status) {
    case KIBBLE_HOST_OWNER_BUSY: .ownerBusy
    case KIBBLE_HOST_INVALID: .invalidRequest
    case KIBBLE_HOST_PROVIDER_INACTIVE: .staleAccount
    case KIBBLE_HOST_OVERLOADED: .overloaded
    case KIBBLE_HOST_PROVIDER_CONFLICT: .revisionConflict
    default: .internalFailure
    }
}

extension Data {
    func withHostBytes<T>(_ body: (KibbleHostBytes) -> T) -> T {
        withUnsafeBytes { bytes in
            body(KibbleHostBytes(data: bytes.bindMemory(to: UInt8.self).baseAddress, size: bytes.count))
        }
    }
}

final class NativeServiceHandle {
    let pointer: OpaquePointer

    init(directory: URL, instanceID: ServiceInstanceID?) throws {
        var pointer: OpaquePointer?
        let status = Data(directory.path.utf8).withHostBytes { directory in
            Data((instanceID?.rawValue ?? "").utf8).withHostBytes { instance in
                kibble_host_open(directory, instance, &pointer)
            }
        }
        guard status == KIBBLE_HOST_OK, let pointer else { throw hostFailure(status) }
        self.pointer = pointer
    }

    deinit {
        kibble_host_close(pointer)
    }

    func stopGoogle(_ account: ConnectedAccountID) -> Int32 {
        Data(account.rawValue.utf8).withHostBytes { kibble_host_stop_google(pointer, $0) }
    }
}
