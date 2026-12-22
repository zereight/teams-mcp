# teams-mcp

A local MCP server for Microsoft Teams, without a window. Read-only unless you pass `--write`.

It signs in through a browser it starts with its own profile, keeps a local SQLite cache in step
with Teams, and serves that cache to agents over MCP on `127.0.0.1`. No app registration, no
tokens on disk.

> Unofficial, not affiliated with Microsoft. It uses the same web APIs as the Teams web app, which
> can change at any time. Check your organization's policy before using a work account.

## Use it from an agent

Paste this into Claude Code, Codex, Cursor or any coding agent with a shell. It builds the server,
starts it, and connects itself.

```text
Set up teams-mcp (https://github.com/zereight/teams-mcp) on this computer and connect yourself to it.

1. Clone the repository if it is not here yet, then build it:
   cargo build --release -p teams-mcp
   (needs Rust 1.93+ and Chrome, Chromium, Edge, Brave, Firefox or Zen; tell me if one is missing)
2. Start the server so it keeps running after this command returns, with its output in a log file:
   ./target/release/teams-mcp serve --chats all --channels all
   On the first run a browser window opens. Tell me to sign in to Teams there and wait for me.
   Never ask for my password or type it yourself.
3. Check http://127.0.0.1:40616/healthz returns 200.
4. Get the bearer token with `./target/release/teams-mcp token`. Do not print it in the chat.
5. Register the MCP server in your own configuration, for all my projects:
   URL http://127.0.0.1:40616/mcp, header "Authorization: Bearer <token>", transport streamable HTTP.
   Claude Code: claude mcp add --transport http --scope user teams-mcp <URL> --header "Authorization: Bearer <token>"
   Codex CLI:   codex mcp add teams-mcp --url <URL> --bearer-token-env-var TEAMS_MCP_TOKEN
                (and export TEAMS_MCP_TOKEN in my shell profile)
6. Tell me if I have to restart you. Then call list_chats and show me five chat titles as proof.

Leave writing off (no --write) unless I ask for it. Read the README's "Writing" section first if I do.
```

When it is done, the server runs on `127.0.0.1:40616` and your agent has the Teams tools.

<details>
<summary>Or set it up by hand</summary>

