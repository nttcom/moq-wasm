import Foundation

/// A pulled FFI object as an `AsyncSequence`, for one consumer. Cancelling the
/// consumer ends the sequence; the end of iteration releases the object, which
/// unsubscribes.
public struct PulledSequence<Element: Sendable>: AsyncSequence, Sendable {
    private let source: PulledThrowingSequence<Element>

    fileprivate init(
        next: @escaping @Sendable () async -> Element?,
        close: @escaping @Sendable () -> Void
    ) {
        source = PulledThrowingSequence(next: next, close: close)
    }

    public func makeAsyncIterator() -> Iterator {
        Iterator(source: source.makeAsyncIterator())
    }

    public struct Iterator: AsyncIteratorProtocol {
        fileprivate var source: PulledThrowingSequence<Element>.Iterator

        public mutating func next() async -> Element? {
            // The pull given to `init` cannot throw.
            try? await source.next()
        }
    }
}

/// A `PulledSequence` of an object that can fail: the failure is thrown once,
/// and ends the sequence.
public struct PulledThrowingSequence<Element: Sendable>: AsyncSequence, Sendable {
    private let source: Source

    fileprivate init(
        next: @escaping @Sendable () async throws -> Element?,
        close: @escaping @Sendable () -> Void
    ) {
        source = Source(Pull(next: next, close: close))
    }

    public func makeAsyncIterator() -> Iterator {
        Iterator(source: source)
    }

    public struct Iterator: AsyncIteratorProtocol {
        fileprivate let source: Source

        public mutating func next() async throws -> Element? {
            guard let pull = source.pull else { return nil }
            // UniFFI cannot cancel a pending call, so closing ends it.
            let result = await withTaskCancellationHandler {
                do {
                    return Result<Element?, Error>.success(try await pull.next())
                } catch {
                    return .failure(error)
                }
            } onCancel: {
                pull.close()
            }
            if case .success(let element?) = result, !Task.isCancelled {
                return element
            }
            pull.close()
            source.release()
            if !Task.isCancelled {
                _ = try result.get()
            }
            return nil
        }
    }
}

private struct Pull<Element: Sendable>: Sendable {
    let next: @Sendable () async throws -> Element?
    let close: @Sendable () -> Void
}

extension PulledThrowingSequence {
    /// Holds the closures, and through them the FFI object, until released.
    fileprivate final class Source: @unchecked Sendable {
        private let lock = NSLock()
        private var value: Pull<Element>?

        init(_ value: Pull<Element>) {
            self.value = value
        }

        var pull: Pull<Element>? {
            lock.withLock { value }
        }

        func release() {
            lock.withLock { value = nil }
        }
    }
}

/// A value any number of readers follow: the current one, then each change. A
/// slow reader skips intermediate values.
final class ValueStream<Value: Equatable & Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: Value
    private var readers: [UUID: AsyncStream<Value>.Continuation] = [:]
    private var finished = false

    init(_ value: Value) {
        self.value = value
    }

    var current: Value {
        lock.withLock { value }
    }

    func values() -> AsyncStream<Value> {
        AsyncStream(bufferingPolicy: .bufferingNewest(1)) { continuation in
            let id = UUID()
            continuation.onTermination = { [weak self] _ in
                _ = self?.lock.withLock { self?.readers.removeValue(forKey: id) }
            }
            let ended = lock.withLock {
                continuation.yield(value)
                if !finished {
                    readers[id] = continuation
                }
                return finished
            }
            // `finish` runs `onTermination`, which takes the lock.
            if ended {
                continuation.finish()
            }
        }
    }

    /// Tells the readers, if `new` differs.
    func send(_ new: Value) {
        lock.withLock {
            guard new != value else { return }
            value = new
            for reader in readers.values {
                reader.yield(new)
            }
        }
    }

    /// Ends every reader, also those to come.
    func finish() {
        let readers = lock.withLock {
            finished = true
            defer { self.readers = [:] }
            return Array(self.readers.values)
        }
        for reader in readers {
            reader.finish()
        }
    }
}

extension BroadcastWatch {
    /// The arrivals and departures of this watch. It throws why a watch
    /// failed, such as a `.RequestRejected` when the relay refuses it, and ends
    /// without an error when the session ends.
    public var events: PulledThrowingSequence<BroadcastEvent> {
        PulledThrowingSequence(next: { try await self.next() }, close: { self.close() })
    }
}

extension CatalogStream {
    /// The catalogs the publisher writes.
    public var catalogs: PulledSequence<Catalog> {
        PulledSequence(next: { await self.next() }, close: { self.close() })
    }
}

extension FollowedTrack {
    /// The objects of the followed track.
    public var objects: PulledSequence<Object> {
        PulledSequence(next: { await self.next() }, close: { self.close() })
    }
}

extension Subscription {
    /// The objects of the subscription. Cancelling sends UNSUBSCRIBE.
    public var objects: PulledSequence<Object> {
        PulledSequence(
            next: { await self.next() },
            close: { Task { try? await self.close() } })
    }
}

extension LogStream {
    /// The queued log and span records.
    public var records: PulledSequence<LogRecord> {
        PulledSequence(next: { await self.next() }, close: { self.close() })
    }
}

extension KeyRotationWatch {
    /// The rotations the key ring asks for.
    public var signals: PulledSequence<KeyRotationNeeded> {
        PulledSequence(next: { await self.next() }, close: { self.close() })
    }
}

extension RemoteEventTimeline {
    /// The records of the event timeline, as JSON.
    public var records: PulledSequence<String> {
        PulledSequence(next: { await self.next() }, close: { self.close() })
    }
}
