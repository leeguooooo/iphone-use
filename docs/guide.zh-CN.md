# iphone-use 完整指南

README 是精简版，这里是全部细节。

## 工作原理

```text
浏览器 <── GET /agent/mjpeg ── iphone-use daemon ── 127.0.0.1:9100 ──┐
浏览器 ── POST /control ─────> iphone-use daemon ── 127.0.0.1:8100 ──┤ iPhone 上的设备 runner
Agent  ── /agent/* ──────────> iphone-use daemon ── 127.0.0.1:8100 ──┘
```

- `scripts/setup-runner.sh` 编译并签名 iphone-use 的**设备 runner**（`runner/IPhoneUseRunner`，一个 XCTest UI 测试包，取代了 WebDriverAgent，HTTP 接口与它兼容），在手机上启动它，用内置的 `iphone-use relay`（走 macOS 自带的 usbmuxd）建两条固定的 loopback 中继：`8100` 控制，`9100` MJPEG 画面。daemon 只和 localhost 说话，后台进程手里不会攥着一个会变的手机 IP。手机插着线时优先走 USB；拔线后，setup、重新拉起和转发都自动走 CoreDevice 的加密 Wi-Fi 隧道，不需要任何开关（`IPU_RUNNER_TRANSPORT=auto` 为默认；`IPU_RUNNER_TRANSPORT=usb` 表示必须插线）。到手机局域网地址的明文 `socat` 中继（`IPU_RUNNER_ALLOW_LAN=1`）只是显式的最后手段：runner 没有鉴权，不可信的网络里不安全。
- 浏览器从 `/agent/mjpeg` 拿实时画面（失败时退回 PNG 静帧），通过 `POST /control` 发输入，每条命令都返回成功或失败，不会把一个可能已经断掉的通道当成功。
- agent 用 `/agent/elements` 读文本形式的辅助功能树，用 `/agent/screenshot` 拿 PNG，用 `/agent/input` 做单步动作，或用 `/agent/actions` 跑一批带检查点的步骤。
- daemon 负责 runner 的生命周期：空闲后释放手机、带退避地重建 runner、把每个状态写进 `/agent/status`。
- v0.20 之前，runner 的设置、状态字段和文件沿用 WebDriverAgent 的名字（`WDA_*`、`IPHONE_USE_WDA_*`、`wda`、`wda_actionable`、`com.leeguoo.iphone-use.wda`）。这些旧名仍然能读；安装器会把已有安装改成现在的名字（`IPU_RUNNER_*`、`IPHONE_USE_RUNNER_*`、`runner`、`runner_actionable`、`com.leeguoo.iphone-use.runner`），手机上的 runner 换成 `com.leeguoo.iphone-use.runner.<team>`，旧的 App 会被删掉。

设计、生命周期、失败状态和安全边界见 **[`docs/direct-device-architecture.html`](direct-device-architecture.html)**。

### 把手机交还给使用者

同时按住两个音量键可结束 iOS UI 自动化。受管 runner 会停住，直到下一次明确的
agent 或网页请求；后台定时任务和预热不会重连。`iphone-use pause` 还会持久保存
人工接管状态，需执行 `iphone-use resume` 或在网页切回 agent 模式。取消自动化的
密码提示也会保存人工接管状态；恢复失败时继续拒绝 agent 输入。

可选通知提供 **结束控制** 按钮。默认启动只使用已有通知授权，不弹权限框；
明确设置通知权限时可用 `IPU_RUNNER_EXIT_NOTICE=1`，`0` 则禁用通知。拒绝授权后
仍可使用音量键或 pause 退出。点通知正文不会结束控制，模拟器不显示该通知。

通知权限需显式设置：`IPU_RUNNER_EXIT_NOTICE=1 iphone-use setup` 在此实例的 Runner
中请求授权；`0` 禁用通知，`auto` 恢复为只使用已有授权、不弹权限框。受管 supervisor
会保存选择，并传给 Xcode 和 iOS 15/16 启动器；其他实例的设置独立保留。


## 快速开始

### 前置条件

- macOS 15 或更高，装**完整 Xcode.app**（只有 Command Line Tools 不够）。在 Xcode → Settings → Accounts 登录并选一个开发团队；免费 Personal Team 能用，但 runner 的描述文件要定期续。也可以用 App Store Connect API key（`IPU_RUNNER_ASC_KEY_PATH`、`IPU_RUNNER_ASC_KEY_ID`、`IPU_RUNNER_ASC_ISSUER_ID`）签名，不需要 Xcode 账号。
- iPhone 开启**开发者模式**，通过 USB 与 Mac 配对并点过信任。
- 编译、启动、使用 runner 期间手机保持**解锁、亮屏**。它过不了 Face ID 和密码。
- 不需要装任何 Homebrew 包：USB 中继内置在 App 里（`iphone-use relay`）；只有 App 版本太旧时才会退回 Homebrew 的 `iproxy`。USB 连接时，setup 直接从手机读取名称、iOS 版本、开发者磁盘映像状态和 runner 是否就绪（`iphone-use device info|ddi|runner-status`，输出 JSON），不再调用 `devicectl`；只有锁屏检查和只走 Wi‑Fi 的手机还用 `devicectl`。
- 只有从源码构建才需要 Rust 工具链。

如果 setup 报 `No Accounts`，但 Xcode 已列出你的 Apple ID，打开报错中显示的 runner 工程（通常是 `~/.iphone-use/runner/IPhoneUseRunner/IPhoneUseRunner.xcodeproj`）。选择 `IPhoneUseRunner` scheme 和你的 iPhone，执行一次 **Product → Build For → Testing**；如果弹出钥匙串访问请求，允许 Xcode 创建签名证书和描述文件，然后重跑 setup。

### 安装并接上第一台手机

```bash
curl -fsSL https://raw.githubusercontent.com/leeguooooo/iphone-use/main/install.sh | sh
```

安装器下载最新 GitHub Release，注册当前用户的 LaunchAgent，写入 loopback 的 runner 地址，安装同版本的 agent skill，把设备 runner 的源码放到 `~/.iphone-use/runner`，并把 `iphone-use` 命令链接到 `~/.local/bin`。在终端里首次安装时，它会接着做完：

- 插着 iPhone 的话，运行 `iphone-use setup`（编译、签名、安装并启动 runner，拉起中继）和 `iphone-use try`（打开设置、读屏、回桌面），安装结束前你就能看到 agent 操作手机；
- 装了 Claude Code 的话，注册 MCP server（`claude mcp add-json -s user iphone-use …`，撤销用 `claude mcp remove -s user iphone-use`）。server 自己从 LaunchAgent 读守护进程地址和令牌，Claude 的配置里不会留下密钥；
- 用一次性登录链接在浏览器里打开控制页，并打印一个手机相机能扫的二维码，不用抄密码。

`--no-setup`（或 `IPHONE_USE_NO_SETUP=1`）跳过配置手机这一步；升级时从不运行它。之后：

```bash
iphone-use doctor    # 缺什么：Xcode、Apple ID、USB、开发者模式、WARP……
iphone-use setup     # 编译、签名、安装、启动 runner，拉起中继
iphone-use status    # 能不能给 agent 用（能用时退出码为 0）
iphone-use try       # 再跑一次无害的首次体验
iphone-use login     # 新的一次性浏览器登录链接和手机二维码
```

`iphone-use setup` 运行的是 `~/.iphone-use/setup-runner.sh`，它还接受 `status`、`pause`、`resume`、`stop`（如 `iphone-use setup status`）。控制页在 **`http://<Mac局域网IP>:44321/phone`**；**`/setup`** 把 `/agent/status` 翻译成当前的阻塞项（USB、信任、开发者服务、runner、外部主机），它不会改你的 VPN，也不会替你跑 setup。

配对了多台 iPhone？两处固定同一个 classic UDID：

```bash
export IPHONE_USE_UDID=00008…
curl -fsSL https://raw.githubusercontent.com/leeguooooo/iphone-use/main/install.sh | sh
IPU_RUNNER_UDID="$IPHONE_USE_UDID" ~/.iphone-use/setup-runner.sh
```

### 把手机还给自己

runner 运行期间会占着手机。想自己用手机，先暂停它，下次 agent 用之前再恢复：

```bash
~/.iphone-use/setup-runner.sh pause     # 禁用 launchd job，只停 PID 校验通过的进程
~/.iphone-use/setup-runner.sh resume
```

更省事的是网页控制栏里的 **交还** 按钮（或 `POST /agent/mode {"mode":"human"}`）：daemon 停掉 runner，手机归拿着它的人用，状态里 `human_handoff:true`。这期间 agent 的输入请求一律 409 `phone_handed_to_human`，不会在你用着的时候把手机抢回去。交还之后同一个按钮变成 **交给 agent**，点它（或 `{"mode":"agent"}`）手机重新交给远程控制。

daemon 也会自己交还：5 分钟没有 agent 活动（释放后很快又被用到，下次的空闲时长会自动翻倍，最长 1 小时）、也没有人在看画面，它就停掉 runner 并停放 supervisor，注销、重启之后也保持停放。runner 常驻的话，iOS 每杀一次它就被拉起一次，每次拉起 iOS 都要输锁屏密码才能开 UI 自动化，结果没人用的时候手机也整天弹密码。下一次 agent 请求或 `POST /agent/mode {"mode":"agent"}` 会用缓存的 runner 产物把它拉回来（不重新编译），手机锁了就解一下。网页 `/phone` 上停放中的手机会显示 **连接手机**，手机解锁、亮屏后点它即可。`IPHONE_USE_IDLE_RELEASE_SECS` 改空闲时长，`0` 表示常驻（v0.6.3–v0.7.3 的行为）。有会话占着手机（owner 租约）期间不做空闲释放，空闲时长从租约释放或过期时开始算。

**重新启动要有人在场的手机，空闲时保留 runner。** 设了锁屏密码的手机，每次启动 runner 都要在手机上输密码；没人在场时这次启动以 `needs_passcode_on_phone` 结束，远程用户一旦让手机空闲就再也连不回来。所以当 `lock_readiness.passcode_protected` 为 `true`（或 setup 在实例状态目录里留下了 `relaunch-needs-person` 标记）时，空闲释放不停掉**正在运行**的 runner，`/agent/status` 里报 `keep_runner_alive: {"reason":"relaunch_needs_person","because":"passcode",…}`（Wi-Fi 启动被拒的手机是 `because:"wifi_start_refused"`）。代价是手机在两次使用之间一直处在自动化模式（“自动化正在运行”）。只保留 runner 进程，空闲时不保持亮屏（防锁屏仍只在使用时生效），手机照常自动锁定；要让远程用户随时能用，把自动锁定设成“永不”。已经**停掉**的 runner 照常释放：停放 supervisor 才能让 KeepAlive 不再反复拉起、反复弹密码，这正是空闲释放存在的原因。设 `IPHONE_USE_IDLE_RELEASE=force` 关掉这个例外，空闲时照常释放。

`needs_passcode_on_phone`：手机设了锁屏密码：这次启动需要有人在手机上输入密码，允许 UI 自动化。之后保持连接就不会再问。`locked_after_restart`：这台 iPhone 重启后还没解锁过：需要有人在手机上输入一次密码，之后会自动连上（这台 Mac 认识的手机插在 USB 上但 usbmuxd 不列出它，不是 Xcode 的问题）。

停放的 runner 拉回来，亮屏时约 5 秒，熄屏后 10–25 秒。为了把这段等待藏起来，daemon 会**预热**：MCP 服务启动、模型通过 MCP 读状态、或者有会话拿到占用权时，就在后台开始拉起（状态里 `warming:true`），等第一个操作到来时手机多半已经就绪。每次拉起 runner 都可能要输锁屏密码，所以预热只在最近一小时内有 agent 用过这台手机时才做（拿占用权不受此限），手机锁着或者读不到锁屏状态时不做，交还给人、有 setup 阻塞原因、或别的会话占着时也不做，同一种触发 10 分钟内最多一次。`IPHONE_USE_PREWARM=0` 关闭预热，`IPHONE_USE_MCP_PREWARM=0` 让单个 MCP 服务不发预热请求。

### 升级

> v0.9 移除了 iPhone 镜像后端；原来设了 `IPHONE_USE_BACKEND=mirror` 的安装，升级后一律走 runner。

```bash
iphone-use upgrade            # 装最新 release（daemon + skill），再刷新其他地方的 skill
iphone-use upgrade --check    # 什么都不改：输出 "iphone-use 0.6.6 -> 0.6.7" 或 "... is up to date"
iphone-use upgrade --json     # 同上，JSON：name、current、latest、update_available、skills
```

安装器会把 `~/.local/bin/iphone-use` 链到 app 里的可执行文件，`~/.local/bin` 在 PATH 上就能直接用。`upgrade` 跑的就是安装那行 `install.sh`（顺带刷新安装器管理的 skill），之后对插件装的 skill 跑 `claude plugin update iphone-use@leeguooooo-plugins`，对 git checkout 跑 `git pull --ff-only`，其他复制来的 skill 会被标为非 release 匹配，提示换成安装器装的那份。退出码 `0` = 升级了 / 已是最新 / 检查成功，`2` = 检查或下载失败。`cargo build` 出来的二进制不会被替换，`upgrade` 只打印安装命令。

