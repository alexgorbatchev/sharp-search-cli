`sharp-search` is a standalone Rust CLI and MCP server that searches the web and fetches web pages as clean Markdown without a headless browser or API keys.

# What It Does

- **Multi-engine web search:** Queries DuckDuckGo, Yahoo, Mojeek, and Wikipedia concurrently and merges results with reciprocal rank fusion, or queries an explicit SearXNG instance when configured.
- **Markdown page fetching:** Converts HTML (including React streaming SSR segments) into readable Markdown while stripping navigation, scripts, styles, and boilerplate.
- **Browser TLS emulation and fallback retries:** Sends requests with Safari's TLS and HTTP/2 fingerprint and optionally retries blocked or sparse pages as link-preview agents.
- **Sandboxed JavaScript navigation:** Runs inline page scripts inside a memory- and time-bounded QuickJS sandbox with no filesystem, process, or network access to follow script-driven redirects and form submissions.
- **SSRF protection:** Resolves DNS before connecting, rejects non-public IP addresses across redirects, and pins each connection to the validated IP.
- **MCP server:** Exposes `search` and `fetch` tools over stdio or localhost-restricted Streamable HTTP with an in-memory LRU chunk cache.

# How It Works

- Run `sharp-search search <QUERY>` to query search engines and print ranked titles, URLs, and snippets.
- Run `sharp-search fetch <URL>` to download a page, follow safe redirects or inline JS navigation, and output Markdown (chunked by character offset when long).
- Run `sharp-search mcp serve` to expose the same `search` and `fetch` tools to MCP-compatible clients over stdio or `--http`.

# How it Really Works

- Every fetch resolves DNS first, prefers IPv4 over IPv6, rejects private, loopback, link-local, multicast, CGNAT, documentation, and reserved IP ranges (including IPv4-mapped IPv6 and NAT64 `64:ff9b::/96`), and pins the HTTP client to that checked IP on every hop up to 5 redirects.
- Each fetch caps downloaded response bodies at 2 MiB and enforces a single deadline across redirects, headers, body streaming, and script execution.
- When an HTML page contains `<script>` tags and yields no visible text, inline scripts run inside an in-process QuickJS sandbox capped at 64 MiB of memory and 5 seconds of execution with zero filesystem, process, or network access; up to two same-origin navigation rounds are followed with cookies preserved.
- If a site answers with HTTP `202`, `401`, `403`, `405`, or `429`, returns known interstitial markers, or returns a sparse scripted page (under 1,000 characters and fewer than 10 links), the fetch retries as Slack and iMessage link previews and keeps whichever yields more text unless `--no-fallbacks` is passed.
- Default searches run concurrently against DuckDuckGo, Yahoo, Mojeek, and Wikipedia, unwrap tracking redirects, deduplicate normalized URLs via reciprocal rank fusion, and report unresponsive engines when no results return. Setting `SEARXNG_URL` or `--searxng-url` switches search to that SearXNG instance's JSON endpoint without following redirects.
- MCP `fetch` caches the last 16 fetched pages in memory so subsequent `offset > 0` chunk reads avoid extra network requests; MCP `--http` binds `POST /mcp`, rejects non-localhost `Origin` headers with `403`, and returns `405` for non-POST methods.
- Output goes to stdout and errors go to stderr with home-directory paths folded to `~`. Setting `AGENT=1` (or `true`/`yes`) switches help output to compact metadata prefixed with the skill alert, formats search output as tab-separated lines, and prints compact single-line JSON when `--json` is passed.
- Exit `0` indicates success; exit `1` indicates invalid arguments, rejected URLs or non-public addresses, empty or `!!` queries, network timeouts or errors, or output write failures.

# Installation

Download the prebuilt binary for your platform from the [latest release](https://github.com/alexgorbatchev/sharp-search-cli/releases/latest), replacing `X.X.X` with the version shown on that page.

```bash
# macOS (Apple Silicon)
curl -sSL https://github.com/alexgorbatchev/sharp-search-cli/releases/latest/download/sharp-search-cli_X.X.X_darwin_arm64.tar.gz | tar -xz -C ~/.local/bin
```

# Setup

- No API keys, browser installation, or background services are required for default operation.
- Optional: set `SEARXNG_URL` (or pass `--searxng-url`) to route searches through an existing [SearXNG](https://docs.searxng.org/) instance.

# Quick Start

```bash
# Search the web with built-in engines
sharp-search search "rust async cancellation" --limit 5

# Fetch a page as Markdown
sharp-search fetch https://example.com/

# Fetch a long page in chunks
sharp-search fetch https://example.com/long --offset 40000 --max-chars 40000

# Start the MCP server over stdio or localhost Streamable HTTP
sharp-search mcp serve
sharp-search mcp serve --http --port 8080

# Print version or agent skill installation instructions
sharp-search --version
sharp-search skill
```

Sample Output:

```text
# Example Domain
https://example.com/

# Example Domain

This domain is for use in illustrative examples in documents.
```

# Options & Flags

| Flag | Short | Default | Description |
| :--- | :--- | :--- | :--- |
| `--version` | `-V` | `false` | Print the version string and exit |
| `--help` | `-h` | `false` | Print command line help |

`sharp-search search <QUERY>` and `sharp-search web search <QUERY>`

| Flag | Short | Default | Description |
| :--- | :--- | :--- | :--- |
| `--limit <COUNT>` | `-n` | `8` | Maximum number of results (`1`–`20`) |
| `--engine <ENGINE>` | `-e` | all built-in | Built-in engines (`duckduckgo`, `ddg`, `yahoo`, `mojeek`, `wikipedia`, `wiki`), comma-separated or repeatable |
| `--searxng-url <URL>` | — | `SEARXNG_URL` | Optional SearXNG instance URL instead of built-in metasearch |
| `--timeout <DURATION>` | — | `20s` | Maximum search duration |
| `--json` | — | `false` | Print structured JSON output |
| `--help` | `-h` | `false` | Print help |

`sharp-search fetch <URL>` and `sharp-search page fetch <URL>`

| Flag | Short | Default | Description |
| :--- | :--- | :--- | :--- |
| `--offset <CHARS>` | — | `0` | Unicode character offset to start from |
| `--max-chars <CHARS>` | — | `40000` | Maximum characters per chunk (`0` prints the full page) |
| `--no-fallbacks` | — | `false` | Disable link-preview user-agent retries on blocked or sparse pages |
| `--timeout <DURATION>` | — | `30s` | Total fetch timeout across redirects and body streaming |
| `--json` | — | `false` | Print structured JSON output |
| `--help` | `-h` | `false` | Print help |

`sharp-search mcp serve`

| Flag | Short | Default | Description |
| :--- | :--- | :--- | :--- |
| `--http` | — | `false` | Serve Streamable HTTP at `/mcp` instead of stdio |
| `--host <ADDR>` | — | `127.0.0.1` | HTTP bind address when `--http` is enabled |
| `--port <PORT>` | — | `8080` | HTTP bind port when `--http` is enabled |
| `--no-fallbacks` | — | `false` | Disable fallback link-preview user agents on blocked or sparse pages |
| `--searxng-url <URL>` | — | `SEARXNG_URL` | Optional SearXNG instance URL instead of built-in metasearch |
| `--help` | `-h` | `false` | Print help |

# License

[MIT License](LICENSE), copyright 2026 Alex Gorbatchev. Based on [sharp-search](https://github.com/Belluxx/sharp-search) by Belluxx.
