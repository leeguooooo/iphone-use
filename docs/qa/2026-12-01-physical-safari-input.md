# iPhone 13：Safari 前台识别与长文本输入

iPhone 13（iPhone14,5，iOS 27.0）实测通过：候选 Runner 能读取 Safari 的网页输入框，MCP 经两次安全续传写入 500 个「字」，网页独立上报的完整值与预期相同。结果见 [JSON](2026-12-01-physical-safari-input-result.json)。

## 修复的故障

基线 `c628ff33` 在这台真机上打开 Safari 后，`/source` 连续返回 `409 foreground_unproven`。屏幕命中的是 WebContent EnhancedSecurity 进程，`activeApplications` 列出的却是 Safari 主进程。原有 PID 投票因此无法选出应用；回到主屏幕后可正常读树。

诊断快照证实，深度 40 的 Safari 树包含被命中的 **同一个 AX 元素**。修复仅在直接 PID 投票没有多数、且存在未知 PID 的命中时检查这种归属。每个命中必须以精确 AX 身份出现在唯一候选根树中，才能计给宿主应用；不根据 WebKit 进程名、候选列表顺序或“只有一个应用”作推断。最后仍须九个屏幕采样点中至少五票一致。

归属检查最多读取四个候选根，每根最多遍历 512 个节点，深度上限 40。缺失、达到上限、归属不唯一或超出检查预算都会保留拒绝。1.5 秒预算在快照调用和节点遍历之间检查；单次同步 AX 调用仍受 Runner 的 5 秒 AX 超时约束，不代表整条命令有 1.5 秒硬截止。

## 验证

- 原生前台选择测试 115 项通过，包含跨进程命中、重复宿主、身份不匹配、缺失快照、节点／深度／候选上限与超时停止。
- 读树保护 30 项、输入绑定 96 项通过。
- `robot` 上 Xcode 27.2 无签名 iOS 编译通过；签名、安装和真机运行在连接手机的 Mac 上完成。没有复制签名凭据到远程机器。
- 真机 `/status` 确认 AX 超时请求为 5 秒，远端已确认，客户端读回一致。
- 真机测试经 source-built MCP → 候选 daemon → Native Runner 完成。网页在每次 input 事件中上报值和单调序号；序号防止并发 HTTP 回执乱序覆盖新值。每个续传边界都检查网页中的完整前缀，出现不确定发送或前缀不符即停止。
- 本次边界为 200／400／500 字，最终 UTF-8 SHA-256 为 `c43a1b625b24cab8ef3f948d824e24c9268e260a03dde211618e22fa190b4f40`。测试结束已收到 Home 和释放租约的确认。

复跑须先准备明确授权的真机和独立候选 daemon，再调用脚本；脚本不会构建、签名、安装或恢复 Runner。`--host-address` 是手机能访问的这台 Mac 的地址。脚本只服务一次性合成测试页，不使用真实账号或密码。

```sh
python3 scripts/test-safari-input-physical.py \
  --udid '<selected-physical-udid>' \
  --daemon-url 'http://127.0.0.1:<candidate-port>' \
  --daemon '<source-built-iphone-use>' \
  --mcp '<source-built-iphone-use-mcp>' \
  --host-address '<reachable-mac-ip>' \
  --bridge-source runner/IPhoneUseRunner/IPhoneUseRunnerUITests/IPURBridge.m \
  --base-revision '<base-commit>' --out '<new-result-directory>'
```

结果记录 Native bridge、daemon、MCP 和脚本的哈希。候选源代码基于 `c628ff33`，本次 Native bridge 哈希为 `2dd8fae22c171aad307ed4b8e03c3fef4a4aa13b880668c709b4fa72ce46c504`，已与远程实际编译输入核对。

## 补充真机验收

同一 Runner、daemon 和 MCP 候选构建还完成了两组检查：

- Safari 网页弹窗 12 项全部通过：`alert` 关闭、`confirm` 接受／取消、`prompt` 接受／取消，以及按实际按钮名称选择。分别测试 `observe:false` 和省略 `observe` 的 MCP 默认行为。每次先核对合成弹窗文本，再仅发送一次操作；网页回调确认返回值，之后原生 `/alert` 返回 404。见 [弹窗结果](2026-12-01-physical-safari-alert-result.json) 和 `scripts/test-safari-alert-physical.py`。脚本需要明确的真机 UDID、候选 daemon／Runner 地址及本次 Runner 启动令牌文件；不会打印令牌。
- HTML textarea 写入 314 个 Unicode 字符（326 个 UTF-16 单元），共 12 行、11 个换行和 12 个 emoji。经过一次安全续传，网页独立确认完整值一致。见 [多行结果](2026-12-01-physical-safari-multiline-result.json)。复跑时给输入脚本增加 `--multiline`。

两组脚本结束均收到了 Home 和释放租约的确认。普通输入的首次结果对应提交 `10289c05` 中的脚本版本；后续脚本增加了多行模式，结果各自保存所运行版本的哈希。

## 证据范围

这是 iPhone 13 的 Safari 普通单行网页输入实测。它尚不能证明原 BicCamera WKWebView 密码表单、WeType PiP、Duo 折叠屏或游戏菜单已验收，也不代表发布版已更新。#471 的其余真机场景、#475 和相关硬件问题仍保持开放。
