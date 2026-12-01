import CoreImage
import CoreMedia
import CryptoKit
import ImageIO
import UIKit
import VideoToolbox
#if SHARE_ENCODER_TEST
@testable import IPhoneUseRemote
#endif

/// Scales each screen frame down, encodes it as H.264 and hands out sealed
/// stream messages (`ShareVideoMessage`). Broadcast extensions live under a
/// tight memory limit (about 50 MB), so nothing is queued: a frame that
/// arrives while the previous one is still encoding, or sooner than the frame
/// rate allows, is skipped, and a frame the viewer cannot take is dropped and
/// followed by a keyframe.
final class ShareEncoder: @unchecked Sendable {
    /// Long side of the encoded picture, in pixels.
    static let maxLongSide = 1440
    static let frameInterval: CFTimeInterval = 1.0 / 15
    static let bitRate = 1_000_000

    private let key: SymmetricKey
    /// Returns false when the frame could not be sent (viewer too slow).
    private let output: @Sendable (Data) -> Bool
    // ReplayKit, the keepalive timer and the viewer can all submit a frame.
    // Drop concurrent submissions; stop waits for the active VT call to return.
    private let submissionLock = NSLock()
    // VideoToolbox may call back before EncodeFrame returns, on another thread.
    // The callback only takes this shorter lock.
    private let callbackLock = NSLock()
    private var session: VTCompressionSession?
    private var transfer: AnyObject? // VTPixelTransferSession on iOS 16+
    private lazy var ciContext = CIContext(options: [.cacheIntermediates: false])
    private var pool: CVPixelBufferPool?
    private var size: (width: Int, height: Int) = (0, 0)
    private typealias Frame = (buffer: CVPixelBuffer, orientation: UInt32)
    private var last: Frame?
    private var lastSubmit: CFTimeInterval = 0
    private var lastEncode: CFTimeInterval = 0
    private var inFlight = false
    private var drainScheduled = false
    private var forceKeyframe = true
    private var stopped = false
    private var keepAlive: DispatchSourceTimer?
    private let start = CACurrentMediaTime()

    init(key: SymmetricKey, output: @escaping @Sendable (Data) -> Bool) {
        self.key = key
        self.output = output
        // The system sends no frames while the screen does not change: repeat
        // the last one now and then so the viewer knows the share is alive.
        let timer = DispatchSource.makeTimerSource(queue: .global(qos: .utility))
        timer.schedule(deadline: .now() + 2, repeating: 2)
        timer.setEventHandler { [weak self] in self?.encodeLast(onlyIfIdle: true) }
        keepAlive = timer
        timer.resume()
    }

    func stop() {
        submissionLock.withLock {
            stopped = true
            keepAlive?.cancel()
            keepAlive = nil
            if let session {
                VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
                VTCompressionSessionInvalidate(session)
            }
            session = nil
            pool = nil
            last = nil
        }
    }

    func requestKeyframe(repeatLast: Bool = false) {
        callbackLock.withLock { forceKeyframe = true }
        if repeatLast { encodeLast() }
    }

    /// ReplayKit tags the quarter-turn of the capture. The wire carries the
    /// inverse turn the viewer applies to the encoded pixels for display.
    static func displayOrientation(forReplayKit raw: UInt32) -> UInt32 {
        switch CGImagePropertyOrientation(rawValue: raw) {
        case .right: return CGImagePropertyOrientation.left.rawValue
        case .left: return CGImagePropertyOrientation.right.rawValue
        default: return raw
        }
    }

    func submit(_ sample: CMSampleBuffer, replayKitOrientation: UInt32) {
        guard let source = CMSampleBufferGetImageBuffer(sample), submissionLock.try() else { return }
        defer { submissionLock.unlock() }
        let now = CACurrentMediaTime()
        guard !stopped, !drainScheduled, now - lastSubmit >= Self.frameInterval,
              !callbackLock.withLock({ inFlight }) else { return }
        lastSubmit = now
        guard let scaled = scale(source) else { return }
        let frame = (buffer: scaled, orientation: Self.displayOrientation(forReplayKit: replayKitOrientation))
        last = frame
        encode(frame)
    }

