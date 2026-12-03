import SwiftUI

// Settings › Account, and the "my devices" lists other screens show. Signing
// in is optional: every QR flow keeps working without it.

struct AccountView: View {
    @ObservedObject var app: AppModel
    @ObservedObject private var account = AccountModel.shared
    @State private var confirmDelete = false
    @State private var showServer = false
    @State private var deleted = false

    var body: some View {
        Form {
            if let session = account.session {
                Section {
                    if let name = session.name, !name.isEmpty {
                        AccountValueRow(title: "名字", value: name)
                    }
                    if let email = session.email, !email.isEmpty {
                        AccountValueRow(title: "邮箱", value: email)
                    }
                    HStack {
                        Text("这台设备的名字")
                        TextField("iPhone", text: $account.deviceName)
                            .multilineTextAlignment(.trailing)
                            .submitLabel(.done)
                            .onSubmit { Task { await account.registerThisDevice(); await account.refreshDevices() } }
                    }
                } header: {
                    Text("账号")
                } footer: {
                    Text("登录同一个账号的手机和 Mac 会互相列出来：看对方屏幕、连接自己的 Mac 都不用扫码。")
                }
                Section {
                    ForEach(account.devices) { device in
                        AccountDeviceRow(device: device, isThis: device.id == account.deviceID) {
                            Task { await app.pair(account: device) }
                        }
                        .swipeActions {
                            if device.id != account.deviceID {
                                Button("移除", role: .destructive) { Task { await account.remove(device) } }
                            }
                        }
                    }
                } header: {
                    Text("我的设备")
                } footer: {
                    Text("Mac 上运行 iphone-use login --account 登录同一个账号后会出现在这里。向左滑可以移除不用的设备。")
                }
                Section {
                    if let url = session.server.accountURL {
                        Link(destination: url) { Label("管理账号", systemImage: "person.crop.circle") }
                    }
                    Button("退出登录") { Task { await account.signOut() } }
                        .disabled(account.busy)
                    Button("删除账号", role: .destructive) { confirmDelete = true }
                        .disabled(account.busy)
                } footer: {
                    Text("退出登录会把这台设备从列表里去掉。已经连接的 Mac 和配对不受影响。")
                }
            } else {
                Section {
                    Button { Task { await account.signIn() } } label: {
                        Label("登录", systemImage: "person.crop.circle.badge.checkmark")
                    }
                    .buttonStyle(ProminentButtonStyle())
                    .disabled(account.busy)
                } footer: {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("登录是可选的。登录后，同一个账号的手机之间看屏不用扫码，App 也会列出已登录的 Mac，直接连接。")
                        Text("账号只用来让你自己的设备找到彼此。屏幕画面仍然端到端加密，对方手机也仍要你同意才能看。")
                        if deleted { Text("账号已删除。") }
                    }
                }
            }
            if let problem = account.problem {
                Section {
                    Label(problem, systemImage: "exclamationmark.triangle.fill")
                        .foregroundStyle(Theme.attention)
                }
            }
            Section {
                DisclosureGroup("服务器（私有部署）", isExpanded: $showServer) {
                    TextField("https://…", text: $account.serverAddress)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.URL)
                        .disabled(account.signedIn)
                    Text("填你自己部署的 iphone-use 中继地址，登录会使用它配置的身份服务。要换服务器，先退出登录。")
                        .font(.footnote).foregroundStyle(.secondary)
                }
            }
        }
        .navigationTitle("账号")
        .confirmationDialog("删除账号？", isPresented: $confirmDelete, titleVisibility: .visible) {
            Button("删除账号", role: .destructive) {
                Task { deleted = await account.deleteAccount() }
            }
        } message: {
            Text("会永久删除这个账号和它的设备列表，不能恢复。这是统一账号：用它登录的其他 App 里的账号也会一起删除。")
        }
        .task {
            await account.registerThisDevice()
            await account.refreshDevices()
        }
        .refreshable { await account.refreshDevices() }
    }
}

