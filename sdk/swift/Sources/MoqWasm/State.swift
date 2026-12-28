/// The state of a publisher or capture source, as a flat value.
public enum MediaState: Equatable, Sendable {
    case idle
    case running
    case stopped
    case failed(reason: String)
}
