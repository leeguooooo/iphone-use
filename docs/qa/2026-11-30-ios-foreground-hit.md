# iOS 前台命中接口修复

原生前台证明选错了接口：`accessibilityElementForElementAtPoint:error:` 在当前 `XCAXClient_iOS` 中只是 macOS 专用断言存根。异常被捕获后，分布式命中一直没有有效票数，导致已显示的 App 仍被判为前台未证明。[验证摘要](2026-11-30-ios-foreground-hit-result.json)。

改为经过 ABI 检查的 `hitTestElement:withPoint:error:`。iOS 实现通过远端 `requestElementAtPoint:reply:` 查询坐标归属，不使用其首个对象参数。三点一致的快速路径、九点多数票、活跃候选 PID 绑定、未知结果拒绝及请求内缓存失效规则均保留。没有退回按活跃列表顺序选 App，也没有绕过 `foreground_unproven`。

静态依据为 Xcode 27.2 的 iPhoneOS `XCUIAutomation` arm64 实现：前者位于 `0x9bf0`，只调用断言处理；后者位于 `0x5700`，其回调转发远端点命中请求。SDK 文件 SHA-256 为 `b5ff9f289d944b5b189e36efb5965fefda414a0c3076ef7c28b599cdbc1c0186`。这些是 SDK 静态观察；实际可用性由下面的 UIKit／MCP 运行验证。

## 已完成的运行验证

环境为 Xcode 27.2／iOS 27.2，输入对照使用独立 iPhone 15 模拟器，Safari 对照使用独立 iPhone 17 Pro Max 模拟器。

修复前，独立 UIKit 回执确认测试 App 已显示，但 `/wda/activeAppInfo` 未返回相同身份，输入验收在发送文本前停止。修复后，原生接口返回的 bundle 与 PID 都匹配独立启动和进程验证，原有 MCP 输入验收完整通过：

- 500 个中文字符经 MCP → daemon → 原生键盘写入，使用两次安全续传；独立 UIKit 全文 SHA-256 匹配。
- 已消费 token 的再次调用被拒绝，字段内容保持一致。
- 从中间光标替换字面 Unicode（含 WebDriver 私用码及 emoji）后全文哈希匹配，Return 事件为零。
- 其他字段保持原值，测试 fixture、实例及模拟器清理通过。

Safari 的 12 项 MCP 弹窗用例也通过。首次弹窗显示时，可选只读 source 诊断返回 HTTP 200、完整覆盖和匹配弹窗的 Safari PID，确实包含 `SFDialogView` 与 `SFDialogViewMessageText`。这补上了先前记录中因前台未证明而缺失的 AX 层级证据；并未取得物理机证据。

前台选择 74 项、前台来源保护 30 项、输入绑定 96 项和受检派发 5 项检查通过。模拟器 Runner 及无签名 iPhoneOS Runner 编译通过。负向测试把 macOS 专用方法设为不可调用，并覆盖只有该方法存在、iOS 方法缺失及 CGPoint ABI 不匹配的情况，避免再次把不存在的 iOS 行为模拟成成功。

这不等于 #471 的多行输入或报告真机已验收。#475 的真实 WeType PiP、#455 的实际锁屏覆盖及 Duo 场景仍需各自设备验证；所有相关 issue 保持开放。实体设备验收未完成。
