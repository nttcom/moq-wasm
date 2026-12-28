import Foundation

/// The one pending `keyframeRequest` of each `MediaSource`, passed on to its
/// publishers. UniFFI cannot cancel a call, so a publisher that replaces another
/// shares the call instead of losing a request to it.
enum KeyframeRequests {
    private struct Listener {
        weak var publisher: VideoPublisher?
    }

    private static let lock = NSLock()
    nonisolated(unsafe) private static var listeners: [ObjectIdentifier: [Listener]] = [:]

    static func forward(from source: MediaSource, to publisher: VideoPublisher) {
        let key = ObjectIdentifier(source)
        let first = lock.withLock {
            let first = listeners[key] == nil
            listeners[key, default: []].append(Listener(publisher: publisher))
            return first
        }
        guard first else { return }
        // The task keeps `source`, so no other object takes its identifier.
        Task {
            while (try? await source.keyframeRequest()) != nil {
                guard let publishers = livePublishers(of: key) else { return }
                for publisher in publishers {
                    publisher.forceKeyframe()
                }
            }
            lock.withLock { listeners[key] = nil }
        }
    }

    /// Nil once no publisher is left, which ends the wait for this source.
    private static func livePublishers(of key: ObjectIdentifier) -> [VideoPublisher]? {
        lock.withLock {
            let publishers = listeners[key]?.compactMap(\.publisher) ?? []
            listeners[key] = publishers.isEmpty ? nil : publishers.map { Listener(publisher: $0) }
            return publishers.isEmpty ? nil : publishers
        }
    }
}
