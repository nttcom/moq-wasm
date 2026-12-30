import CoreVideo
import VideoToolbox

/// Flips pictures left to right, for the front camera's preview. Used by one
/// queue at a time.
final class PictureMirror {
    private var session: VTPixelRotationSession?
    private var pool: CVPixelBufferPool?
    private var made: (width: Int, height: Int, format: OSType) = (0, 0, 0)

    /// A mirrored copy of `source`, or nil when none can be made.
    func mirrored(_ source: CVPixelBuffer) -> CVPixelBuffer? {
        if session == nil {
            VTPixelRotationSessionCreate(kCFAllocatorDefault, &session)
            if let session {
                VTSessionSetProperty(
                    session, key: kVTPixelRotationPropertyKey_FlipHorizontalOrientation,
                    value: kCFBooleanTrue)
            }
        }
        let wanted = (
            width: CVPixelBufferGetWidth(source), height: CVPixelBufferGetHeight(source),
            format: CVPixelBufferGetPixelFormatType(source))
        if pool == nil || made != wanted {
            let attributes: [String: Any] = [
                kCVPixelBufferWidthKey as String: wanted.width,
                kCVPixelBufferHeightKey as String: wanted.height,
                kCVPixelBufferPixelFormatTypeKey as String: wanted.format,
                kCVPixelBufferIOSurfacePropertiesKey as String: [String: Any](),
            ]
            pool = nil
            CVPixelBufferPoolCreate(kCFAllocatorDefault, nil, attributes as CFDictionary, &pool)
            made = wanted
        }
        guard let session, let pool else { return nil }
        var destination: CVPixelBuffer?
        CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &destination)
        guard let destination,
            VTPixelRotationSessionRotateImage(session, source, destination) == noErr
        else { return nil }
        return destination
    }
}
