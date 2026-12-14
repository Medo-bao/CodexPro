# CodexPro 1.0.0

在 Windows 版 Codex 的输入框下方显示一行用量信息。打开本地编程会话后，状态栏会随会话切换，窗口变窄时自动缩短标签。

**[下载 CodexPro.exe · Windows x64](https://github.com/Medo-bao/CodexPro/releases/download/v1.0.0/CodexPro.exe)**　·　[版本说明](https://github.com/Medo-bao/CodexPro/releases/tag/v1.0.0)

CodexPro 是独立的第三方工具，与 OpenAI 无隶属关系。程序使用与 ChatGPT 相同的图标，Windows 文件属性中的产品名称为 CodexPro。本版本未签名。

![模拟会话中的用量状态栏](docs/statusbar-dark.png)

<details>
<summary>查看浅色窄窗口示例</summary>

<img src="docs/statusbar-light.png" alt="浅色主题窄窗口中的五项读数" width="320">

两张示例均使用模拟数据。
</details>

## 开始使用

1. 确认已安装 Windows 应用包版 Codex，系统中可能显示为 **ChatGPT**。保存工作并等当前任务结束，从系统托盘完全退出客户端。
2. 下载并运行 `CodexPro.exe`。第一次启动时，选择「是」会安装到 `%LOCALAPPDATA%\CodexPro`，并在桌面和开始菜单创建「Codex」快捷方式。选择「否」可直接免安装运行。两种选择都只询问一次。
3. 打开一个本地编程会话。鼠标悬停在读数上可查看明细。以后从新快捷方式或下载的 EXE 启动即可。已有同名入口时，新快捷方式会命名为「Codex（用量状态栏）」。

**连接方式**　普通启动会在本机回环地址 `127.0.0.1` 开启临时调试端口。本机其他程序也可能通过该端口访问客户端，仅在可信的电脑上使用。完全退出客户端才会关闭端口。CodexPro 不修改官方应用包、账号配置或模型请求，不需要额外的 API Key。

**管理员模式**　仅在确实需要时以管理员身份运行 CodexPro。它会尝试通过已注册的应用执行别名以同等权限启动 ChatGPT，并使用私有管道。已运行的普通权限窗口不会被强制关闭或提升权限。

## 读数含义

| 指标 | 计算方式 |
| --- | --- |
| tok/s | 同轮相邻用量记录中，输出增量之和除以有效间隔之和。至少需要两次采样，可能包含工具调用与等待时间。 |
| 首 Token | 使用任务完成记录的 `time_to_first_token_ms`。本轮尚未结束时显示上一已完成轮次，并在悬停提示中注明。 |
| 缓存命中 | 本轮缓存输入量除以输入总量。优先读取 `turn_token_usage`，缺失时按有效调用去重汇总。找不到轮次边界时标为单次缓存。 |
| 累计 | 当前会话的 `thread_token_usage.total_tokens`，缺失时用 `total_token_usage.total_tokens`。缓存输入已计入，不重复相加。该数字不代表费用。 |
| 圆环 | 最近一次调用使用的 Token 数除以模型上下文容量。新一轮首次调用前保留上次读数。 |

数据来自当前用户的 `CODEX_HOME` 或 `%USERPROFILE%\.codex`。程序只读查询本地索引，初次读取会话记录末尾最多 8 MiB，随后增量读取。数据不足时显示 `--`。状态栏不会额外调用模型。

## 恢复与移除

- 首页、设置页、无法唯一识别会话的页面以及已有 Codex++ 同类状态栏的页面不会重复显示。官方应用更新可能影响兼容性。
- 隐藏到托盘后辅助进程保持运行。页面重载或短时失联会自动重连，重试间隔最长 5 秒。普通模式下若辅助进程意外退出，再次双击「Codex」可尝试接回已核实的原窗口。
- 如果第一次启动时系统已运行其他实例，请在任务完成后从托盘完全退出客户端，再打开 CodexPro。连接事件写入 `%TEMP%\CodexPro-status.log`，不记录会话内容、标识、端口或用量。日志达到 128 KiB 后停止写入。
- 在下载目录打开 PowerShell，按需运行下表命令。卸载前请完全退出 ChatGPT，并使用安装目录外的 EXE。程序会保留被改指的快捷方式和官方应用数据。

| 命令 | 作用 |
| --- | --- |
| `.\CodexPro.exe --launch` | 启动，与双击相同 |
| `.\CodexPro.exe --install` | 首次跳过安装后补建快捷方式 |
| `.\CodexPro.exe --stop` | 移除状态栏并保留客户端。管理员模式会保留管道，再以管理员身份打开即可恢复 |
| `.\CodexPro.exe --uninstall` | 移除安装和快捷方式，或重置首次启动提示 |

## 从源码构建

使用 Windows x64、Rust MSVC 工具链、Visual Studio C++ 构建工具与 Windows SDK。测试需要安装官方应用和 Chrome，使用普通权限终端执行。

```powershell
cargo build --release --locked
cargo test --release --locked
```

成品位于 `target\release\CodexPro.exe`。隔离测试使用临时浏览器资料和模拟会话，覆盖状态栏、跨会话切换、用量解析、断线重连、私有管道、快捷方式与卸载。非默认 Chrome 路径可用 `CODEXPRO_TEST_CHROME` 指定。仅显式设置 `CODEXPRO_CHECK_LOCAL_THREAD` 时才额外只读检查对应的本地会话。
