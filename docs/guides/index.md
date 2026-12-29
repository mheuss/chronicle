# Developer Guides

How the pieces of Chronicle work and how to change them. Start here if you're
new to the codebase.

For the project overview, see the [README](../../README.md).

## Components

| Guide | Crate | What it covers |
|-------|-------|----------------|
| [Storage Engine](storage-engine.md) | `chronicle-storage` | SQLite schema, FTS5 search, file management, retention |
| [Screen Capture](screen-capture.md) | `chronicle-capture` | Display enumeration, SCStream setup, frame delivery |
| [Chronicle Daemon](chronicle-daemon.md) | `chronicle-daemon` | Startup, pipelines, permissions, shutdown, workspace overview |
| [Look-Back Side by Side](lookback-side-by-side.md) | `chronicle-ui` | Which displays share a pane, pane order, a monitor's new id, stand-ins |
| [Setting Up AI Assistants](assistants.md) | `chronicle-ui` | For people who use Chronicle: one-click and by-hand setup, the DEVONthink example, where the token lives, known limits |
