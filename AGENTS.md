# sharp-search-cli

Standalone Rust CLI for web search and Markdown page fetching, ported from `Belluxx/sharp-search`. The executable and agent skill are both named `sharp-search`.

## Source installation

With the Rust toolchain (`rustc` >= 1.87) plus `cmake`, `clang`, `perl`, and `nasm` (for BoringSSL via `wreq`), run `cargo install --locked --path .`.

## Commands

- `just setup`: fetch locked Cargo dependencies.
- `just build`: compile the release binary into `bin/sharp-search`.
- `just run [args...]` / `just run-ai [args...]`: run the CLI in human or `AGENT=1` mode.
- `just test` / `just test-affected`: run offline tests (full or changed-input selection).
- `just fmt` / `just fmt-check`: format or check Rust formatting.
- `just lint`: run `cargo clippy --locked --all-targets -- -D warnings`.
- `just coverage`: enforce >= 90% line and function coverage on `src/` via `cargo llvm-cov`.
- `just check`: read-only gate (`fmt-check`, `lint`, `test`, `coverage`).

## Contracts

- **Public repository:** Never commit secrets, credentials, or private internal hostnames or domains. Keep the repository, tests, and CI completely independent of parent workspace paths or sibling checkouts.
- **SSRF protection (`src/net.rs`, `src/fetch.rs`):** Validate every URL (`http`/`https`, non-empty host, rejecting empty-authority `http:///path`), check every resolved IP (including IPv4-mapped IPv6 and NAT64 `64:ff9b::/96`) against `IpPolicy`, manually follow at most 5 redirects re-checking every hop, and pin each connection through `PinnedResolver`.
- **JS navigation sandbox (`src/challenge.rs`):** Keep `rquickjs` on QuickJS's own allocator (never enable `rquickjs/rust-alloc`, which turns `set_memory_limit` into a no-op). Always enforce memory, stack, and interrupt-handler time limits, expose zero filesystem/process/network APIs, and validate same-origin navigation in Rust before issuing the next request.
- **CLI & Agent Skill (`src/cli.rs`, `skills/sharp-search/SKILL.md`):** Use `clap` and `cli-command-kit`. Fold home-directory paths in diagnostics, keep `skill` output byte-identical across modes without embedding `SKILL.md`, and keep raw `--version` to `<version>\n`. Update `skills/sharp-search/SKILL.md` (including `metadata.last_modified`) in the same change as any command, argument, flag, default, environment variable, output, or side-effect change; `tests/cli.rs` verifies `cli_command_kit::skill_omissions` is empty.
- **Site parsers (`src/sites/`):** The general converter in `src/markdown.rs` keeps only text and `<a href>` links and stays site-agnostic. Put site-specific handling in `src/sites/<site>.rs` as a `SiteParser`, registered in `PARSERS` in `src/sites/mod.rs`. Match hosts with `host_is` (exact domain or subdomain, never substring), replace only the elements the site needs, and return `None` for everything else so the general rules apply. Emit only `http`/`https` URLs. Cover each parser in `tests/sites.rs` with saved-markup fixtures, including its non-matching hosts and fallback paths.
- **Offline hermetic tests:** Never hit live third-party websites or anti-bot gates in tests. Use local loopback HTTP servers and injected `HostResolver` / `IpPolicy` implementations, and maintain at least 90% line and function coverage across `src/`.
