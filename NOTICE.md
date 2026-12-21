# Notice

This repository contains code from [rusty-teams](https://github.com/danieldaeschle/rusty-teams),
Copyright (c) 2026 Daniel Däschle, MIT License (see `LICENSE`), taken at commit `d17ad4a`.

| Path | Origin | Changes |
|---|---|---|
| `crates/browser` | `crates/browser` | Added `Config::with_executable` |
| `crates/chatsvc` | `crates/chatsvc` | `emoticons.tsv` moved from `crates/app/assets` into `crates/chatsvc/assets` |
| `crates/core`, `crates/graph`, `crates/mcp`, `crates/session`, `crates/store` | same paths | none |
| `crates/teams-mcp/src/extras.rs`, `image_scale.rs` | `crates/app-base/src/agent_api` | unit tests removed |
| `crates/teams-mcp/src/source.rs`, `host.rs` | modelled on `crates/app-state/src/agent_api/source.rs` and `crates/app/src/linux_browser.rs` | rewritten without the window |
| `crates/teams-mcp/src/writer.rs` | modelled on `crates/cli/src/chat_commands.rs` (`send`, `react`) | rewritten around a review dialog |
