import CryptoKit
import Foundation
import os
import Security

// Screen sharing between two phones that only have this app (#452).
//
// The sharing phone keeps one WebSocket open to the relay's tunnel endpoint
// (`/t/<id>`, the same protocol the on-phone daemon speaks), so it needs no
// open port and no Mac. The viewing phone sends HTTPS requests to
// `/p/<id>/share/…`. Before the person on the sharing phone starts the system
// broadcast, the app itself answers the tunnel (join and approval); once the
// broadcast runs, its upload extension takes the tunnel over and streams the
// screen.
//
// The relay only routes. The invite link carries a 32-byte secret that never
// goes through the relay: every request is signed with a key derived from it,
// and every body and video frame is sealed with AES-GCM, so the relay sees
// sizes and timing, not the picture or the guidance text.
//
// Sharing shows the screen and carries guidance. It cannot tap, swipe or type
// into other apps: iOS has no public API for that.

enum ShareConstants {
    static let defaultRelay = URL(string: "https://iphone-use-relay.leeguoo.com")!
    /// An invite that nobody has accepted stops working after this.
    static let inviteLifetime: TimeInterval = 15 * 60
    /// Signed requests older (or newer) than this are refused.
    static let clockSkew: TimeInterval = 120
    /// An approval must be followed by the broadcast within this time; a
    /// broadcast started later (from Control Center, say) streams to nobody.
    static let approvalLifetime: TimeInterval = 10 * 60

    /// The containing app's bundle id, also when running in the extension
    /// (`<app>.broadcast`).
    static var appBundleID: String {
        let id = Bundle.main.bundleIdentifier ?? "com.leeguoo.iphone-use.remote"
        return id.hasSuffix(".broadcast") ? String(id.dropLast(".broadcast".count)) : id
    }

    static var broadcastExtensionID: String { appBundleID + ".broadcast" }
    /// Darwin notifications between the app and the extension.
    static var stopNotification: String { appBundleID + ".share.stop" }
    static var changedNotification: String { appBundleID + ".share.changed" }
}

/// What the sharing phone hands the viewer: QR code or link
/// `iphoneuse://view?r=<relay>&i=<id>&k=<secret>&n=<name>`.
struct ShareInvite: Equatable, Sendable {
    let relay: URL
    let id: String
    let secret: Data
    var sharerName: String

    /// Where the viewer sends its requests.
    var base: URL { relay.appendingPathComponent("p").appendingPathComponent(id) }

    var link: URL {
        var components = URLComponents()
        components.scheme = "iphoneuse"
        components.host = "view"
        components.queryItems = [
            URLQueryItem(name: "r", value: relay.absoluteString),
            URLQueryItem(name: "i", value: id),
            URLQueryItem(name: "k", value: secret.shareBase64URL),
            URLQueryItem(name: "n", value: sharerName),
        ]
        return components.url!
    }

    static func isID(_ id: String) -> Bool {
        id.count == 32 && id.allSatisfy { ("0"..."9").contains($0) || ("a"..."f").contains($0) }
    }

    static func parse(_ text: String) -> ShareInvite? {
        guard let components = URLComponents(string: text.trimmingCharacters(in: .whitespacesAndNewlines)),
              components.scheme?.lowercased() == "iphoneuse", components.host == "view" else { return nil }
        func value(_ name: String) -> String? {
            components.queryItems?.first { $0.name == name }?.value.flatMap { $0.isEmpty ? nil : $0 }
        }
        guard let r = value("r"), let relay = URL(string: r), relay.scheme == "https" || relay.scheme == "http",
              relay.host != nil,
              let id = value("i"), isID(id),
              let k = value("k"), let secret = Data(shareBase64URL: k), secret.count == 32 else { return nil }
        return ShareInvite(relay: relay, id: id, secret: secret, sharerName: String((value("n") ?? "iPhone").prefix(60)))
    }
}

/// Keys derived from the invite secret.
struct ShareKeys: Sendable {
    let auth: SymmetricKey
    let control: SymmetricKey
    let video: SymmetricKey

