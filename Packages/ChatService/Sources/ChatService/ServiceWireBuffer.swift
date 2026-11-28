import Foundation
internal import KibbleServiceFFI

func borrowServiceWireBytes(_ data: NSData?) -> KibbleServiceBytes {
    guard let data, data.length > 0 else { return KibbleServiceBytes(bytes: nil, count: 0) }
    return KibbleServiceBytes(bytes: data.bytes.assumingMemoryBound(to: UInt8.self), count: data.length)
}

func appendServiceWireBytes(
    _ context: UnsafeMutableRawPointer?, _ bytes: UnsafePointer<UInt8>?, _ count: Int
) {
    guard let context, let bytes else { return }
    context.assumingMemoryBound(to: Data.self).pointee.append(bytes, count: count)
}
