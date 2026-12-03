# Atum

Atum 是用 Rust 实现的桌面终端复用器。默认启动 GPUI 原生窗口。后台服务管理工作区、标签页、窗格和 PTY。关闭窗口后，进程继续运行。再次启动 Atum 即可重连。

## 在 macOS 上运行

准备 Rust stable、Xcode、Metal 工具链和 Zig 0.16.0。打包时还需要 Python 3。首次构建需要联网获取锁定的依赖。Zig 可以放在 PATH 中，也可以通过环境变量 ZIG 指定可执行文件。

```sh
cargo run --locked --bin atum
```

在仓库根目录执行以下命令，即可生成 Finder 能打开的应用包。

```sh
./scripts/package-macos.sh
```

打包脚本输出应用包的绝对路径。两个版本可以同时放入“应用程序”，分别启动。应用包包含当前构建架构的可执行文件，并使用本机临时签名。

| 版本 | 打包命令 | 应用包 | Bundle ID |
| --- | --- | --- | --- |
| 正式版 | `./scripts/package-macos.sh` | `Atum.app` | `dev.atum.desktop` |
| 调试版 | `./scripts/package-macos.sh debug` | `Dtum.app` | `dev.atum.desktop.debug` |

应用内的命令行程序位于 `Atum.app/Contents/MacOS/atum`。若已将应用安装到“应用程序”，可以运行以下命令。

```sh
/Applications/Atum.app/Contents/MacOS/atum workspace list
```

## 基本操作

- 点击标签栏的加号，新建标签页。点击侧栏底部的 menu 查看可用动作与快捷键。
- 默认先按 Ctrl+B，再按小写 v 向右分割窗格。按 Ctrl+B 再按小写 q 分离窗口。
- 鼠标可以切换窗格、拖动分隔线、选择文本和滚动。macOS 可以用 Cmd+V 粘贴。
- 在终端运行 `atum --terminal` 可连接同一个后台服务。运行 `atum --terminal --remote HOST` 可通过 SSH 连接远端。将 `HOST` 替换为可登录的 SSH 主机。
- 打开命名会话可使用 atum session attach work。每个会话有独立的服务器与快照。
- 调试构建在 XDG_CONFIG_HOME 下使用 atum-dev 目录，发布构建使用 atum。CLI 和图形窗口连接同一套本地 API。

如需指定本地套接字，设置 `ATUM_SOCKET_PATH` 即可覆盖 JSON API 路径。客户端路径会自动派生。例如 `/tmp/atum.sock` 对应 `/tmp/atum-client.sock`。只需指定客户端路径时，可单独设置 `ATUM_CLIENT_SOCKET_PATH`。使用 `--session` 指定会话时，会话路径优先。

以下命令假设 `atum` 在 PATH 中。窗格 ID 取自 `pane list`。

```sh
atum workspace list
atum tab list
atum pane list
atum pane split w1:p1 --direction right
atum pane read w1:p1 --source visible
atum agent list
atum worktree --help
atum machine --help
atum plugin --help
atum api schema --json
```

## 从命令行运行后台 Agent

`atum agent run` 可以在指定目录启动 Codex、Claude Code 或 agy。Agent 就绪后，命令输出一行 JSON 并退出。关闭调用它的终端后，会话继续运行。整个过程无需打开 Atum 窗口或选择窗格。

```sh
atum agent run --agent agy --cwd ./project --effort high
atum agent run --agent claude --cwd ./project --model sonnet --effort high "检查当前改动"
```

成功回执包含 `ok: true` 和 `session_id`。拿到 Agent 原生会话 ID 后，回执也包含 `agent_session_id`。后续命令使用 Atum 的 `session_id`。以下示例用 `jq` 保存该 ID。

```sh
id=$(atum agent run --agent codex --cwd . | jq -er '.session_id')
atum agent send "$id" "解释这个项目的入口"
atum agent status "$id"
```

`send` 在消息提交后返回。`status` 返回 `state` 和 `last_reply`。处理消息时状态为 `working`，需要人工处理时为 `blocked`。第一条完整回复到达前，`last_reply` 为 `null`。运行或发送失败时，命令输出包含 `error.code` 和 `error.message` 的 JSON，并返回非零退出码。收到 `busy` 时，等待当前任务完成后再发送。

用 `--file` 添加本地文件。重复传入该参数可以发送多个文件。路径相对于运行 Atum 命令时的目录解析。

`agent options` 返回模型菜单 `models`、权限菜单 `permission_modes` 和当前模型的思考程度菜单 `effort_levels`。每个菜单的 `options` 列出原生选项。将所选项的 `value` 传给 `agent set`，每次更改一项。切换模型后，请重新查询该模型支持的档位。思考程度只读时，`effort_levels` 为 `null`，`effort_read_only_reason` 会说明原因。

