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

打包脚本输出应用包的绝对路径。默认生成发行构建。传入 `debug` 可生成调试构建。可以把应用包复制到“应用程序”，然后双击启动。应用包包含当前构建架构的可执行文件，并使用本机临时签名。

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

## Codex 双栏会话

在任一窗格中运行 `codex`。Atum 会把这个窗格分成两栏。左侧是原来的 PTY，可以继续使用 Codex 的命令、快捷键和审批界面。右侧 Chat 显示该会话的用户消息和 Codex 回复。退出 Codex 后，PTY 自动恢复原宽度。

点击右侧输入框，或按 F6，从 Chat 输入。按 Enter 发送。使用中文输入法时，先确认候选词，再按 Enter 发送。按 Esc 或 F6 返回终端。两侧提交的消息都交给同一个 Codex 进程。每个窗格单独绑定自己的会话，即使两个 Codex 在同一目录运行也是如此。

Codex 在计划模式（`/plan`）下可以调用 `request_user_input` 提问。左侧终端会打开 Codex 的选择框，右侧 Chat 同步显示当前问题和选项。点击任意一侧的选项即可作答。也可以用上下方向键选择，再按 Enter 确认。要用键盘操作右侧 Chat，先按 F6。

一组有多道题时，确认后会显示下一题。要修改先前的选择，可在左侧按左方向键返回上一题。要给答案补充说明，可在左侧选中选项，按 Tab 写备注，再按 Enter 提交。整组答完后，发起提问的 Codex 会收到答案并继续执行。

Chat 保留最近的对话。生成回复时，“终端实况”会显示可识别的当前回复。完整消息到达后会替换这段预览。两侧共享已发送的消息，草稿保留在各自的输入框。左侧正在编辑或等待审批时，右侧会保留待发消息。窗格宽度不足 20 列，或内部高度不足 3 行时，PTY 使用整个窗格。

在 macOS 和 Linux 上，Atum 通过前台 Codex 进程识别会话。使用共享后台时，Atum 通过窗格专属的临时 TUI 事件文件取得消息 ID，再到 Codex 的本地历史记录中匹配会话。窗格关闭时会清理临时目录。在 Windows 上，运行 `atum integration install codex` 可安装会话启动钩子。钩子会提供该窗格的会话 ID 和记录路径。

## 实现

- 后台通过 portable-pty 管理窗格的伪终端，通过 Ghostty VT 解析终端输出。后台还负责智能体检测、持久化、SSH 桥接和插件运行。CLI、命名会话和按行分隔的 JSON API 共享服务端状态。
- src/client/desktop 是原生显示和输入层。GPUI 直接绘制语义帧的单元格、光标和图片。客户端负责布局、命中测试和交互状态。Ratatui 的内存缓冲区用于生成语义网格。
- 原生输入经过与窗格相同的会话事件循环。窗口尺寸变化会更新 PTY。界面默认使用黑白灰。终端程序输出的 ANSI 颜色单独保留。
- 插件清单使用 `atum-plugin.toml`。插件和集成脚本通过 `ATUM_*` 环境变量读取窗格和会话信息。SSH 主机需要安装 Atum。当前源码构建通过重新构建更新。

## 来源

上游来源和授权见项目根目录的 `LICENSE` 和 `NOTICE`。应用包的 `Contents/Resources/licenses` 包含依赖清单和许可证。
