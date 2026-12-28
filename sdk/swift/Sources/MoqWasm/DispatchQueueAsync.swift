import Foundation

extension DispatchQueue {
    /// Runs `work` on this queue, suspending the caller instead of blocking its
    /// thread: device calls take long.
    func perform(_ work: @escaping @Sendable () throws -> Void) async throws {
        try await withCheckedThrowingContinuation { (done: CheckedContinuation<Void, Error>) in
            self.async {
                done.resume(with: Result { try work() })
            }
        }
    }
}