```sh
atum agent send "$id" --file "./资料/接口说明.md" --file ./example.json "对照这两个文件检查接口"
atum agent options "$id"
atum agent set "$id" --model "$model"
atum agent options "$id"
atum agent set "$id" --effort "$effort"
atum agent set "$id" --permission-mode "$mode"
```

启动时可同时传入 `--file`、`--model`、`--effort` 和 `--permission-mode`。Atum 在提交首条消息前应用设置。agy 的思考程度在运行中只读。要指定档位，请在 `agent run --agent agy` 时传入 `--effort`。

遇到原生授权请求时，`agent status` 的 `approval` 包含操作说明、请求标识 `token` 和选项列表。选定允许或拒绝后，把该选项的 `value` 与本次请求标识一起提交。

```sh
atum agent approve "$id" --request "$token" --choice "$value"
```

若启动时选择的权限模式需要原生二次确认，`run` 返回会话 ID、`state: "blocked"` 和 `prompt_submitted: false`。答复审批后，用 `send` 发送首条消息及附件。任务完成后，用 `atum agent stop "$id"` 停止会话。

`status` 的 `model`、`effort` 和 `permission_mode` 是当前会话已报告的值。原生会话尚未报告某项设置时，该字段为 `null`。

省略 `--cwd` 时使用当前目录。省略 `--model` 时使用 Agent 自身的配置。正式版和调试版分别管理各自的会话。

## 从 Rust 或 FFI 宿主接入 Agent

UI 工程可用 Cargo 直接依赖本仓库的 `atum` 包，并在自己的 FFI 层调用 `atum::agent`。本机路径依赖和 Git 依赖都支持。构建需要本项目使用的 Rust、Zig 和系统依赖。

```toml
[dependencies]
atum = { git = "https://github.com/xiexufeng-tech/Atum.git" }
```

```rust
use atum::agent::{AgentClient, Provider, RunOptions};

fn send(atum_executable: &std::path::Path, cwd: &std::path::Path)
    -> Result<atum::agent::AgentSession, atum::agent::Error>
{
    let client = AgentClient::new(atum_executable);
    let run = client.run(RunOptions::new(Provider::Codex, cwd))?;
    run.session.send("解释这个项目的入口", vec![])?;
    Ok(run.session)
}
```

- **宿主与线程。** 传入同版本、同构建配置（Debug 或 Release）的 Atum 可执行文件绝对路径。库在启动托管后台时使用它。所有接口都是阻塞调用，请在 UI 工作线程使用。FFI 桥负责保存和释放 Rust 句柄，并将拥有所有权的结果转成目标语言的数据。释放句柄后，后台会话继续运行。
- **会话控制。** `list_sessions()` 枚举当前本机服务里的窗格 Agent 和本机托管会话。`snapshot()` 返回当前消息、提问、审批和能力。`send` 支持文本和本机附件。`answer` 使用问题 ID。`options`、`set`、`approve` 保留原生菜单和审批令牌。窗格中的 Agent 切换对话后，需重新获取句柄。`stop` 仅用于托管会话。
- **订阅。** `subscribe()` 捕获初始快照。`next_event()` 等待下一次更新。`poll()` 执行一次本地查询，便于工作线程在两次调用之间响应取消。更新可能合并；收到 `Gap` 后用下一次 `Resynced` 提供的完整快照刷新界面。每次返回的 `Error` 包含可供程序判断的 `code` 和展示用的 `message`。例如，`draft_present` 表示原生输入框有草稿，`approval_required` 表示需要处理审批，`stale_binding` 表示需要重新获取会话句柄。
- **历史。** `session.history(None, 50)` 读取最近 50 条。将 `next_cursor` 传入下一次调用可读更早的消息。每页按时间正序排列。Agent 退出后，可从 `client.history_sessions()` 获取本机已索引的原始会话，再调用 `client.history(...)`。源记录删除后返回 `history_unavailable`，游标失效时返回 `cursor_expired`。桌面和终端 Chat 向上滚动到顶部可加载更早记录，回到底部恢复实时视图。

运行 `cargo run --example agent_chat -- /absolute/path/to/atum` 可列出会话。再传入工作目录、提示词和可选附件路径，会启动 Codex、发送消息并显示状态更新。示例退出后可用现有 CLI 继续操作会话。[完整示例](examples/agent_chat.rs)

## 智能体双栏会话

在 Atum 窗格中运行 `codex`、`claude` 或 `agy`（Antigravity CLI）。左侧终端保留智能体的原生界面。右侧 Chat 显示这个会话的用户消息和智能体回复。退出智能体后，终端恢复原宽度。桌面和 `atum --terminal` 都支持双栏。

首次启动 agy 时，请在左侧终端完成登录和工作区确认。看到 `>` 输入提示后，就可以从右侧 Antigravity Chat 发送消息。处理中会显示动态的“正在思考…”提示。

