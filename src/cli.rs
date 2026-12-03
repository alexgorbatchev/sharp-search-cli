use std::ffi::OsString;
use std::io::Write;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use cli_command_kit::{HelpOptions, Mode, SkillSource, display_message};
use tokio::io::{BufReader, stdin, stdout};

use crate::fetch::{
    DEFAULT_PAGE_CHARACTERS, DEFAULT_TIMEOUT, FetchOptions, Fetcher, chunk_page, format_page_chunk,
    normalize_url,
};
use crate::mcp::{DEFAULT_HTTP_PORT, McpServer};
use crate::search::{
    DEFAULT_LIMIT, DEFAULT_SEARCH_TIMEOUT, MAX_LIMIT, SearchConfig, SearchEngine, Searcher,
    format_search_agent, format_search_text,
};

pub const CLI_NAME: &str = "sharp-search";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SKILL_REPO: &str = "alexgorbatchev/sharp-search-cli";
pub const SKILL_BRANCH: &str = "main";

pub fn help_options() -> HelpOptions {
    HelpOptions {
        skill: Some(
            SkillSource::new(SKILL_REPO, SKILL_BRANCH)
                .expect("the static skill repository and branch are valid"),
        ),
        ..Default::default()
    }
}

pub fn parse_duration(value: &str) -> Result<Duration, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("duration must not be empty".to_string());
    }
    let dur = humantime::parse_duration(trimmed).map_err(|err| err.to_string())?;
    if dur.is_zero() {
        return Err("duration must be positive".to_string());
    }
    Ok(dur)
}