    init(secret: Data) {
        func derive(_ info: String) -> SymmetricKey {
            HKDF<SHA256>.deriveKey(inputKeyMaterial: SymmetricKey(data: secret),
                                   salt: Data("iphone-use-share-v1".utf8),
                                   info: Data(info.utf8), outputByteCount: 32)
        }
        auth = derive("auth")
        control = derive("control")
        video = derive("video")
    }

    static func seal(_ plain: Data, _ key: SymmetricKey) -> Data {
        // `combined` is non-nil for the default 12-byte nonce.
        (try? AES.GCM.seal(plain, using: key).combined) ?? Data()
    }

    static func open(_ sealed: Data, _ key: SymmetricKey) -> Data? {
        guard let box = try? AES.GCM.SealedBox(combined: sealed) else { return nil }
        return try? AES.GCM.open(box, using: key)
    }

    func proof(method: String, path: String, viewer: String, time: Int, nonce: String) -> String {
        let message = "v1\n\(method.uppercased())\n\(path)\n\(viewer)\n\(time)\n\(nonce)"
        let mac = HMAC<SHA256>.authenticationCode(for: Data(message.utf8), using: auth)
        return Data(mac).map { String(format: "%02x", $0) }.joined()
    }

    /// Four digits both phones show for one viewer, so the person approving
    /// can check the request is the phone in front of them (iOS hides real
    /// device names from apps).
    func matchCode(viewer: String) -> String {
        let mac = HMAC<SHA256>.authenticationCode(for: Data("match\n\(viewer)".utf8), using: auth)
        let bytes = Array(mac)
        let value = (UInt32(bytes[0]) << 16 | UInt32(bytes[1]) << 8 | UInt32(bytes[2])) % 10_000
        return String(format: "%04u", value)
    }

    /// Headers that sign one viewer request.
    func signedHeaders(method: String, path: String, viewer: String, now: Date = Date()) -> [String: String] {
        let time = Int(now.timeIntervalSince1970)
        let nonce = shareRandomHex(12)
        return ["x-share-viewer": viewer, "x-share-time": String(time), "x-share-nonce": nonce,
                "x-share-proof": proof(method: method, path: path, viewer: viewer, time: time, nonce: nonce)]
    }

    /// The viewer id of a correctly signed, fresh request, or nil.
    func verify(method: String, path: String, headers: [String: String], now: Date = Date()) -> String? {
        guard let viewer = headers["x-share-viewer"], !viewer.isEmpty, viewer.count <= 64,
              let timeText = headers["x-share-time"], let time = Int(timeText),
              abs(Double(time) - now.timeIntervalSince1970) <= ShareConstants.clockSkew,
              let nonce = headers["x-share-nonce"], (16...64).contains(nonce.count),
              let given = headers["x-share-proof"] else { return nil }
        let expected = proof(method: method, path: path, viewer: viewer, time: time, nonce: nonce)
        // Constant-time compare.
        guard given.utf8.count == expected.utf8.count else { return nil }
        var diff: UInt8 = 0
        for (a, b) in zip(given.utf8, expected.utf8) { diff |= a ^ b }
        return diff == 0 ? viewer : nil
    }
}

/// One message on the share video stream, before sealing:
/// `[u8 flags][u64 BE pts µs][Annex-B access unit]`. Flags: bit 0 keyframe,
/// bits 1–4 the picture's `CGImagePropertyOrientation` (0 = up), bit 7 the
/// sharer ended the session (no picture). On the wire each message is sealed
/// with the video key and framed as `[u32 BE length][sealed]`.
struct ShareVideoMessage: Equatable, Sendable {
    static let ended: UInt8 = 0x80

    var flags: UInt8
    var ptsMicros: UInt64
    var annexB: Data

    var keyframe: Bool { flags & 1 != 0 }
    var orientation: UInt32 { UInt32((flags >> 1) & 0x0F) }
    var isEnd: Bool { flags & Self.ended != 0 }

    static func flags(keyframe: Bool, orientation: UInt32) -> UInt8 {
        (keyframe ? 1 : 0) | UInt8((orientation & 0x0F) << 1)
    }

