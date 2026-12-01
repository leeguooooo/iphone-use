import CoreImage
import CoreMedia
import CryptoKit
import UIKit
import VideoToolbox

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
    private let lock = NSLock()
    private var session: VTCompressionSession?
    private var transfer: AnyObject? // VTPixelTransferSession on iOS 16+
    private lazy var ciContext = CIContext(options: [.cacheIntermediates: false])
    private var pool: CVPixelBufferPool?
    private var size: (width: Int, height: Int) = (0, 0)
    private var last: CVPixelBuffer?
    private var orientation: UInt32 = 0
    private var lastSubmit: CFTimeInterval = 0
    private var lastEncode: CFTimeInterval = 0
    private var inFlight = false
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
        timer.setEventHandler { [weak self] in self?.repeatIfIdle() }
        keepAlive = timer
        timer.resume()
    }

    func stop() {
        let session = lock.withLock { () -> VTCompressionSession? in
            stopped = true
            keepAlive?.cancel()
            keepAlive = nil
            defer { self.session = nil; last = nil; pool = nil }
            return self.session
        }
        if let session {
            VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
            VTCompressionSessionInvalidate(session)
        }
    }

    func requestKeyframe(repeatLast: Bool = false) {
        lock.withLock { forceKeyframe = true }
        if repeatLast { encodeLast() }
    }

    func submit(_ sample: CMSampleBuffer, orientation: UInt32) {
        guard let source = CMSampleBufferGetImageBuffer(sample) else { return }
        let now = CACurrentMediaTime()
        let go = lock.withLock { () -> Bool in
            guard !stopped, !inFlight, now - lastSubmit >= Self.frameInterval else { return false }
            lastSubmit = now
            self.orientation = orientation
            return true
        }
        guard go, let scaled = scale(source) else { return }
        lock.withLock { last = scaled }
        encode(scaled)
    }

    // MARK: -

    private func repeatIfIdle() {
        let idle = lock.withLock { CACurrentMediaTime() - lastEncode > 1.8 }
        if idle { encodeLast() }
    }

    private func encodeLast() {
        guard let last = lock.withLock({ inFlight || stopped ? nil : last }) else { return }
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
            let transfer = lock.withLock { () -> VTPixelTransferSession? in
                if let t = self.transfer { return (t as! VTPixelTransferSession) }
                var t: VTPixelTransferSession?
                VTPixelTransferSessionCreate(allocator: nil, pixelTransferSessionOut: &t)
                self.transfer = t
                return t
            }
            if let transfer, VTPixelTransferSessionTransferImage(transfer, from: source, to: out) == noErr { return out }
        }
        let image = CIImage(cvPixelBuffer: source).transformed(by: CGAffineTransform(scaleX: CGFloat(width) / CGFloat(sw),
                                                                                       y: CGFloat(height) / CGFloat(sh)))
        ciContext.render(image, to: out)
        return out
    }

    private func pool(width: Int, height: Int) -> CVPixelBufferPool? {
        lock.withLock {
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
            pool = created
            size = (width, height)
            if let session {
                // New size (rotation of an iPad, say): start a new encoder.
                VTCompressionSessionInvalidate(session)
                self.session = nil
            }
            return created
        }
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

    private func encode(_ buffer: CVPixelBuffer) {
        let width = CVPixelBufferGetWidth(buffer), height = CVPixelBufferGetHeight(buffer)
        let prepared = lock.withLock { () -> (VTCompressionSession, Bool, UInt32)? in
            guard !stopped, !inFlight else { return nil }
            if session == nil { session = makeSession(width: width, height: height); forceKeyframe = true }
            guard let session else { return nil }
            inFlight = true
            lastEncode = CACurrentMediaTime()
            defer { forceKeyframe = false }
            return (session, forceKeyframe, orientation)
        }
        guard let (session, keyframe, orientation) = prepared else { return }
        let pts = CMTime(seconds: CACurrentMediaTime() - start, preferredTimescale: 1_000_000)
        let properties = keyframe ? [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue] as CFDictionary : nil
        let status = VTCompressionSessionEncodeFrame(session, imageBuffer: buffer, presentationTimeStamp: pts,
                                                     duration: .invalid, frameProperties: properties,
                                                     infoFlagsOut: nil) { [weak self] status, _, sample in
            self?.encoded(status: status, sample: sample, orientation: orientation)
        }
        if status != noErr {
            lock.withLock { inFlight = false; forceKeyframe = true }
        }
    }

    private func encoded(status: OSStatus, sample: CMSampleBuffer?, orientation: UInt32) {
        lock.withLock { inFlight = false }
        guard status == noErr, let sample, let annexB = Self.annexB(sample) else { return }
        let message = ShareVideoMessage(
            flags: ShareVideoMessage.flags(keyframe: annexB.keyframe, orientation: orientation),
            ptsMicros: UInt64(max(0, CMSampleBufferGetPresentationTimeStamp(sample).seconds) * 1_000_000),
            annexB: annexB.data)
        if !output(message.frame(key)) {
            // The viewer missed this frame: the next one must stand alone.
            lock.withLock { forceKeyframe = true }
        }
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
