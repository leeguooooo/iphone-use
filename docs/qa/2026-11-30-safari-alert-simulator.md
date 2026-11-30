# Safari 弹窗 MCP 模拟器回归

对应 [#471 第 1 项](https://github.com/leeguooooo/iphone-use/issues/471)。生产代码基准为 `d54a57ba`；本次只新增回归工具和验证记录。

12 个 MCP 用例全部通过，当前模拟器环境未复现报告中的关闭失败。两组调用各操作一次，原生日志共 12 次 alert POST，每次 `applied_actions=1`，网页回执各一条，操作后原生 `/alert` 均返回 404。设备和进程清理未报错。[结果摘要与产物哈希](2026-11-30-safari-alert-simulator-result.json)。

| 弹窗与操作 | 网页收到的结果 | `observe=false` | 默认观察 |
|---|---|---|---|
| alert → dismiss | `closed` | 通过 | 通过 |
| confirm → dismiss | `false` | 通过 | 通过 |
| confirm → accept | `true` | 通过 | 通过 |
| prompt → dismiss | `null` | 通过 | 通过 |
| prompt → accept | `seed` | 通过 | 通过 |
| confirm → 当前确认按钮名称 | `true` | 通过 | 通过 |

测试使用远端 Mac 的 Xcode 27.2、iOS 27.2 模拟器（iPhone 17 Pro Max）。每轮创建独立设备，使用本机 HTTP 合成页面触发 `alert`、`confirm` 和 `prompt`，不连接现有手机、模拟器或用户账号。构建出的 daemon、MCP 和无签名 Runner 都参与执行。

## 验证方法

每个用例先只读确认当前弹窗文本，再通过一次 `phone_run_steps` 的 `alert` 步骤操作。返回后同时核对 MCP 结果、原生 `/alert` 已无弹窗、网页 JavaScript 回调的实际值。网页回执逐条写入 `page-events.jsonl`，每个用例必须恰好收到一条，不能只凭按钮请求返回成功判定完成。

六种操作各跑两组：一组显式 `observe=false` 隔离按钮派发，另一组不传 `observe`，覆盖 MCP 默认的操作后观察。原生请求日志还必须恰好有 12 次 alert POST。调用等待超时只继续等待原 pending handle，不重发操作。

输出 `result.json` 记录脚本、Runner、daemon、MCP 和 xctestrun 的 SHA-256，以及设备 UUID、用例结果和清理错误。结束时停止本轮进程，关闭并删除本轮设备，移除临时凭据并清理日志中的临时 token。

## 重跑

在有空闲资源、已安装所需 Xcode／运行时的构建机执行。先构建当前源码的 daemon、MCP 及 Simulator Runner，显式传入其产物；脚本不自动构建、不使用现有设备，输出目录必须尚不存在。

```sh
python3 scripts/test-safari-alert-simulator.py \
  --xctestrun /path/to/Build/Products/Runner.xctestrun \
  --daemon /path/to/iphone-use \
  --mcp /path/to/iphone-use-mcp \
  --runtime com.apple.CoreSimulator.SimRuntime.iOS-27-2 \
  --out /path/to/new-safari-alert-proof
```

## 验收范围

原生对照中，弹窗期间的完整 `/source` 返回过 `foreground_unproven`，未取得可确认 `SFDialogView` 层级的完整 AX 树。此工具依靠原生弹窗读取及网页回执验证操作；它不证明所有 Safari 系统弹窗、权限弹窗、真机命中或实际用户网页都正常。

#471 保持开放。模拟器结果不能替代报告设备上的复现与验收；长文本输入及该 issue 的其他条目，也应分别按各自证据判断。
