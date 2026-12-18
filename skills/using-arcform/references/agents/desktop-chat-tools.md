# A desktop chat app

A desktop chat app, such as Claude Desktop, has no local shell on the user's machine. It reaches local `arc` through the MCP tools, so follow the MCP column of each skill and never the `arc ...` commands. The environment check's "With only the server's tools" column is the one that applies.

## Built-in cloud containers, web fetch and browser tools

Some desktop chat apps also expose a built-in cloud bash container (such as `/home/claude`), web fetch or a browser connector. Do not use those to fetch, parse or analyse tabular data or run one-off Python or shell scripts:

- **Prefer local `arc` MCP from the start.** `arc mcp` runs on the user's machine and writes the Protocol folder directly onto local disk so the user can re-run it, commit it and open it in Brightfield. Work done in an ephemeral cloud container leaves no local Protocol behind.
- **Local network access beats sandboxed egress.** Cloud containers often block outbound requests to public APIs or dataset hosts. Never give up when a cloud container or web fetch cannot reach a URL: create the Protocol with `protocol_create`, record an `http_fetch` step through `operator_record` (or a raw SQL URL load through `sql_record`) and run `protocol_run`, which fetches directly over the user's local network.

## Loading the skills

There is no plugin to install. Claude Desktop takes each skill as a ZIP of its folder, uploaded through its skills settings. Run `arc skills install --target <folder>` to write this arc's skills into a folder of your choosing, then zip each skill folder there (start with `using-arcform`) and upload it: from that folder, `zip -r using-arcform.zip using-arcform -x '*/.arc-skill'`. Leave out the `.arc-skill` marker, as that command does: it tells `arc skills install` the folder is its own to replace, which means nothing to an uploaded copy. `arc skills list` prints the skills this arc carries and the version each was written for. Upload the skills again after upgrading arc.

## Connecting `arc mcp`

Add the server to the app's MCP configuration. For Claude Desktop, open Settings, then Developer, then Edit Config, which opens `claude_desktop_config.json` (on macOS, in `~/Library/Application Support/Claude/`):

```json
{
  "mcpServers": {
    "arc": {
      "command": "/Users/you/.local/bin/arc",
      "args": ["mcp"],
      "env": {
        "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
      }
    }
  }
}
```

Quit and reopen the app to start the server. A desktop app does not inherit your shell's `PATH`, so give `arc` by its absolute path (`which arc` prints it) and a `PATH` that holds `duckdb`, `finetype` and `uv`.

## Tool names

| The skills write | In a desktop chat app |
| --- | --- |
| `sql_query`, and every other arc tool | The same tool, listed under the `arc` server |
| An `arc ...` command | Not available: use the matching tool from the skill's verb table, or ask the user to run the command |
| "Load `references/...`" | Read the reference from the uploaded skill |
