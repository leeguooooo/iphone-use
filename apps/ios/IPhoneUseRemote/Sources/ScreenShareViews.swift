import CoreImage
import CoreImage.CIFilterBuiltins
import SwiftUI
import UIKit

/// Wraps an invite so it can drive `fullScreenCover(item:)`.
struct ShareInviteItem: Identifiable {
    let invite: ShareInvite
    /// Set for a share found in the account directory (no QR code).
    var epk: String? = nil
    var id: String { invite.id }
}

/// The limit, in one sentence, shown before and during every share.
private var shareLimitText: LocalizedStringKey { "只能看屏幕和发指引（文字、在画面上指位置），不能替对方点按、滑动或输入。需要直接操作时，用 FaceTime 的远程控制。" }

// MARK: - Hub

/// "Two phones, no Mac": share this screen, or watch someone else's.
struct ScreenShareHubView: View {
    @ObservedObject var app: AppModel
    @ObservedObject private var host = ShareHostModel.shared
    @State private var scanning = false
    @State private var pasteFailed = false
    @State private var faceTime = false

    var body: some View {
        Form {
            Section {
                NavigationLink { ShareHostView() } label: {
                    Label {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("共享我的屏幕")
                            Text("让对方看到这台手机的屏幕，给你指引").font(.footnote).foregroundStyle(.secondary)
                        }
                    } icon: { Image(systemName: "rectangle.on.rectangle.angled") }
                }
                Button { scanning = true } label: {
                    Label {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("查看对方的屏幕").foregroundStyle(.primary)
                            Text("扫对方手机上显示的二维码").font(.footnote).foregroundStyle(.secondary)
                        }
                    } icon: { Image(systemName: "qrcode.viewfinder") }
                }
                Button { pasteInvite() } label: {
                    Label("粘贴对方发来的链接", systemImage: "doc.on.clipboard")
                }
            } header: {
                Text("两台手机，不用 Mac")
            } footer: {
                VStack(alignment: .leading, spacing: 6) {
                    Text("两台手机都装 Phone Use Remote 即可。被查看的一方要先同意，再在系统弹窗里开始共享，随时可以结束。")
                    Text(shareLimitText)
                    if pasteFailed {
                        Text("剪贴板里没有共享链接。").foregroundStyle(Theme.attention)
                    }
                }
            }
            AccountShareOffersSection(app: app)
            Section {
                Button { faceTime = true } label: {
                    Label("用 FaceTime 远程控制", systemImage: "video")
                }
            } footer: {
                Text("iOS 18 起，FaceTime 通话里共享屏幕后，对方可以请求直接操作你的手机。这是系统功能，Phone Use Remote 只做引导。")
            }
        }
        .navigationTitle("屏幕共享")
        .fullScreenCover(isPresented: $scanning) {
            ShareScanSheet { invite in app.openShare(invite) }
        }
        .sheet(isPresented: $faceTime) { FaceTimeGuideView() }
    }

    private func pasteInvite() {
        guard let text = UIPasteboard.general.string, let invite = ShareInvite.parse(text) else {
            pasteFailed = true
            return
        }
        pasteFailed = false
        app.openShare(invite)
    }
}

// MARK: - Sharing

struct ShareHostView: View {
    @ObservedObject private var host = ShareHostModel.shared
    @ObservedObject private var account = AccountModel.shared
    @State private var name = UIDevice.current.name
    @State private var showRelay = false
    @State private var faceTime = false
    @State private var sharing = false
    private let picker = ShareBroadcastPicker.Holder()

