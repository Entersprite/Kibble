import ChatAPI
import ChatService

public extension SQLiteAccountStorage {
    func operation(_ id: ServiceOperationID) throws -> ServiceOperation? {
        try database.read { db in try DurableStorageCore.operation(id, in: db) }
    }

    func reserve(_ id: ServiceOperationID, request: ServiceRequest) throws -> ServiceOperation {
        // Historical rows compare canonical request bytes. Retry metadata does
        // not contribute to the operation's intent.
        let canonical = ServiceRequest(
            header: ServiceRequestHeader(requestID: ServiceRequestID(""), accountID: account),
            operation: request.operation,
            payload: request.payload
        )
        let intent = try ServiceCodec.encode(canonical)
        let accepted = ServiceOperation(id: id, state: "accepted")
        return try database.write { db in
            try DurableStorageCore.reserve(
                accepted, intent: intent, limits: limits, clock: retentionClock, in: db
            )
        }
    }

    func finish(_ operation: ServiceOperation) throws {
        let uncertain = try database.write { db in
            try DurableStorageCore.finish(operation, maximumBytes: limits.operationBytes, in: db)
        }
        if uncertain {
            throw ServiceFailure.operationUnknown
        }
    }
}
