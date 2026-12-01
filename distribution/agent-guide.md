# Atum agent guide

Atum is a terminal multiplexer. A background server owns the PTYs. The desktop client and terminal client connect to the same server. Detaching a client keeps pane processes running.

## Run Atum

Build the macOS desktop app with `./scripts/package-macos.sh` from the repository root. Launch the resulting Atum.app. Use `atum --terminal` for a terminal client. The [README](../README.md) lists the prerequisites and default controls.

## Work with a session

- A session owns workspaces. A workspace contains tabs. Each tab has one or more panes.
- Run `atum workspace list`, `atum tab list`, or `atum pane list` to inspect the session. Use the returned pane ID in pane commands.
- Run `atum session attach work` to open a named session.
- Press Ctrl+B, then v, to split a pane. Press Ctrl+B, then q, to detach.
- Run `atum agent list` to check agent states. Use `atum agent explain <target> --json` to inspect a classification.
- Run `atum integration status` to inspect agent integrations.
- From inside a pane, use `atum --skill` for CLI automation instructions. Use `atum api schema --json` for the socket API.
- Run `atum --default-config` for configuration options. Run `atum server reload-config` to apply edits.
- Use `atum status` to check the local runtime. Use `atum --terminal --remote HOST` to attach to a host with Atum installed.