**1. Start the server** (see [Build](#build) for the binary)

```bash
./target/release/teams-mcp serve --chats all --channels all
```

The first run opens a browser window: sign in to Teams there. The window closes by itself and
later runs stay hidden. Leave the server running; agents talk to it at
`http://127.0.0.1:40616/mcp`.

**2. Check that it answers**

```bash
curl -s http://127.0.0.1:40616/healthz -o /dev/null -w '%{http_code}\n'   # 200
```

**3. Connect your agent**

`teams-mcp token` prints the bearer token every client has to send.

Claude Code:

```bash
claude mcp add --transport http --scope user teams-mcp http://127.0.0.1:40616/mcp \
  --header "Authorization: Bearer $(./target/release/teams-mcp token)"
```

Codex CLI (reads the token from an environment variable, so export it in your shell profile):

```bash
export TEAMS_MCP_TOKEN="$(./target/release/teams-mcp token)"
codex mcp add teams-mcp --url http://127.0.0.1:40616/mcp --bearer-token-env-var TEAMS_MCP_TOKEN
```

Any other client that speaks streamable HTTP MCP (Cursor, pi, ...) takes the same two values. Most
read a JSON entry like this one:

```json
{
  "mcpServers": {
    "teams-mcp": {
      "url": "http://127.0.0.1:40616/mcp",
      "headers": { "Authorization": "Bearer PASTE_TOKEN_HERE" }
    }
  }
}
```

</details>

### Then ask

- "What did I miss in Teams since yesterday evening? Only what mentions me."
- "Search Teams for the release checklist and summarize the latest thread."
- "Read the last 30 messages of the Platform channel."

The agent picks the tools itself; the ones it will reach for:

| You want | Tool |
|---|---|
| Catch up across everything | `recent_messages` (`since`, `unread_only`) |
| Find a conversation | `list_chats`, `list_channels` |
| Read one conversation | `read_messages` |
| Find a word or phrase | `search_messages` |
| Look at a picture in a message | `get_image` |
| Write or react (needs `--write`) | `write_message`, `add_reaction` |

Good to know:

- The agent sees only the conversations you allowed with `--chats` and `--channels`.
- Answers come from the local cache: recent and active conversations are there, old history
  nobody opened is not.
- Writing is off until you start the server with `--write`, and then every message waits for your
  click in a dialog. See [Writing](#writing).
- `401` means the token is missing or wrong, `403` that the request did not come from this
  computer. A connection error means the server is not running.

## How it works

The short version: a hidden browser keeps you signed in, Rust talks to Teams with tokens borrowed
from that browser, everything it reads lands in a local SQLite cache, and agents only ever talk to
that cache.

### The parts

![The parts of teams-mcp](docs/diagrams/01-parts.png)

| Part | What it does | Code |
|---|---|---|
| Hidden browser | Holds the Microsoft sign-in in a profile of its own. Nothing else. It does not render Teams for anyone and is not scraped. | `crates/browser`, `crates/teams-mcp/src/host.rs` |
| Session | Asks the Teams page for an access token per API and keeps it in memory until it expires. | `crates/session` |
| Sync engine | Calls the Teams chat service and Graph over HTTPS, listens to Trouter, writes to the cache. | `crates/core`, `crates/chatsvc`, `crates/graph`, `crates/teams-mcp/src/sync.rs` |
| Cache | One SQLite file: chats, channels, messages, images, and FTS5 indexes for search. | `crates/store` |
| MCP server | Streamable HTTP on loopback. Checks the bearer token, then the allow-list, then answers from the cache. | `crates/mcp` |
| Writer | With `--write`: turns a draft into a dialog, sends only after **Send**. | `crates/teams-mcp/src/writer.rs` |

### 1. Starting and signing in

The MCP server answers from the cache straight away; sign-in and the first sync follow behind it.

![Starting and signing in](docs/diagrams/02-sign-in.png)

The browser is driven over the DevTools pipe (Chromium on macOS and Linux) or a loopback debug
port (Firefox, Windows). A watchdog restarts it when it hangs or dies and shows the window again
when Microsoft asks for a new sign-in.

### 2. Borrowing a token

There is no app registration and no client secret. The Teams web app already holds tokens in its
MSAL cache; `teams-mcp` runs a small script inside that page to read them.

![Borrowing a token](docs/diagrams/03-token.png)

One token per API: the chat service (`ic3.teams.office.com`), Graph (`graph.microsoft.com`),
presence and the Teams middle tier. Tokens are never written to disk; the refresh token never
leaves the browser profile. If every refresh token has expired, the watchdog opens the sign-in
window.

### 3. Keeping the cache in step

Four loops run next to each other (`crates/teams-mcp/src/sync.rs`).

![Keeping the cache in step](docs/diagrams/04-sync.png)

Trouter only says *that* something changed and where; the message itself is then read from the
chat service. That is why the cache holds what Teams pushed or what was recently active, and not
old history nobody opened. `recent_messages` says so in its description.

### 4. An agent reads

![An agent reads](docs/diagrams/05-read.png)

Reads cost no Teams request, so they are fast and cannot be rate-limited by Microsoft. Images,
the calendar (`--calendar`) and transcripts (`--transcripts`) are the exceptions: they are fetched
when asked for.

### 5. An agent writes (`--write`)

![An agent writes](docs/diagrams/06-write.png)

The dialog is shown by `osascript`. The message text is passed as an argument, never spliced into
the script, so a message cannot change what the dialog does.

The diagrams show the usual path only. Their sources are in `docs/diagrams/*.puml`; render them
with `plantuml -tpng docs/diagrams/0*.puml`.

### What leaves your computer

Only what the Teams web app would send too: requests to Microsoft's sign-in, Teams and Graph
hosts. The MCP server binds to `127.0.0.1`, refuses requests whose `Host` or `Origin` is not
loopback, and compares the bearer token in constant time.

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
