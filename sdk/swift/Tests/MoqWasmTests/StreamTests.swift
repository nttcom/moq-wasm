import CoreMedia
import Foundation
import XCTest
@testable import MoqWasm

final class WeakBox<T: AnyObject>: @unchecked Sendable {
    private let lock = NSLock()
    private weak var value: T?

    init(_ value: T?) {
        self.value = value
    }

    var current: T? {
        lock.lock()
        defer { lock.unlock() }
        return value
    }
}

final class StreamTests: XCTestCase, @unchecked Sendable {
    private func makeVideoSequence(_ remote: RemoteBroadcast) throws -> PulledSequence<Object> {
        let track = try remote.follow(
            name: "video",
            options: FollowOptions(priority: 128, deliveryTimeoutMs: 2_000)
        )
        return track.objects
    }

    private func makeSubscriptionSequence(
        _ session: Session, namespace: [String]
    ) async throws -> PulledSequence<Object> {
        let subscription = try await session.subscribe(
            namespace: namespace,
            name: "video",
            options: SubscribeOptions(
                filter: .largestObject,
                forward: true,
                priority: 128,
                deliveryTimeoutMs: nil
            )
        )
        return subscription.objects
    }

    private func makeCatalogSequence(
        _ remote: RemoteBroadcast
    ) async throws -> (PulledSequence<Catalog>, WeakBox<CatalogStream>) {
        let stream = try await remote.catalogs()
        let weak = WeakBox(stream)
        return (stream.catalogs, weak)
    }

    private func demandWanted(
        _ source: MediaSource, track: String, wanted: Bool,
        file: StaticString = #filePath, line: UInt = #line
    ) async {
        let reached = expectation(description: "demand \(track) = \(wanted)")
        Task {
            while !Task.isCancelled {
                guard let demand = try? await source.demandChange() else { return }
                if demand.trackName == track && demand.wanted == wanted {
                    reached.fulfill()
                    return
                }
            }
        }
        await fulfillment(of: [reached], timeout: 8)
    }

