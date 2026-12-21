# teams-mcp

A local MCP server for Microsoft Teams, without a window. Read-only unless you pass `--write`.

It signs in through a browser it starts with its own profile, keeps a local SQLite cache in step
with Teams, and serves that cache to agents over MCP on `127.0.0.1`. No app registration, no
tokens on disk.

> Unofficial, not affiliated with Microsoft. It uses the same web APIs as the Teams web app, which
> can change at any time. Check your organization's policy before using a work account.

## How it works

1. `teams-mcp` starts a Chromium browser (or Firefox) with a profile of its own. The first run
   shows the window so you can sign in to Teams; afterwards the browser runs hidden.
2. A script inside the Teams page hands over a short-lived access token per API. Tokens stay in
   memory. The Microsoft session stays in the browser profile.
3. Rust calls Graph and the Teams chat service itself, listens on the Trouter socket for
   changes, and writes what it reads to the cache.
4. MCP tools read the cache.

## Build

```bash
cargo build --release -p teams-mcp
```

Needs Rust 1.93+ and Chrome, Chromium, Edge, Brave, Firefox or Zen.

## Run

```bash
# everything readable
./target/release/teams-mcp serve --chats all --channels all

# only some conversations (ids as list_chats / list_channels print them)
./target/release/teams-mcp serve --chats "19:abc@thread.v2" --channels none

# browsers that can hold the Teams session, and picking one
./target/release/teams-mcp browsers
./target/release/teams-mcp serve --browser chrome --chats all --channels all

# the bearer token MCP clients send
./target/release/teams-mcp token
```

| Flag | Default | Meaning |
|---|---|---|
| `--port` | `40616` | Loopback port of the MCP server |
| `--chats`, `--channels` | `none` | `all`, `none`, or ids separated by commas |
| `--calendar` | off | `list_meetings`, `find_availability` |
| `--transcripts` | off | `get_transcript` |
| `--write` | off | Agents may write messages and reactions; each one asks in a dialog first (macOS) |
| `--write-direct` | none | Conversation ids, separated by commas, where agents write without the dialog |
| `--browser` | a Chromium browser, else Firefox-based | Name from `teams-mcp browsers` (`chrome`, `zen`) or a path |
| `--data-dir` | user data folder, `teams-mcp` | Cache and token |

The sign-in browser always runs on a profile of its own, so your everyday browser and its
default-browser role are left alone.

Connect a client to `http://127.0.0.1:40616/mcp` with the header `Authorization: Bearer <token>`.

## Tools

Read: `list_chats`, `list_channels`, `read_messages`, `recent_messages`, `search_messages`,
`get_image`, `wait_for_event`, and with their flags `list_meetings`, `find_availability`,
`get_transcript`.

## Writing

Off by default: `write_message` and `add_reaction` exist and refuse.

With `--write`, what an agent writes becomes a draft. A macOS dialog shows where it goes and its
text, with **Discard** and **Send**. Only a click on Send sends it; closing the dialog, Escape, and
ten minutes without an answer discard it. The agent learns the outcome through `wait_for_event`.

```bash
# every message asks first
./target/release/teams-mcp serve --chats all --channels all --write

# the chat with yourself goes out without asking, everything else asks
./target/release/teams-mcp serve --chats all --channels all --write --write-direct 48:notes
```

`--write-direct` names the conversations that skip the dialog. Nothing in them is reviewed, so
keep the list to places where a wrong message costs nothing. There is no switch that turns the
dialog off everywhere.

Not supported yet: images in a message, the quote of the answered message in a chat reply (the
reply is sent as a plain message), `create_meeting`, and the dialog outside macOS.

## Where things are

| What | Where (macOS) |
|---|---|
| Cache, MCP token | `~/Library/Application Support/teams-mcp/cache.sqlite3` |
| Sign-in profile | `~/Library/Application Support/teams-mcp-chrome` |

The cache is not encrypted; it relies on disk encryption. To sign out, stop the server and delete
both.

## Credits

The crates `browser`, `session`, `graph`, `chatsvc`, `core`, `store` and `mcp` come from
[rusty-teams](https://github.com/danieldaeschle/rusty-teams) by Daniel Däschle (MIT), at commit
`d17ad4a`. See `NOTICE.md` for what was changed. `crates/teams-mcp` is new.