fn search_subcommand() -> Command {
    Command::new("search")
        .about("Search the web and return ranked titles, URLs, and snippets")
        .arg(Arg::new("QUERY").required(true).help("Search query string"))
        .arg(
            Arg::new("limit")
                .short('n')
                .long("limit")
                .value_name("COUNT")
                .default_value("8")
                .value_parser(value_parser!(u64).range(1..=(MAX_LIMIT as u64)))
                .help("Maximum number of results (1-20)"),
        )
        .arg(
            Arg::new("engine")
                .short('e')
                .long("engine")
                .value_name("ENGINE")
                .value_delimiter(',')
                .action(ArgAction::Append)
                .value_parser(["duckduckgo", "ddg", "yahoo", "mojeek", "wikipedia", "wiki"])
                .help("Built-in search engines to query (comma-separated or repeatable)"),
        )
        .arg(
            Arg::new("searxng-url")
                .long("searxng-url")
                .value_name("URL")
                .env("SEARXNG_URL")
                .help("Optional SearXNG instance URL instead of built-in metasearch"),
        )
        .arg(
            Arg::new("timeout")
                .long("timeout")
                .value_name("DURATION")
                .default_value("20s")
                .value_parser(parse_duration)
                .help("Maximum search duration, e.g. 20s"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print results as JSON"),
        )
}

fn fetch_subcommand() -> Command {
    Command::new("fetch")
        .about("Fetch a web page as Markdown with Safari TLS emulation and sandboxed JS navigation")
        .arg(
            Arg::new("URL")
                .required(true)
                .help("HTTP or HTTPS URL to fetch"),
        )
        .arg(
            Arg::new("offset")
                .long("offset")
                .value_name("CHARS")
                .default_value("0")
                .value_parser(value_parser!(usize))
                .help("Character offset to start from"),
        )
        .arg(
            Arg::new("max-chars")
                .long("max-chars")
                .value_name("CHARS")
                .default_value("40000")
                .value_parser(value_parser!(usize))
                .help("Maximum characters per chunk (0 for full page)"),
        )
        .arg(
            Arg::new("no-fallbacks")
                .long("no-fallbacks")
                .action(ArgAction::SetTrue)
                .help("Disable fallback link-preview user agents on blocked or sparse pages"),
        )
        .arg(
            Arg::new("timeout")
                .long("timeout")
                .value_name("DURATION")
                .default_value("30s")
                .value_parser(parse_duration)
                .help("Total fetch timeout, e.g. 30s"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print page metadata and content as JSON"),
        )
}

fn mcp_serve_subcommand() -> Command {
    Command::new("serve")
        .about("Start the MCP server over stdio or Streamable HTTP")
        .arg(
            Arg::new("http")
                .long("http")
                .action(ArgAction::SetTrue)
                .help("Serve Streamable HTTP at /mcp instead of stdio"),
        )
        .arg(
            Arg::new("host")
                .long("host")
                .value_name("ADDR")
                .default_value("127.0.0.1")
                .help("HTTP bind address when --http is enabled"),
        )
        .arg(
            Arg::new("port")
                .long("port")
                .value_name("PORT")
                .default_value("8080")
                .value_parser(value_parser!(u16))
                .help("HTTP bind port when --http is enabled"),
        )
        .arg(
            Arg::new("no-fallbacks")
                .long("no-fallbacks")
                .action(ArgAction::SetTrue)
                .help("Disable fallback link-preview user agents on blocked or sparse pages"),
        )
        .arg(
            Arg::new("searxng-url")
                .long("searxng-url")
                .value_name("URL")
                .env("SEARXNG_URL")
                .help("Optional SearXNG instance URL instead of built-in metasearch"),
        )
}

pub fn build_command() -> Command {
    let search = search_subcommand();
    let fetch = fetch_subcommand();
    let mcp_serve = mcp_serve_subcommand();

    Command::new(CLI_NAME)
        .about("Search the web and fetch pages as Markdown without a browser or API keys")
        .disable_version_flag(true)
        .disable_help_subcommand(true)
        .arg(
            Arg::new("version")
                .short('V')
                .long("version")
                .action(ArgAction::SetTrue)
                .help("Print the version string and exit"),
        )
        .subcommand(search.clone())
        .subcommand(fetch.clone())
        .subcommand(
            Command::new("web")
                .about("Search the web")
                .disable_help_subcommand(true)
                .subcommand_required(true)
                .subcommand(search),
        )
        .subcommand(
            Command::new("page")
                .about("Fetch and convert web pages")
                .disable_help_subcommand(true)
                .subcommand_required(true)
                .subcommand(fetch),
        )
        .subcommand(
            Command::new("mcp")
                .about("Run the Model Context Protocol server")
                .disable_help_subcommand(true)
                .subcommand_required(true)
                .subcommand(mcp_serve),
        )
        .subcommand(
            Command::new("help")
                .about("Print help for a command")
                .hide(true)
                .arg(
                    Arg::new("command")
                        .num_args(0..)
                        .action(ArgAction::Append)
                        .help("Command path"),
                ),
        )
}

pub fn configured_command(mode: Mode, options: &HelpOptions) -> Command {
    cli_command_kit::setup(build_command(), mode, options)
        .expect("the static command tree is valid")
}

#[derive(Debug)]
pub struct CliError {
    pub message: String,
}

impl CliError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn format_for_mode(&self, mode: Mode) -> String {
        let folded = display_message(&self.message);
        match mode {
            Mode::Agent => format!("ERR: {folded}"),
            Mode::Human => format!("[ERROR] {folded}"),
        }
    }
}

pub async fn run<I, T, W>(args: I, mode: Mode, out: &mut W) -> Result<(), CliError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    W: Write + Send,
{
    let argv: Vec<OsString> = args.into_iter().map(Into::into).collect();
    run_inner(argv, mode, out, None, None).await
}

pub async fn run_with_backends<I, T, W>(
    args: I,
    mode: Mode,
    out: &mut W,
    custom_searcher: Option<Searcher>,
    custom_fetcher: Option<Fetcher>,
) -> Result<(), CliError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    W: Write + Send,
{
    let argv: Vec<OsString> = args.into_iter().map(Into::into).collect();
    run_inner(argv, mode, out, custom_searcher, custom_fetcher).await
}

async fn run_inner(
    args: Vec<OsString>,
    mode: Mode,
    mut out: &mut (dyn Write + Send),
    custom_searcher: Option<Searcher>,
    custom_fetcher: Option<Fetcher>,
) -> Result<(), CliError> {
    let help = help_options();
    let root = configured_command(mode, &help);
    let matches = match root.clone().try_get_matches_from(args) {
        Ok(m) => m,
        Err(err) if err.kind() == clap::error::ErrorKind::DisplayHelp => {
            write!(out, "{err}").map_err(io_err)?;
            return Ok(());
        }
        Err(err) => {
            return Err(CliError::new(err.to_string().trim().to_string()));
        }
    };

    if matches.get_flag("version") {
        writeln!(out, "{VERSION}").map_err(io_err)?;
        return Ok(());
    }

    if cli_command_kit::write_completion(&root, &matches, &mut out).map_err(io_err)?
        || cli_command_kit::write_skill(&root, &matches, &help, &mut out).map_err(io_err)?
    {
        return Ok(());
    }

    let base_cmd = build_command();
    match matches.subcommand() {
        Some(("help", sub)) => {
            let path: Vec<&str> = sub
                .get_many::<String>("command")
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect();
            let help_text =
                cli_command_kit::render_help(&base_cmd, &path, mode, &help).map_err(io_err)?;
            write!(out, "{help_text}").map_err(io_err)
        }
        Some(("search", sub)) => execute_search(sub, mode, out, custom_searcher).await,
        Some(("web", group)) => match group.subcommand() {
            Some(("search", sub)) => execute_search(sub, mode, out, custom_searcher).await,
            _ => unreachable!("clap subcommand_required enforces web subcommand"),
        },
        Some(("fetch", sub)) => execute_fetch(sub, mode, out, custom_fetcher).await,
        Some(("page", group)) => match group.subcommand() {
            Some(("fetch", sub)) => execute_fetch(sub, mode, out, custom_fetcher).await,
            _ => unreachable!("clap subcommand_required enforces page subcommand"),
        },
        Some(("mcp", group)) => match group.subcommand() {
            Some(("serve", sub)) => execute_mcp(sub, custom_searcher, custom_fetcher).await,
            _ => unreachable!("clap subcommand_required enforces mcp subcommand"),
        },
        _ => {
            let help_text =
                cli_command_kit::render_help(&base_cmd, &[], mode, &help).map_err(io_err)?;
            write!(out, "{help_text}").map_err(io_err)
        }
    }
}

fn io_err(err: impl std::fmt::Display) -> CliError {
    CliError::new(err.to_string())
}

async fn execute_search(
    matches: &ArgMatches,
    mode: Mode,
    out: &mut (dyn Write + Send),
    custom_searcher: Option<Searcher>,
) -> Result<(), CliError> {
    let query = matches
        .get_one::<String>("QUERY")
        .map(String::as_str)
        .unwrap_or("");
    let limit = matches
        .get_one::<u64>("limit")
        .copied()
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_LIMIT);
    let timeout = matches
        .get_one::<Duration>("timeout")
        .copied()
        .unwrap_or(DEFAULT_SEARCH_TIMEOUT);
    let searxng_url = matches
        .get_one::<String>("searxng-url")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let as_json = matches.get_flag("json");

    let engines = match matches.get_many::<String>("engine") {
        Some(vals) => {
            let mut parsed = Vec::new();
            for val in vals {
                parsed.push(SearchEngine::parse(val).map_err(io_err)?);
            }
            parsed
        }
        None => Vec::new(),
    };

    let searcher = custom_searcher.unwrap_or_else(|| {
        Searcher::with_config(SearchConfig {
            searxng_url,
            engines,
            timeout,
            ..Default::default()
        })
    });

    let response = searcher.search(query, limit).await.map_err(io_err)?;

    if as_json {
        let encoded = match mode {
            Mode::Agent => serde_json::to_string(&response),
            Mode::Human => serde_json::to_string_pretty(&response),
        }
        .map_err(io_err)?;
        writeln!(out, "{encoded}").map_err(io_err)?;
    } else {
        let rendered = match mode {
            Mode::Agent => format_search_agent(&response),
            Mode::Human => format_search_text(&response),
        };
        writeln!(out, "{rendered}").map_err(io_err)?;
    }
    Ok(())
}