    func encoded() -> Data {
        var out = Data([flags])
        for shift in stride(from: 56, through: 0, by: -8) { out.append(UInt8(truncatingIfNeeded: ptsMicros >> UInt64(shift))) }
        out.append(annexB)
        return out
    }

    init(flags: UInt8, ptsMicros: UInt64, annexB: Data) {
        self.flags = flags
        self.ptsMicros = ptsMicros
        self.annexB = annexB
    }

    init?(decoding data: Data) {
        guard data.count >= 9 else { return nil }
        let bytes = [UInt8](data.prefix(9))
        flags = bytes[0]
        var pts: UInt64 = 0
        for i in 1..<9 { pts = pts << 8 | UInt64(bytes[i]) }
        ptsMicros = pts
        annexB = Data(data.dropFirst(9))
    }

    /// Sealed and framed for the stream.
    func frame(_ key: SymmetricKey) -> Data {
        let sealed = ShareKeys.seal(encoded(), key)
        var length = UInt32(sealed.count).bigEndian
        var out = Data(bytes: &length, count: 4)
        out.append(sealed)
        return out
    }
}

/// Reads framed, sealed messages back out of the stream.
struct ShareVideoParser {
    private var buffer = Data()
    let key: SymmetricKey
    /// Frames that failed to open (wrong key, tampered).
    private(set) var rejected = 0

    init(key: SymmetricKey) { self.key = key }

    mutating func push(_ chunk: Data) -> [ShareVideoMessage] {
        buffer.append(chunk)
        var out: [ShareVideoMessage] = []
        while buffer.count >= 4 {
            let s = buffer.startIndex
            let length = Int(buffer[s]) << 24 | Int(buffer[s + 1]) << 16 | Int(buffer[s + 2]) << 8 | Int(buffer[s + 3])
            // 12-byte nonce + 16-byte tag + at least the 9-byte header.
            guard length >= 37, length < 8 << 20 else { buffer.removeAll(); rejected += 1; break }
            guard buffer.count >= 4 + length else { break }
            let sealed = buffer.subdata(in: (s + 4)..<(s + 4 + length))
            buffer.removeSubrange(s..<(s + 4 + length))
            if let plain = ShareKeys.open(sealed, key), let message = ShareVideoMessage(decoding: plain) {
                out.append(message)
            } else {
                rejected += 1
            }
        }
        return out
    }
}

/// What the viewer may send the sharer as guidance.
struct ShareHint: Codable, Equatable, Sendable {
    var text: String?
    /// Position on the upright shared screen, from 0 to 1 measured from its top-left corner.
    var x: Double?
    var y: Double?

    var isValid: Bool {
        let hasText = !(text ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let hasPoint = x.map { (0...1).contains($0) } == true && y.map { (0...1).contains($0) } == true
        return (hasText || hasPoint) && (text?.count ?? 0) <= 500
    }
}

/// The shared secret of an account share (no QR code). Both phones make an
/// ephemeral P-256 key; the secret is HKDF over their ECDH result, bound to
/// the tunnel id and both public keys. A directory that swapped a key would
/// end up with different secrets on the two phones, so the check codes differ.
enum ShareAccountKey {
    static let info = Data("iphone-use/share/account/v1".utf8)

    static func derive(_ shared: SharedSecret, tunnel: String, sharerPublic: Data, viewerPublic: Data) -> Data {
        let key = shared.hkdfDerivedSymmetricKey(using: SHA256.self, salt: Data(tunnel.utf8),
                                                 sharedInfo: info + sharerPublic + viewerPublic, outputByteCount: 32)
        return key.withUnsafeBytes { Data($0) }
    }

    /// The viewer's side: the secret and the public key to send as `x-share-epk`.
    static func viewer(offerPublic: String, tunnel: String) -> (secret: Data, publicKey: String)? {
        guard let sharerPublic = Data(shareBase64URL: offerPublic),
              let peer = try? P256.KeyAgreement.PublicKey(x963Representation: sharerPublic) else { return nil }
        let own = P256.KeyAgreement.PrivateKey()
        guard let shared = try? own.sharedSecretFromKeyAgreement(with: peer) else { return nil }
        let viewerPublic = own.publicKey.x963Representation
        return (derive(shared, tunnel: tunnel, sharerPublic: sharerPublic, viewerPublic: viewerPublic), viewerPublic.shareBase64URL)
    }

