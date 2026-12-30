import XCTest
@testable import MoqWasm

final class SessionTests: XCTestCase, @unchecked Sendable {
    private func urlWithPort(_ url: String, port: Int) -> String {
        guard let schemeRange = url.range(of: "://") else { return url }
        let rest = url[schemeRange.upperBound...]
        let hostPort = rest.prefix { $0 != "/" }
        let host = hostPort.split(separator: ":").first.map(String.init) ?? "127.0.0.1"
        let path = rest.dropFirst(hostPort.count)
        return "\(url[..<schemeRange.upperBound])\(host):\(port)\(path)"
    }

    func testConnectCloseAndWrongPort() async throws {
        let url = try relayURL()

        // Act / Assert: nothing listens on port 1, so connecting fails with Connect.
        do {
            _ = try await connect(to: urlWithPort(url, port: 1))
            XCTFail("a connection to a closed port must fail")
        } catch let error as MoqError {
            guard case .Connect(let reason) = error else {
                XCTFail("expected MoqError.Connect, got \(error)")
                return
            }
            XCTAssertFalse(reason.isEmpty)
        }

        // Arrange / Act: connect to the relay and close the session.
        let session = try await connect(to: url)
        await session.close()

        // Assert: closed reports Closed.
        let expectation = expectation(description: "session closed")
        Task {
            let end = await session.closed()
            XCTAssertEqual(end, .closed)
            expectation.fulfill()
        }
        await fulfillment(of: [expectation], timeout: 5)
    }

    func testCertificateVerification() async throws {
        let url = try relayURL()

        // Act / Assert: the self-signed relay is refused with the system trust store.
        do {
            _ = try await connect(to: url, verification: .system)
            XCTFail("the self-signed relay must be refused with system verification")
        } catch let error as MoqError {
            guard case .Connect(let reason) = error else {
                XCTFail("expected MoqError.Connect, got \(error)")
                return
            }
            let lower = reason.lowercased()
            XCTAssertTrue(
                lower.contains("cert") || lower.contains("tls") || lower.contains("unknown"),
                "expected a certificate error, got: \(reason)"
            )
        }

        // Act / Assert: disabled verification connects and closes cleanly.
        let session = try await connect(to: url, verification: .disabled)
        await session.close()
        let expectation = expectation(description: "session closed")
        Task {
            let end = await session.closed()
            XCTAssertEqual(end, .closed)
            expectation.fulfill()
        }
        await fulfillment(of: [expectation], timeout: 5)
    }
}
