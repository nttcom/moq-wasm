import Foundation

extension MoqError {
    /// The human-readable reason of this error.
    public var reason: String {
        switch self {
        case .Connect(let reason),
            .Unauthorized(let reason),
            .RequestRejected(let reason, _, _),
            .SessionClosed(let reason),
            .PublishTrack(let reason),
            .CatalogParse(let reason),
            .InvalidMedia(let reason),
            .MediaStopped(let reason),
            .InvalidArgument(let reason),
            .Logging(let reason),
            .Other(let reason):
            return reason
        }
    }
}

func describeError(_ error: Error) -> String {
    if let error = error as? MoqError {
        return error.reason
    }
    return String(describing: error)
}
