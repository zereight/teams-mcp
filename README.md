# teams-mcp

A local MCP server for Microsoft Teams, without a window. Read-only unless you pass `--write`.

It signs in through a browser it starts with its own profile, keeps a local SQLite cache in step
with Teams, and serves that cache to agents over MCP on `127.0.0.1`. No app registration, no
tokens on disk.

> Unofficial, not affiliated with Microsoft. It uses the same web APIs as the Teams web app, which
> can change at any time. Check your organization's policy before using a work account.

## How it works

The short version: a hidden browser keeps you signed in, Rust talks to Teams with tokens borrowed
from that browser, everything it reads lands in a local SQLite cache, and agents only ever talk to
that cache.

### The parts

```mermaid
flowchart LR
    Agent["Agent<br/>(Claude Code, Codex, pi ...)"]

    subgraph Local["Your computer"]
        direction LR
        subgraph Proc["teams-mcp process (Rust)"]
            direction TB
            MCP["MCP server<br/>127.0.0.1:40616/mcp"]
            Policy["Allow-list<br/>--chats / --channels"]
            Sync["Sync engine"]
            Writer["Writer<br/>(only with --write)"]
            Tokens["Access tokens<br/>in memory only"]
        end
        Cache[("cache.sqlite3<br/>messages + FTS5 search")]
        Browser["Hidden browser<br/>own profile, Teams page open"]
        Dialog["macOS dialog<br/>Discard / Send"]
    end

    subgraph MS["Microsoft"]
        direction TB
        Login["login.microsoftonline.com"]
        ChatSvc["Teams chat service<br/>+ Graph"]
        Trouter["Trouter<br/>(WebSocket push)"]
    end

    Agent -- "HTTP + bearer token" --> MCP
    MCP --> Policy --> Cache
    Sync -- "writes" --> Cache
    Browser -- "hands over tokens" --> Tokens
    Browser <-- "sign-in session" --> Login
    Tokens --> Sync
    Sync -- "HTTPS" --> ChatSvc
    Trouter -- "something changed" --> Sync
    MCP -. "draft" .-> Writer
    Writer -.-> Dialog
    Writer -. "send" .-> ChatSvc
```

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

```mermaid
sequenceDiagram
    autonumber
    participant U as You
    participant T as teams-mcp
    participant B as Browser (own profile)
    participant M as Microsoft login

    T->>T: start MCP server on 127.0.0.1
    alt first run (no profile yet)
        T->>B: start with a visible window
        U->>B: sign in to Teams (password, MFA)
        B->>M: sign-in
        M-->>B: session cookies + MSAL token cache
        T->>B: poll every 2 s until Teams is ready
        T->>B: restart hidden (headless)
    else later runs
        T->>B: start hidden (headless)
    end
    T->>B: "give me a token" (see step 2)
    T->>T: sync starts (see step 3)
```

The browser is driven over the DevTools pipe (Chromium on macOS and Linux) or a loopback debug
port (Firefox, Windows). A watchdog restarts it when it hangs or dies and shows the window again
when Microsoft asks for a new sign-in.

### 2. Borrowing a token

There is no app registration and no client secret. The Teams web app already holds tokens in its
MSAL cache; `teams-mcp` runs a small script inside that page to read them.

```mermaid
sequenceDiagram
    autonumber
    participant R as Rust (session)
    participant P as Teams page in the browser
    participant M as login.microsoftonline.com
    participant A as Teams API

    R->>P: run script: acquire(resource, scope)
    alt a fresh access token is in the page's cache
        P-->>R: access token
    else none fresh
        P->>M: refresh-token grant, from inside the page
        M-->>P: new access token
        P-->>R: access token
    end
    R->>R: keep in memory until 2 min before expiry
    R->>A: HTTPS request with the token
    A-->>R: JSON
    Note over R,A: on 401 the token is dropped and step 1 runs again
```

One token per API: the chat service (`ic3.teams.office.com`), Graph (`graph.microsoft.com`),
presence and the Teams middle tier. Tokens are never written to disk; the refresh token never
leaves the browser profile. If every refresh token has expired, the watchdog opens the sign-in
window.

### 3. Keeping the cache in step

Four loops run next to each other (`crates/teams-mcp/src/sync.rs`).

```mermaid
flowchart TD
    Start(["connected to Teams"]) --> Sidebar

    Sidebar["Sidebar loop<br/>list of chats, teams, channels<br/>every 5 minutes"] --> Warm
    Warm["Warm-up, once<br/>the 40 most recently active conversations:<br/>fetch their newest messages"]

    Start --> Realtime
    Realtime["Realtime loop<br/>WebSocket to Trouter<br/>reconnects after 2 s up to 30 s"]
    Realtime -- "new message / edit / thread update<br/>in conversation X" --> Fetch["fetch newer messages of X<br/>from the chat service"]

    Sidebar --> DB[("cache.sqlite3")]
    Warm --> DB
    Fetch --> DB

    DB -- "messages changed" --> Announce["Announce loop<br/>tells waiting agents<br/>(wait_for_event)"]
```

Trouter only says *that* something changed and where; the message itself is then read from the
chat service. That is why the cache holds what Teams pushed or what was recently active, and not
old history nobody opened. `recent_messages` says so in its description.

### 4. An agent reads

```mermaid
sequenceDiagram
    autonumber
    participant G as Agent
    participant S as MCP server
    participant C as cache.sqlite3
    participant A as Teams API

    G->>S: POST /mcp  tools/call recent_messages<br/>Authorization: Bearer TOKEN
    S->>S: Host is loopback? token matches? else 401/403
    S->>S: drop conversations outside --chats / --channels
    S->>C: SQL query (FTS5 for search_messages)
    C-->>S: rows
    S-->>G: messages as JSON
    opt get_image, image not cached yet
        S->>A: download the image
        A-->>S: bytes
        S-->>G: scaled image
    end
```

Reads cost no Teams request, so they are fast and cannot be rate-limited by Microsoft. Images,
the calendar (`--calendar`) and transcripts (`--transcripts`) are the exceptions: they are fetched
when asked for.

### 5. An agent writes (`--write`)

```mermaid
flowchart TD
    Call["Agent calls write_message<br/>or add_reaction"] --> On{"--write given?"}
    On -- no --> Refuse["refused"]
    On -- yes --> Draft["stored as a draft"]
    Draft --> Direct{"conversation listed in<br/>--write-direct?"}
    Direct -- yes --> Send
    Direct -- no --> Dialog["macOS dialog:<br/>To, text, Discard / Send<br/>closes itself after 10 minutes"]
    Dialog -- "Send clicked" --> Send["markdown to Teams HTML,<br/>POST to the chat service"]
    Dialog -- "Discard, Escape,<br/>close, timeout" --> Drop["discarded"]
    Send --> Event["outcome reaches the agent<br/>through wait_for_event"]
    Drop --> Event
```

The dialog is shown by `osascript`. The message text is passed as an argument, never spliced into
the script, so a message cannot change what the dialog does.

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
