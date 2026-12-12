# 两台 iPhone 仅装商店版的能力边界

核对日期：2026-11-30。对应 [#452](https://github.com/leeguooooo/iphone-use/issues/452)。

当前代码不能完成“两台手机仅从 App Store 安装、直接配对、查看屏幕并跨 App 点按／滑动／输入”的整套流程。现有配对连接的是已准备好的 iphone-use 服务；本机独立控制仍需电脑完成首次安装和配对。不能把开发者包的运行结果当成商店双机验收。

公开 API 已能支持屏幕采集。iOS 27 的 ScreenCaptureKit 新增手机端能力，Apple 示例通过系统选择器选择整屏或本 App 内容，再启动采集。较早系统可以评估 ReplayKit 广播扩展。接入这些 API 后还需实现传输、配对和会话结束；当前 App 没有这条双机观看链路。[ScreenCaptureKit 官方示例](https://developer.apple.com/documentation/screencapturekit/capturing-screen-content-on-ios)、[ReplayKit 采样处理器](https://developer.apple.com/documentation/replaykit/rpbroadcastsamplehandler)。

| 场景 | 本次核对结论 | 当前项目状态 |
|---|---|---|
| 被控端同意后共享屏幕 | 有公开采集 API；实际可见内容受系统和来源 App 限制 | 双机传输、授权和停止流程尚未实现、未验收 |
| 对 Phone Use 自己拥有的界面或网页执行约定操作 | 可在本 App 的业务逻辑内实现；权限范围不覆盖其他 App | 现有内置浏览器能力需按各自验收记录判断 |
| 切换到其他 App 后接收远程触控、滑动、输入 | 本次文档和 SDK 核对未找到可用于商店分发的公开输入接口 | 不能承诺纯商店双机控制；保留为未解决需求 |
| 通过电脑准备的 XCTest／本机控制包 | 项目已有实现，首次准备仍依赖电脑和开发者运行环境 | 不满足本 issue 的分发及首次使用条件 |
| 使用 FaceTime 自带远程控制 | Apple 提供系统级流程，双方确认后可操作，任一方可结束 | 由系统提供；未证明第三方 App 能接管或自动发起该控制会话 |

采集权限本身不授予其他 App 的输入权限。Apple 的 FaceTime 文档说明了系统远控、联系人和系统版本等条件；不能据此推断第三方 App 拥有相同接口。[FaceTime 官方说明](https://support.apple.com/guide/iphone/request-give-remote-control-a-facetime-call-iph5d70f34a3/ios)。

本次还核对了 Xcode 27.2 的 iPhoneOS 27.2 SDK 中 ScreenCaptureKit 公开头文件：采集选择器和流接口标有 iOS 27 可用，未发现跨 App 输入入口。这是核对范围内的工程判断，不是 Apple 对未来 API 的承诺，也不是 App Review 批准。商店包必须遵守公开 API、后台用途和录屏知情同意要求；现有私有 XCTest／AX 路径不能作为公开接口依据。[App Review Guidelines 2.5.1、2.5.4、2.5.14](https://developer.apple.com/app-store/review/guidelines/#software-requirements)。

若开发仅观看模式，配对前须标明“仅共享屏幕，不能远程点按、滑动或输入其他 App”，会话中只提供观看和指引。被控端主动打开系统采集选择器，明确选择共享对象和接收方；停止采集、结束连接或撤回授权后，发送端必须停止传帧，接收端清除画面及会话凭据。第三方 App 可隐藏敏感内容，不能把黑屏或被遮挡画面解释为网络故障。[敏感内容保护](https://developer.apple.com/documentation/swiftui/protecting-sensitive-content-when-screen-sharing)。

本 issue 保持开放。完成验收需两台仅安装目标商店版本的真机，记录版本与系统、双方发起和拒绝／同意、切到其他 App 后的可见画面、真实输入是否落到目标 App，以及被控端随时结束后连接和画面确实失效。现场不能依赖已准备的 Runner、电脑托管或开发者包。公开跨 App 输入接口未建立前，不能用仅观看功能替代完整控制需求并关闭 issue。

## 2026-12-01 更新：看屏 + 指引已实现

leo 选定的方向：两台手机只装 Phone Use Remote，一台共享屏幕，另一台看屏并发指引；真正代操作交给 FaceTime 的系统远程控制，App 只做引导。实现见 `apps/ios/README.md` 的「Screen sharing between two phones」。

- 采集用 ReplayKit 广播上传扩展（iOS 15 起都能用，切到其他 App 后继续采集），没有用 iOS 27 的 ScreenCaptureKit。
- 传输复用中继现有的 `/t/<id>` 隧道协议，中继不用改也不用重新部署。画面和指引端到端加密，密钥只在邀请二维码里。
- 同意分两步：被看的一方先在 App 里同意具体某个请求，再在系统弹窗里开始直播。系统状态栏、控制中心、App 里、看屏一方都能随时结束，结束后看屏一方清掉画面。
- 指引（文字、点画面指位置）列在共享一方的共享页上。广播扩展发出的通知 iOS 不显示：iOS 27 上实测，打开「设置 › 通知 › 屏幕共享 › 允许通知」后也一样。所以不靠通知。

2026-12-01 真机验证：iPhone 13（iOS 27.0）开发包共享，iPhone 17 模拟器看屏，走默认中继。以下都通过：同意、跨 App 实时画面、文字和位置指引、看屏一方退出、共享一方从 App 和系统弹窗结束。

横屏复验使用同一台 iPhone 13 共享离线四色测试页，iPhone 17 模拟器观看。共享端依次切换左右横屏和竖屏，观看端四角颜色、标签均与共享端一致。点右上色块中心，共享端收到 `📍 75%, 25%`。

还没做的：两台装商店版的真机验收（要等上架），以及跨 App 输入（公开 API 仍然没有）。
