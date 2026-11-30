# AX 请求超时与恢复的模拟器对照

[#463](https://github.com/leeguooooo/iphone-use/issues/463) 的原生等待已有可验证的缩短：在合成 App 主线程暂停 15 秒的对照中，默认配置的快照等待约 14.820 秒；配置 5 秒 AX IPC timeout 后，约 5.007 秒返回 `kAXErrorIPCTimeout`。随后主屏 AX 读取约 8 毫秒完成，当时原 App 还未结束暂停。[原始对照、正常操作结果及产物／源码哈希](2026-11-30-ax-timeout-result.json)。

这是 Xcode 27.2／iOS 27.2 模拟器的一次受控故障对照，不是实际视频、地图或购物 App 的性能统计，也不代表真机验收通过。

| 配置 | 对故障 App 的快照 | 主屏读取 | 故障 App 在恢复读取时是否已结束暂停 |
|---|---|---|---|
| 默认，客户端时限值 60 秒 | 约 14.820 秒，等到 App 恢复才成功 | 约 18 毫秒 | 是 |
| 5 秒，远端确认且客户端值匹配 | 约 5.007 秒，明确返回 AX IPC 超时 | 约 8 毫秒 | 否 |

原 App 的独立文件回执确认暂停发生在主线程，PID 与 Runner 预先绑定的测试 App 一致。控制器收到暂停开始回执后才允许一次快照请求，不重发请求。两组均执行一次 Home，再直接读取 SpringBoard。基准没有产生至少 8 秒等待、5 秒配置未确认、故障未触发或恢复读取过慢，均不能判为通过。

## 改动与边界

Runner 启动时配置进程内 XCTest AX IPC timeout，分别核对远端 setter 确认和客户端值。缺少符号、ABI 不匹配、远端拒绝、异常和非有限值都不能冒充配置成功。原生 `/status.capabilities.axTimeout` 保留配置结果。

`kAXErrorIPCTimeout` 不再触发更低深度的重试，也不进入 XCUI 全量回退。已有的遍历预算仍负责停止后续子树扩展。daemon 收到明确的原生 AX／工作预算超时后立即返回 `runner_source_timeout`，不排队第二次查询、alert／health 探测、session 重建或 Runner 重启，不把慢 App 标成整个 Runner 故障。

这会结束 AX 请求的等待，不会强制终止目标 App 的主线程代码。5 秒也不是整个 `phone_elements` 命令的墙钟上限；排队、前台判定和 XCTest transport wrapper 仍有开销。旧运行时若不支持配置，状态会保留未确认信息，不能假定已经获得同样上限。

静态定位使用 Xcode 27.2 随附 `XCUIAutomation` 的 arm64 实现：同步快照通过 AX IPC 时限加固定开销的 Future 等待，导出的 `_XCTAXIPCTimeout`／`_XCTSetAXIPCTimeout` 与远端 `_setAXTimeout:error:` 可用于设置。SDK 文件 SHA-256 为 `b5ff9f289d944b5b189e36efb5965fefda414a0c3076ef7c28b599cdbc1c0186`；REA Mach-O 标识证据为 `ev_5d2f66e5932be86437af5b77ffe8fded6a46992170c3b878c0e7e30b3561152b`。调用关系另由 LLVM 反汇编观察；静态证据本身不证明运行效果，效果来自上述故障对照。

## 回归与重跑

相同 Runner 二进制以启动配置正常运行 daemon／MCP 的 12 项 Safari 弹窗回归，显式 `observe=false` 与默认观察均通过，原生派发数为 12。运行状态确认远端已接受 5 秒配置，客户端值也为 5。两项模拟器测试清理均无错误。

构建机上先生成当前源码的 Simulator Runner，再运行：

```sh
python3 scripts/test-ax-timeout-simulator.py \
  --xctestrun /path/to/Build/Products/Runner.xctestrun \
  --runtime com.apple.CoreSimulator.SimRuntime.iOS-27-2 \
  --out /path/to/new-ax-timeout-proof
```

脚本仅创建、操作和删除自己的模拟器，输出目录须尚不存在。测试方法在真机和未提供专用 run ID 时跳过。原始 `result.json` 保存 Runner、fixture、脚本及 recipe 的哈希，`XCTest.xcresult` 记录执行情况。

原生配置的 11 项 ABI／状态用例、13 项遍历覆盖用例、9 项 source 路由用例，以及服务端回归分别验证负向路径和不追加工作。#463 保持开放，仍需在报告的真机重型页面上验证首次失败、切换到轻页面后的恢复、USB／Wi-Fi 两种传输及旧运行时兼容性。
