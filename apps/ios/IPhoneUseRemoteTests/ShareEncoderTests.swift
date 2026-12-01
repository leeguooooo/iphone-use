import CoreMedia
import CryptoKit
import UIKit
import XCTest
@testable import IPhoneUseRemote

final class ShareEncoderTests: XCTestCase {
    func testReplayKitLandscapeTurnsBecomeDisplayCorrections() {
        XCTAssertEqual(ShareEncoder.displayOrientation(forReplayKit: 6), 8)
        XCTAssertEqual(ShareEncoder.displayOrientation(forReplayKit: 8), 6)
        // These orientations are their own inverse. A missing or unknown tag is preserved.
        for value: UInt32 in [0, 1, 2, 3, 4, 5, 7, 9] {
            XCTAssertEqual(ShareEncoder.displayOrientation(forReplayKit: value), value)
        }
    }

    @MainActor
    func testRepeatAfterRejectedRotationKeepsThePictureAndItsOrientation() throws {
        let key = SymmetricKey(size: .bits256)
        let frames = EncodedFrames()
        let encoder = ShareEncoder(key: key, output: { frames.receive($0) })
        defer { encoder.stop() }
        var parser = ShareVideoParser(key: key)
        let display = VideoDisplayView(frame: .zero)

        func expectFrame(width: Int, height: Int, orientation: UInt32) throws {
            let data = try frames.next()
            let frame = try XCTUnwrap(parser.push(data).first)
            XCTAssertTrue(frame.keyframe)
            XCTAssertEqual(frame.orientation, orientation)
            display.enqueue(H264Message(keyframe: frame.keyframe, ptsMicros: frame.ptsMicros, annexB: frame.annexB))
            XCTAssertEqual(display.videoSize, CGSize(width: width, height: height))
        }

        encoder.submit(try sample(width: 160, height: 240), replayKitOrientation: 1)
        try expectFrame(width: 160, height: 240, orientation: 1)

        // One-pixel-wide BGRA is valid input. Rounding to the even dimensions
        // required by the encoder rejects it before it can replace the picture.
        Thread.sleep(forTimeInterval: ShareEncoder.frameInterval * 2)
        encoder.submit(try sample(width: 1, height: 240), replayKitOrientation: 6)
        encoder.requestKeyframe(repeatLast: true)
        try expectFrame(width: 160, height: 240, orientation: 1)

        Thread.sleep(forTimeInterval: ShareEncoder.frameInterval * 2)
        encoder.submit(try sample(width: 240, height: 160), replayKitOrientation: 6)
        try expectFrame(width: 240, height: 160, orientation: 8)
    }

    private func sample(width: Int, height: Int) throws -> CMSampleBuffer {
        var buffer: CVPixelBuffer?
        XCTAssertEqual(CVPixelBufferCreate(nil, width, height, kCVPixelFormatType_32BGRA,
                                           nil, &buffer), kCVReturnSuccess)
        let pixels = try XCTUnwrap(buffer)
        var format: CMVideoFormatDescription?
        XCTAssertEqual(CMVideoFormatDescriptionCreateForImageBuffer(allocator: nil,
                                                                    imageBuffer: pixels,
                                                                    formatDescriptionOut: &format), noErr)
        let description = try XCTUnwrap(format)
        var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: .zero, decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        XCTAssertEqual(CMSampleBufferCreateReadyWithImageBuffer(allocator: nil, imageBuffer: pixels,
                                                                formatDescription: description,
                                                                sampleTiming: &timing, sampleBufferOut: &sample), noErr)
        return try XCTUnwrap(sample)
    }
}

/// VideoToolbox delivers encoded frames on its own thread.
private final class EncodedFrames: @unchecked Sendable {
    private let lock = NSLock()
    private let ready = DispatchSemaphore(value: 0)
    private var frames: [Data] = []

    func receive(_ frame: Data) -> Bool {
        lock.withLock { frames.append(frame) }
        ready.signal()
        return true
    }

    func next() throws -> Data {
        XCTAssertEqual(ready.wait(timeout: .now() + 5), .success, "encoder did not emit a frame")
        return try XCTUnwrap(lock.withLock { frames.isEmpty ? nil : frames.removeFirst() })
    }
}