    // MARK: -

    private func encodeLast(onlyIfIdle: Bool = false) {
        guard submissionLock.try() else { return }
        defer { submissionLock.unlock() }
        guard !stopped, !drainScheduled, let last, !onlyIfIdle || CACurrentMediaTime() - lastEncode > 1.8,
              !callbackLock.withLock({ inFlight }) else { return }
        encode(last)
    }

    private func scale(_ source: CVPixelBuffer) -> CVPixelBuffer? {
        let sw = CVPixelBufferGetWidth(source), sh = CVPixelBufferGetHeight(source)
        let factor = min(1, Double(Self.maxLongSide) / Double(max(sw, sh)))
        let width = Int(Double(sw) * factor) & ~1, height = Int(Double(sh) * factor) & ~1
        guard width > 0, height > 0, let pool = pool(width: width, height: height) else { return nil }
        var out: CVPixelBuffer?
        guard CVPixelBufferPoolCreatePixelBuffer(nil, pool, &out) == kCVReturnSuccess, let out else { return nil }
        if #available(iOS 16.0, *) {
            if transfer == nil {
                var created: VTPixelTransferSession?
                VTPixelTransferSessionCreate(allocator: nil, pixelTransferSessionOut: &created)
                transfer = created
            }
            if let transfer, VTPixelTransferSessionTransferImage(transfer as! VTPixelTransferSession,
                                                                 from: source, to: out) == noErr { return out }
        }
        let image = CIImage(cvPixelBuffer: source).transformed(by: CGAffineTransform(scaleX: CGFloat(width) / CGFloat(sw),
                                                                                       y: CGFloat(height) / CGFloat(sh)))
        ciContext.render(image, to: out)
        return out
    }

    private func pool(width: Int, height: Int) -> CVPixelBufferPool? {
        if let pool, size == (width, height) { return pool }
        var created: CVPixelBufferPool?
        let attributes: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            kCVPixelBufferWidthKey as String: width,
            kCVPixelBufferHeightKey as String: height,
            kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
        ]
        CVPixelBufferPoolCreate(nil, [kCVPixelBufferPoolMinimumBufferCountKey as String: 3] as CFDictionary,
                                attributes as CFDictionary, &created)
        last = nil // A repeat must use the same dimensions as the next session.
        pool = created
        size = (width, height)
        if let session {
            // New size (rotation of an iPad, say): start a new encoder.
            VTCompressionSessionInvalidate(session)
            self.session = nil
        }
        return created
    }

    private func makeSession(width: Int, height: Int) -> VTCompressionSession? {
        var session: VTCompressionSession?
        guard VTCompressionSessionCreate(allocator: nil, width: Int32(width), height: Int32(height),
                                         codecType: kCMVideoCodecType_H264, encoderSpecification: nil,
                                         imageBufferAttributes: nil, compressedDataAllocator: nil,
                                         outputCallback: nil, refcon: nil, compressionSessionOut: &session) == noErr,
              let session else { return nil }
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ProfileLevel, value: kVTProfileLevel_H264_Main_AutoLevel)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: Self.bitRate as CFNumber)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits,
                             value: [Self.bitRate * 3 / 2 / 8, 1] as CFArray)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, value: 4 as CFNumber)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: 15 as CFNumber)
        VTCompressionSessionPrepareToEncodeFrames(session)
        return session
    }

    /// Called with submissionLock held and no frame in flight.
    private func encode(_ frame: Frame) {
        if session == nil {
            session = makeSession(width: CVPixelBufferGetWidth(frame.buffer), height: CVPixelBufferGetHeight(frame.buffer))
            callbackLock.withLock { forceKeyframe = true }
        }
        guard let session else { return }
        let keyframe = callbackLock.withLock {
            inFlight = true
            defer { forceKeyframe = false }
            return forceKeyframe
        }
        lastEncode = CACurrentMediaTime()
        let orientation = frame.orientation
        let pts = CMTime(seconds: CACurrentMediaTime() - start, preferredTimescale: 1_000_000)
        let properties = keyframe ? [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue] as CFDictionary : nil
        let status = VTCompressionSessionEncodeFrame(session, imageBuffer: frame.buffer, presentationTimeStamp: pts,
                                                     duration: .invalid, frameProperties: properties,
                                                     infoFlagsOut: nil) { [weak self] status, _, sample in
            self?.encoded(status: status, sample: sample, orientation: orientation)
        }
        if status != noErr {
            callbackLock.withLock { inFlight = false; forceKeyframe = true }
        } else if callbackLock.withLock({ inFlight }) {
            // Some encoders buffer the first frame until another is submitted.
            // Hold this submission slot until its drain finishes off ReplayKit's
            // sample thread, even if the normal callback wins the race.
            drainScheduled = true
            DispatchQueue.global(qos: .userInitiated).async { [weak self] in self?.drainIfNeeded() }
        }
    }

    private func drainIfNeeded() {
        submissionLock.withLock {
            drainScheduled = false
            guard !stopped, let session, callbackLock.withLock({ inFlight }) else { return }
            VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
        }
    }

    private func encoded(status: OSStatus, sample: CMSampleBuffer?, orientation: UInt32) {
        var delivered = false
        defer {
            callbackLock.withLock {
                if !delivered { forceKeyframe = true }
                inFlight = false
            }
        }
        guard status == noErr, let sample, let annexB = Self.annexB(sample) else { return }
        let message = ShareVideoMessage(
            flags: ShareVideoMessage.flags(keyframe: annexB.keyframe, orientation: orientation),
            ptsMicros: UInt64(max(0, CMSampleBufferGetPresentationTimeStamp(sample).seconds) * 1_000_000),
            annexB: annexB.data)
        delivered = output(message.frame(key))
    }

    /// AVCC sample → Annex-B, with SPS/PPS in front of keyframes.
    static func annexB(_ sample: CMSampleBuffer) -> (data: Data, keyframe: Bool)? {
        guard let block = CMSampleBufferGetDataBuffer(sample) else { return nil }
        var keyframe = true
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]],
           let first = attachments.first, let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool {
            keyframe = !notSync
        }
        let startCode = Data([0, 0, 0, 1])
        var out = Data()
        if keyframe, let format = CMSampleBufferGetFormatDescription(sample) {
            var count = 0
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, parameterSetIndex: 0, parameterSetPointerOut: nil,
                                                               parameterSetSizeOut: nil, parameterSetCountOut: &count,
                                                               nalUnitHeaderLengthOut: nil)
            for index in 0..<count {
                var pointer: UnsafePointer<UInt8>?
                var size = 0
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, parameterSetIndex: index,
                                                                      parameterSetPointerOut: &pointer,
                                                                      parameterSetSizeOut: &size, parameterSetCountOut: nil,
                                                                      nalUnitHeaderLengthOut: nil) == noErr, let pointer {
                    out.append(startCode)
                    out.append(pointer, count: size)
                }
            }
        }
        var length = 0
        var pointer: UnsafeMutablePointer<CChar>?
        guard CMBlockBufferGetDataPointer(block, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &length,
                                          dataPointerOut: &pointer) == noErr, let pointer else { return nil }
        let bytes = UnsafeRawPointer(pointer).assumingMemoryBound(to: UInt8.self)
        var offset = 0
        while offset + 4 <= length {
            let nal = Int(bytes[offset]) << 24 | Int(bytes[offset + 1]) << 16 | Int(bytes[offset + 2]) << 8 | Int(bytes[offset + 3])
            offset += 4
            guard nal > 0, offset + nal <= length else { break }
            out.append(startCode)
            out.append(bytes + offset, count: nal)
            offset += nal
        }
        return out.isEmpty ? nil : (out, keyframe)
    }
}
