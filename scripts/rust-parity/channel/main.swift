import Foundation

private struct Step: Decodable {
    var input: String
    var status: Int?
    var text: String?

    var event: ChannelInput {
        switch input {
        case "connect": .connect
        case "registered": .registered
        case "open": .streamOpened(status: status ?? 200, initialResponse: text)
        case "body": .body(Data((text ?? "").utf8))
        case "end": .bodyEnded
        case "retry": .retry
        case "disconnect": .disconnect
        case "offline": .failed(.transport(.notConnectedToInternet))
        case "timeout": .failed(.transport(.timedOut))
        case "transport": .failed(.transport(nil))
        case "status": .failed(.unexpectedStatus(status ?? 0))
        case "close": .failed(.serverClosed)
        case "stop": .failed(.serverStopped)
        case "malformed": .failed(.malformedChunk(text ?? "fixture error"))
        default: preconditionFailure("Unknown fixture input")
        }
    }
}

private func phase(_ value: ChannelPhase) -> [Any] {
    switch value {
    case .idle: ["idle"]
    case .registering: ["registering"]
    case .handshaking: ["handshaking"]
    case let .listening(sid): ["listening", sid]
    case let .reopening(sid): ["reopening", sid]
    case let .reconnecting(attempt): ["reconnecting", attempt]
    case let .failed(failure): ["failed", describe(failure)]
    case .closed: ["closed"]
    }
}

private func describe(_ failure: ChannelFailure) -> String {
    // Foundation prints these NSError dictionary entries in either order.
    failure.description.replacingOccurrences(
        of: #"UserInfo=\{NSJSONSerializationErrorIndex=([0-9]+), NSDebugDescription=([^\n]*)\}$"#,
        with: "UserInfo={NSDebugDescription=$2, NSJSONSerializationErrorIndex=$1}",
        options: .regularExpression
    )
}

private func describe(_ effect: ChannelEffect) throws -> [Any] {
    switch effect {
    case .register: ["register"]
    case .handshake: ["handshake"]
    case let .sendInitialPing(sid, aid): ["ping", sid, aid]
    case let .reopen(sid, aid): ["reopen", sid, aid]
    case let .reconnect(attempt, failure): ["reconnect", attempt, failure.map(describe) ?? ""]
    case let .awaitNetwork(attempt): ["awaitNetwork", attempt]
    case let .deliver(arrays): ["deliver", try arrays.map {
        [$0.aid, String(decoding: try $0.data.jsonData(sortedKeys: true), as: UTF8.self)]
    }]
    case let .report(failure): ["report", describe(failure)]
    case .finished: ["finished"]
    }
}

while let line = readLine() {
    let steps = try JSONDecoder().decode([Step].self, from: Data(line.utf8))
    var state = ChannelState()
    let output: [[String: Any]] = try steps.map { step in
        let effects = try ChannelReducer.reduce(&state, step.event).map(describe)
        return ["phase": phase(state.phase), "aid": state.highestProcessedAid, "attempt": state.attempt,
                "effects": effects]
    }
    let json = try JSONSerialization.data(withJSONObject: output, options: [.sortedKeys])
    print(String(decoding: json, as: UTF8.self))
}