点击右侧输入框或按 F6 可以输入消息。按 Enter 发送。使用中文输入法时，先确认候选词，再按 Enter 发送。按 Esc 或 F6 返回左侧终端。左右两侧共用当前窗格的智能体进程。若左侧还有草稿或正在等待审批，Chat 会保留待发消息。两个窗格即使在同一目录工作，也各自绑定自己的会话。

**文件附件。** 点击桌面 Chat 输入框的「＋」可选择多个文件。发送前可以检查文件名、大小或图片预览，也可以逐个移除。普通文件以副本发送到 Agent 所在主机，保留原文件名。远端 Agent 也能读取所选副本。每条消息最多附带 4 个文件，合计不超过 16 MiB。PNG、JPEG、WebP、GIF 和 BMP 作为原生图片发送。agy 只收图片时需要附带文字。

在 `atum --terminal` 中按 F6 聚焦 Chat。使用「＋」输入文件路径，也可以拖入文件或粘贴绝对路径。Ctrl+V 可以添加剪贴板中的图片。输入框为空时，按退格键移除最后一个附件。

**模型、权限和思考程度。** Agent 就绪后，Chat 会自动读取当前会话的三项设置，首条消息发送前即可查看。如果原生输入框里有草稿，Chat 会等输入框清空再查询缺失项。尚未确认的值显示为「未确认」。在终端 Chat 中，F7 打开模型菜单，F8 打开权限菜单。思考程度控件显示当前档位。支持切换时，点击控件或按 F9 可查看当前模型的可选档位。切换思考程度只影响当前会话。切换模型时，如果 Agent 同时更新新会话的默认模型，菜单会标出作用范围。遇到逐次审批时，Chat 显示原生请求与选项。可在 Chat 或左侧终端完成审批。

如果 Chat 提示「请更新并重启后台」，表示当前后台未提供思考程度切换能力。重新打开窗口会连接原来的后台。更新后台后，当前会话支持的设置才可以切换。

**Claude Code 提问。** Claude Code 调用 `AskUserQuestion` 时，左右两侧会显示同一道题。点击任意一侧的选项即可作答。多选题可以逐项勾选或取消，再选择提交。若出现复核页，确认答案后选择 `Submit answers`。Claude Code 收到整组答案后会继续对话。选择自定义选项可以输入自己的答案。

**Antigravity 提问。** agy 调用 `ask_question` 时，可在 Chat 中选择单项、勾选多项或填写自定义答案。

**Codex 提问。** Codex 在计划模式（`/plan`）下可以调用 `request_user_input`。点击任意一侧的选项即可作答。也可以用上下方向键选择，再按 Enter 确认。要用键盘操作右侧 Chat，先按 F6。一组有多道题时，确认后会显示下一题。在左侧按左方向键可以返回上一题。要补充说明，在左侧选中选项，按 Tab 写备注，再按 Enter 提交。

Chat 首先显示最近的对话。本机有原始记录时，可向上翻阅历史。生成回复时，“终端实况”会显示可识别的当前回复。完整消息到达后会替换这段预览。窗格宽度不足 20 列，或内部高度不足 3 行时，终端使用整个窗格。

Atum 通过前台进程识别智能体。Claude Code 会话使用该进程登记的会话 ID 来匹配本地对话记录。使用共享后台的 Codex 会话在 macOS 和 Linux 上通过窗格专属的临时 TUI 事件文件匹配。窗格关闭时会清理临时目录。在 macOS 和 Linux 上，Atum 可通过 agy 前台进程持有的会话锁识别当前对话。需要安装会话钩子时，运行 `atum integration install agy`、`atum integration install claude` 或 `atum integration install codex`，然后重启对应智能体。钩子向 Atum 提供当前窗格的会话信息。

## 实现

- 后台通过 portable-pty 管理窗格的伪终端，通过 Ghostty VT 解析终端输出。后台还负责智能体检测、持久化、SSH 桥接和插件运行。CLI、命名会话和按行分隔的 JSON API 共享服务端状态。
- src/client/desktop 是原生显示和输入层。GPUI 直接绘制语义帧的单元格、光标和图片。客户端负责布局、命中测试和交互状态。Ratatui 的内存缓冲区用于生成语义网格。
- 原生输入经过与窗格相同的会话事件循环。窗口尺寸变化会更新 PTY。界面默认使用黑白灰。终端程序输出的 ANSI 颜色单独保留。
- 插件清单使用 `atum-plugin.toml`。插件和集成脚本通过 `ATUM_*` 环境变量读取窗格和会话信息。SSH 主机需要安装 Atum。当前源码构建通过重新构建更新。

## 来源

上游来源和授权见项目根目录的 `LICENSE` 和 `NOTICE`。应用包的 `Contents/Resources/licenses` 包含依赖清单和许可证。