    /// The sharer's side, once a viewer's key arrives.
    static func sharer(offerKey: Data, viewerPublic: String, tunnel: String) -> Data? {
        guard let own = try? P256.KeyAgreement.PrivateKey(rawRepresentation: offerKey),
              let viewerData = Data(shareBase64URL: viewerPublic),
              let peer = try? P256.KeyAgreement.PublicKey(x963Representation: viewerData),
              let shared = try? own.sharedSecretFromKeyAgreement(with: peer) else { return nil }
        return derive(shared, tunnel: tunnel, sharerPublic: own.publicKey.x963Representation, viewerPublic: viewerData)
    }
}

/// The sharing phone's session, kept in the shared Keychain group so the
/// broadcast extension (a separate process) can read it.
struct ShareRecord: Codable, Equatable, Sendable {
    enum Phase: String, Codable, Sendable { case waiting, live, ended }

    struct Viewer: Codable, Equatable, Sendable {
        var id: String
        var name: String
        var approved: Bool
        var requestedAt: Date
        var approvedAt: Date? = nil
    }

    var id: String
    /// Pins this id at the relay (the relay keeps its hash).
    var tunnelKey: String
    var secret: Data
    var relay: URL
    var sharerName: String
    var createdAt: Date
    var phase: Phase = .waiting
    var viewer: Viewer?
    /// Viewer ids the person said no to; they are refused from then on.
    var denied: [String] = []
    var endedReason: String?
    /// Guidance received during the share, newest last (at most 20).
    var hints: [String]? = nil
    /// Offered to the person's own signed-in devices instead of a QR code
    /// (docs/design/accounts.md). Until a viewer arrives `secret` is empty
    /// and this holds the sharer's ephemeral P-256 private key.
    var offerKey: Data? = nil
    var viaAccount: Bool? = nil

    static func new(relay: URL, sharerName: String) -> ShareRecord {
        ShareRecord(id: shareRandomHex(16), tunnelKey: shareRandomHex(32), secret: shareRandomBytes(32),
                    relay: relay, sharerName: sharerName, createdAt: Date())
    }

    /// A share offered through the account directory: the secret is agreed
    /// with the first viewer (ECDH), so the directory never holds it.
    static func newAccountOffer(relay: URL, sharerName: String) -> ShareRecord {
        var record = new(relay: relay, sharerName: sharerName)
        record.secret = Data()
        record.offerKey = P256.KeyAgreement.PrivateKey().rawRepresentation
        record.viaAccount = true
        return record
    }

    /// The public half of `offerKey`, as published in the directory.
    var offerPublicKey: String? {
        guard let offerKey, let key = try? P256.KeyAgreement.PrivateKey(rawRepresentation: offerKey) else { return nil }
        return key.publicKey.x963Representation.shareBase64URL
    }

    var invite: ShareInvite { ShareInvite(relay: relay, id: id, secret: secret, sharerName: sharerName) }

    mutating func addHint(_ hint: ShareHint) {
        let line: String
        if let text = hint.text, !text.isEmpty {
            line = text
        } else if let x = hint.x, let y = hint.y {
            line = String(format: "📍 %.0f%%, %.0f%%", x * 100, y * 100)
        } else {
            return
        }
        hints = Array(((hints ?? []) + [line]).suffix(20))
    }
    var keys: ShareKeys { ShareKeys(secret: secret) }

    /// The approved viewer may still be streamed to (see approvalLifetime).
    func approvalFresh(now: Date = Date()) -> Bool {
        guard let viewer, viewer.approved, let at = viewer.approvedAt else { return false }
        return now.timeIntervalSince(at) <= ShareConstants.approvalLifetime
    }

    var inviteDeadline: Date? {
        guard phase == .waiting, viewer?.approved != true else { return nil }
        return createdAt.addingTimeInterval(ShareConstants.inviteLifetime)
    }

