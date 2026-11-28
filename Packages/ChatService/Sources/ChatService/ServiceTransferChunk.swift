import ChatAPI
internal import KibbleServiceFFI

enum ServiceTransferChunk: Sendable {
    case read(ReadTransferChunk)
    case write(WriteTransferChunk)

    init(request: ServiceRequest, bodyBytes: Int) throws {
        switch request.operation {
        case ReadTransferChunk.operation:
            let chunk = try request.decodePayload(ReadTransferChunk.self)
            try Self.check(kibble_transfer_validate_chunk(false, chunk.offset, Int64(chunk.count), bodyBytes))
            self = .read(chunk)
        case WriteTransferChunk.operation:
            let chunk = try request.decodePayload(WriteTransferChunk.self)
            try Self.check(kibble_transfer_validate_chunk(true, chunk.offset, Int64(chunk.count), bodyBytes))
            self = .write(chunk)
        default:
            throw ServiceFailure.unsupportedOperation
        }
    }

    static func readSpan(
        _ chunk: ReadTransferChunk, length: Int
    ) throws -> (count: Int, receipt: TransferChunkReceipt) {
        guard length >= 0 else { throw ServiceFailure.invalidRequest }
        let span = kibble_transfer_read_span(chunk.offset, Int64(chunk.count), UInt64(length))
        try check(span.status)
        return (span.count, receipt(chunk.transferID, span: span))
    }

    static func writeSpan(
        _ chunk: WriteTransferChunk, staged: Int, length: Int
    ) throws -> (requiresRetry: Bool, receipt: TransferChunkReceipt) {
        let span = kibble_transfer_write_span(
            chunk.offset, Int64(chunk.count), UInt64(staged), UInt64(length)
        )
        try check(span.status)
        return (span.identical_retry_required, receipt(chunk.transferID, span: span))
    }

    private static func receipt(_ id: ServiceTransferID, span: KibbleTransferSpan) -> TransferChunkReceipt {
        TransferChunkReceipt(
            transferID: id, nextOffset: Int64(span.next_offset), isComplete: span.is_complete
        )
    }

    private static func check(_ status: UInt32) throws {
        switch Int(status) {
        case KIBBLE_TRANSFER_OK: return
        case KIBBLE_TRANSFER_INVALID_REQUEST: throw ServiceFailure.invalidRequest
        case KIBBLE_TRANSFER_FRAME_TOO_LARGE: throw ServiceFailure.frameTooLarge
        case KIBBLE_TRANSFER_OPERATION_CONFLICT: throw ServiceFailure.operationConflict
        default: throw ServiceFailure.internalFailure
        }
    }
}