daemon 每天检查一次 GitHub，在 `/agent/status` 里报 `version` / `latest` / `update_available`，网页会挂横幅。一次性命令（`iphone-use stop`）每天最多在 stderr 打一行 `iphone-use X is available (you have Y). Upgrade: iphone-use upgrade`（缓存在 `${XDG_CACHE_HOME:-~/.cache}/iphone-use/update-check.json`，超时 2 秒）。设了 `CI`、`IPHONE_USE_NO_UPDATE_CHECK` 或 `USE_NO_UPDATE_CHECK` / `USE_NO_AUTOUPDATE`，每日检查和提示都关掉。安装器具体校验什么见[运维 → 升级](#升级-1)。

**自动升级**默认开启，只在手机空闲时动手。安装器会注册一个每天 04:30 运行的任务，把这台 Mac 上的每个 daemon（默认实例和每个 `--instance`）升到最新 release，前提是有新版本，而且没人在用那台手机：没有 `X-Phone-Owner` 租约、没有 hold、daemon 不在释放或重连、没人在看画面、最近 15 分钟没有 agent 请求（看 `/agent/status` 的 `idle_secs`，用 `AUTO_UPDATE_IDLE_SECS` 改）。手机连着、runner 开着但没人操作，也算空闲。手机忙就跳过，第二天再试；每次判断在 `~/Library/Logs/iPhoneUse/auto-update.log` 记一行。

升级用的是该 release 自己的 `install.sh`，带 SHA-256 校验和回滚，daemon plist 里的设置全部保留。重启后的 daemon 报出新版本才算成功。结果写在 `~/.iphone-use/auto-update-last.json`，`/agent/status` 的 `auto_update`、`iphone-use doctor` 和 `iphone-use upgrade --check` 都会显示。

```bash
~/.iphone-use/auto-update.sh disable    # 关掉，之后重装也保持关闭
~/.iphone-use/auto-update.sh enable     # 重新打开
~/.iphone-use/auto-update.sh status     # 开没开、现在会怎么做、上次结果
~/.iphone-use/auto-update.sh run --dry-run
```

安装时加 `--no-auto-update`（或 `IPHONE_USE_AUTO_UPDATE=0`）效果相同。设了 `CI`、`IPHONE_USE_NO_UPDATE_CHECK` 或 `USE_NO_UPDATE_CHECK` / `USE_NO_AUTOUPDATE` 时，安装器不动这个任务。

## 在浏览器里操作手机

`/phone` 显示手机实时画面：浏览器支持 WebCodecs 时走 `/agent/h264`（device runner 在手机上直接编码 H.264，daemon 原样转发；用 WebDriverAgent 或旧版 runner 时，daemon 退回到在 Mac 上把 JPEG 帧重新编码），否则退回 `/agent/mjpeg`（12–40 Mbit/s，只适合局域网）。设 `IPHONE_USE_H264_PASSTHROUGH=0` 可强制在 Mac 上重新编码。

工具栏的 **画面** 按钮在 自动 → 性能 → 画质 之间切换，每个浏览器各自记住（iOS App 里是 性能 / 画质 按钮）；其他客户端在 `/agent/h264`、`/agent/mjpeg` 上加 `?mode=performance|quality` 即可。默认的「自动」在这台 Mac 或同一局域网里看时用画质，从别处看时用性能；浏览器解码一直跟不上时自动降到性能：

| 模式 | 画面 | 静止时 | 滚动时 |
|---|---|---|---|
| 性能 | 半分辨率，最高 30 fps | 约 0.04 Mbit/s | 约 1.5 Mbit/s |
| 画质 | 原生分辨率（17 Pro Max 为 1320×2868），约 50 fps | 约 0.1 Mbit/s | 约 6 Mbit/s |

画面没变时 runner 不重新编码，只每秒发一个心跳帧；关键帧只在有新观看者、或观看者请求时才发（`POST /agent/h264/keyframe`，网页在解码跟不上时会自动请求）。所有观看者共用一路上游，只要有一个画质观看者，上游就按画质跑。页面把你的点击、拖动、长按、滚动和输入（含中文）变成带 `ttl_ms` 上限、逐条确认的 `POST /control` 命令，不抢 Mac 焦点。**控件**面板列出辅助功能树，可以按精确标签点，不用对像素。

用鼠标时：单击是点按，拖动是滑动，按住不动是长按（按住后再拖是拖拽），右键也是长按，滚轮和触控板是滚动。点过一下手机屏幕后，键盘直接输入到手机（中文输入法照常在浏览器里选词；⌘V 粘贴，Esc 退出），按 `?` 看全部快捷键。标签页切到后台、或窗口被别的窗口挡住时，画面和输入暂停，45 秒内切回来下一帧就恢复；超过 45 秒才断开画面，免得挡住设备空闲释放。

**流程**面板把你的操作录成可重放的 flow 文件：

- 只记录服务端确认成功的动作。优先保存精确的辅助功能标签；坐标手势标为易失。
- 输入的文字变成命名的运行参数，原文丢弃，不写进下载的 JSON。
- 每个动作后录制器比对元素树，能证明出现了新的唯一 identifier 或前台 app 变化时，插入一个可审阅的 `wait_for` 检查点；否则保留一段可见的短等待。它不会把任意标签或值抄进检查点，那里面可能有隐私。
- 审阅、排序、删除、填参数，然后下载合法的 flow v1 JSON 或执行一次。有动作没记下来的录制标为不完整草稿，不能执行。执行前必须填满参数，并勾选"不含不可逆操作"。
- **打开脚本**按和 CLI 相同的限制严格校验后，重新载入保存过的 flow；字面文字会被拒绝，必须是命名参数。

在这里录下来的东西，就是[官方源](#flow-与官方-flow-源)分发的东西。

## 用原生 iOS App 操作手机

`apps/ios` 是原生 SwiftUI App（最低部署版本 iOS 15）。**扫码连接**：在 Mac 上打开 iphone-use 页面，点工具栏的「扫码」，用 App 扫一下就连上（用 iPhone 自带相机扫也行，还能直接在浏览器里控制）。二维码只能用一次、5 分钟内有效；App 会保存一个设备令牌自动续登录，改控制密码会让所有已配对的手机失效。也可以手动填地址和控制密码。App 用系统硬件解码播放 H.264 画面，点击、长按、滑动、按住拖动、输入文字和回主屏幕都发到 `POST /control`，跟网页走同一套接口。被控的那台 iPhone 要保持解锁：iOS 不允许自动化输入锁屏密码，所以手机锁着时 App 几秒内就会提示「请解锁」，解锁后马上连上。遇到 App 禁止截屏的界面（支付、银行类 App），画面不再是一片白，而是显示守护进程按控件树画的线框图。

### 安装 App

App 不上 App Store，用你自己的签名团队（就是 `iphone-use setup` 给 runner 用的那个）编译安装：

```bash
iphone-use setup-app            # 第二台手机加 --instance <名字>
```

它会下载本版本的 App 源码（`iphone-use-app.tar.gz`，校验 SHA-256），用你的团队编译，再用 `devicectl` 装到手机上。装到哪个版本取决于团队：

- **付费开发者团队：带本机控制的完整版。** App 里的网络扩展在手机上自己启动 runner，运行时不需要 Mac（iOS 17.4 及以上）。首次配对要插一次 USB 线，`setup-app` 会生成配对记录交给 App；之后在手机上打开 Phone Use › 设置 › 本机控制 › 启用本机控制，并允许添加 VPN 配置。本机控制运行时占用手机的自动化会话，Mac 端 runner 启动不了（会一直等待）。要回到由 Mac 控制，先在 App 里停止本机控制（本机控制 › 停止本机控制），再运行 `iphone-use setup resume`；`iphone-use setup pause` 则是停掉 Mac 端 runner，让本机控制能启动。
- **免费 Apple ID：远程版。** iOS 不让免费团队签网络扩展，这一版只能控制 Mac 托管的手机（用上面的扫码连接）。付费团队也可以用 `--remote-only` 只装远程版。

`--no-install` 只编译不安装，`--no-pair` 跳过 USB 配对。在仓库里用 `IPHONE_USE_APP_SRC=$PWD iphone-use setup-app` 编译当前检出的源码（需要 `xcodegen`、`scripts/build-browser-session.sh device`、`scripts/build-tailcat.sh device`（要装 Go）和 `experiments/phone-self-host/launcher/build.sh` 编出的启动库；见 `apps/ios/README.md`）。

## 在任意网络远程控制（Tailscale / Cloudflare Tunnel）

daemon 只在这台 Mac 上监听。要在别的网络（蜂窝、公司、酒店）控制手机，让 daemon 替你开一条隧道。下面三种方式重装、升级后都还在。没有 daemon 密码、也没配对过的人，用哪种都控制不了手机。

**扫码直连**（用 Phone Use Remote App，不用账号，也不用装 VPN）：

```bash
iphone-use remote tailcat on
```

之后照常扫码：在网页上点「扫码」；手机在别的网络时，用 `iphone-use remote pair` 打印的二维码。Mac 在局域网里能连上时 App 走局域网，其他时候走隧道，会自动切换。以前配对过的手机不用重扫，下次在 Mac 的局域网里登录时就会拿到隧道地址。

它基于 [Tailcat](https://github.com/tailscale/tailcat)，也就是不需要账号的 Tailscale 加密通道。网络允许时手机和 Mac 直接相连，否则经过 Tailscale 的公共中继。中继只看得到加密后的数据，有限速，也不保证一直可用。想用自己的中继，把它的 DERP region 存成 JSON，放在 `~/.iphone-use/remote/tailcat-region.json`。Mac 只放行配对过的手机。新手机只能打开配对页，而且只在二维码有效期内。`off` 会保留已配对的手机，下次 `on` 接着用；`reset` 清空它们，并给 Mac 换一个地址。浏览器和 agent 用不了这种方式，要用下面两种。

**Tailscale**（推荐：只有自己的设备能连，端到端加密，实时画面完整）：

```bash
iphone-use remote tailscale on        # 第一次会打印登录链接，打开登录即可
```

iphone-use 会像 Rex 那样，以独立设备的身份加入你的 tailnet，设备名是 `iphone-use`（第二台手机是 `iphone-use-<实例名>`）。它靠随包附带的小程序 `iphone-use-tailnet`（基于 Tailscale 的 `tsnet`）跑在 daemon 旁边，这台 Mac 上不用装或登录 Tailscale App。在任何登录了你 Tailscale 的设备上，用浏览器或 Phone Use Remote App 打开 `https://iphone-use.<tailnet>.ts.net`，或 `http://<tailnet IP>:44321`。默认只放行拥有这个节点的 Tailscale 账号的设备；加 `--allow-tailnet-members` 放行 tailnet 里的其他人（他们仍要输密码）。其他选项：`--hostname NAME`；`--auth-key-file FILE` 用一次性 auth key 入网，不走登录链接，key 不能写在命令行上；`--control-url URL` 用于 Headscale。`off` 停止服务但保留登录，`login` 重新给一个登录链接，`logout` 退出登录，`rename NAME` 改设备名。

HTTPS 地址要在 Tailscale 管理后台 › DNS 里打开 **HTTPS Certificates**。没打开时只能用明文地址，浏览器在明文页面上用不了 WebCodecs，画面会退回 MJPEG。

**Cloudflare Tunnel**（对方设备不用装 Tailscale；需要先 `brew install cloudflared`）：

```bash
iphone-use remote cloudflare on                     # quick tunnel，不用账号
iphone-use remote cloudflare on --token-file token.txt --url https://phone.example.com
```

不带 token 时开的是 quick tunnel：随机的 `https://….trycloudflare.com` 地址，daemon 每次重启都会变。Cloudflare 在 quick tunnel 上会把流式响应攒到结束才发，所以那里的实时画面是一张张截图（每秒约两张），点击、输入和 agent 照常可用。要实时视频就用 named tunnel：在 Cloudflare Zero Trust › Networks › Tunnels 新建一条，把一个公网域名指向 `http://localhost:44321`，把 token 存进文件，两个参数一起传。named tunnel 的域名前面加 Cloudflare Access 只适合浏览器使用：App 和 agent 过不了 Access 登录。

之后：

- `iphone-use remote status` 显示开了哪些、地址是什么（脚本用 `--json`）；`/agent/status` 的 `remote` 字段内容相同。
- `iphone-use remote pair` 打印已开启方式的一次性二维码和链接，用你要拿来远程控制的手机或电脑扫。网页上的「扫码」也会把远程地址排在最前面。
- 别的电脑上的 agent：见下面[让 agent 操作别的电脑上的手机](#让-agent-操作别的电脑上的手机)，也可以直接设 `IPHONE_USE_URL=<地址> IPHONE_USE_TOKEN=<daemon 密码或 agent token>`。
- daemon 没设密码时拒绝开启远程访问。日志在 `~/.iphone-use/remote/`（`tailcat.log`、`tailnet.log`、`cloudflared.log`）；Tailscale 小程序不向 Tailscale 上传日志。

## 让 agent 操作别的电脑上的手机

一台电脑上的 agent 可以按名字使用另一台电脑连着的手机。先在连着手机的 Mac 上运行：

```bash
iphone-use hosts invite               # 打印一条命令，拿到另一台电脑上运行
```

10 分钟内，在跑 agent 的电脑上运行它打印的命令：

```bash
iphone-use hosts add iuhosts1_… --as macmini
iphone-use hosts check                # 看哪些手机能连上，走的是哪个地址
```

能 ssh 到那台 Mac 时，一条命令就够：`iphone-use hosts add --ssh leo@macmini.local`。

之后 `phone_instances` 会列出 `macmini/default`、`macmini/i13`，所有 `phone_*` 工具都认这个名字，例如 `phone_status({"instance":"macmini/i13"})`。MCP 配置不用改，也不用重启。`iphone-use-mcp flow` 和 `test` 用环境变量 `IPHONE_USE_INSTANCE=macmini/i13` 选手机。

- **地址**：邀请里带着那台 daemon 的全部地址，包括局域网、Tailscale、Cloudflare named tunnel 和中继。局域网能通就走局域网，中继排最后，断了会自动换。要在局域网外使用，先开好上面任意一种远程方式再生成邀请，之后新增的地址要重新邀请一次。那台 daemon 只监听 127.0.0.1 又没开远程时，无法邀请。
- **权限**：每台电脑拿到自己的凭据，拿不到密码。凭据能对这些手机做 agent 能做的所有操作，但不能生成登录链接，也不能再邀请别人。在连着手机的 Mac 上，`iphone-use hosts allowed` 列出哪些电脑有权限，`iphone-use hosts revoke ID` 立即收回一台，改密码会全部收回。在 agent 这边，`iphone-use hosts remove macmini` 删掉记录并交还权限。对方连不上时记录会留着，可以稍后重试，或者加 `--force` 只删本机记录。
- **不会连错手机**：发送凭据之前，对方 daemon 要先证明自己就是发邀请的那台。连不上就报错，不会换成别的手机。局域网的 `http://` 地址本身不加密，和平时在局域网里使用 daemon 一样；Tailscale 和 https 地址是加密的。
- **对方版本太旧**：没有 `hosts invite` 的版本可以按地址添加：`iphone-use hosts add --url http://192.168.1.50:44321 --token-file token.txt --as macmini`。

## 登录账号（App 不用扫码就能找到这台 Mac）

可选。这台 Mac 和 Phone Use Remote App 登录同一个 iphone-use 账号后，App 会在「我的设备」里列出它，点一下就连上，不用扫码。不登录账号时，扫码配对照样能用。

```bash
iphone-use login --account            # 打印一个链接和一组验证码，在浏览器里确认
iphone-use account                    # 这台 Mac 登录的是谁，设备 id 是什么
iphone-use logout                     # 从设备列表移除并退出登录
```

不带参数的 `iphone-use login` 仍然是上面那个一次性浏览器登录链接；加 `--account`（或 `--relay <地址>`）才是登录账号。`--instance NAME` 只给这个实例登录。登录信息存在 `~/.iphone-use/account.json`（只有你自己能读），正在运行的 daemon 几秒内就会读到。之后 daemon 会：

- 把这台 Mac 的名字和地址（局域网地址、中继地址，设了 `IPHONE_USE_PUBLIC_URL` 时还有它）写进你的设备列表，每 10 分钟和地址变化时更新；
- 用账号的中继打开云中继，除非 `IPHONE_USE_RELAY_URL` 指定了别的中继或设成 `off`。和其他远程访问一样，中继要求 daemon 设了密码；
- 允许 App 用它的账号登录代替配对码连接，但只认同一个人登录的 App。

账号服务器结束了这次登录（你在别处退出了全部登录，或登录过期）时，`iphone-use account` 会提示，App 也不能再通过账号连这台 Mac；重新运行 `iphone-use login --account` 即可。

**自己部署服务器。** 用哪个登录服务器由中继告诉 daemon，所以自建时只要给出你的中继地址：`iphone-use login --account --relay https://relay.example.com`（或设置 `IPHONE_USE_RELAY_URL`）。中继和登录服务器各要配置什么，见 [docs/design/accounts.md](design/accounts.md)。

## Agent API

完整参考：**[`docs/agent-api.html`](agent-api.html)**。随包的 skill（[`skills/iphone-use/SKILL.md`](../skills/iphone-use/SKILL.md)）教 agent 这套循环。

### 鉴权与请求头

| 请求头 | 何时 | 含义 |
|---|---|---|
| `Authorization: Bearer <token>` | 每个 `/agent/*` 调用 | 设了 `IPHONE_USE_AGENT_TOKEN` 就用它；否则回退到 daemon 密码。 |
| `X-Phone-Control: 1` | 每个改状态的 POST | 鉴权之上的 CSRF / 意图保护，不能代替鉴权。`/control`、`/agent/input`、`/agent/actions`、`/agent/mode`、`/agent/hold`、`/agent/owner` 和 `/agent/inbox` 的 POST 都要。网页和 MCP 客户端会自动加。 |
| `X-Phone-Owner: <会话名>` | 控制请求 | 为本会话认领手机（issue #72）。租约存活期间（每次请求刷新，`IPHONE_USE_OWNER_LEASE_SECS` 默认 300）其他会话和不带头的客户端收到 `409 phone_owned`，附 owner 名和剩余秒数。只读调用不受影响。`X-Phone-Owner-Takeover: 1` 强行接管并记日志。 |

### 端点

| 方法 | 路径 | 用途 |
|---|---|---|
| `GET` | `/agent/status` | 就绪与生命周期：`backend`、`device_state`、`drivable`、`runner_actionable`、`recovery_owner`、`setup_blocked_on` / `setup_phase` / `setup_message`、`hint`、viewer 计数、`instance`、`udid`、`owner` / `owner_lease_remaining_secs`、`hold_remaining_secs`、`screen_private_secs`（私密 hold：有人正在手机上验证身份，这段时间不读屏幕）、`idle_secs`（距上一次 agent 请求的秒数，轮询状态不算）、`capture_redacted`（正在看的画面因为 App 禁止截屏而是空白的）、`version` / `latest`。 |
| `GET` | `/agent/screenshot` | 当前屏幕 PNG，来自手机。遇到 App 禁止截屏的界面，返回的是把控件树画在空白处的线框图，响应头带 `X-Capture-Redacted: 1`；`?raw=1` 返回原始截图。 |
| `GET` | `/agent/elements` | 扁平化的辅助功能树，带一次性 `snapshot` 令牌、`ax_stats` 可用性块，以及系统弹窗在场时的 `alert` 块。`?since=<snapshot>` 只返回 `delta`。runner 缺失或繁忙 `503`，source 失败 `502`，不会用空数组伪装 `200`。 |
| `GET` | `/agent/mjpeg` | 鉴权后的实时 MJPEG。 |
| `POST` | `/agent/input` | 一个动作：点按、拖动、长按、滚动、文字、按键、`home` / `spotlight`、`launch_app`、`set_value`、`perform`、`alert`。`?return=delta` 会在动作后于预算内反复采样元素树并返回其变化，以及一个 `settle` 块（`settled`、`reason`：`stable` / `budget_exhausted` / `observation_failed`、`waited_ms`、`captures`、`budget_ms`，必要时还有 `sparse` / `stale`）。观察是尽力而为的：读取慢或失败绝不会把已经生效的动作降级成未知结果。树已稳定、且没有任何行新增、变化或消失时，还会带上 `no_visible_change: true`（滚动或点按没碰到会响应的东西）。 |
| `POST` | `/agent/actions` | 最多 24 个 `action` / `wait_for` / `pause` 步骤，整批预校验，一把 runner 锁，首个失败即停。返回 `completed`、`applied_actions`、`failed_step`、`outcome`（失败步骤的结果）、`failed_step_outcome`、`batch_outcome`（`nothing_applied` / `partially_applied` / `unknown`）、`retry_safe`（整批语义，也是唯一授权重跑的字段）。 |
| `POST` | `/agent/mode` | `{"mode":"agent"}` 在已配置的手机上拉起 runner，不换 UDID。`{"mode":"human"}` 停掉 runner，把手机交还给持有人；之后 agent 输入返回 `409 phone_handed_to_human`，直到 `agent` 把手机要回来。 |
| `POST` | `/agent/hold` | `{"secs":N}`（0 清除，上限 14400）在人工暂停期间阻止空闲释放。释放已经开始时返回 `503 device_release_in_progress`。 |
| `POST` | `/agent/owner` | `{"release":true}` 提前归还 owner 租约。 |
| `POST` | `/agent/login` | 用用户自己密码库（bitwarden-use）里的条目填写并提交 App 的登录表单（`{"item"?, "user"?, "submit"?}`）。账号密码在 daemon 内部从密码库直接写进手机，返回里只有条目名和打码后的账号。命令行：`iphone-use auth login --bwu`。 |
| `POST` | `/agent/login/code` | 填写 App 要的验证码：来自短信（message-use）、邮件（mail-use）或条目自带的动态码（`{"via":"sms"\|"mail"\|"totp"\|"auto", "from"?, "wait_secs"?}`），每次登录最多两次。命令行：`iphone-use auth code`。 |
| `GET` | `/agent/apps` | 已安装 App 及其 `version` / `bundle_version` / `system`，外加 `device.ios`，由 daemon 所在 Mac 上的 `devicectl` 读取。缓存 10 分钟；`?bundle=<id>` 过滤，`?refresh=1` 绕过缓存。失败返回 `503 apps_unavailable`（绝不返回空列表）；连着多台手机又没配置 UDID 时返回 `409 target_required`。 |
| `GET` | `/agent/intents` | 语义意图注册表，见[语义意图](#语义意图手机端快捷指令)。 |
| `POST` | `/agent/intent` | 派发一个已注册的 verb，结果落到 `/agent/inbox`。 |
| `GET` / `POST` | `/agent/inbox`、`/agent/inbox/drain` | 查看 / 追加 / 原子清空快捷指令结果队列。 |
| `POST` | `/control` | 浏览器输入，cookie 鉴权，`ttl_ms` 必填且在 1–2500 ms 之间。 |

### agent 必须遵守的语义

- **只看 `drivable:true`**（以及 `runner_actionable:true`）。`screen_reads_ok:false` 表示能操作、但读不到控件树，改用 OCR 和坐标点击。`device_state` 取值：`ready`、`locked`、`blocked`、`offline`、`releasing`、`released`、`reconnecting`；`mode` 是 `agent` 或 `offline`。
- **至多送达一次。** 派发前过期返回 `408 not_sent`，`retry_safe:true`。派发后传输失败 `502`，派发后超时 `504`，两者都是 `outcome_unknown`、`retry_safe:false`：先看屏幕，再决定要不要再来一次。设备 runner 在触屏前就拒绝的动作返回 `422 runner_rejected`（`not_sent`，`retry_safe:true`）；`runner_error` 带着 runner 自己给的原因。
- **目标绑定快照。** 元素索引只在同一次 `/agent/elements` 返回的 `snapshot` 下有效，树变了就 `409 stale_element_snapshot`。精确标签点按在零匹配或多匹配时都不动作。脚本里存标签、identifier、locator，不存索引和快照令牌。
- **元素级动作。** `set_value` 直接写字段（先清再填），带 `element` 的 `scroll` 把手势限制在该元素内，`perform` 调用命名能力（`increment`、`decrement`、`adjust`、`toggle`、`menu`、`double_tap`、`two_finger_tap`、`scroll_to_visible`、`pinch`、`rotate`、`force_press`）。`force_press` 需要 3D Touch：iPhone XR / 11 之后的机型上 runner 在触屏前就拒绝，daemon 返回 `422 force_press_unsupported`（`not_sent`，`retry_safe:true`），改用 `menu`（长按）。`{"type":"scroll","page":true,"dy":N}` 滚动页面本身：daemon 找到页面的滚动视图，从避开输入框、按钮、内层滚动区和工具栏的位置起手（找不到时返回 `422 no_page_scroller`）。盖在 app 上的系统层（通知横幅、灵动岛、锁屏）里的行带 `overlay` 字段（`notification`、`dynamic_island`、`cover_sheet`）。`IPHONE_USE_ELEMENTS_AFFORDANCES=1` 让树上标出每行支持哪些动作。
- **会点歪的点击直接拒绝。** 要点的元素中心被别的控件盖住（固定标题栏、键盘、悬浮按钮）时，返回 `409 element_occluded`、`not_sent`：先用 `perform` 的 `scroll_to_visible` 把它滚出来，重新读一次再点；目标被 runner 标成 `visible:false`（在树里但没画出来，比如 Chrome 压在网页后面的标签页网格）时返回 `409 element_not_visible`。确实要点那个位置就加 `"allow_occluded":true`。按文字点击可以加 `"kind":"Button"` 限定类型，屏幕外的行不会和屏幕上的同名行抢匹配。
- **`set_value` 写完会读回核对。** 字段没变（网页输入框常常不认直接写入）就返回 `409 value_not_applied`、`outcome:"no_effect"`，改成先点输入框再用 `text` 输入。输入框自己加的格式（分隔符、空格）算写入成功。密码框读不出内容，只看得出空不空：直接写入后仍是空的，`set_value` 会自己点一下输入框再用键盘输进去，还是空的才返回 `409 value_not_applied`。
- **禁止截屏的界面**（PayPay、银行、钱包）从 `/agent/screenshot` 拿到的是线框图，响应头带 `X-Capture-Redacted: 1`。在这类界面上按元素操作，不要对着空白截图做视觉识别。
- **每个 `/agent/*` 响应都带耗时**：JSON 里有 `timing`（`total_ms`、`runner_ms`、`daemon_ms`，以及每个 runner 调用的次数、毫秒和字节数），另有 `Server-Timing` 响应头；每个请求还会在 `~/.iphone-use/agent-timing.jsonl` 里记一行（只有路径、owner 和耗时，从不记请求内容或屏幕内容）。
- 不认识的动作 `type` 返回 `400 invalid_action` 和支持的类型列表；常见的猜测（`scroll_into_view`、`click`、`fill` 等）还会直接给出该发的请求。
- **系统弹窗是另一层。** 点它的按钮会被确认但不生效。用 `{"type":"alert","button":"…"}` 或 `{"action":"accept"|"dismiss"}`。App Switcher 和控制中心是系统手势，runner 够不着。
- **`/agent/actions`** 只要有动作已落地，就不会把整批重放标成安全。`tap_locator` 与 `wait_for` 用同一套精确的 label / identifier / kind / value / 状态字段，要求当前唯一命中。

```bash
HOST=http://<Mac局域网IP>:44321; AUTH="Authorization: Bearer $TOKEN"
MUTATION="X-Phone-Control: 1"; OWNER="X-Phone-Owner: my-script"
curl -s -H "$AUTH" "$HOST/agent/status"
curl -s -H "$AUTH" "$HOST/agent/screenshot" -o screen.png
curl -s -H "$AUTH" -H "$MUTATION" -H "$OWNER" -X POST "$HOST/agent/input" -d '{"type":"tap","x":0.5,"y":0.3}'
curl -s -H "$AUTH" -H "$MUTATION" -H "$OWNER" -X POST "$HOST/agent/input" -d '{"type":"text","text":"你好"}'
curl -s -H "$AUTH" -H "$MUTATION" -H "$OWNER" -X POST "$HOST/agent/actions" \
  -d '{"steps":[{"kind":"action","action":{"type":"shortcut","name":"home"}},{"kind":"wait_for","expect":{"present":[{"label":"搜索"}]},"timeout_ms":3000}]}'
```

### 语义意图（手机端快捷指令）

界面够不着、或点起来太慢的事（电量、健康样本、带原生确认的发消息），走一组精选的 **verb**，由一个桥接快捷指令执行。daemon 通过 runner 在手机上打开 `shortcuts://run-shortcut`，不经过 Spotlight 和剪贴板；快捷指令把结果 POST 回 `/agent/inbox`。

```bash
python3 deploy/make-bridge-shortcut.py --token "$IPHONE_USE_AGENT_TOKEN" \
  --verb ping --verb battery --verb focus_on --verb focus_off
open "iU Bridge.shortcut"     # 接受导入；iCloud 会同步到手机
```

装到手机上可以交给 AI：把生成的文件放进 iCloud 云盘，在手机「文件」里搜 `iU Bridge`，点开后选「添加快捷指令」，不用在 Mac 上点导入框。

**AI 操作时自动勿扰。** 桥接快捷指令和注册表里有 `focus_on` / `focus_off` 时，AI 会话期间守护进程会开勿扰（你本来就开着专注模式时不动），交还手机、空闲释放或交给人工时再关掉。运行时快捷指令 App 会在前台闪一下，所以它只挑没人注意的时机：你自己在遥控或有人开着实时画面时不跑，只在 AI 打开某个 App 或手机停在主屏幕时跑。开、关时手机上都会弹提醒。第一次运行会问一次是否允许桥接快捷指令发通知，AI 会收到 `agent_focus: needs_permission`，请到快捷指令里点「始终允许」。只发不收，不需要打开下面的回传通道。设 `IPHONE_USE_AUTO_FOCUS=0` 可以关掉。

verb 定义在 `~/.iphone-use/intents-registry.json`（从 [`deploy/intents-registry.example.json`](../deploy/intents-registry.example.json) 起步）。快捷指令名必须等于注册表的 `bridge.name`，bearer token 放在快捷指令自己的请求头里。`--self-test` 检查 plist 里那些会静默失败的部分。每个 verb 首次使用要在手机上点一次授权，调用期间快捷指令会到前台。

**回传路径要求手机能连到 daemon**（issue #59）。默认的 `IPHONE_USE_HOST=127.0.0.1` 能派发 verb 但收不到回答，所以意图通道默认是关着的，要用得先从下面选一个回传路径：

| 回传路径 | 做法 | 代价 |
|---|---|---|
| 绑局域网 | `IPHONE_USE_HOST=0.0.0.0`，同时设密码**和** `IPHONE_USE_AGENT_TOKEN` | 最简单；daemon 的鉴权面暴露给整个局域网。 |
| USB 反向隧道 | 把手机侧端口转回 Mac 的 loopback 监听 | 不暴露局域网；多几样要维护的东西。 |

只发不收的 verb 在纯 loopback 下能用。不可信网络上别绑 `0.0.0.0`。（runner 自己的 `8100` / `9100` 只接受签名请求，见“安全”。）

## MCP server

[`iphone-use-mcp`](../crates/mcp/README.md) 随安装的 app 一起交付（`~/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp`），每个 release 也单独发一份带校验的压缩包。它通过 stdio 说 MCP，并自动给 daemon 请求加 `X-Phone-Control` 和 `X-Phone-Owner`（`IPHONE_USE_OWNER`，默认 `mcp-<pid>`）。

```json
{
  "mcpServers": {
    "iphone-use": {
      "command": "/Users/YOUR_ACCOUNT/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp",
      "env": {
        "IPHONE_USE_URL": "http://127.0.0.1:44321",
        "IPHONE_USE_TOKEN": "<agent-token>"
      }
    }
  }
}
```

| 分组 | 工具 |
|---|---|
| 看 | `phone_status`、`phone_capabilities`（这个版本支持什么，以及此刻能不能用；不唤醒手机、不占租约）、`phone_screenshot`、`phone_elements`（带 `registry` 块，列出当前屏幕上这个 app 已安装的 flow）、`phone_read_value`（读一个元素的完整 AX 值，不点、不占租约，给 `value_truncated` 的行用）、`phone_subtree`（只读一个元素的有界子树）、`phone_scroll_find`（找一个精确标签，最多滑 `max_swipes` 次）、`phone_collect_list`（一次调用翻页读完一个列表）、`phone_screen`（在支持 MCP Apps 的客户端里打开实时画面面板；`phone_screen_frame` 是它的帧传输，对模型隐藏）、`phone_instances`（本机装了哪些手机实例及其只读状态；任何调用传 `instance` 选其一）、`phone_apps`（按名字查 app 的 bundle id，不用猜）、`phone_home_layout`（不打开任何东西就读出全部主屏页面、Dock、文件夹和小组件；`backup` / `preview` / `apply` / `restore` 可写） |
| 动 | `phone_tap`、`phone_tap_element`（绑定快照）、`phone_tap_label`（精确标签唯一）、`phone_scroll`、`phone_type`（中文无损）、`phone_key`、`phone_shortcut`（`home` / `spotlight`）——每个都可选传 `observe` |
| 批 | `phone_run_steps`：最多 24 步，含 `tap_locator`、`launch_app`、`picker`、`alert`、`perform`（切换开关、调节滑块）、长按 / 多指长按 / 滑动 / 拖动、`wait_for`；`phone_jev_run`：把整个目标交给手机上的快速 agent |
| 生命周期 | `phone_reconnect`（在已配置的手机上重启设备运行器，不换 UDID）、`phone_hold`、`phone_release_owner`、`phone_login`（在 daemon 内用用户自己的密码库登录 app） |
| Flow | `phone_flow_list`、`phone_flow_info`、`phone_flow_run`、`phone_flow_draft`、`phone_flow_update`、`phone_flow_publish`、`phone_flow_report` |
| 统计 | `phone_run_start`、`phone_run_end`（精确统计一次任务的调用）、`phone_run_trace`（`trace=true` 启动的那次运行的脱敏动作时间线）、`phone_metrics`（本客户端 owner 的任务性能汇总） |
| 设备 | `phone_logs`（抓取并读取手机的实时系统日志）、`phone_crashes`（列出崩溃报告，或按 `name` 读一份）、`phone_record`（把手机屏幕录成 Mac 上的 MP4：开始、做任务、停止）、`phone_install_app`（从 Mac 装 `.ipa` / `.app`，或装一个 https 的 `.ipa` 链接）、`phone_set_location`（给需要定位的 app 模拟 GPS）、`phone_app_notes`（读或改某个 bundle id 的持久备注：导航路径和怪癖） |

`phone_elements` 默认把屏外或未绘制的元素合并成摘要，最多列出 5 个标签。传
`include_hidden: true` 可逐行查看它们，保留原始索引、标识和值，并标注 `hidden`。
文本仍受 200 行和 32 KiB 预算限制，长列表可配合 `query`、`limit` 缩小范围。
操作前先滚动到目标，再读取一次屏幕。

需要在边缘停留后继续拖拽时，可在 `phone_run_steps` 的 `drag` 步骤中传
`points: [{x, y, dwell_ms}, …]`，指定 2–16 个归一化坐标点。`duration_ms`
是每段移动的时间，`hold_ms` 是起始按住时间，加上各点停留后总时长不超过 10 秒。

路径通过 `/agent/input`、`/agent/actions` 或 MCP/Flow 发送；浏览器 `/control` 的短截止时间不接受路径。
路径写法要求每段移动 80–2000 ms、起始按住最多 2000 ms。四坐标写法接受 1–10000 ms 移动和最多 10000 ms 按住，Runner 会将实际移动限制到 80–2000 ms、按住限制到最多 2000 ms。使用前需重建 Runner；旧 Runner 会返回 `runner_upgrade_required`，不发送手势。能力读取失败则返回 `runner_capability_unavailable`，应先检查连接再重试。
含 `points` 的 Flow 需要新版客户端，在新版发布普及前不要提交到公共 Flow 注册表。

整个路径中手指保持按下；Flow 草稿会保留路径和停留时间。原有四坐标写法仍可用。

这 43 个工具的返回通常分为两部分：

* **文本块**是写给模型看的精简内容：动作工具执行后稳定下来的变化，`phone_elements` 每个元素一行，批次的结论和结束时的屏幕。批次失败时，文本给出失败的那一步、它的错误、`retry_safe` 和结束时的屏幕。
* **`structuredContent`** 默认是精简版：只保留程序做分支要用的字段（`ok`、`outcome`、`retry_safe`、`error`、`failed_step`、`snapshot` 等），文本放在 `summary` 里。设 `IPHONE_USE_MCP_STRUCTURED=full` 会给出 daemon 的完整 JSON，设 `off` 则不给结构化内容。

默认用精简版，是因为各个客户端交给模型的部分不一样：Claude Code 在调用成功时只把 `structuredContent` 交给模型，Codex CLI 则两部分都交。

有三个工具例外：`phone_status` 和 `phone_capabilities` 直接返回 JSON，`phone_screenshot` 返回图片。`phone_screen` 打开的是面板而不是给模型的回答，`phone_screen_frame` 只给那个面板喂帧。

无法确认结果时，返回会带 `outcome: "unknown"` 和 `retry_safe: false`。判断能否重发一律看显式的 `retry_safe` 布尔值，不要看 `outcome`。完整对照表见 [`crates/mcp/README.md`](../crates/mcp/README.md)。

单步动作工具传 `observe: true`，daemon 会在动作之后观察屏幕稳定下来并把变化一起返回（`settle`、`snapshot`、`delta`）。默认关闭，因为这段等待是动作本身不必付的延迟。`settle.reason` 三态：`stable`、`budget_exhausted`（观察预算用尽，动作本身已经发生）、`observation_failed`（读取链路坏了）；`stale: true` 表示返回的树是上一次成功的读取而不是当前屏幕，`sparse: true` 表示空树或纯容器树，这种树两次相同也不算 stable。

收起键盘、卸载、目标配置仍只走 HTTP。完整 schema 见 [`crates/mcp/README.md`](../crates/mcp/README.md)。

在 MCP server 的 `env` 里设 `IPHONE_USE_MCP_TOOLS` 可以缩小模型看到的工具面：`all`（默认）、`core`（去掉六个开发者工具：`phone_logs`、`phone_crashes`、`phone_record`、`phone_install_app`、`phone_set_location`、`phone_app_notes`）、`readonly`（只有标了只读的工具，外加 `phone_flow_draft` 和 `phone_home_layout`），或者用逗号列出工具名（列了 `phone_screen` 会带上 `phone_screen_frame`）。被隐藏的工具既不列出也不能调用；调用会被拒绝并指出这个设置，请求不会到手机。

### 多指长按与 Jev 读取恢复

`phone_run_steps` 和保存的 flow 支持 `kind:"multi_longpress"`：

```json
{"kind":"multi_longpress","points":[{"x":0.3,"y":0.5},{"x":0.5,"y":0.5},{"x":0.7,"y":0.5}],"duration_ms":1500}
```

`points` 包含 2–5 个互不重复的归一化坐标，数组长度就是手指数。
HTTP `/agent/input` 或 `/agent/actions` 使用 `type:"multi_longpress"`。
时长默认 1000 ms，范围 1–10000 ms；发送前检查全部坐标，失败时不会降级为单指。
普通 `longpress` 收到 `fingers:3` 会拒绝执行。协议与批处理已有自动化测试，
具体 App 能否识别这一手势仍需真机验证。

### 双指捏合缩放

照片裁剪、地图这类只能双指缩放的界面用 `kind:"pinch"`（HTTP 用 `type:"pinch"`）：

```json
{"kind":"pinch","x":0.5,"y":0.5,"scale":0.7}
```

`scale` 小于 1 是捏小（缩小），大于 1 是张开（放大），范围 0.2–5，不能离 1 太近（差值至少 0.05）。
`x`/`y` 是中心（默认屏幕中心），`angle` 是两指连线角度（0 为水平），
`spread` 是两指较大间距占屏幕短边的比例（默认 0.6），`duration_ms` 100–2000（默认 500）。
手指不会落进屏幕边缘的系统手势区；放不下的捏合在发送前就会拒绝。想缩放更多就重复这一步。

Jev 遇到 HTTP 504 `runner_source_timeout` 时，会按响应中的
`retry_after_secs` 等待 1–60 秒，仅重试一次读取，让服务端返回有界树。
不会重放前一步点击。操作后的读取恢复失败时返回 `status:"blocked"`，
保留 `history` 和 `last_successful_action`，供后续接手核验。

Jev 收到确认未发送的 `element_occluded`，且当前读屏中键盘可见时，会尝试一次
`DISMISS_KEYBOARD` 并重新读屏。该动作使用独立的 `keyboard_dismiss_only`，只匹配明确的
“隐藏键盘”按钮，不按 Done、Return 或 Search；没有这种按钮时返回 blocked。
旧 daemon 会拒绝这个独立动作，不会忽略保护参数后按下 Search。
它不清空搜索词、不提交，也不绕过遮挡保护。
键盘仍在或再次遇到遮挡时返回 blocked；动作结果未知时不触发这条自动恢复路径。

## Flow 与官方 flow 源

**flow** 是一份严格的 JSON（`version: 1`），步骤和 `phone_run_steps` 一样带检查点，外加命名的字符串参数。`iphone-use-mcp` 二进制能校验并运行它，全程不经过模型：

```bash
MCP="$HOME/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp"
"$MCP" flow validate examples/flows/search-spotlight.json          # 离线
IPHONE_USE_TOKEN=… "$MCP" flow run examples/flows/search-spotlight.json --input 'query=咖啡'
```

**官方源** [`leeguooooo/iphone-use-flows`](https://github.com/leeguooooo/iphone-use-flows) 是唯一支持的源，把 flow 做成可安装的目录，按 app 分组、经过审阅，和 chrome-use 分发 site 包一个思路：

```bash
"$MCP" flow update                        # 同步到 ~/.iphone-use/flows：sha256 + 严格校验，0600
"$MCP" flow list --category health        # id · risk · verified · inputs · name
"$MCP" flow info health/export-all-zh-cn  # 元数据和步骤模板
IPHONE_USE_TOKEN=… "$MCP" flow run health/export-all-zh-cn
IPHONE_USE_TOKEN=… "$MCP" flow run health/export-all-zh-cn --artifacts-dir ./runs   # 记录本次执行（文件 0600）
"$MCP" flow add my.json --as myapp/daily  # 自己的 flow，update 不会删
"$MCP" flow publish my.json --as myapp/daily --alias 某App --note "iPhone 17 Pro Max, iOS 26"   # 用 gh 开 PR
"$MCP" flow report health/export-all --result @run.json --note "资料按钮改名了"                  # 提 flow-broken issue
```

执行失败时结果里会多一个 **`diagnosis`** 块：daemon 原始的 0-based
`failed_step`、屏幕当时能不能读（`observable`）、原因（`locator_matches_now`、
`locator_no_match`、`locator_ambiguous`、`still_present`、`no_similar_element`、
`locator_state_unproven`、`wait_threshold_matches_now`、`invalid_wait_selector`、`no_readable_tree`、`screen_unreadable`、`diagnosis_timeout`、
`step_has_no_locator`），以及最多五
个候选元素，附上它们是按哪些定位字段 `matched` / `differed` / `unproven` 挑出来的（身份
字段 `identifier` 优先于 `label`）。诊断读取保留同一快照中的已知布尔状态和空字符串。
旧版紧凑响应缺失的 value、不支持的值类型、受保护或被截断的值，以及未知布尔状态，
都记为 `unproven`，不能据此证明匹配或持续存在。不完整快照还会报告 `partial:true`，
不能据此排除其他匹配。`exact_matches` 只统计
已证实的匹配，`unproven_candidates` 统计尚不能确定的候选；仅凭 `exact_matches:1`
不能判断唯一性。这是执行结束后一次有界（4 秒）的只读：
不重发任何动作，不静默改写 flow，也不改动本次执行的 `outcome` /
`applied_actions` / `retry_safe`。CLI 和 `phone_flow_run` 走的是同一条路径。

等待定位器还支持从0开始的 `index`，范围0–199。例如
`{"label_contains":"Save","kind":"Button","index":2}` 要求至少3个确定匹配；
放在 `absent` 中则要求能够证明可能匹配少于3个。未知属性和不完整树不能证明
数量不足；返回的 `present_counts` / `absent_counts` 会列出确定、未证实和要求的数量。
这个序号不是 snapshot 元素编号、点击目标或业务条目标识，动作定位器不接受它。
`coverage:unknown` 表示提供端没有确认完整性；足够的确定匹配仍可证明存在，但不能
证明数量不足。负条件需要新版 Native 完整性标记，所选实例的 Runner 也需更新。

几行里有同名按钮时，用 `within` 限定范围：
`{"label":"删除","within":{"kind":"Cell","label":"张三"}}` 只匹配这一行里面的按钮。
如果有多个元素符合 `within`，不会点击，返回 `container_ambiguous`。
`value_contains` 匹配 value 的一部分，规则和 `label_contains` 相同。

标签有动态部分时，可以用 `label_contains:"下载"`，并与 identifier、kind 等条件
一起匹配。它是区分大小写的字面子串，长度为 1–1000 个字符；定位字符串不接受 NUL。
树等待的 `timeout_ms:0` 表示最多用 500ms 做一次观察，不轮询，不做可选探测或读取重试，
也不自动预热或开启 Focus。独立请求的预算包含 runner 锁排队；批量中的零等待在到达
该步骤时开始计时，并按 500ms 计入总预算。`phone_run_steps` 传 `observe:false` 可省去
独立的结束观察；Flow 失败诊断复用零等待的结果。未知状态、空树或读取失败都不能
证明目标不存在。`single_read_timeout` 表示预算内没有读到树，不能据此认定 runner
断线，也不会因此丢弃现有 session。OCR 等待仍要求正数超时。

`--artifacts-dir DIR` 把本次执行写成可机器读取的记录——schema、flow 名称
与 sha256（算的是本次真正解析的那份文件内容）、执行时所对的各版本（读不到
就写 `unavailable`，绝不猜，也不会为了收集元数据去打扰设备）、真实耗时、
以及投影后的结果。目录在**发出任何动作之前**先验证可写；文件以 0600 独占
创建，不覆盖已有证据、不写穿 symlink，同一秒的两次运行各留各的记录。只落
结构化字段：输入的文字和屏幕文本一律不写盘。如果动作已经执行、写盘才失
败，结果照常完整打印，另加一个 `artifact_error`——记录失败不能改写已经发
生的事；反过来 `artifact_error` 也不会把成功的执行说成失败。

flow 上的源元数据都是可选的：`app`（bundle id）、`category`、`risk`（`read_only` · `navigation` · `side_effect`，`side_effect` 没有 `--confirm` / `confirm=true` 拒绝运行）、`locale`（标签和语言绑定）、`tags`、`verified_on`（证明过这份文件的真机记录）。文件是纯 JSON，安装源不执行任何代码；任何一个校验或哈希失败都会中止整次更新，本地目录原样不动。

格式里定死的规则：`--input KEY=VALUE` 只在本次运行解析，不写回文件；flow 在第一个失败步骤停下，不自动重试；命令行参数会留在 shell 历史里，所以参数不能装凭据、验证码或隐私内容，发送 / 发布 / 支付 / 删除类动作必须声明 `side_effect`。

app 更新不会让源悄悄失效：每条 flow 记着它在哪个 app（系统 app 则是 iOS）版本上验过，CLI 读出手机上实际装的版本（`flow apps`），每次列表都给出 `compat` 结论：`verified`、`untested-newer`、`incompatible`、`broken`、`needs-verification`、`draft`、`unknown`。`flow run` 对 broken / incompatible 的 flow 不带 `--force` 就拒跑。夜间 canary（`scripts/flow-reverify.py`）在真机上重跑已验证的只读 flow，每条给出三种结论之一：**verified**（刷新 `verified_on`）、**failed**（打 `needs-verification` 标记并提 `flow-broken` issue）、**skipped**——手机锁着、被别人占着、不可驱动，或者 daemon 自己也判不出结果。skipped 的 flow 原样不动：手机不可用的那一晚说明不了 flow 的任何事，既不该判它坏，也不该给它记一个没发生过的验证日期。

agent 不靠记性去查源，而是被推着走：`phone_elements` 直接列出屏幕上这个 app 已安装的 flow；`phone_run_steps` 成功跑完 3 步以上会提示把这段存成 flow；`phone_flow_run` 失败时保留现场，`phone_flow_report` 只需补一句说明。格式背后的调研见 [`docs/scripted-flows-research.html`](scripted-flows-research.html)。

## 运维

### 第二台手机（命名实例）

一个 daemon 管一台手机。要同时控制另一台 iPhone，给它装一个命名实例，默认安装原样不动：

```bash
./install.sh --instance lab --udid <UDID>      # UDID 用 xcrun devicectl list devices 查
iphone-use setup --instance lab                # 这台手机插上时安装器运行的就是它
```

这个实例有自己的一份 app、状态目录（`~/.iphone-use/instances/lab`，runner 编译产物在它的 `runner-build/` 下；`~/.iphone-use/runner` 的源码各实例共用）、launchd 标签（`com.leeguoo.iphone-use.lab`、`com.leeguoo.iphone-use.runner.lab`）、只监听 loopback 的 daemon、agent token 和端口。端口按名字推导并持久化，安装器会打印，之后可以用 `IPHONE_USE_INSTANCE=lab setup-runner.sh instance-context` 查看。签名（团队、bundle id、App Store Connect key）没有单独设置时继承默认实例的 runner supervisor。已被别的实例管着的手机，或者别的实例占着的端口，在改动任何东西之前就会被拒绝。agent 用 `IPHONE_USE_URL=http://127.0.0.1:<端口>` 加这个实例的 `IPHONE_USE_AGENT_TOKEN`（在 `~/Library/LaunchAgents/com.leeguoo.iphone-use.lab.plist` 里）指向它。只卸这一个实例用 `uninstall.sh --instance lab`；还有命名实例在，默认卸载会拒绝。

**几台手机共用一个域名。** 给每个命名实例一个路径：`IPHONE_USE_BASE_PATH=/lab`（运行 `./install.sh --instance lab` 时设置；重装会保留；路径里某一段和 daemon 自己的路由重名，比如 `/agent` 或 `/ix/phone`，会被忽略）。daemon 之后把页面放在 `/lab` 下（`/lab/phone`、`/lab/login`），会话 cookie 只限这个路径，不带前缀的页面请求会转到这里。API 仍在不带前缀的路径上，所以 MCP、iOS App 和只知道端口的局域网客户端照常工作。在隧道里按路径分流，路径原样传过去：

```yaml
ingress:
  - hostname: phone.example.com
    path: ^/lab(/|$)
    service: http://127.0.0.1:<lab 端口>
  - hostname: phone.example.com
    service: http://127.0.0.1:44321        # 默认实例仍在 /
  - service: http_status:404
```

### 模拟器（预览）

设备 runner 也能跑在 iOS 模拟器上：不需要手机、Apple ID 和签名，只需要一台装了 Xcode 和至少一个 iOS 模拟器运行时的 Mac。`iphone-use simulators` 列出模拟器（也可加 `--json`）。`iphone-use simulator start "iPhone 16 Pro"`（也可传 UDID，`--port N` 指定端口）会依次完成以下步骤：

1. 启动模拟器。
2. 为模拟器构建 runner，不签名，使用独立的 derived data：在仓库里用 `runner/build.sh --simulator`，否则直接对安装程序放在 `~/.iphone-use/runner` 的 Xcode 工程执行 `xcodebuild build-for-testing`。也可以用 `IPU_RUNNER_SRC` 指向仓库的 `runner/`，或用 `--xctestrun` 传入现成的模拟器构建。
3. 用 `xcodebuild test-without-building -destination id=<udid>` 启动 runner。
4. 等 runner 在 `127.0.0.1:<端口>` 上应答。默认端口从 8200 起取第一个空闲的，视频端口是该端口加 1000。
5. 在后台为这台模拟器启动 daemon（端口从 44331 起取第一个空闲的），等它开始监听。日志在实例目录的 `simulator-daemon.log`。加 `--no-serve` 则只打印 daemon 的启动命令（`IPHONE_USE_INSTANCE=sim IPHONE_USE_SIMULATOR=<udid> IPHONE_USE_RUNNER_URL=http://127.0.0.1:<端口> … iphone-use serve`）。

开发时整个流程就是：

```bash
iphone-use simulator start "iPhone 16 Pro"
claude mcp add iphone-sim -e IPHONE_USE_INSTANCE=sim -- iphone-use-mcp   # 只需一次
```

一条命令之后 agent 就能操作模拟器，实时画面在 `http://127.0.0.1:<daemon 端口>/phone`。其他 MCP 客户端同理：用 `IPHONE_USE_INSTANCE=sim` 运行 `iphone-use-mcp` 即可。

第一台模拟器使用实例 `sim`（`~/.iphone-use/instances/sim`），所以 `IPHONE_USE_INSTANCE=sim` 总能找到你启动的模拟器：`iphone-use-mcp` 会从该目录的 `simulator.json` 读取 daemon 端口。`sim` 被占用时再启动第二台，会用 `sim-<UDID 前 8 位>`；`--instance 名字` 可以指定任意名字。runner 和 daemon 都不注册 launchd。设置 `IPHONE_USE_SIMULATOR` 后，daemon 的处理方式有以下变化：

- 设备日志、崩溃报告、模拟定位、安装和卸载 app、已安装 app 清单都改走 `xcrun simctl`。
- 崩溃报告取自 `~/Library/Logs/DiagnosticReports`，只包含这台模拟器的报告。
- 安装只接受模拟器构建的 `.app`，不接受 `.ipa`。
- 录屏（`POST /agent/record`、`phone_record`）改用 `simctl io recordVideo`，不依赖 H.264 实时画面。结果里有 `"via":"simctl"`，没有帧数。
- 模拟器启动中时 `device_state` 是 `booting`，关机时是 `shutdown`。
- 保持唤醒和勿扰模式不启用。
- `/agent/status` 里会给出 `"target":"simulator"`，`lock_readiness.verdict` 为 `"ready"`，`device` 是模拟器的名字和运行时。

`iphone-use simulator stop <名字|udid>` 会停止 daemon 和 runner，并释放 `sim` 实例。它只停止自己记录并核实过的进程，加 `--shutdown` 会同时关闭模拟器。

`iphone-use setup --simulator <名字|udid>` 等同于 `simulator start`，跳过真机配置。安装器也支持 `--simulator <名字>`（`curl … install.sh | sh -s -- --simulator "iPhone 16 Pro"`）：装完后启动这台模拟器，并在 Claude Code 里注册名为 `iphone-sim` 的 MCP 服务；模拟器启动失败时安装也算失败。没插手机时，安装器的首次运行会提示可以改用 `simulator start`。`iphone-use doctor` 会多一行，列出可用和已启动的模拟器。

预览版还不支持以下内容：

- `IPHONE_USE_TARGET` 不写进实例 plist：模拟器实例不走 launchd，重启 Mac 后不会自动恢复（再执行一次 `simulator start` 即可）。
- 模拟器上 runner 的 H.264 实时画面尚未验证（MJPEG 和录屏不依赖它）。
- 模拟器没有相机、App Store app、真实推送和 Face ID，依赖这些的任务只能在真机上做。

### 生命周期与恢复

`/agent/status` 是唯一事实来源。`recovery_owner` 在托管 loopback runner 下是 `daemon`，首次接入尚未持久化目标时是 `unconfigured`，不托管的端点是 `external`。启动 runner 之前，daemon 会先问手机是否锁屏：锁着的手机在连接后几秒内就显示 `setup_blocked_on:"locked"`（以前要等 Xcode 约 70 秒超时），连续两次读到解锁才启动。仍然因锁屏失败的，从 5 秒到 1 分钟安静重试；其他失败从 5 秒退避到 5 分钟；一次成功恢复清零两种退避。交互式 setup 最多等 5 分钟解锁。

在 iPhone 17 Pro Max（iOS 27）上实测：手机解锁时冷连接 13–22 秒可操作；锁着时约 4 秒提示解锁，解锁后约 14 秒可操作；按编号点击并等画面稳定（`?return=delta`）约 4 秒。`POST /agent/mode {"mode":"agent"}`（MCP 里是 `phone_reconnect`）只重启一次已配置的目标，不要循环调；先读 `hint` 和 `setup_blocked_on`（`warp|proxy|usb|trust|ddi|account|automation_mode_disabled|xcode_too_old|ios_too_old|ddi_needs_reboot|legacy_needs_usb|locked`）。iOS 15 和 16 的手机不用升级系统：Xcode 26 起根本看不到这类手机，setup 会走自己的旧系统路径——为通用 iOS 设备构建 runner、换上自带的测试宿主、用 App Store Connect API 注册手机并生成开发描述文件、下载对应版本的开发者磁盘映像（doronz88/DeveloperDiskImage，固定版本并校验 sha256，缓存在 `~/.iphone-use/ddi/`，只下载不分发），再用随 iphone-use 一起发布的 `iphone-use-legacy-launch`（crates/legacy-launch，基于 MIT 许可的 idevice）挂载映像、安装并启动 runner。runner 的寿命等于启动它的 testmanagerd 会话；只要手机的 lockdownd 能通过局域网地址连上（第一次插线时 setup 会打开 Wi-Fi 调试连接，地址取自 runner、上次记录或 Bonjour），setup 就通过 Wi-Fi 启动，之后可以拔线，空闲释放后再启动也走 Wi-Fi；否则走 USB，拔线 runner 就停。通过 Wi-Fi 启动是 `IPU_RUNNER_TRANSPORT=auto`（默认）对这类手机的含义，`usb` 则只用数据线。拔线后要控制它只能走局域网：iOS 15/16 没有 CoreDevice 隧道，usbmuxd 的 Wi-Fi 通道也到不了 runner 的端口（实测拔线后 runner 仍在局域网地址上应答，转发却连不上）。runner 只接受用本次启动的令牌签名的请求，setup 确认它拒绝未签名请求（未签名的 `/status` 得到 401）后，默认就打开这条局域网转发；还不支持签名的旧 runner 仍需 `IPU_RUNNER_ALLOW_LAN=1`。这条路有签名但不加密：能看到这段 Wi-Fi 流量的人能看到屏幕，但操作不了手机；`/agent/status` 里 `legacy_ios.unplug_ok` 表示能否拔线，`legacy_ios.wifi_off_ok` 表示能否关 Wi-Fi。启动 runner 用的那条路断了（走 Wi-Fi 启动后关了 Wi-Fi，或走线启动后拔了线），而另一条路还通时，runner 会随之结束，监管进程约 15 秒内从另一条路重新启动它，不当作有人在手机上结束会话。这需要付费开发者账号的 App Store Connect API 密钥（`IPU_RUNNER_ASC_KEY_PATH`、`IPU_RUNNER_ASC_KEY_ID`、`IPU_RUNNER_ASC_ISSUER_ID`），没有密钥或系统是 iOS 14 及更早时报 `ios_too_old`。`ddi_needs_reboot` 表示手机上残留了旧的磁盘映像（重新挂载后所有开发者服务仍然 `InvalidService`），重启一次手机即可；`legacy_needs_usb` 表示手机既没插线、Wi-Fi 也连不到，插一次线并解锁。`automation_mode_disabled` 表示手机已解锁但 iOS 未开启 UI 自动化：在手机上打开“设置 › 开发者 › 启用 UI 自动化”，并在解锁状态下确认密码或“允许自动化”提示。

**谁有权结束一次重连。** 一次启动归发起它的任务所有，只有这个所有者能结束它。每次开始都会生成一个代次，所以迟到的任务无法结束接替它的那一轮；`GET /agent/status` 也永远不会结束重连——读状态会刷新健康缓存，但不移动生命周期。一次等待只以一个原因结束：手机可驱动了、锁屏了、setup 报出了前置阻塞、预算用尽、或被另一轮接管，每种都有日志。整个等待受预算约束：探针由绝对截止时间掐断而不是它自己的上限，超过截止时间才返回的证据一律丢弃，被取消的等待（进程关闭、future 被 drop）会释放自己那一轮而不是把 `reconnecting` 永久留下。启动之前缓存的证据，永远不算作这次启动已完成的证明。

### 升级

```bash
iphone-use upgrade    # 或者：curl -fsSL https://raw.githubusercontent.com/leeguooooo/iphone-use/main/install.sh | sh
```

安装器把 release tag 解析成一个确定的 commit，helper 和 skill 都钉在上面；daemon app 取对应 Release asset 并校验 SHA-256；先把 skill 安装到 `~/.agents/skills/iphone-use`、逐字节校验落盘内容和 Claude Code 发现链接，再替换 daemon。skill 失败中止升级；之后 daemon 失败则恢复旧 skill。`IPHONE_USE_SKIP_SKILL=1` 保留现有 skill，这是降级安装，安装器不保证新 daemon 和旧 skill 兼容。已有的配置（`IPHONE_USE_RUNNER_URL`、密码、token、UDID）原样保留。`IPHONE_USE_NO_UPDATE_CHECK=1`（或 `USE_NO_UPDATE_CHECK=1` / `USE_NO_AUTOUPDATE=1`）关掉每日检查。

安装时保留有效的现有签名，签名无效就用不动 keychain 的 ad-hoc 签名补上；daemon 不持有任何 macOS 授权，换签名不会让什么失效。

### 命令行

除了 `setup`、`doctor`、`status`、`try`、`login`、`upgrade`、`remote`、`setup-app`，`iphone-use` 还有：

| 命令 | 作用 |
|---|---|
| `iphone-use files receive\|status\|stop\|result` | 接收用户在手机上明确“存储到文件”进 runner 收件箱的文件；保存完成后再运行 `receive`。需要 Xcode 的 CoreDevice 工具。 |
| `iphone-use home-layout backup [文件]`、`apply <文件>`、`restore [文件]` | 备份或替换主屏幕布局（icon state plist）；`restore` 不给文件就用最新的自动备份，每次写入先备份被替换的布局，`--dry-run` 只打印预览。需要 `IPHONE_USE_UDID`。 |
| `iphone-use metrics [--owner <id>] [--json]` | 按运行统计任务指标：HTTP 调用数（不是模型轮次）、批次、观察到的动作、失败和 p50/p95。 |
| `iphone-use test <suite> …` | 在手机上跑一个 YAML/JSON 测试套件（setup，再逐个 case 跑步骤和断言）；退出码 0 全过，1 有 case 失败，2 套件不合法或手机不能驱动。参数同 `iphone-use-mcp test`，见 [`testing.zh-CN.md`](testing.zh-CN.md)。 |
| `iphone-use schedule add\|list\|runs\|run\|enable\|disable\|rm …` | 定时跑 flow 和测试套件，是 `/agent/schedules` 的命令行（[参考](agent-reference.md#http-api)）。 |
| `iphone-use device info\|ddi\|runner-status --udid <UDID> [--port 8100]` | 直接通过 usbmuxd 读手机：名称和 iOS 版本、开发者磁盘映像是否挂载、runner 在设备端口上的 `/status`（还没人应答时退出码 1）。 |

`metrics`、`test`、`schedule` 都接受 `--instance <名字>` 指定第二台手机（默认 `IPHONE_USE_INSTANCE`）。

### 配置

早期版本把这些变量叫 `PHONE_REMOTE_*`。旧名字仍然有效，环境变量和已安装的 LaunchAgent plist 里都认；两个都设了以 `IPHONE_USE_*` 为准，下一次运行 `install.sh` 会改写成新名字。`IPHONE_USE_INTERNAL_TEST_*` 是测试用的，不列。

**daemon**（LaunchAgent plist 的 `EnvironmentVariables`，或 `iphone-use serve` 的环境）：

| 环境变量 | 默认 | 用途 |
|---|---|---|
| `IPHONE_USE_HOST` / `IPHONE_USE_PORT` | `127.0.0.1` / `44321` | 监听地址和端口（局域网用 `0.0.0.0`，此时必须设密码）。 |
| `IPHONE_USE_BASE_PATH` | 无 | 把页面放在一个路径前缀下（`/lab`），几个 daemon 共用一个域名；见[第二台手机](#第二台手机命名实例)。API 不带前缀。 |
| `IPHONE_USE_PASSWORD` | 无 | 浏览器登录密码；没设 agent token 时兼作 bearer。 |
| `IPHONE_USE_AGENT_TOKEN` | 无 | 专用 agent bearer。设了以后是**唯一**接受的 bearer。 |
| `IPHONE_USE_SESSION_TTL` | `28800`（8 小时） | 浏览器会话 cookie 的存活时间。`0` 或非法值回到默认，没有“永不过期”。 |
| `IPHONE_USE_UDID` | 安装器识别并持久化 | 托管 runner 和破坏性命令使用的 canonical iPhone。请求不能临时换机，要改就改部署并重启。setup 时传同值 `IPU_RUNNER_UDID`。 |
| `IPHONE_USE_BACKEND` | `direct` | setup 写入。`direct` 通过设备 runner 控制手机，也是唯一的后端；`mirror`（iPhone 镜像，v0.9 已移除）会被拒绝并提示，改走 runner。 |
| `IPHONE_USE_SIMULATOR` | 未设 | 这个 daemon 控制的模拟器（预览；`simulator start` 设置）。设备服务改走 `simctl`，见[模拟器](#模拟器预览)。 |
| `IPHONE_USE_RUNNER_URL` / `IPHONE_USE_RUNNER_MJPEG_URL` | `http://127.0.0.1:8100` / `:9100` | runner 控制和 MJPEG 的 loopback。不可达时控制请求直接失败。外部 runner 要么两个都设，要么都不设；安装器不接受远程控制地址配 loopback 视频地址。 |
| `IPHONE_USE_RUNNER_MANAGED` | loopback 端点默认开 | daemon 是否负责 runner supervisor / 中继的生命周期。 |
| `IPHONE_USE_PREWARM` | 开 | `0` 关闭预热。`IPHONE_USE_PREWARM_RECENT_SECS`（默认 `3600`）是多久内用过才预热，`IPHONE_USE_PREWARM_INTERVAL_SECS`（默认 `600`）限制每种触发的频率。 |
| `IPHONE_USE_IDLE_RELEASE_SECS` | `300` | 空闲多少秒后停 runner 并停放 supervisor，下一次 agent 请求再拉起；`0` 表示常驻，代价是 iOS 每杀一次 runner 就弹一次密码。 |
| `IPHONE_USE_IDLE_RELEASE` | 未设 | `force` 让下次启动需要人介入的手机（有锁屏密码、或不能走 Wi‑Fi 启动）空闲时也释放 runner；见生命周期一节的 `keep_runner_alive`。 |
| `IPHONE_USE_KEEP_AWAKE_SECS` | `120` | 有人在操作手机时、以及最后一次请求之后这么多秒内，不让手机自动锁屏（hold、实时画面、owner 租约期间也一样）。runner 每 10 秒按一下 iOS 不响应的 F13 键，已锁屏的手机不碰。`0` 关闭。 |
| `IPHONE_USE_OWNER_LEASE_SECS` | `300` | `X-Phone-Owner` 租约在没有请求刷新时的存活时间。 |
| `IPHONE_USE_AUTO_FOCUS` | 开 | `0` 关掉自动勿扰：装了 `focus_on` / `focus_off` 意图后，agent 会话的第一个控制请求会在安静时刻打开勿扰（不碰用户自己选的专注模式），交还手机时关掉。 |
| `IPHONE_USE_SOURCE_MAX_NODES` | `1000` | 节点数超过这个值的读树保持“精简”（不带 `isVisible`）。只是 daemon 侧的阈值；runner 自己把每次读树限制在 5000 个节点、64 层。 |
| `IPHONE_USE_IMAGE_BUDGET_BYTES` | `3500000` | `/agent/elements` 附带截图（控件树不可用时的视觉回退）时的体积上限：图片按 1200、800、500 px 依次尝试，直到整个 JSON 低于客户端常见的 4 MB 读取上限，文字不会被图片挤掉。 |
| `IPHONE_USE_H264_PASSTHROUGH` | 开 | `0` 让 runner 的 H.264 一律在 Mac 上重新编码，不直接透传手机的码流。 |
| `IPHONE_USE_RUNNER_SNAPSHOT_MAX_DEPTH` | runner 默认 64 | 只对外部 WebDriverAgent 生效；设备 runner 自己限制读树（深度阶梯、5000 个节点）。 |
| `IPHONE_USE_RUNNER_SNAPSHOT_TIMEOUT_S` | — | 同上，只对 WebDriverAgent 生效。 |
| `IPHONE_USE_ELEMENTS_AFFORDANCES` | 关 | `1` 给 `/agent/elements` 的行加稀疏的 `actions`、`selected`、`min` / `max`。 |
| `IPHONE_USE_ELEMENTS_TRAITS` | 关 | `1` 再输出原始的辅助功能 trait 名。 |
| `IPHONE_USE_FLOWS_DIR` | `~/.iphone-use/flows` | daemon、`iphone-use-mcp` 和定时任务共用的本地 flow 存储（权限 0700）。 |
| `IPHONE_USE_FLOWS_REPO` | `leeguooooo/iphone-use-flows` | `flow publish` 开 PR、`flow report` 提 issue 的那个源（`owner/name`，都走 `gh`）。 |
| `IPHONE_USE_NO_UPDATE_CHECK` | 关 | 跳过每日 release 检查。 |
| `IPHONE_USE_TELEMETRY` | 这个构建里关 | 匿名用量遥测没有配置项目 token（`IPHONE_USE_TELEMETRY_TOKEN`）时什么都不发；`0` / `false` / `off` / `no` 或 `DO_NOT_TRACK=1` 一律关闭。见 [`telemetry.md`](telemetry.md)。 |
| `IPHONE_USE_TAILNET_BIN` / `IPHONE_USE_CLOUDFLARED` | `iphone-use` 旁边 / PATH，再找 Homebrew | 远程访问的两个 helper（见“在任意网络远程控制”）。它们的设置不在环境变量里，而在 `iphone-use remote` 写的 `~/.iphone-use/remote/remote.json`。 |

**setup 和设备 runner**（`iphone-use setup`、`~/.iphone-use/setup-runner.sh`；supervisor plist 会记住重连和升级需要的那些）：

| 环境变量 | 默认 | 用途 |
|---|---|---|
| `IPU_RUNNER_UDID` | 唯一那台 USB iPhone | 给哪台手机做 setup；插了几台时必填。和 `IPHONE_USE_UDID` 同值。 |
| `IPU_RUNNER_TEAM_ID` | Xcode 上次选的团队 | 给 runner 签名的 Apple 开发团队。命名实例继承默认实例的。 |
| `IPU_RUNNER_BUNDLE_ID` | 由团队 id 推导 | runner 的 bundle id。 |
| `IPU_RUNNER_ASC_KEY_PATH` / `IPU_RUNNER_ASC_KEY_ID` / `IPU_RUNNER_ASC_ISSUER_ID` | 无 | App Store Connect API key（`.p8` 绝对路径、key id、issuer id，三个都要），不登录 Xcode 账号也能签。iOS 15/16 的手机必须用它。 |
| `IPU_RUNNER_PORT` / `MJPEG_PORT` | `8100` / `9100`（命名实例按名字推导） | Mac 侧 runner 控制和视频的中继端口，两个不能相同。 |
| `IPU_RUNNER_TRANSPORT` | `auto` | `auto`：没插线时走 CoreDevice 加密的 Wi‑Fi 隧道（有线优先）；`usb` 必须插线。 |
| `IPU_RUNNER_ALLOW_LAN` | 关 | `1` 额外开一条到手机地址的明文局域网中继，只适合可信的隔离网络。不影响选哪台手机。 |
| `IPU_RUNNER_EXIT_NOTICE` | `auto` | runner 能否在手机上显示退出提示：`auto` 只用已有的通知权限，`1` 主动申请，`0` 不显示。 |
| `IPU_RUNNER_KEEPALIVE` | supervisor plist 设置 | `1` 标记 launchd 运行的那份 setup 脚本，由它保持 runner 存活。不用手动设。 |
| `IPU_RUNNER_SRC` | `~/.iphone-use/runner` | setup 编译的设备 runner 源码（仓库里的 `scripts/setup-runner.sh` 用仓库自己的 `runner/`）。只有不是默认值时才持久化。 |
| `IPU_RUNNER_REBUILD` | 关 | `1` 让下一次 setup 忽略记录的 runner 产物、重新编译。 |
| `IPU_EMBED` | 开 | `0` 编译不带手机端 daemon 的设备 runner。会写进 supervisor。 |
| `IPU_EMBED_LIB` | `~/.iphone-use/runner/embed/libipu_embed.a` | setup 链接进 runner 的手机端 daemon 库（绝对路径）。仓库里用 `scripts/build-ios-embed.sh` 现编；都找不到就编普通 runner。会写进 supervisor。 |
| `IPU_DAEMON_HOST` | `127.0.0.1` | runner 里的 daemon 在手机上监听的地址；`0.0.0.0` 让别的设备也能通过它操作这台手机（仍要 token）。会写进 supervisor。 |
| `IPHONE_USE_XCODE` | 当前选中的 Xcode | 这台手机专用的 `Xcode.app`（`iphone-use setup --xcode`），给 iOS 版本需要另一个 Xcode 的手机用。 |
| `IPHONE_USE_LEGACY_LAUNCH` | 二进制旁边，再找已安装的 app | 在 iOS 15/16 上启动 runner 的 `iphone-use-legacy-launch` helper。 |
| `IPHONE_USE_DDI_BASE_URL` | Apple 的 | iOS 15/16 开发者磁盘映像的 `https://` 镜像地址。 |
| `IPHONE_USE_APP_SRC` | 本版本的 `iphone-use-app.tar.gz` | `iphone-use setup-app` 改从这个检出编译原生 iOS App；见[安装 App](#安装-app)。 |

**安装器和升级**（`install.sh`、每晚的自动升级任务）：

| 环境变量 | 默认 | 用途 |
|---|---|---|
| `IPHONE_USE_NO_SETUP` | 关 | `1`（或 `--no-setup`）让首次安装跳过手机那一步；升级从不跑它。 |
| `IPHONE_USE_SKIP_SKILL` | 关 | `1` 不动 agent skill（降级安装，不保证兼容）。 |
| `IPHONE_USE_AUTO_UPDATE` | 开 | `0`（或 `--no-auto-update`）持久关闭每晚自动升级任务；见[升级](#升级)。 |
| `IPHONE_USE_AUTO_UPDATE_JOB` | `auto-update.sh` 设置 | `1` 告诉 `install.sh` 它在每晚任务下运行（安静，不开浏览器）。不用手动设。 |

**MCP server 和命令行**（客户端给 `iphone-use-mcp` 的 `env`，或 shell）：

| 环境变量 | 默认 | 用途 |
|---|---|---|
| `IPHONE_USE_URL` | 从 LaunchAgent 读 | 要连的 daemon（`http://127.0.0.1:44321`；命名实例用它的端口）。 |
| `IPHONE_USE_TOKEN` | 从 LaunchAgent 读 | agent bearer（`IPHONE_USE_AGENT_TOKEN` 的值）。 |
| `IPHONE_USE_INSTANCE` | `default` | 命令行和 MCP server 指向哪个 daemon / 手机（命令行用 `--instance`）。 |
| `IPHONE_USE_OWNER` | `mcp-<pid>` | MCP server 和 `flow run` 发送的 `X-Phone-Owner`；owner 租约按这个值区分。 |
| `IPHONE_USE_MCP_TOOLS` | `all` | MCP server 列出并接受哪些工具：`core`（不含开发者工具）、`readonly`，或逗号列表；见 [MCP server](#mcp-server)。 |
| `IPHONE_USE_MCP_STRUCTURED` | 精简 | `full` 把 daemon 的完整 JSON 作为 `structuredContent` 返回，`off` 不返回。 |
| `IPHONE_USE_MCP_PREWARM` | 关 | `1` 让 MCP server 启动时请 daemon 预热 runner；默认关，发现工具和闲聊不会吵醒手机。 |
| `IPHONE_USE_MCP_TOKEN` | 无 | `iphone-use-mcp --listen` 时 HTTP 客户端必须带的 bearer；监听非 loopback 地址时必填。 |

## 安全

daemon 把手机的实时控制放到了网络上，它的 URL 和密码要当凭据对待。

- 密码 / cookie / bearer 保护 `44321`。手机上 runner 的 `8100` 和 `9100` 监听所有网卡，但不带本次启动令牌签名的请求一律 401、不做任何事：签名是 HMAC-SHA256，覆盖方法、路径、请求体、时间戳和一次性 nonce。令牌只存在 Mac 上（状态目录里的 `runner-token`，权限 0600）和 runner 的测试环境里，从不在网络上传输，所以截获的请求既不能重放也不能篡改。没拿到令牌就启动的 runner 拒绝一切请求。
- 签名不等于加密。USB 和 CoreDevice 隧道只通到这台 Mac；iOS 15/16 的局域网转发和 `IPU_RUNNER_ALLOW_LAN=1` 都是明文 HTTP，截图、元素树、视频对能看到这段 Wi-Fi 流量的人可见。能读你这个用户文件的人也能读到令牌。
- **Wi-Fi**：usbmuxd 对 Wi-Fi 手机的网络连接只能到 lockdownd，到不了 runner 的端口，所以 `iphone-use relay` 改走 CoreDevice 的隧道（`devicectl list devices` 里 `tunnelState` 为 `connected` 时的 `tunnelIPAddress`）。这条隧道是加密的、只有这台 Mac 能走，比局域网 `socat`（`IPU_RUNNER_ALLOW_LAN=1`）安全，所以默认就开：已配对、没插线但隧道在线的手机，setup 和重新拉起都直接走隧道（`IPU_RUNNER_TRANSPORT=auto`；没设 `IPU_RUNNER_UDID` 又没插线时，只在恰好一台手机有隧道时选它，多台就拒绝猜）。插着线时仍然走 USB；隧道上一次点击约 330–380 ms，USB 约 280 ms。状态里 `transport` 显示 `wifi-tunnel`。`IPU_RUNNER_TRANSPORT=usb` 恢复「setup 必须插线」的旧规则。`IPU_RUNNER_ALLOW_LAN=1` 是另一个独立的、不安全的开关，只管明文局域网中继（`transport` 为 `wifi`）；plist 里写着 `IPU_RUNNER_ALLOW_LAN=0` 的老安装升级后会走隧道，但不会因此打开局域网中继。不少手机在 Wi-Fi 下也能重新启动 runner（iOS 27.0 的 iPhone 17 Pro Max 几秒就起来）；但有的 iOS 不允许通过 Wi-Fi 启动 UI 自动化（`wifi_automation_refused`，在 iOS 27.2 beta 的 iPhone 14 上遇到：没有密码提示，「启用 UI 自动化」已打开，Xcode 27.0 和 27.2 beta 都一样，手机上没有能点的选项）。这种手机插一次线启动，之后拔掉可以一直用 Wi-Fi，直到设备服务重启（比如手机重启）时再插一次。为此 setup 会在实例目录留下 `wifi-start-refused` 标记（下次在 Wi-Fi 下启动成功就删掉），标记存在且手机走 Wi-Fi 隧道时，空闲释放不再停 runner，状态里 `wifi_start_refused` 为 true；代价是空闲时手机一直处于自动化状态。走 USB 时照常空闲释放。
- 从局域网外访问时用 `iphone-use remote`（见[在任意网络远程控制](#在任意网络远程控制tailscale--cloudflare-tunnel)），或者你自己的带鉴权 HTTPS 反向代理、VPN，绝不要把 runner 的端口暴露出去。daemon 只提供明文 HTTP，识别 `X-Forwarded-Proto`，session cookie 是 `HttpOnly` + `SameSite=Lax`（经 HTTPS 时带 `Secure`）。quick tunnel 的地址是公开的，知道地址的人都能打开登录页，所以密码要够强，不用时关掉（`iphone-use remote cloudflare off`）。
- owner 租约（`X-Phone-Owner`）是协作会话之间的协调机制，不是安全边界。
- 开放访问期间不要停在支付、私聊或 2FA 画面。不用时停掉 LaunchAgent。

### WARP / VPN

WARP 一类 VPN 会切断 runner 依赖的 CoreDevice 隧道。`setup-runner.sh doctor` 能检测到，`/agent/status` 会报 `device_state:"blocked"`、`setup_blocked_on:"warp"`；两者都不会去改你的 VPN，那是操作者的决定，公司电脑需要管理员配 split tunnel。

### CoreDevice 代理诊断

SOCKS 代理即使能连通，也可能影响**新建 Wi-Fi 隧道**。[#313](https://github.com/leeguooooo/iphone-use/issues/313)
记录了 macOS 27.0.1、Xcode 27.0、iOS 27.0.1 的一个案例；当时也刷新了当前用户的
设备服务、通过 USB 启动 runner，因此还不能把原因单独归结为 SOCKS。该案例中，
给手机配置 DIRECT 绕过没有恢复连接。

若 USB 正常、拔线后新读屏失败，操作者可做一次有时间限制的对照：在“系统设置 →
网络 → 各个活动服务 → 详细信息 → 代理”记录原设置，**只关闭 SOCKS**，保留 HTTP/HTTPS；
手机解锁并插线启动现有 runner，拔线后用新读屏、动作后的目标画面核验。对照结束立即
恢复全部原设置，失败时也要恢复，再做一次拔线核验。不要删除配对记录、重启 root
服务或把长期关闭代理当作修复。工具不会自动改代理或 VPN。

`drivable`、`transport` 是缓存观察，不能证明下一次操作或拔线隧道正常。健康探测超过
15 秒后会撤销可操作状态，但不会据此认定 runner 已停、也不会重启它；后续完成的探测
可恢复就绪。code 74 本身不能证明用户漏输密码，也不能证明 Wi-Fi 永远无法启动。
保持手机解锁，有提示时处理；已经授权则检查隧道和 runner 日志。该环境的纯 Wi-Fi
冷启动、隔离其他变量的 SOCKS 对照仍未验证。

[v0.23.0 实机验收](qa/2026-10-26-wifi-bootstrap.md) 按上述诊断执行，未刷新设备服务，恢复 SOCKS 后无线输入仍通过；不代表已确认 SOCKS 唯一根因或纯无线冷启动。


### 恢复缺失配置的命名实例

命名实例丢失 LaunchAgent 后，setup 可从该实例私有的 `runner-product.json`
（schema 1、v3 产品键）恢复目标设备；显式参数和 plist 配置优先，不借用其他
实例或默认手机。记录无效时仍需明确 UDID。缺少 daemon 时，在构建或启动 Runner
前提示带实例名和目标的官方安装器命令，doctor、resume 使用同一恢复方向。
凭据、端口和 LaunchAgent 仍由官方安装器管理。手机不可见时先 USB 连接、解锁，
有提示时完成信任；不可见本身不能证明配对丢失。

## 开发

```bash
cargo build --release --bin iphone-use --bin iphone-use-mcp
./scripts/make-app.sh                  # → ./iPhoneUse.app
./install.sh ./iPhoneUse.app           # 签名、安装、写 LaunchAgent（使用工作树里的 skill）

# 或者不安装直接跑 daemon
IPHONE_USE_RUNNER_URL=http://127.0.0.1:8100 \
IPHONE_USE_RUNNER_MJPEG_URL=http://127.0.0.1:9100 \
IPHONE_USE_HOST=0.0.0.0 IPHONE_USE_PASSWORD=secret ./target/release/iphone-use serve
```

发版：`scripts/release.sh 0.6.8` 升 crate 版本、跑发版门禁测试、推 tag、等 release 构建完成后同步插件市场（`--dry-run` 只预演）。

| 路径 | 内容 |
|---|---|
| `crates/server` | daemon：设备控制（WebDriverAgent 协议）、MJPEG 代理、浏览器 `/control`、agent API |
| `runner/` | 设备 runner：在手机上提供控制接口和 MJPEG 的 XCTest UI 测试包 |
| `crates/mcp` | `iphone-use-mcp`：MCP server、flow 运行器、源客户端、`flow publish` / `report` |
| `crates/core` | 共用的鉴权工具 |
| `web/index.html` | 浏览器客户端（MJPEG + `/control`） |
| `skills/iphone-use` | 安装器随包交付的 agent skill |
| `scripts/`、`deploy/`、`install.sh` | runner 设置、打包、LaunchAgent、桥接快捷指令生成器 |
| `docs/` | 架构、agent API 参考、设备设置常见坑、flow 调研 |

### 路线

- [x] Direct/runner 元素树控制、Unicode 文字、标签点按、手机端截图（iPhone 17 / iOS 27 上有组件级记录，见 [`docs/runner-setup.html`](runner-setup.html)）。
- [x] MCP server；CI 出 release 二进制，一行命令安装。
- [x] 确定性 flow、官方 flow 源，以及 publish / report 两条回路。
- [ ] 记完下面的浏览器整链路真机验收矩阵。
- [ ] 让首次接机、签名续期、休眠 / 重连恢复、多设备选择在产品界面里看得懂。
- [ ] 在真机上逐条重验每个对外宣称的命令。
- [x] iOS 原生 companion App，支持扫码配对（`apps/ios`）。
- [x] 逐请求耗时统计，以及据此做的第一轮提速（按编号点击和等画面稳定都只读一次控件树）。
- [ ] Phase 2 局域网以外的带鉴权设备传输（受控隧道）。
- [ ] 一段 agent 操作手机的演示。

### 真机验收边界

下面各项都在真实 iPhone 上观察到，浏览器这条路径才算验收：

1. Mac 不给 app 任何 macOS 隐私授权，安装并跑 runner setup，runner 持续在线。
2. `/agent/status` 对目标 UDID 报 `backend:"direct"`、`runner:true`、`runner_actionable:true`、`drivable:true`。
3. 另一台设备打开 `/phone` 画面持续更新；停掉 9100 中继后界面报降级 / 离线，而不是装作正常。
4. `/control` 的点按、拖动、长按、滚动、ASCII 和中文各执行一次，都有确认且只落地一次。
5. `/agent/elements`、`/agent/screenshot`、`/agent/input` 走 bearer 鉴权正常，runner 故障时也符合文档；任何命令都不动 Mac 光标。
6. 观察到 `releasing → released → reconnecting → ready`，并覆盖锁屏 / 解锁、USB 重连、Mac 重启、runner 重签重装，多设备 Mac 上目标不串。
7. 在隔离网络里记录手机 IP 是否暴露无鉴权的 `8100/9100`。

## 其他文档

- [`agent-reference.md`](agent-reference.md)（英文）：给 agent 看的参考，也在 `/agent/reference` 提供：状态、HTTP API、动作、flow。
- [`agent-task.md`](agent-task.md)（英文）：`/agent/task`，把一个目标整个交给 daemon，在 Mac 或手机上跑。
- [`testing.zh-CN.md`](testing.zh-CN.md)：可重复运行的测试套件（`iphone-use test`）。
- [`telemetry.md`](telemetry.md)（英文）和 [`privacy.zh-CN.md`](privacy.zh-CN.md)：哪些数据离开 Mac，怎么关。
- [`security/`](security/centralized-scan-review.md)（英文）：2026-10-17 插件目录扫描的复核和由此做的改动。
- 历史记录，不再维护：[`measurements/`](measurements/agent-loop-ab-2026-10-07/README.md)（单次调用 vs 一个批次，2026-10-07）、[`promo/`](promo/README.md)（宣传片，用 v0.17.14 录制）、[`discoverability/`](discoverability/README.md)（搜索和 AI 发现的笔记）。

## 反馈

碰到问题请[开 issue](https://github.com/leeguooooo/iphone-use/issues)。也欢迎 AI agent 来提：随包的 skill 让它在 API 误导自己时（经用户同意）提结构化 issue，flow 的问题则提到[官方源](https://github.com/leeguooooo/iphone-use-flows/issues)。

## 许可证

[PolyForm Shield 1.0.0](../LICENSE)。本项目采用源码可见许可，允许符合条款的非竞争用途、修改和分发；禁止使用本软件提供竞争产品或服务，包括免费竞品。详见[许可范围与第三方声明](../LICENSING.md)。

## 通过互联网回连 Mac（实验性）

同一个已签名的 Runner 支持 USB、局域网直连和外出时手动回连。使用带内嵌守护进程的 Runner，把同版本的 `iphone-use` 与 `iphone-use-mcp` 放在同一目录。Mac 需要保持唤醒，无需 VPS。

1. 使用自己控制且支持 WebSocket 的稳定 HTTPS 域名，避免使用可能被重新分配的临时隧道名。只把 `/t/<32 位小写十六进制字符>` 转到 `http://127.0.0.1:44430`。终止 TLS 的服务可以看到流量、插入操作、伪造响应，也可能在手机退出后继续维持与 Mac 的连接。只使用可信服务，在入口限制升级请求频率并关闭敏感日志。切勿公开本地控制端口 44431。
2. 手机解锁并通过 Apple 设备服务连接后，退出运行中的 Runner。使用独立实例和已安装测试包的完整标识符。

```sh
iphone-use remote --instance remote-mac connect-back pair --url https://phone.example.org --device "$UDID" --bundle-id "$RUNNER_BUNDLE_ID"
iphone-use remote --instance remote-mac connect-back serve
```

3. 保持接收端运行。在解锁的手机上点开 Runner，按提示允许联网。将下面命令配置为 MCP 客户端的 stdio 服务。

```sh
iphone-use remote --instance remote-mac connect-back mcp
```

先用 `phone_status` 检查 `drivable`，再读屏。断线时先检查操作结果，接收端不会重放动作。响应中途截断时，操作结果仍不确定，需要读回确认。接收端支持最多 32 MiB 的有限响应。多段视频流、异常帧或超大响应只取消对应请求。操作超时由调用端决定。

接收端和手机端都核对允许的请求方法和路径。回连可查找应用、读屏、输入及释放控制。登录、账号管理、守护进程配对、保存流程、写入应用笔记、修改主屏布局以及所有计划操作（含启停用的 PATCH）请用直连。回连启动时不运行调度器，每次新配对也有独立的状态目录，旧配对的计划不会恢复执行。撤销连接无法撤回已发给应用的动作。

切换方式前先退出运行中的 Runner。主机带凭据启动时沿用原直连方式。手动会话空闲五分钟后结束。有效的保留请求会延长会话，解除或到期后恢复空闲检查。只有回连的实际操作或读取能延长会话，状态查询、心跳和守护进程内部轮询都不计入。锁屏时重连可能暂时无法读取受保护的配对文件，解锁后可再次读到原配对。公网无法唤醒已退出的 Runner，签名和更新仍走本地安装流程。

### 配对和撤销

- 命令行、内嵌守护进程和 Runner 使用配套版本。每次成功配对都会更换设备配对标识、隧道凭据和 Mac 的 MCP 凭据。重启接收端和 MCP，再打开 Runner。新连接使用派生凭据和一次性随机挑战，只有旧握手记录无法建立新会话。037c3d28 之前的草稿会让 TLS 终止端看到配对密钥，重新配对或撤销前应视为已暴露。升级时请重新配对。Mac 的控制凭据只在本机使用，手机端只接收 `/agent/` 请求，并在本机加入每次启动新生成的控制凭据。
- `paired_snapshot` 清单仅供应用查找。需要更新名称时在本地重新配对，远程刷新只会重读原清单。在 iOS 上使用完整应用标识启动时跳过清单检查，新装应用也可以直接尝试启动。依赖实时 Apple 设备服务的功能仍需本地连接。
- 正常解除配对时，先停止接收端、退出 Runner 并连回本地，再运行 `iphone-use remote --instance remote-mac connect-back forget`。先清空手机配对，再撤销 Mac 配对。手机写入失败会保留 Mac 原配对。同一 Mac 用户的配对和撤销依次执行，清除前核对当前归属。跨 Mac 或跨用户操作请安排好先后，读取归属和写入设备是两次操作。如果写入手机后中断，请重新配对恢复两端一致，或用 `forget --local` 完成 Mac 端撤销。
- 手机丢失或无法连接时，用 `iphone-use remote --instance remote-mac connect-back forget --local` 单独撤销 Mac 配对。运行中的接收端每秒检查一次，发现配对更换或消失就会退出。手机上的副本仍然存在。如果 TLS 入口也失去信任，还需单独关闭入口或路由。取回手机后在本地清除旧配对。