/// A title and a value on one row (LabeledContent needs iOS 16).
private struct AccountValueRow: View {
    let title: LocalizedStringKey
    let value: String

    var body: some View {
        HStack {
            Text(title)
            Spacer()
            Text(value).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
        }
    }
}

struct AccountDeviceRow: View {
    let device: AccountDevice
    let isThis: Bool
    var connect: (() -> Void)? = nil

    var body: some View {
        HStack(spacing: Theme.Space.m) {
            Image(systemName: device.symbol).frame(width: 28).foregroundStyle(Theme.accent)
            VStack(alignment: .leading, spacing: 2) {
                Text(isThis ? String(localized: "\(device.name)（这台）") : device.name)
                Text(detail).font(.footnote).foregroundStyle(.secondary)
            }
            Spacer()
            if device.isDaemon, let connect {
                Button("连接", action: connect).buttonStyle(.bordered)
            }
        }
    }

    private var detail: String {
        // The relay's clock, not ours: never show a time in the future.
        let formatter = RelativeDateTimeFormatter()
        formatter.dateTimeStyle = .named
        let now = Date()
        let seen = formatter.localizedString(for: min(Date(timeIntervalSince1970: device.updatedAt), now), relativeTo: now)
        if device.openOffer() != nil { return String(localized: "正在共享屏幕 · \(seen)") }
        return String(localized: "活跃于 \(seen)")
    }
}

/// The Macs on the account, offered where a Mac is added (no scan).
struct AccountMacsSection: View {
    @ObservedObject var app: AppModel
    var onConnected: (() -> Void)? = nil
    @ObservedObject private var account = AccountModel.shared

    var body: some View {
        Section {
            if account.signedIn {
                if account.daemons.isEmpty {
                    Text("账号里还没有 Mac。在 Mac 上运行 iphone-use login --account，登录同一个账号。")
                        .font(.footnote).foregroundStyle(.secondary)
                }
                ForEach(account.daemons) { mac in
                    Button {
                        Task {
                            if case .connected = await app.pair(account: mac) { onConnected?() }
                        }
                    } label: {
                        Label(mac.name, systemImage: mac.symbol)
                    }
                    .disabled(app.adding)
                }
            } else {
                NavigationLink { AccountView(app: app) } label: {
                    Label("登录账号，直接连接你的 Mac", systemImage: "person.crop.circle")
                }
            }
        } header: {
            Text("我账号里的 Mac")
        }
        .task(id: account.signedIn) { await account.refreshDevices() }
    }
}

/// Phones on the account that are offering their screen right now.
struct AccountShareOffersSection: View {
    @ObservedObject var app: AppModel
    @ObservedObject private var account = AccountModel.shared

    var body: some View {
        Section {
            if account.signedIn {
                if account.shareOffers.isEmpty {
                    Text("你账号里的其他手机在「共享我的屏幕」里选「让我账号里的设备查看」后，会出现在这里。")
                        .font(.footnote).foregroundStyle(.secondary)
                }
                ForEach(account.shareOffers) { device in
                    Button {
                        if let item = account.invite(for: device) { app.shareInvite = item }
                    } label: {
                        Label {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("查看「\(device.name)」的屏幕").foregroundStyle(.primary)
                                Text("同一个账号，不用扫码").font(.footnote).foregroundStyle(.secondary)
                            }
                        } icon: { Image(systemName: device.symbol) }
                    }
                }
            } else {
                NavigationLink { AccountView(app: app) } label: {
                    Label("登录账号，自己的手机之间不用扫码", systemImage: "person.crop.circle")
                }
            }
        } header: {
            Text("我的设备")
        }
        .task(id: account.signedIn) {
            // Offers come and go: poll while this list is on screen.
            while account.signedIn, !Task.isCancelled {
                await account.refreshDevices()
                try? await Task.sleep(nanoseconds: 3_000_000_000)
            }
        }
    }
}
