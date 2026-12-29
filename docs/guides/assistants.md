# Setting Up AI Assistants

This guide is for people who use Chronicle. It shows how to let an AI
assistant read what Chronicle recorded. It also says what to watch out for.

Each assistant you add in Chronicle gets its own token and its own limits. The
limits say how far back it may read and whether it may read screen text or
transcripts. They also say whether it may read while the Mac is locked. The
assistant reaches Chronicle through a small helper inside the app,
`/Applications/Chronicle.app/Contents/MacOS/chronicle-mcp`. The helper offers
two read-only tools, `search` and `read_around`.

To add an assistant, open Chronicle's Settings, go to the Assistants tab, and
click Add Assistant. Pick a name and the limits, then approve with Touch ID or
your password. Chronicle then shows the hand-over step. The token can be handed
over only once. Finish this step before you close the sheet.

## One-click setup for Claude Desktop and Claude Code

The hand-over step has two buttons, Set Up Claude Desktop and Set Up Claude
Code. Each one writes the new assistant into that app's settings for you.

**Claude Desktop.** Quit Claude Desktop first. Chronicle won't change its
settings while it runs. Click Set Up Claude Desktop, then open Claude Desktop.
Chronicle adds an entry named `chronicle` to the app's server list. It rewrites
the settings file. The file's layout and key order may change. Your other
settings keep their values.
Use Chronicle from a regular chat. A cloud Code session can't start a program
on your Mac. That is why Claude Desktop shows `chronicle` grayed out there.

**Claude Code.** Click Set Up Claude Code. Chronicle runs Claude Code's own
`claude mcp add-json` command to add the `chronicle` server for your user. The
token goes in on standard input, never on the command line. Claude Code starts
Chronicle's helper only in a folder you have trusted.

**Supported versions.** One-click setup needs Claude Code 2.1.358 or later.
It was checked with Claude Desktop 20.3155.2. For an older Claude Code, use
Copy Token and the steps below.

**The name `chronicle` is Chronicle's.** Setup replaces a `chronicle` entry in
Claude Desktop. It also replaces one set for your user in Claude Code. A
`chronicle` entry in a Claude Code project stays. It wins in that project's
folder. If you already have a server called `chronicle` for something else,
rename it first.

**What the row shows.** After setup, the assistant's row in the Assistants tab
says which apps it is set up in. If an app loses Chronicle's settings, the row
says so and shows Set Up Again. Set Up Again removes the assistant, with its
Claude Desktop and Claude Code settings. Then it opens Add with the same name
and limits.

**Removing an assistant.** Remove takes the assistant off Chronicle's list.
Its token stops working right away. Chronicle also takes its entry out of
Claude Desktop and Claude Code. Quit Claude Desktop first. Otherwise its
entry stays.

### Removing a leftover entry by hand

If Chronicle says an app may still list the assistant, remove the entry
yourself.

- **Claude Desktop:** quit it. Open
  `~/Library/Application Support/Claude/claude_desktop_config.json` in a text
  editor. Delete the `chronicle` entry under `mcpServers`, and save.
- **Claude Code:** run `claude mcp remove chronicle --scope user`.

## Set up other assistants by hand

For any other assistant, click Copy Token in the hand-over step. The token
stays on the clipboard for up to 1 minute. Then Chronicle clears it. Quitting
Chronicle clears it too, so paste it first. Paste it into the assistant's
settings as the value of `CHRONICLE_ASSIST_TOKEN`.

Every assistant needs the same three things:

- the command, `/Applications/Chronicle.app/Contents/MacOS/chronicle-mcp`
- no arguments
- the variable `CHRONICLE_ASSIST_TOKEN`, set to the token

The shapes below come from each project's own docs, read on 2026-12-29. The
docs carry no version number. The source file is named instead. Check them
if your version behaves differently.

### Codex

Codex reads `~/.codex/config.toml`. Add a table for Chronicle. (Source: the
`[mcp_servers.<name>]` schema in `codex-rs/config/src/mcp_types.rs` in the
openai/codex repository.)