    var body: some View {
        Form {
            switch host.phase {
            case .idle:
                startSection
            case .waiting:
                if host.record?.viaAccount == true { accountOfferSection } else { inviteSection }
                Section { stopButton(String(localized: "取消邀请")) }
            case .asking(let viewer, let id, let code):
                Section {
                    Text("「\(viewer)」想查看你的屏幕").font(.headline)
                    Text("核对码 \(code)：和对方手机上显示的一样才同意。")
                        .font(.subheadline.monospacedDigit())
                    Text("同意后，对方能看到你接下来打开的所有内容，直到你结束共享。不认识就拒绝。")
                        .font(.footnote).foregroundStyle(.secondary)
                    Button("同意") { host.approve(viewer: id) }.buttonStyle(ProminentButtonStyle())
                    Button("拒绝", role: .destructive) { host.deny(viewer: id) }
                } header: { Text("查看请求") }
            case .approved(let viewer):
                Section {
                    Text("已同意「\(viewer)」查看。点下面的按钮，在系统弹窗里选 Phone Use Remote，再点开始。")
                        .font(.footnote)
                    Text("对方发来的文字指引和指出的位置会列在这一页，随时切回 Phone Use Remote 查看。")
                        .font(.footnote).foregroundStyle(.secondary)
                    Button { picker.present() } label: {
                        Label("开始共享屏幕", systemImage: "record.circle")
                    }
                    .buttonStyle(ProminentButtonStyle())
                    .background(ShareBroadcastPicker(holder: picker).frame(width: 1, height: 1))
                    stopButton(String(localized: "取消"))
                } footer: { Text(shareLimitText) }
            case .live(let viewer):
                Section {
                    Label("「\(viewer)」正在看你的屏幕", systemImage: "dot.radiowaves.left.and.right")
                        .foregroundStyle(Theme.down)
                    Text("可以切到其他 App 操作，对方会实时看到。点状态栏的红色标记，或回到这里，都能结束。")
                        .font(.footnote).foregroundStyle(.secondary)
                    Text("对方发来的文字指引和指出的位置会列在这一页，随时切回 Phone Use Remote 查看。")
                        .font(.footnote).foregroundStyle(.secondary)
                    stopButton(String(localized: "结束共享"))
                }
                hintsSection
            case .ended(let reason):
                Section {
                    Label(reason, systemImage: "checkmark.circle")
                    Button("重新共享") { host.begin(name: name, viaAccount: host.record?.viaAccount == true) }
                    Button("完成") { host.reset() }
                }
                hintsSection
            }
            Section {
                Button { faceTime = true } label: { Label("对方需要直接操作？用 FaceTime", systemImage: "video") }
            }
        }
        .navigationTitle("共享我的屏幕")
        .sheet(isPresented: $faceTime) { FaceTimeGuideView() }
        .onAppear { host.reload() }
        .task(id: host.record?.inviteDeadline) {
            guard let deadline = host.record?.inviteDeadline else { return }
            do { try await Task.sleep(for: .seconds(max(0, deadline.timeIntervalSinceNow))) }
            catch { return }
            host.reload()
        }
    }

