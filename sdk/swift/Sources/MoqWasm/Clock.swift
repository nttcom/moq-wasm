import Darwin
import Foundation
import os

/// Moves the platform's capture clock (`mach_absolute_time`, the clock of
/// `AVCaptureSession` and `AVAudioTime`) to Unix microseconds with one offset
/// for the process, so audio and video share a clock.
///
/// The capture clock stops while the device sleeps, so the offset is taken again
/// when a publisher starts while no other one runs. It never goes down, because
/// timestamps that go back end a track.
enum CaptureClock {
    private static let shared = OSAllocatedUnfairLock(
        initialState: (offsetMicros: measureOffset(now: Date()), publishers: 0))

    private static func measureOffset(now: Date) -> Double {
        now.timeIntervalSince1970 * 1_000_000 - hostMicros(mach_absolute_time())
    }

    /// `now` is replaced by tests.
    static func publisherStarted(now: Date = Date()) {
        shared.withLock {
            if $0.publishers == 0 {
                $0.offsetMicros = max($0.offsetMicros, measureOffset(now: now))
            }
            $0.publishers += 1
        }
    }

    static func publisherStopped() {
        shared.withLock { $0.publishers -= 1 }
    }

    private static let timebase: mach_timebase_info_data_t = {
        var info = mach_timebase_info_data_t()
        mach_timebase_info(&info)
        return info
    }()

    /// Unix microseconds for a host time in ticks.
    static func unixMicros(hostTime: UInt64) -> UInt64 {
        let micros = hostMicros(hostTime) + shared.withLock { $0.offsetMicros }
        return UInt64(max(micros.rounded(), 0))
    }

    /// The capture clock in microseconds, the clock players run on.
    static func localMicros(hostTime: UInt64 = mach_absolute_time()) -> Int64 {
        Int64(hostMicros(hostTime).rounded())
    }

    private static func hostMicros(_ ticks: UInt64) -> Double {
        Double(ticks) * Double(timebase.numer) / Double(timebase.denom) / 1_000
    }
}