    private func waitUntil(
        timeout: TimeInterval = 6, _ condition: @escaping () -> Bool
    ) async -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if condition() { return true }
            try? await Task.sleep(nanoseconds: 10_000_000)
        }
        return condition()
    }

    func testStreamHelpersUnsubscribeOnCancel() async throws {
        let url = try relayURL()
        let namespace = makeNamespace("swift-streams")
        let publisher = try await connect(to: url)
        let builder = try publisher.createBroadcast(namespace: namespace)
        let broadcast = try await builder.announce()
        let source = try broadcast.addMediaSource(
            options: MediaSourceOptions(
                video: "video",
                audio: "audio",
                label: "camera",
                videoBitrate: 500_000,
                videoFramerate: 30,
                onDemand: true,
                audioDelivery: .subgroup
            ))
        let videoPublisher = try VideoPublisher(
            source: source,
            options: VideoPublisherOptions(width: 320, height: 240, frameRate: 30)
        )
        let audioPublisher = try AudioPublisher(source: source, options: AudioPublisherOptions())
        let base = mach_absolute_time()
        let videoTask = pushPattern(into: videoPublisher)
        let audioTask = Task.detached {
            var index = 0
            while !Task.isCancelled {
                let captured = hostTime(after: base, seconds: Double(index) * 0.02)
                _ = try? audioPublisher.push(
                    makeTone(frame: index, framesPerChunk: 960),
                    sampleRate: 48_000,
                    channels: 1,
                    hostTime: captured
                )
                index += 1
                try? await Task.sleep(nanoseconds: 20_000_000)
            }
        }
        defer {
            videoTask.cancel()
            audioTask.cancel()
        }

        let viewer = try await connect(to: url)
        let watchViewer1 = try await connect(to: url)
        let watchViewer2 = try await connect(to: url)

        // BroadcastWatch: consuming and then cancelling drops the watch.
        var watch: BroadcastWatch? = watchViewer1.watchBroadcasts(prefix: ["anon"])
        let watchEvents = watch!.events
        watch = nil
        let watchReceived = expectation(description: "broadcast arrived")
        let watchTask = Task {
            for try await event in watchEvents {
                if case .arrived(let remote) = event, remote.namespace() == namespace {
                    watchReceived.fulfill()
                    return
                }
            }
        }
        await fulfillment(of: [watchReceived], timeout: 10)
        _ = await watchTask.result

        var watchStream: BroadcastWatch? = watchViewer2.watchBroadcasts(prefix: ["anon"])
        let cancelledWatch = WeakBox(watchStream)
        let cancelledEvents = watchStream!.events
        watchStream = nil
        let cancelledWatchTask = Task {
            for try await _ in cancelledEvents {}
        }
        // Cancel while the consumer waits for the next event.
        try await Task.sleep(nanoseconds: 100_000_000)
        cancelledWatchTask.cancel()
        let watchTaskDone = expectation(description: "watch task ended")
        Task {
            _ = await cancelledWatchTask.result
            watchTaskDone.fulfill()
        }
        await fulfillment(of: [watchTaskDone], timeout: 5)
        // Nothing else arrives: cancelling alone must end the pending next.
        let released = await waitUntil { cancelledWatch.current == nil }
        XCTAssertTrue(released, "the cancelled watch must be released")

        let browseWatch = viewer.watchBroadcasts(prefix: ["anon"])
        let remote = try await withTimeout(seconds: 10) {
            for try await event in browseWatch.events {
                if case .arrived(let remote) = event, remote.namespace() == namespace {
                    return remote
                }
            }
            throw MoqError.Other(reason: "watch ended")
        }
        withExtendedLifetime(browseWatch) {}

        // FollowedTrack: cancelling the consumer drops the track and unsubscribes.
        let followSequence = try makeVideoSequence(remote)
        let gotVideo = expectation(description: "first video object")
        let followTask = Task {
            for await object in followSequence {
                if object.payload.isEmpty { continue }
                gotVideo.fulfill()
            }
        }
        await fulfillment(of: [gotVideo], timeout: 10)
        followTask.cancel()
        let followDone = expectation(description: "follow consumer ended")
        Task {
            _ = await followTask.result
            followDone.fulfill()
        }
        await fulfillment(of: [followDone], timeout: 5)
        await demandWanted(source, track: "video", wanted: false)

        // Subscription: cancelling the consumer drops the subscription and sends UNSUBSCRIBE.
        let subscriptionSequence = try await makeSubscriptionSequence(viewer, namespace: namespace)
        let gotSubscription = expectation(description: "first subscribed object")
        let subscriptionTask = Task {
            for await object in subscriptionSequence {
                if object.payload.isEmpty { continue }
                gotSubscription.fulfill()
            }
        }
        await fulfillment(of: [gotSubscription], timeout: 10)
        subscriptionTask.cancel()
        let subscriptionDone = expectation(description: "subscription consumer ended")
        Task {
            _ = await subscriptionTask.result
            subscriptionDone.fulfill()
        }
        await fulfillment(of: [subscriptionDone], timeout: 5)
        await demandWanted(source, track: "video", wanted: false)

        // CatalogStream: cancelling drops the stream.
        let (catalogSequence, weakCatalog) = try await makeCatalogSequence(remote)
        let gotCatalog = expectation(description: "first catalog")
        let catalogTask = Task {
            for await catalog in catalogSequence {
                if !catalog.tracks().isEmpty {
                    gotCatalog.fulfill()
                }
            }
        }
        await fulfillment(of: [gotCatalog], timeout: 10)
        catalogTask.cancel()
        let catalogDone = expectation(description: "catalog consumer ended")
        Task {
            _ = await catalogTask.result
            catalogDone.fulfill()
        }
        await fulfillment(of: [catalogDone], timeout: 5)
        let catalogReleased = await waitUntil { weakCatalog.current == nil }
        XCTAssertTrue(catalogReleased, "the cancelled catalog stream must be released")

        // LogStream: cancelling closes the stream.
        let logStream: LogStream
        do {
            logStream = try setLogSink(level: .info, spans: false)
        } catch let error as MoqError {
            if case .Logging = error {
                throw XCTSkip("the log sink was already set")
            }
            throw error
        }
        let logTask = Task {
            for await record in logStream.records {
                if record.json.isEmpty { break }
            }
        }
        try await Task.sleep(nanoseconds: 100_000_000)
        logTask.cancel()
        let logDone = expectation(description: "log consumer ended")
        Task {
            _ = await logTask.result
            logDone.fulfill()
        }
        await fulfillment(of: [logDone], timeout: 5)
        let logClosed = expectation(description: "log stream closed")
        Task {
            for _ in 0..<10_000 {
                let record = await logStream.next()
                if record == nil {
                    logClosed.fulfill()
                    return
                }
            }
        }
        await fulfillment(of: [logClosed], timeout: 5)

        videoTask.cancel()
        audioTask.cancel()
        _ = await videoTask.result
        _ = await audioTask.result
        await viewer.close()
        await watchViewer1.close()
        await watchViewer2.close()
        try await broadcast.close()
        await publisher.close()
    }
}
