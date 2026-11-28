import ChatAPI
import Foundation

extension AccountRuntime {
    func handleBinary(
        _ request: ServiceRequest, chunk: ServiceTransferChunk, body: Data, context: ServiceSessionContext
    ) async throws -> ServiceBinaryFrame {
        try requireRuntimeAccess(transport: true)
        guard requests.count + binaryRequests.count < 32 else { throw ServiceFailure.overloaded }
        let id = UUID()
        let epoch = currentEpoch
        let work = Task {
            try dispatchBinary(request, chunk: chunk, body: body, context: context, epoch: epoch)
        }
        binaryRequests[id] = work
        defer { binaryRequests[id] = nil }
        return try await withTaskCancellationHandler { try await work.value } onCancel: { work.cancel() }
    }

    private func dispatchBinary(
        _ request: ServiceRequest, chunk: ServiceTransferChunk, body: Data,
        context: ServiceSessionContext, epoch: RuntimeEpoch
    ) throws -> ServiceBinaryFrame {
        try checkEpoch(epoch)
        if let deadline = request.header.deadline,
           deadline <= Date() {
            throw ServiceFailure.deadlineExceeded
        }
        let receipt: TransferChunkReceipt
        let bytes: Data
        switch chunk {
        case let .write(chunk):
            receipt = try writeUpload(chunk, body: body, context: context)
            bytes = Data()
        case let .read(chunk):
            (receipt, bytes) = try readDownload(chunk, context: context)
        }
        return try ServiceBinaryFrame(
            header: ServiceReplyEncoding.encode(
                replyingTo: request,
                result: .success(ServiceCodec.value(receipt))
            ),
            body: bytes
        )
    }
}