```toml
[mcp_servers.chronicle]
command = "/Applications/Chronicle.app/Contents/MacOS/chronicle-mcp"
args = []

[mcp_servers.chronicle.env]
CHRONICLE_ASSIST_TOKEN = "paste the token here"
```

### VS Code

GitHub Copilot in VS Code reads `~/.copilot/mcp-config.json` for servers you
use in every workspace. If you set `COPILOT_HOME`, the file is
`$COPILOT_HOME/mcp-config.json`. (Source:
`docs/agents/reference/mcp-configuration.md` in the microsoft/vscode-docs
repository. It calls the older `servers` format in `.vscode/mcp.json`
deprecated.)

```json
{
  "mcpServers": {
    "chronicle": {
      "type": "stdio",
      "command": "/Applications/Chronicle.app/Contents/MacOS/chronicle-mcp",
      "args": [],
      "tools": ["*"],
      "env": { "CHRONICLE_ASSIST_TOKEN": "paste the token here" }
    }
  }
}
```

### Cursor

Cursor reads `~/.cursor/mcp.json` for servers you use in every project.
(Source: the Global Configuration part of Cursor's MCP page,
cursor.com/docs/mcp.)

```json
{
  "mcpServers": {
    "chronicle": {
      "command": "/Applications/Chronicle.app/Contents/MacOS/chronicle-mcp",
      "args": [],
      "env": { "CHRONICLE_ASSIST_TOKEN": "paste the token here" }
    }
  }
}
```

If the file already has an `mcpServers` object, add the `chronicle` entry
inside it. Don't replace the other servers.

## Example: from a Chronicle search to a DEVONthink note

This example uses Claude Desktop with DEVONthink's own MCP server set up too.
The meeting below is made up.

1. Add an assistant in Chronicle with Transcripts on and "How far back" set to
   7 days. Click Set Up Claude Desktop, then open Claude Desktop.
2. Ask Claude: "Search Chronicle for what was said about the budget review
   this week, and read around the best match."
3. Claude calls Chronicle's `search`, then `read_around`. It gets back the
   transcript lines and the screen text from that time.
4. Ask Claude: "Write a short summary of that meeting as a new note in my
   DEVONthink inbox."
5. Claude calls DEVONthink's tool to make the note. Claude Desktop asks you to
   allow it. Read what it is about to write, then click Allow.

**Don't pick "Always allow" for DEVONthink's tools that write.** Chronicle
hands Claude text it captured from your screen and your meetings. Some of that
text came from other people, such as a web page, an email or a shared
document. Text like that can try to steer the assistant into doing something
you didn't ask for. Approving each write yourself keeps you in charge of what
gets saved.

## Where the token lives

- Claude Desktop keeps the token in plain text in its settings file.
- Claude Code keeps it in plain text in its own settings file. Claude Code
  also keeps older copies of that file in `~/.claude/backups/`. Removing the
  assistant doesn't clear those copies.
- Any assistant you set up by hand keeps it wherever its settings live.

Another program running as you can read those files. So treat each token like
a password. A stolen token can read only what that assistant's limits allow.
It stops working as soon as you remove the assistant in Chronicle.

## Claude Code and `CLAUDE_CONFIG_DIR`

Claude Code moves its settings file when the `CLAUDE_CONFIG_DIR` variable is
set. Chronicle follows that variable only when Chronicle itself was started
with it. If you set it only in your shell, Chronicle looks in the default place.
In that case, set Claude Code up by hand with Copy Token, or run
`claude mcp add-json` yourself.

## Known limits

- **One reply holds about 4,500 tokens.** A screen with more text than that
  comes back marked `text_cut`. Asking again with fewer minutes returns the
  same cut text. The assistant can't read such a screen in full.
- **Recent speech may be missing.** Chronicle saves speech in pieces about 30
  seconds long. Speech from about the last 30 seconds may not be there yet.
  A `read_around` reply says so when that may be the case. A `search` reply
  doesn't.
- **The server name is fixed.** Chronicle's setup uses the name `chronicle`.
- **Each assistant has a daily cap.** An assistant can read only so many
  tokens a day. Once it reaches that, its reads stop until the next day.