    func expired(now: Date = Date()) -> Bool {
        inviteDeadline.map { now >= $0 } ?? false
    }
}

/// The shared Keychain item holding the current `ShareRecord`.
enum ShareStore {
    private static let service = "iphone-use.screen-share"
    private static let account = "current"

    /// `$(AppIdentifierPrefix)com.leeguoo.iphone-use.remote`, from Info.plist
    /// of whichever bundle is running (app or extension).
    private static var group: String? {
        (Bundle.main.object(forInfoDictionaryKey: "IPUShareKeychainGroup") as? String).flatMap {
            $0.contains("$(") ? nil : $0
        }
    }

    private static func query() -> [String: Any] {
        var q: [String: Any] = [kSecClass as String: kSecClassGenericPassword,
                                kSecAttrService as String: service,
                                kSecAttrAccount as String: account]
        if let group { q[kSecAttrAccessGroup as String] = group }
        return q
    }

    static func load() -> ShareRecord? {
        var q = query()
        q[kSecReturnData as String] = true
        q[kSecMatchLimit as String] = kSecMatchLimitOne
        var out: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess, let data = out as? Data else { return nil }
        return try? JSONDecoder().decode(ShareRecord.self, from: data)
    }

    @discardableResult
    static func save(_ record: ShareRecord) -> Bool {
        guard let data = try? JSONEncoder().encode(record) else { return false }
        let update: [String: Any] = [kSecValueData as String: data]
        var status = SecItemUpdate(query() as CFDictionary, update as CFDictionary)
        if status == errSecItemNotFound {
            var add = query()
            add[kSecValueData as String] = data
            add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            status = SecItemAdd(add as CFDictionary, nil)
        }
        if status != errSecSuccess {
            Logger(subsystem: "com.leeguoo.iphone-use.share", category: "store")
                .error("share record not saved: \(status, privacy: .public)")
        }
        return status == errSecSuccess
    }

    static func clear() {
        SecItemDelete(query() as CFDictionary)
    }
}

/// Darwin notifications: the only channel between the app and its broadcast
/// extension that needs no App Group (a free Apple ID cannot sign one).
enum ShareSignal {
    static func post(_ name: String) {
        CFNotificationCenterPostNotification(CFNotificationCenterGetDarwinNotifyCenter(),
                                             CFNotificationName(name as CFString), nil, nil, true)
    }

    /// Calls `handler` (on an arbitrary thread) for each `name` posted.
    /// Keep the returned token; observing stops when it is released.
    static func observe(_ name: String, _ handler: @escaping @Sendable () -> Void) -> ShareSignalToken {
        let token = ShareSignalToken(name: name, handler: handler)
        let observer = Unmanaged.passUnretained(token).toOpaque()
        CFNotificationCenterAddObserver(CFNotificationCenterGetDarwinNotifyCenter(), observer, { _, observer, _, _, _ in
            guard let observer else { return }
            Unmanaged<ShareSignalToken>.fromOpaque(observer).takeUnretainedValue().handler()
        }, name as CFString, nil, .deliverImmediately)
        return token
    }
}

final class ShareSignalToken: @unchecked Sendable {
    let name: String
    let handler: @Sendable () -> Void

    init(name: String, handler: @escaping @Sendable () -> Void) {
        self.name = name
        self.handler = handler
    }

    deinit {
        CFNotificationCenterRemoveObserver(CFNotificationCenterGetDarwinNotifyCenter(),
                                           Unmanaged.passUnretained(self).toOpaque(),
                                           CFNotificationName(name as CFString), nil)
    }
}

func shareRandomBytes(_ count: Int) -> Data {
    var bytes = [UInt8](repeating: 0, count: count)
    _ = SecRandomCopyBytes(kSecRandomDefault, count, &bytes)
    return Data(bytes)
}

func shareRandomHex(_ byteCount: Int) -> String {
    shareRandomBytes(byteCount).map { String(format: "%02x", $0) }.joined()
}

extension Data {
    var shareBase64URL: String {
        base64EncodedString().replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    init?(shareBase64URL text: String) {
        var s = text.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        while s.count % 4 != 0 { s += "=" }
        self.init(base64Encoded: s)
    }
}