async fn execute_fetch(
    matches: &ArgMatches,
    mode: Mode,
    out: &mut (dyn Write + Send),
    custom_fetcher: Option<Fetcher>,
) -> Result<(), CliError> {
    let raw_url = matches
        .get_one::<String>("URL")
        .map(String::as_str)
        .unwrap_or("");
    let url = normalize_url(raw_url).map_err(io_err)?;
    let offset = matches.get_one::<usize>("offset").copied().unwrap_or(0);
    let max_chars = matches
        .get_one::<usize>("max-chars")
        .copied()
        .unwrap_or(DEFAULT_PAGE_CHARACTERS);
    let fallbacks = !matches.get_flag("no-fallbacks");
    let timeout = matches
        .get_one::<Duration>("timeout")
        .copied()
        .unwrap_or(DEFAULT_TIMEOUT);
    let as_json = matches.get_flag("json");

    let fetcher = custom_fetcher.unwrap_or_else(|| {
        Fetcher::with_options(FetchOptions {
            fallbacks,
            timeout,
            ..Default::default()
        })
    });

    let page = fetcher.fetch(&url).await.map_err(io_err)?;
    let chunk = chunk_page(&page, offset, max_chars);

    if as_json {
        let encoded = match mode {
            Mode::Agent => serde_json::to_string(&chunk),
            Mode::Human => serde_json::to_string_pretty(&chunk),
        }
        .map_err(io_err)?;
        writeln!(out, "{encoded}").map_err(io_err)?;
    } else {
        let rendered = format_page_chunk(&chunk);
        writeln!(out, "{rendered}").map_err(io_err)?;
    }
    Ok(())
}

async fn execute_mcp(
    matches: &ArgMatches,
    custom_searcher: Option<Searcher>,
    custom_fetcher: Option<Fetcher>,
) -> Result<(), CliError> {
    let http = matches.get_flag("http");
    let host = matches
        .get_one::<String>("host")
        .map(String::as_str)
        .unwrap_or("127.0.0.1");
    let port = matches
        .get_one::<u16>("port")
        .copied()
        .unwrap_or(DEFAULT_HTTP_PORT);
    let fallbacks = !matches.get_flag("no-fallbacks");
    let searxng_url = matches
        .get_one::<String>("searxng-url")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let searcher = custom_searcher.unwrap_or_else(|| {
        Searcher::with_config(SearchConfig {
            searxng_url,
            ..Default::default()
        })
    });
    let fetcher = custom_fetcher.unwrap_or_else(|| {
        Fetcher::with_options(FetchOptions {
            fallbacks,
            ..Default::default()
        })
    });
    let server = McpServer::new(searcher, fetcher);

    if http {
        eprintln!("sharp-search: listening on http://{host}:{port}/mcp");
        server.serve_http(host, port).await.map_err(io_err)
    } else {
        let reader = BufReader::new(stdin());
        server.serve_streams(reader, stdout()).await.map_err(io_err)
    }
}
