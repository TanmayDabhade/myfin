# Aperture MCP server

`aperture --mcp` runs the desktop app's binary as a Model Context Protocol server over stdio, with no window. Claude Code, Claude Desktop, Codex, Cursor, VS Code, Gemini CLI, Windsurf, Zed and any other MCP client can then research with the user's local Aperture data.

## Connect

Settings → Connect AI shows the exact setup for every client on the computer it runs on. From a terminal, `aperture --mcp-config` prints all of them, and `aperture --mcp-config codex` (or `claude-code`, `claude-desktop`, `cursor`, `vscode`, `gemini`, `windsurf`, `zed`, `other`) prints one. On a Mac with the app in Applications:

| Client | Setup |
|---|---|
| Claude Code | `claude mcp add --scope user aperture -- "/Applications/Aperture.app/Contents/MacOS/aperture" --mcp` |
| Claude Desktop | `~/Library/Application Support/Claude/claude_desktop_config.json`: `{ "mcpServers": { "aperture": { "command": "/Applications/Aperture.app/Contents/MacOS/aperture", "args": ["--mcp"] } } }` |
| Codex (CLI, IDE, app) | `~/.codex/config.toml`: see below |
| Cursor | `~/.cursor/mcp.json`: same `mcpServers` block as Claude Desktop |
| VS Code | `code --add-mcp '{"name":"aperture","type":"stdio","command":"/Applications/Aperture.app/Contents/MacOS/aperture","args":["--mcp"]}'` |
| Gemini CLI | `~/.gemini/settings.json`: `mcpServers` block, with `"timeout": 600000` |
| Windsurf | `~/.codeium/windsurf/mcp_config.json`: `mcpServers` block |
| Zed | `settings.json`: `"context_servers": { "aperture": { "source": "custom", "command": "…", "args": ["--mcp"] } }` |

Codex:

```toml
[mcp_servers.aperture]
command = "/Applications/Aperture.app/Contents/MacOS/aperture"
args = ["--mcp"]
startup_timeout_sec = 20
tool_timeout_sec = 600   # Codex's default is 60 s; programs that download on free plans can take longer
```

## Remote access: claude.ai, ChatGPT, Claude mobile

Web and mobile apps can only reach an HTTPS address; they can't start a program on your computer. Settings → Remote access turns on the same server over Streamable HTTP:

1. Install `cloudflared` once (`brew install cloudflared` on a Mac, `winget install --id Cloudflare.cloudflared` on Windows). Aperture starts a free Cloudflare quick tunnel; no Cloudflare account is needed.
2. Click **Turn on**. Settings shows the connector URL (`https://<random>.trycloudflare.com/mcp`).
3. **Claude** (web, desktop or mobile): Settings → Connectors → Add custom connector → paste the URL → Connect. **ChatGPT**: Settings → Apps & Connectors → Advanced → Developer mode, then Create → paste the URL, authentication OAuth.
4. The sign-in page asks for an access code. Click **Get code** in Settings and enter it. The app is connected.

Quick-tunnel addresses change every time remote access starts. For a fixed address, run your own tunnel (a named Cloudflare tunnel, Tailscale Funnel, ngrok) to the local address Settings shows, and enter its URL under "Use my own tunnel".

Without the window: `aperture --mcp-remote [--port N] [--public-url https://…] [--no-tunnel] [--tools core]` prints the URL and an access code and runs until Ctrl-C. `aperture --mcp-remote-code` prints a new code.

How it's protected:

- The server listens on 127.0.0.1 only; the tunnel is the one way in, and it's off by default and stops when Aperture quits.
- Every MCP request needs an OAuth 2.1 access token. Aperture is its own authorization server: protected-resource metadata (RFC 9728), authorization-server metadata (RFC 8414) with `iss` in responses (RFC 9207), dynamic client registration (RFC 7591), PKCE S256 only, and form-encoded token requests.
- Clients can register only Claude's (`https://claude.ai/api/mcp/auth_callback`, `https://claude.com/…`) and ChatGPT's (`https://chatgpt.com/connector_platform_oauth_redirect`, `https://chatgpt.com/connector/oauth/…`) callbacks, or loopback for local clients. A request with any other redirect gets an error page, never a redirect.
- Each connection is approved with an access code made on demand in Aperture (Get code). A code lasts 10 minutes, works once, and is thrown away after five wrong tries, so guessing gets nowhere and nobody can lock you out. With no code outstanding nothing can be approved, which stops a sign-in link from someone else's Claude or ChatGPT account being completed with a standing secret.
- The sign-in page names where access goes (Claude, ChatGPT or a program on this computer) from the registered redirect, not the name the app gave itself, and warns not to continue from a link someone sent.
- The app and a separate `aperture --mcp-remote` share `mcp-remote.json` and re-read it when it changes, so signing out anywhere signs out everywhere.
- Access tokens last an hour, refresh tokens 30 days and rotate on each use. Only SHA-256 hashes are stored, in `mcp-remote.json` (owner-only). Settings → Sign out all ends every session and voids any code.
- The sign-in page sends a strict Content-Security-Policy and can't be framed.
- The tools are the same read-only set with the same sandbox and limits. Whatever a tool returns goes to the AI app you connected, as with any connector.

`--data <folder>` (or `APERTURE_DATA_DIR`) points at a different data folder. By default it's the app's own: `~/Library/Application Support/com.aperture.desktop` on macOS, `%APPDATA%\com.aperture.desktop` on Windows and `~/.local/share/com.aperture.desktop` on Linux.

## Design: code execution instead of one tool per fact

The server has three core tools:

