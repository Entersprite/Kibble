import Foundation

struct Sample: Decodable {
    var method: String?
    var account: Int?
    var counter: Int?
    var key: String?
    var token: String?
    var body: [UInt8]
}

while let line = readLine() {
    let sample = try JSONDecoder().decode(Sample.self, from: Data(line.utf8))
    let body = Data([0xFA, 0xFB] + sample.body).dropFirst(2)
    let output: [String: Any]
    if let method = sample.method, let key = sample.key, let counter = sample.counter {
        let endpoints = ChatEndpoints(account: sample.account.map(ChatEndpoints.Account.index) ?? .none)
        let request = APIRequests(endpoints: endpoints, apiKey: key).request(
            method: method, counter: counter, body: body, xsrfToken: sample.token
        )
        output = [
            "url": request.url.absoluteString,
            "method": request.method.rawValue,
            "label": request.traceLabel ?? "",
            "headers": request.headers.fields.map { [$0.name, $0.value] },
            "seconds": request.timeout.components.seconds,
            "body": Array(request.body ?? Data())
        ]
    } else {
        output = ["candidates": APIResponseBody.candidates(body).map {
            ["encoding": $0.encoding.rawValue, "bytes": Array($0.bytes)] as [String: Any]
        }]
    }
    let result = try JSONSerialization.data(withJSONObject: output, options: [.sortedKeys, .withoutEscapingSlashes])
    print(String(decoding: result, as: UTF8.self))
}
