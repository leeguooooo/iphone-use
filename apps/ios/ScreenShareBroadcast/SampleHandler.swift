import CoreImage
import os
import ReplayKit
import UIKit

/// The broadcast upload extension: the system starts it when the person on
/// this phone picks "Phone Use Remote" in the screen-broadcast sheet, and
/// stops it from the red status-bar pill, Control Center, or our app. While
/// it runs it owns this phone's relay tunnel and streams the screen to the
/// one viewer the person approved in the app.
final class SampleHandler: RPBroadcastSampleHandler, @unchecked Sendable {
    private let log = Logger(subsystem: "com.leeguoo.iphone-use.share", category: "broadcast")
    private let lock = NSLock()
    private var host: ShareHost?
    private var tunnel: RelayTunnel?
    private var encoder: ShareEncoder?
    private var sink: RelayResponder?
    private var stopToken: ShareSignalToken?
    private var tornDown = false

    override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        guard var record = ShareStore.load(), record.phase == .waiting, record.approvalFresh() else {
            finish(L("先在 Phone Use Remote 里同意对方查看，再开始共享。",
                     "Approve the viewer in Phone Use Remote first, then start sharing."))
            return
        }
        record.phase = .live
        ShareStore.save(record)
        ShareSignal.post(ShareConstants.changedNotification)

        let encoder = ShareEncoder(key: record.keys.video) { [weak self] frame in self?.deliver(frame) ?? false }
        var events = ShareHost.Events()
        events.videoOpened = { [weak self] responder in self?.attach(responder) }
        events.keyframe = { [weak encoder] in encoder?.requestKeyframe() }
        let hostBox = LockedBox<ShareHost?>(nil)
        // Guidance is kept in the record; the app lists it on its share page.
        // (Notifications posted from a broadcast extension are not shown:
        // checked on iOS 27, also with notifications allowed while sharing.)
        events.hint = { hint, _ in
            hostBox.value?.update { $0.addHint(hint) }
            ShareSignal.post(ShareConstants.changedNotification)
        }
        events.viewerLeft = { [weak self] in
            self?.finish(L("对方已结束查看，共享已停止。", "The viewer left; sharing stopped."))
        }
        let host = ShareHost(record: record, role: .broadcast, events: events)
        hostBox.value = host
        let tunnel = RelayTunnel(relay: record.relay, id: record.id, key: record.tunnelKey,
                                 onState: { _ in }, handler: { request, responder in host.handle(request, responder) })
        // Never tear down inside the Darwin callback: releasing the observer
        // from within its own callback can deadlock the extension.
        let stop = ShareSignal.observe(ShareConstants.stopNotification) { [weak self] in
            DispatchQueue.global(qos: .userInitiated).async {
                self?.finish(L("你已结束共享。", "You stopped sharing."))
            }
        }
        lock.withLock {
            self.encoder = encoder
            self.host = host
            self.tunnel = tunnel
            self.stopToken = stop
        }
        tunnel.start()
        log.notice("broadcast started for share \(record.id.prefix(6), privacy: .public)")
    }

    override func processSampleBuffer(_ sampleBuffer: CMSampleBuffer, with type: RPSampleBufferType) {
        guard type == .video else { return }
        let orientation = (CMGetAttachment(sampleBuffer, key: RPVideoSampleOrientationKey as CFString,
                                           attachmentModeOut: nil) as? NSNumber)?.uint32Value ?? 0
        lock.withLock { encoder }?.submit(sampleBuffer, replayKitOrientation: orientation)
    }

    override func broadcastPaused() {}
    override func broadcastResumed() { lock.withLock { encoder }?.requestKeyframe() }

    override func broadcastFinished() {
        teardown(reason: nil)
    }

    // MARK: -

    private func attach(_ responder: RelayResponder) {
        let old = lock.withLock { () -> RelayResponder? in
            defer { sink = responder }
            return sink
        }
        old?.end()
        responder.onCancel { [weak self, weak responder] in
            self?.lock.withLock { if self?.sink === responder { self?.sink = nil } }
        }
        lock.withLock { encoder }?.requestKeyframe(repeatLast: true)
    }

    /// Returns false when the viewer is too slow and the frame was dropped.
    private func deliver(_ frame: Data) -> Bool {
        guard let sink = lock.withLock({ sink }) else { return true }
        return sink.send(frame)
    }

    private func finish(_ message: String) {
        teardown(reason: message)
        // The system's alert reads "stopped because: <failure reason>".
        finishBroadcastWithError(NSError(domain: "PhoneUseRemote.ScreenShare", code: 1,
                                         userInfo: [NSLocalizedDescriptionKey: message,
                                                    NSLocalizedFailureReasonErrorKey: message]))
    }

    /// Ends the session for good: the viewer is told, the record is marked
    /// ended (an invite is used once), and the tunnel closes.
    private func teardown(reason: String?) {
        let parts = lock.withLock { () -> (RelayResponder?, RelayTunnel?, ShareEncoder?, ShareHost?)? in
            guard !tornDown else { return nil }
            tornDown = true
            defer { sink = nil; tunnel = nil; encoder = nil }
            return (sink, tunnel, encoder, host)
        }
        guard let (sink, tunnel, encoder, host) = parts else { return }
        encoder?.stop()
        let why = reason ?? "stopped by the system"
        log.notice("broadcast ending: \(why, privacy: .public)")
        host?.update {
            $0.phase = .ended
            $0.endedReason = reason ?? L("共享已结束。", "Sharing ended.")
        }
        ShareSignal.post(ShareConstants.changedNotification)
        if let sink, let key = host?.current.keys.video {
            sink.send(ShareVideoMessage(flags: ShareVideoMessage.ended, ptsMicros: 0, annexB: Data()).frame(key), force: true)
            sink.end()
        }
        // Let the last frames leave before the socket closes.
        Thread.sleep(forTimeInterval: 0.4)
        tunnel?.stop()
    }
}

/// A value shared with a completion handler.
final class LockedBox<Value>: @unchecked Sendable {
    private let lock = NSLock()
    private var stored: Value
    init(_ value: Value) { stored = value }
    var value: Value {
        get { lock.withLock { stored } }
        set { lock.withLock { stored = newValue } }
    }
}

/// Chinese or English, by the person's first preferred language. The
/// extension has no string tables of its own.
func L(_ chinese: String, _ english: String) -> String {
    (Locale.preferredLanguages.first ?? "").hasPrefix("zh") ? chinese : english
}
