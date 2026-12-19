// iphone-use-ocr: recognize the text in a screenshot with Apple's Vision framework.
//
// The daemon embeds this source and compiles it on first use
// (`xcrun swiftc -O ocr.swift -o <state dir>/bin/iphone-use-ocr`), for
// screens whose accessibility tree is empty or useless (games, canvases,
// Flutter/Unity apps).
//
// Usage: iphone-use-ocr <image.png>
//        iphone-use-ocr --warm
// Prints a JSON array on stdout:
//   [{"text": "...", "confidence": 0.98, "rect": [x, y, w, h]}, ...]
// with rects in image pixels, top-left origin. Exits non-zero with a message
// on stderr when the image cannot be read or recognition fails.
//
// Vision compiles its text models for this Mac's Neural Engine on first use
// and caches the result per process name, in
// ~/Library/Caches/iphone-use-ocr/com.apple.e5rt.e5bundlecache. A run that
// finds no valid cache entry spends 15-60 s of CPU compiling (measured on a
// loaded M-series Mac, macOS 27.0.1); a run killed half-way leaves nothing
// usable, so the next run compiles again. `--warm` recognizes a rendered
// sample of Chinese and English text so the daemon can pay that compile in
// the background; concurrent warm runs (several daemons starting at login)
// take turns on a lock file instead of compiling side by side.

import CoreText
import Foundation
import ImageIO
import Vision

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("iphone-use-ocr: \(message)\n".utf8))
    exit(1)
}

func recognize(_ image: CGImage) -> [[String: Any]] {
    let width = Double(image.width)
    let height = Double(image.height)

    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.usesLanguageCorrection = true
    // Ask only for languages this macOS can recognize; an unsupported one fails
    // the whole request.
    let wanted = ["zh-Hans", "zh-Hant", "en-US"]
    if let supported = try? request.supportedRecognitionLanguages() {
        let languages = wanted.filter { supported.contains($0) }
        if !languages.isEmpty {
            request.recognitionLanguages = languages
        }
    }
    request.automaticallyDetectsLanguage = true

    let handler = VNImageRequestHandler(cgImage: image, options: [:])
    do {
        try handler.perform([request])
    } catch {
        fail("text recognition failed: \(error.localizedDescription)")
    }

    var rows: [[String: Any]] = []
    for observation in request.results ?? [] {
        guard let candidate = observation.topCandidates(1).first else { continue }
        // Vision boxes are normalized with a bottom-left origin.
        let box = observation.boundingBox
        let x = Double(box.minX) * width
        let y = (1.0 - Double(box.maxY)) * height
        let w = Double(box.width) * width
        let h = Double(box.height) * height
        rows.append([
            "text": candidate.string,
            "confidence": Double(candidate.confidence),
            "rect": [x, y, w, h],
        ])
    }
    return rows
}

/// Black lines of Chinese and English on white, roughly phone UI sized.
func warmSample() -> CGImage {
    let lines = ["设置 通用 显示与亮度 通知", "設定 一般 螢幕與亮度", "Settings General Wi-Fi 123"]
    let width = 1200
    let height = 160 * lines.count
    guard let context = CGContext(
        data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
        space: CGColorSpaceCreateDeviceRGB(),
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
    else {
        fail("cannot create the warm-up canvas")
    }
    context.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
    context.fill(CGRect(x: 0, y: 0, width: width, height: height))
    let font = CTFontCreateUIFontForLanguage(.system, 64, nil)
        ?? CTFontCreateWithName("Helvetica" as CFString, 64, nil)
    for (index, text) in lines.enumerated() {
        let attributes: [NSAttributedString.Key: Any] = [
            NSAttributedString.Key(kCTFontAttributeName as String): font,
            NSAttributedString.Key(kCTForegroundColorAttributeName as String):
                CGColor(red: 0, green: 0, blue: 0, alpha: 1),
        ]
        let line = CTLineCreateWithAttributedString(
            NSAttributedString(string: text, attributes: attributes))
        context.textPosition = CGPoint(x: 40, y: height - 110 - index * 160)
        CTLineDraw(line, context)
    }
    guard let image = context.makeImage() else {
        fail("cannot render the warm-up sample")
    }
    return image
}

/// Hold an exclusive lock shared by every helper of this user until exit.
func takeWarmLock() {
    let caches = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
        ?? URL(fileURLWithPath: NSTemporaryDirectory())
    let path = caches.appendingPathComponent("iphone-use-ocr.warm.lock").path
    let fd = open(path, O_RDWR | O_CREAT, 0o644)
    if fd >= 0 {
        _ = flock(fd, LOCK_EX)
    }
}

let arguments = CommandLine.arguments
guard arguments.count == 2 else {
    fail("usage: iphone-use-ocr <image.png> | iphone-use-ocr --warm")
}

let image: CGImage
if arguments[1] == "--warm" {
    takeWarmLock()
    image = warmSample()
} else {
    let url = URL(fileURLWithPath: arguments[1])
    guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
          let read = CGImageSourceCreateImageAtIndex(source, 0, nil)
    else {
        fail("cannot read an image from \(arguments[1])")
    }
    image = read
}

let rows = recognize(image)
do {
    let data = try JSONSerialization.data(withJSONObject: rows, options: [])
    FileHandle.standardOutput.write(data)
    FileHandle.standardOutput.write(Data("\n".utf8))
} catch {
    fail("cannot encode the result: \(error.localizedDescription)")
}