| Tool | What it does |
|---|---|
| `aperture_run` | Runs a JavaScript program (QuickJS) against the `ap` API and returns only what the program returns |
| `aperture_sql` | Runs one read-only SQLite query and returns a compact tab-separated table |
| `aperture_docs` | Returns the reference (`api`, `data`, `providers`, `examples`) or the live `schema` and `inventory` |

The model loads, joins and filters data inside its program, and only the small result comes back into the conversation. A program that scans all 6,000 NVDA 13F holders (2.4 MB) and ten stocks' five-year price histories (1.3 MB) returns about 3 KB. The tool list and server instructions are small (about 3 KB in total), and the long reference is read only when it's needed. This follows the "code execution with MCP" pattern ([Anthropic](https://www.anthropic.com/engineering/code-execution-with-mcp), [Cloudflare Code Mode](https://blog.cloudflare.com/code-mode/)).

### Quick tools

Eight more tools answer common questions in one call with no code. They're for quick questions and for clients whose models don't write programs well (smaller local models, some IDE agents). Each is a built-in program in `recipes.js` that runs through the same sandbox and `ap` API as `aperture_run`, so it has the same limits and safety.

| Tool | Returns |
|---|---|
| `aperture_stock` | One-stock brief: price, 1m/3m/1y/YTD returns, volatility, Sharpe, drawdown, RSI, distance from the 200-day average, beta and correlation to SPY; Finnhub ratios; 13F holder trend and top holders; recent filings; implied-volatility history; gs-quant results; the user's notes |
| `aperture_compare` | Up to 25 tickers side by side over a window, against a benchmark, with a correlation matrix |
| `aperture_holders` | 13F holders of a stock: trend, top holders, biggest buyers and sellers, put/call holder counts |
| `aperture_fund` | A 13F manager's portfolio and biggest moves, found by name or CIK |
| `aperture_filings` | Recent SEC filings, optionally searching the newest matching filing's text and returning the passages |
| `aperture_portfolio` | The paper account marked to the last close: cost basis, P&L, weights, cash; volatility, Sharpe, beta, 1-day 95% VaR, drawdown, correlation |
| `aperture_macro` | FRED: rates, 2s10s, CPI, unemployment, VIX, oil and high-yield spreads, with previous and year-ago values |
| `aperture_search` | Stocks and ETFs worldwide by ticker or name |

`--tools core` (or `APERTURE_MCP_TOOLS=core`) serves only the three core tools, for the smallest tool list.

All tools carry `readOnlyHint` annotations, and their input schemas avoid type arrays so Gemini and OpenAI-style function calling accept them.

### Prompts

`research` (one stock), `portfolio`, `compare`, `fund`, `filing-risks` (a 10-K's risk factors) and `macro` show up as slash commands in clients that support MCP prompts.

`ap` exposes:

- the workspace (loaded prices, paper accounts, notes, cached provider datasets)
- 13F holders and fund portfolios, paired quarter over quarter with a status for each position (new, added, reduced, unchanged, exited, not yet filed)
- SEC filings and full filing text
- the listing directory
- recorded option-volatility history
- gs-quant results, Quant Lab records and the market map
- downloads through the user's keys
- news and readable web pages
- statistics helpers: returns, volatility, correlation, beta, drawdown, SMA/EMA, RSI, Sharpe, Sortino, CAGR, quantiles, z-scores

The `api` doc topic is the reference.

## Safety

- **Read-only data access.** The SQL connection sets `query_only` and installs an authorizer that refuses `ATTACH`, `DETACH`, `load_extension` and every `PRAGMA` except schema-reading ones. Only one statement runs per query.
- **No host access from scripts.** QuickJS runs without `std` or `os` modules, timers or `fetch`. The only way out is the `ap` bridge.
- **Limits on every call.** Each run gets its own runtime with a 512 MB memory cap, a stack cap and a deadline (default 120 s, at most 600 s). A client's `notifications/cancelled` stops it. Results are capped (default 24,000 characters) with a note telling the model to return less.
- **Shared budgets.** Downloads go through `src-tauri/src/fetch.rs`, the same code the desktop app uses, so the cache and the free-plan request log in `aperture.sqlite` are shared between the app and the server.
- **No orders, no settings changes, no keys.** Nothing places orders or changes settings. Keys are read from `credentials.json` and never returned; `ap.status()` reports only which providers are configured.
- **No synthetic data.** `workspace.assets`, the app's demo prices, are never served as market data.
- **Untrusted web content.** News and web pages are marked as untrusted third-party text. Programs can read private data, so outbound web access is narrowed to stop it being sent out after a prompt injection: news queries are at most 80 characters of plain words, and `ap.readPage` opens only URLs that `ap.news` returned.
- **Logging.** One line per call goes to `mcp.log` in the data folder (started over past 1 MB).

## Code

`src-tauri/src/mcp/`:

| File | Contents |
|---|---|
| `mod.rs` | Protocol loop and tool dispatch |
| `store.rs` | Data folder and read-only SQL |
| `api.rs` | The `ap` functions |
| `sandbox.rs` | QuickJS runtime |
| `prelude.js` | The JavaScript side of `ap` and the helpers |
| `docs.rs` | Instructions, tool descriptions and reference pages |
| `recipes.js` | The quick tools' programs |
| `clients.rs` | Setup for each MCP client (Settings and `--mcp-config`) |
| `remote.rs` | Remote access: Streamable HTTP, sign-in pages, OAuth metadata, the Cloudflare quick tunnel, `--mcp-remote` |
| `oauth.rs` | The authorization server: registration, access codes, PKCE, tokens |

Tests run with `cargo test --no-default-features --lib mcp`.
