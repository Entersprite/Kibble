import ChatAPI
import Foundation

extension ChatService: ServiceBinaryEndpoint {
    public func binary(
        _ header: Data, body: Data, context: ServiceSessionContext
    ) async throws -> ServiceBinaryFrame {
        guard header.count <= ServiceBinaryLimits.maximumHeaderBytes,
              body.count <= ServiceBinaryLimits.maximumChunkBytes else { throw ServiceFailure.frameTooLarge }
        let request = try ServiceRequestDecoding.decode(header)
        do {
            try ServiceAdmission.checkVersion(request.header.version)
            let chunk = try ServiceTransferChunk(request: request, bodyBytes: body.count)
            try ServiceAdmission.checkAvailability(
                ready: restoredForSubscriptions && !shuttingDown, deadline: request.header.deadline
            )
            let record = request.header.accountID.flatMap { records[$0] }
            try ServiceAdmission.binary(admissionFacts(for: request.header, record: record, context: context))
            guard let record, let runtime = runtimes[record.id] else { throw ServiceFailure.internalFailure }
            return try await runtime.handleBinary(request, chunk: chunk, body: body, context: context)
        } catch {
            return try ServiceBinaryFrame(
                header: ServiceReplyEncoding.encode(
                    replyingTo: request,
                    result: .failure(serviceFailure(error))
                ),
                body: Data()
            )
        }
    }
}
