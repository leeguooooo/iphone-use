# 长文本与多行输入的 MCP 模拟器验收

[#471 第 2 项](https://github.com/leeguooooo/iphone-use/issues/471) 的五项合成输入验收通过。环境为 Xcode 27.2／iOS 27.2 的独立 iPhone 15 模拟器，使用当前原生 Runner、daemon 与 MCP，UITextField／UITextView 自行保存全文哈希、字符数和事件回执。[结果及产物哈希](2026-11-30-multiline-input-result.json)。

| 用例 | 实际结果 |
|---|---|
| 500 个中文字符 | 全文哈希一致，实际使用两次安全续传，已消费 token 再次调用被拒绝 |
| 中间光标替换字面 Unicode／emoji | 全文哈希一致，未触发 UITextField Return |
| 单行框输入换行，`clear=true` | `newline_requires_multiline_field`，`outcome:not_sent`、`retry_safe:true`，原文保留，Return 为零 |
| 20,001 字符请求，`clear=true` | `invalid_text_request`，明确说明 20,000 scalars 上限，派发前拒绝，原文保留 |
| UITextView 多行输入 | 336 scalars／348 UTF-16 单元／12 个 LF，全文哈希一致，实际使用一次安全续传；原单行框及其他字段未变 |

每个续传边界都先核对独立 UIKit 状态；只有已确认前缀、零不确定字符和有效的一次性 token 才继续。没有重发整个文本。多行焦点通过绑定 run ID、PID 和序号的独立 fixture 命令准备，实际文本经 Native 键盘路径输入。工具没有放宽前台进程证明或直接给控件赋入被测文本。

fixture 增加默认隐藏的 UITextView；原有六个控制项及默认输入用例保持原样。新焦点命令的 48 项实际 fixture 处理器检查通过，包括外来身份拒绝、API 拒绝保留、实际回执及重复命令不重放；输入判定 14 项、probe manifest 7 项检查通过。MCP 进程已退出、fixture 已卸载、独立模拟器已删除，清理无错误。

在专用构建机上准备匹配源码的 Runner 和同目录 `iphone-use`／`iphone-use-mcp` 二进制后运行：

```sh
python3 scripts/run-collect-simulator.py --probe mcp-multiline \
  --daemon /path/to/bin/iphone-use --mcp /path/to/bin/iphone-use-mcp \
  --runner-source /path/to/runner \
  --xctestrun /path/to/Build/Products/Runner.xctestrun \
  --runtime com.apple.CoreSimulator.SimRuntime.iOS-27-2 \
  --out /path/to/new-multiline-proof
```

本次没有修改生产输入逻辑。结果覆盖合成 UIKit 控件和 LF 换行，不覆盖 CRLF、任意 WKWebView、第三方输入法、实际登录页面或真机。#471 保持开放，报告设备和真实 App 验收仍未完成。
