import XCTest
@testable import PyOutreachPush

final class FakeServer: URLProtocol {
    nonisolated(unsafe) static var seen: [(URLRequest, [String: String])] = []
    nonisolated(unsafe) static var status = 204
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        var body = Data()
        if let stream = request.httpBodyStream {
            stream.open()
            var buffer = [UInt8](repeating: 0, count: 4096)
            while case let n = stream.read(&buffer, maxLength: 4096), n > 0 { body.append(contentsOf: buffer[..<n]) }
        }
        Self.seen.append((request, (try? JSONDecoder().decode([String: String].self, from: body)) ?? [:]))
        let response = HTTPURLResponse(url: request.url!, statusCode: Self.status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(#"{"error":"nope"}"#.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
    override func stopLoading() {}
}

final class PyOutreachPushTests: XCTestCase {
    var push: PyOutreachPush!
    override func setUp() {
        FakeServer.seen = []
        FakeServer.status = 204
        UserDefaults.standard.removeObject(forKey: PyOutreachPush.Unsent.key)
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [FakeServer.self]
        push = PyOutreachPush(url: URL(string: "https://po.example")!, session: URLSession(configuration: config)) { "tok" }
    }

    func testRegistersTheDevice() async throws {
        try await push.register(deviceToken: Data([0x0a, 0xff]))
        let (request, body) = FakeServer.seen[0]
        XCTAssertEqual(request.httpMethod, "PUT")
        XCTAssertEqual(request.url?.absoluteString, "https://po.example/v1/client/device")
        XCTAssertEqual(request.value(forHTTPHeaderField: "authorization"), "Bearer tok")
        XCTAssertEqual(body, ["platform": "ios", "token": "0aff"])
    }

    func testReportsRefusals() async {
        FakeServer.status = 401
        do {
            try await push.register(deviceToken: Data([1]))
            XCTFail("should have failed")
        } catch {
            XCTAssertEqual("\(error)", "PyOutreach: nope")
        }
    }

    func testReportsWaitForAConnection() async throws {
        FakeServer.status = 503
        await push.opened(["pyoutreach": ["message_id": "m", "receipt": "r1"]])
        await push.opened(["pyoutreach": ["message_id": "n", "receipt": "r2"]])
        FakeServer.status = 204
        FakeServer.seen = []
        try await push.register(deviceToken: Data([1]))
        XCTAssertEqual(FakeServer.seen.dropFirst().map { $0.1["receipt"] }, ["r1", "r2"])
        XCTAssertEqual(PyOutreachPush.Unsent.all(), [])
        // One that is refused for good does not hold up the rest.
        FakeServer.status = 422
        await push.opened(["pyoutreach": ["message_id": "o", "receipt": "r3"]])
        XCTAssertEqual(PyOutreachPush.Unsent.all(), [])
    }

    func testReceipts() async {
        let data: [String: Any] = ["message_id": "m", "receipt": "r", "title": "T", "body": "B", "link": "app://x"]
        let message = await push.opened(["pyoutreach": data])
        XCTAssertEqual(message?.link, URL(string: "app://x"))
        XCTAssertEqual(FakeServer.seen[0].1, ["receipt": "r", "kind": "clicked"])
        let other = await push.opened(["aps": ["alert": "someone else"]])
        XCTAssertNil(other)
        XCTAssertEqual(FakeServer.seen.count, 1)
    }
}