    @ViewBuilder private var startSection: some View {
        Section {
            TextField("显示给对方的名字", text: $name)
            Button { host.begin(name: name.isEmpty ? "iPhone" : name) } label: {
                Label("生成邀请", systemImage: "qrcode")
            }
            .buttonStyle(ProminentButtonStyle())
            if account.signedIn {
                Button { host.begin(name: name.isEmpty ? "iPhone" : name, viaAccount: true) } label: {
                    Label("让我账号里的设备查看（不用扫码）", systemImage: "person.2")
                }
                .buttonStyle(ProminentButtonStyle(filled: false))
            }
        } footer: {
            VStack(alignment: .leading, spacing: 6) {
                Text("会生成一个 15 分钟内有效、只能用一次的二维码。对方扫码后，你在这里同意，再开始共享。")
                Text(shareLimitText)
            }
        }
        Section {
            DisclosureGroup("中继服务器", isExpanded: $showRelay) {
                TextField("https://…", text: $host.relayAddress)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .keyboardType(.URL)
                Text("画面和指引在两台手机之间端到端加密，中继服务器只转发，看不到内容。也可以填自己部署的中继。")
                    .font(.footnote).foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder private var inviteSection: some View {
        if let invite = host.invite {
            Section {
                HStack {
                    Spacer()
                    QRCodeImage(text: invite.link.absoluteString)
                        .frame(width: 220, height: 220)
                        .accessibilityLabel(Text("共享邀请二维码"))
                    Spacer()
                }
                Button { sharing = true } label: { Label("把链接发给对方", systemImage: "square.and.arrow.up") }
                HStack {
                    Circle().fill(host.relayConnected ? Theme.ok : Theme.busy).frame(width: 8, height: 8)
                    Text(host.relayConnected ? "等待对方扫码…" : "正在连接中继…")
                        .font(.footnote).foregroundStyle(.secondary)
                }
            } header: {
                Text("让对方用 Phone Use Remote 扫这个码")
            } footer: {
                Text("保持这个页面打开，直到对方发来请求。")
            }
            .sheet(isPresented: $sharing) { ActivityView(items: [invite.link]) }
        }
    }

    @ViewBuilder private var accountOfferSection: some View {
        Section {
            Text("已发到你登录同一个账号的其他设备。在那台设备上打开「设置 › 屏幕共享」，点「查看「\(host.record?.sharerName ?? "")」的屏幕」。")
                .font(.footnote)
            HStack {
                Circle().fill(host.relayConnected ? Theme.ok : Theme.busy).frame(width: 8, height: 8)
                Text(host.relayConnected ? "等待你的其他设备…" : "正在连接中继…")
                    .font(.footnote).foregroundStyle(.secondary)
            }
        } header: {
            Text("同一账号，不用扫码")
        } footer: {
            Text("15 分钟内有效。对方发来请求后，你仍要核对四位数字并同意。保持这个页面打开。")
        }
    }

    @ViewBuilder private var hintsSection: some View {
        if let hints = host.record?.hints, !hints.isEmpty {
            Section("对方的指引") {
                ForEach(Array(hints.enumerated().reversed()), id: \.offset) { Text($0.element) }
            }
        }
    }

    private func stopButton(_ title: String) -> some View {
        Button(title, role: .destructive) { host.stop() }
    }
}

// MARK: - Viewing

struct ShareViewerView: View {
    @StateObject private var model: ShareViewerModel
    let onClose: () -> Void
    @State private var text = ""
    @State private var faceTime = false
    @FocusState private var typing: Bool

    init(invite: ShareInvite, epk: String? = nil, onClose: @escaping () -> Void) {
        _model = StateObject(wrappedValue: ShareViewerModel(invite: invite, epk: epk))
        self.onClose = onClose
    }

    var body: some View {
        VStack(spacing: 0) {
            topBar
            ZStack {
                Theme.stage
                ShareVideoSurface(model: model)
                    .opacity(model.phase == .live ? 1 : 0.35)
                if model.phase != .live { overlay.padding(Theme.Space.xl) }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            guidanceBar
        }
        .background(Theme.stage.ignoresSafeArea())
        .onAppear { model.start() }
        .sheet(isPresented: $faceTime) { FaceTimeGuideView() }
    }

    private var topBar: some View {
        HStack(spacing: Theme.Space.m) {
            VStack(alignment: .leading, spacing: 2) {
                Text(model.invite.sharerName).font(.headline).lineLimit(1)
                Text(statusLine).font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            Button { faceTime = true } label: { Image(systemName: "video") }
                .accessibilityLabel(Text("用 FaceTime 远程控制"))
            Button(model.isOver ? String(localized: "关闭") : String(localized: "结束")) {
                model.leave()
                onClose()
            }
            .font(.headline)
        }
        .padding(.horizontal, Theme.Space.l)
        .padding(.vertical, Theme.Space.s)
    }

    private var statusLine: String {
        switch model.phase {
        case .joining: return String(localized: "正在连接…")
        case .waitingApproval: return String(localized: "等对方同意")
        case .waitingBroadcast: return String(localized: "等对方开始共享")
        case .live: return String(localized: "只读 · 点画面可以给对方指位置")
        case .reconnecting: return String(localized: "画面中断，正在重连…")
        case .finished: return String(localized: "已结束")
        }
    }

    @ViewBuilder private var overlay: some View {
        VStack(spacing: Theme.Space.m) {
            switch model.phase {
            case .joining:
                ProgressView()
                Text("正在连接对方的手机…")
            case .waitingApproval:
                ProgressView()
                Text("已发出请求，等「\(model.invite.sharerName)」在手机上同意。")
                Text("核对码 \(model.matchCode)").font(.title2.monospacedDigit().weight(.semibold))
            case .waitingBroadcast:
                ProgressView()
                Text("对方已同意，等对方在系统弹窗里开始共享。")
            case .reconnecting:
                ProgressView()
                Text("画面中断，正在重连…")
            case .finished(let reason):
                Image(systemName: "stop.circle").font(.largeTitle)
                Text(reason)
                Button("关闭") { onClose() }.buttonStyle(ProminentButtonStyle(filled: false)).frame(maxWidth: 220)
            case .live:
                EmptyView()
            }
            if !model.isOver {
                Text(shareLimitText).font(.footnote).foregroundStyle(.secondary)
            }
        }
        .multilineTextAlignment(.center)
        .padding(Theme.Space.l)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
    }

    private var guidanceBar: some View {
        VStack(spacing: Theme.Space.xs) {
            if let notice = model.notice {
                Text(notice).font(.caption).foregroundStyle(.secondary)
            }
            HStack(spacing: Theme.Space.s) {
                TextField("给对方发文字指引", text: $text)
                    .textFieldStyle(.roundedBorder)
                    .focused($typing)
                    .submitLabel(.send)
                    .onSubmit(send)
                    .accessibilityIdentifier("share-hint")
                Button(action: send) { Image(systemName: "paperplane.fill") }
                    .disabled(text.trimmingCharacters(in: .whitespaces).isEmpty || model.sending)
                    .accessibilityLabel(Text("发送"))
                    .accessibilityIdentifier("share-send")
            }
        }
        .padding(.horizontal, Theme.Space.l)
        .padding(.vertical, Theme.Space.s)
        .disabled(model.phase != .live && model.phase != .reconnecting)
    }

    private func send() {
        let message = text
        Task {
            if await model.sendText(message) {
                text = ""
                typing = false // give the picture its room back
            }
        }
    }
}

/// The decoded picture, turned upright, with taps turned into "look here".
struct ShareVideoSurface: UIViewRepresentable {
    @ObservedObject var model: ShareViewerModel

    func makeUIView(context: Context) -> ShareVideoContainer {
        let view = ShareVideoContainer()
        model.display = view.display
        view.display.onNeedKeyframe = { [weak model] in model?.needKeyframe() }
        view.onPoint = { [weak model] x, y in
            Task { @MainActor in
                guard let model, model.phase == .live else { return }
                _ = await model.sendPoint(x: x, y: y)
            }
        }
        return view
    }

    func updateUIView(_ view: ShareVideoContainer, context: Context) {
        view.orientation = model.orientation
    }
}

final class ShareVideoContainer: UIView {
    let display = VideoDisplayView(frame: .zero)
    var onPoint: ((Double, Double) -> Void)?
    var orientation: UInt32 = 0 {
        didSet { if orientation != oldValue { setNeedsLayout() } }
    }

    override init(frame: CGRect) {
        super.init(frame: frame)
        backgroundColor = .clear
        display.backgroundColor = .clear
        addSubview(display)
        display.onContentChange = { [weak self] in self?.setNeedsLayout() }
        addGestureRecognizer(UITapGestureRecognizer(target: self, action: #selector(tapped(_:))))
        isAccessibilityElement = true
        accessibilityLabel = String(localized: "对方的屏幕。点一下给对方指位置。")
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    // The accessible target follows the picture when rotation moves the black bars.
    override var accessibilityFrame: CGRect {
        get {
            guard display.hasPicture, window != nil else { return super.accessibilityFrame }
            layoutIfNeeded()
            return UIAccessibility.convertToScreenCoordinates(display.videoRect, in: display)
        }
        set { super.accessibilityFrame = newValue }
    }

    /// EXIF maps the encoded pixel axes into upright screen space (UIKit y points down).
    private var uprightTransform: CGAffineTransform {
        switch CGImagePropertyOrientation(rawValue: orientation) {
        case .upMirrored: return CGAffineTransform(scaleX: -1, y: 1)
        case .down: return CGAffineTransform(scaleX: -1, y: -1)
        case .downMirrored: return CGAffineTransform(scaleX: 1, y: -1)
        case .leftMirrored: return CGAffineTransform(a: 0, b: 1, c: 1, d: 0, tx: 0, ty: 0)
        case .right: return CGAffineTransform(a: 0, b: 1, c: -1, d: 0, tx: 0, ty: 0)
        case .rightMirrored: return CGAffineTransform(a: 0, b: -1, c: -1, d: 0, tx: 0, ty: 0)
        case .left: return CGAffineTransform(a: 0, b: -1, c: 1, d: 0, tx: 0, ty: 0)
        default: return .identity
        }
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        let transform = uprightTransform
        let sideways = transform.a == 0
        display.bounds = CGRect(origin: .zero, size: sideways ? CGSize(width: bounds.height, height: bounds.width) : bounds.size)
        display.center = CGPoint(x: bounds.midX, y: bounds.midY)
        display.transform = transform
    }

    @objc private func tapped(_ gesture: UITapGestureRecognizer) {
        guard display.hasPicture else { return }
        layoutIfNeeded()
        let point = gesture.location(in: self)
        guard let hint = guidancePoint(at: point, encodedRect: display.videoRect) else { return }
        mark(point)
        onPoint?(Double(hint.x), Double(hint.y))
    }

    func guidancePoint(at point: CGPoint, encodedRect: CGRect) -> CGPoint? {
        let uprightRect = display.convert(encodedRect, to: self)
        guard !uprightRect.isEmpty, uprightRect.contains(point) else { return nil }
        return CGPoint(x: (point.x - uprightRect.minX) / uprightRect.width,
                       y: (point.y - uprightRect.minY) / uprightRect.height)
    }

    private func mark(_ point: CGPoint) {
        let ring = CAShapeLayer()
        ring.path = UIBezierPath(arcCenter: point, radius: 22, startAngle: 0, endAngle: .pi * 2, clockwise: true).cgPath
        ring.strokeColor = UIColor.systemRed.cgColor
        ring.fillColor = UIColor.systemRed.withAlphaComponent(0.2).cgColor
        ring.lineWidth = 4
        layer.addSublayer(ring)
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) { ring.removeFromSuperlayer() }
    }
}

// MARK: - FaceTime

/// The system's own remote control: FaceTime screen sharing, then "request
/// remote control". We can only explain it and open FaceTime.
struct FaceTimeGuideView: View {
    @Environment(\.dismiss) private var dismiss
    @State private var contact = ""

    var body: some View {
        AppNavigationStack {
            Form {
                Section {
                    Text("FaceTime 的远程控制由 iOS 提供，第三方 App 无法替你发起或操作。需要双方都是 iOS 18 或更新，并且彼此在通讯录里。")
                        .font(.footnote)
                }
                Section("步骤") {
                    Text("1. 一方给另一方打 FaceTime 视频或语音。")
                    Text("2. 被帮助的一方点通话里的「共享」按钮，共享自己的屏幕。")
                    Text("3. 帮助的一方点屏幕共享画面上的「远程控制」按钮，发出请求。")
                    Text("4. 被帮助的一方点「允许」。任何一方都可以随时结束远程控制。")
                }
                Section {
                    TextField("对方的电话或 Apple 账户邮箱（可选）", text: $contact)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.emailAddress)
                    Button("打开 FaceTime") { openFaceTime() }
                }
            }
            .navigationTitle("用 FaceTime 远程控制")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("关闭") { dismiss() } } }
        }
    }

    private func openFaceTime() {
        let handle = contact.trimmingCharacters(in: .whitespaces).replacingOccurrences(of: " ", with: "")
        let encoded = handle.addingPercentEncoding(withAllowedCharacters: .urlHostAllowed) ?? ""
        let url = URL(string: encoded.isEmpty ? "facetime://" : "facetime://\(encoded)")
        if let url { UIApplication.shared.open(url) }
    }
}

// MARK: - Pieces

/// Scans a share invite; a Mac pairing code is pointed elsewhere.
struct ShareScanSheet: View {
    let onFound: (ShareInvite) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var note: String?
    @State private var failure: String?

    var body: some View {
        ZStack {
            if let failure {
                Text(failure).multilineTextAlignment(.center).padding(32)
            } else {
                QRScannerView(onFound: { _ in
                    note = String(localized: "这是 Mac 的配对码。请扫对方手机「共享我的屏幕」里显示的二维码。")
                }, onFailure: { failure = $0 }, onOther: {
                    note = String(localized: "这不是共享邀请二维码。")
                }, onShare: { invite in
                    dismiss()
                    onFound(invite)
                })
                .ignoresSafeArea()
            }
            VStack {
                Text(note ?? String(localized: "扫对方手机「共享我的屏幕」里显示的二维码"))
                    .font(.callout)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 16).padding(.vertical, 10)
                    .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 14))
                    .padding(.top, 24)
                    .padding(.horizontal)
                Spacer()
                Button("取消") { dismiss() }
                    .font(.headline)
                    .padding(.horizontal, 28).padding(.vertical, 12)
                    .background(.ultraThinMaterial, in: Capsule())
                    .padding(.bottom, 32)
            }
        }
        .background(Color.black.ignoresSafeArea())
    }
}

struct QRCodeImage: View {
    let text: String

    var body: some View {
        if let image = Self.render(text) {
            Image(uiImage: image).interpolation(.none).resizable().scaledToFit()
        } else {
            Image(systemName: "qrcode").resizable().scaledToFit().foregroundStyle(.secondary)
        }
    }

    static func render(_ text: String) -> UIImage? {
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(text.utf8)
        filter.correctionLevel = "M"
        guard let output = filter.outputImage?.transformed(by: CGAffineTransform(scaleX: 8, y: 8)),
              let cg = CIContext().createCGImage(output, from: output.extent) else { return nil }
        return UIImage(cgImage: cg)
    }
}

struct ActivityView: UIViewControllerRepresentable {
    let items: [Any]

    func makeUIViewController(context: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: items, applicationActivities: nil)
    }

    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}
