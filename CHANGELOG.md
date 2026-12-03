# Atum 更新记录

## [Unreleased]

- Antigravity CLI（`agy`）支持双栏 Chat。可以在当前窗格收发文字和图片，查看回复和思考状态。
- Codex 和 Claude Code 的 Chat 支持发送图片。桌面和终端均可预览待发附件、已发送的图片和智能体返回的图片。
- Claude Code 窗格支持双栏对话。可在终端或 Chat 回答 `AskUserQuestion`，包括单选、多选和自定义答案。
- Codex 提问时，终端和 Chat 同步显示选项。可从任意一侧作答，答案会返回发起提问的 Codex 会话。
- 窗格运行 Codex 时自动显示 PTY 和 Codex Chat。两个视图共享同一会话，退出 Codex 后恢复完整终端。
- 命令行、插件清单和集成脚本统一使用 `atum`。环境变量统一使用 `ATUM_` 前缀。
