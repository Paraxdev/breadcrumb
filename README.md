# breadcrumb

Git-backed memory and backlog for AI coding agents, a CLI and an MCP server. Personal tool, shared as is.

Install or update, the same line each time ([UPGRADE.md](UPGRADE.md) has a prompt to paste into Claude Code):

```
irm https://raw.githubusercontent.com/Paraxdev/breadcrumb/main/install.ps1 | iex         # Windows
curl -fsSL https://raw.githubusercontent.com/Paraxdev/breadcrumb/main/install.sh | sh    # macOS, Linux
```

From source: `cargo install --path .`, `breadcrumb init`, `claude mcp add --scope user breadcrumb -- breadcrumb mcp`, `breadcrumb hooks install`. Later, `breadcrumb upgrade` pulls and rebuilds the checkout, or fetches the latest release.

Shared repos: `breadcrumb share init` in a repo writes the project's backlog, decisions and gotchas to a committed `.breadcrumb/` folder. Everyone with breadcrumb gets them loaded into their own vault when a session starts there, and what changed is written back when it ends.

Phone: install Tailscale on the PC and the phone, run `tailscale serve --bg 7878` on the PC, then `crumb serve --remote --allow-host <the PC's tailnet name>` and open the login link it prints.

Every CLI command and MCP call is counted in the vault's ignored `.local/usage.log`, without note text, `crumb usage` shows what is used, what fails and what is never used, and a miss several sessions repeat is filed as a judgment.

Secrets: `crumb secret init`, then `crumb secret set blitz/panel-key` in your own terminal (typed twice without echo, or piped with `--stdin`). Agents list names (`crumb secret list`, the MCP `secrets` tool) and run a command with a value through `crumb secret run --env TOKEN=blitz/panel-key -- deploy.sh`, which puts it in the command's environment and replaces it with `***` in the output, there is no way for an agent to print one. The store is one encrypted file at `~/.breadcrumb-secrets/store.json`, outside every vault and repo, the key wrapped by Windows DPAPI (elsewhere a 0600 key file, weaker). `crumb secret init --mode password` asks a password instead (Argon2id), `crumb secret unlock --for 8h` lets runs without a terminal use it for a while. [AGENTS.md](AGENTS.md) has the details.

Agents: read [AGENTS.md](AGENTS.md). MIT licensed.
