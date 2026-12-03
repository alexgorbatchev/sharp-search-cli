use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use cli_command_kit::{Mode, fold_message, skill_omissions};
use serde_json::{Value, json};
use sharp_search_cli::cli::{
    VERSION, build_command, configured_command, help_options, parse_duration, run,
    run_with_backends,
};
use sharp_search_cli::fetch::{FetchOptions, Fetcher};
use sharp_search_cli::net::{IpPolicy, SystemHostResolver};
use sharp_search_cli::search::{SearchConfig, Searcher};

#[derive(Debug)]
struct LoopbackOnly;

impl IpPolicy for LoopbackOnly {
    fn is_allowed(&self, ip: IpAddr) -> bool {
        ip == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
    }
}

struct FailingWriter;

impl io::Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
    }
}

async fn spawn_fixture_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let app = Router::new()
        .route(
            "/long",
            get(|| async {
                    let body = format!("<title>One</title><p>{}</p>", "a".repeat(40_010));
                    let mut resp = (StatusCode::OK, body).into_response();
                    resp.headers_mut()
                        .insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
                    resp
            }),
        )
        .route(
            "/search",
            get(|| async {
                let payload = json!({
                    "results": [
                        {"title": "Example", "url": "https://example.com/", "content": "Example snippet"}
                    ]
                });
                let mut resp = (StatusCode::OK, payload.to_string()).into_response();
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                resp
            }),
        );

    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{port}"), handle)
}

fn make_backends(base: &str) -> (Searcher, Fetcher) {
    let searcher = Searcher::with_config(SearchConfig {
        searxng_url: Some(base.to_string()),
        ..Default::default()
    });
    let fetcher = Fetcher {
        options: FetchOptions::default(),
        resolver: Arc::new(SystemHostResolver),
        ip_policy: Arc::new(LoopbackOnly),
    };
    (searcher, fetcher)
}

#[tokio::test]
async fn cli_commands_modes_skill_and_errors() {
    let (base, handle) = spawn_fixture_server().await;

    // --version prints raw version + newline
    let mut out = Vec::new();
    run(["sharp-search", "--version"], Mode::Human, &mut out)
        .await
        .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), format!("{VERSION}\n"));

    // Human help has tree glyphs and no agent alert
    let mut human_help = Vec::new();
    run(["sharp-search", "--help"], Mode::Human, &mut human_help)
        .await
        .unwrap();
    let human_help = String::from_utf8(human_help).unwrap();
    assert!(human_help.contains("├─"));
    assert!(human_help.contains("╰─"));
    assert!(!human_help.contains("ALERT:"));

    // Agent help opens with the required alert across root and subcommands
    for argv in [
        vec!["sharp-search", "--help"],
        vec!["sharp-search", "search", "--help"],
        vec!["sharp-search", "fetch", "--help"],
        vec!["sharp-search", "web", "--help"],
        vec!["sharp-search", "page", "--help"],
    ] {
        let mut buf = Vec::new();
        run(argv.clone(), Mode::Agent, &mut buf).await.unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(
            text.starts_with(
                "ALERT: Agents must read `AGENT=1 sharp-search skill` before using this tool."
            ),
            "missing alert for {argv:?}: {text}"
        );
    }

    // No-args prints root help
    let mut no_args = Vec::new();
    run(["sharp-search"], Mode::Human, &mut no_args)
        .await
        .unwrap();
    assert!(
        String::from_utf8(no_args)
            .unwrap()
            .contains("Available Commands:")
    );

    // skill output is byte-identical in human and agent modes
    let mut skill_human = Vec::new();
    let mut skill_agent = Vec::new();
    run(["sharp-search", "skill"], Mode::Human, &mut skill_human)
        .await
        .unwrap();
    run(["sharp-search", "skill"], Mode::Agent, &mut skill_agent)
        .await
        .unwrap();
    assert_eq!(skill_human, skill_agent);
    assert_eq!(
        String::from_utf8(skill_human).unwrap(),
        "Install the sharp-search skill using the Skills CLI:\n\n  npx skills add alexgorbatchev/sharp-search-cli --skill sharp-search\n\nSkill:\n\n  https://github.com/alexgorbatchev/sharp-search-cli/tree/main/skills/sharp-search\n"
    );

    // skill rejects extra args and propagates write failures
    assert!(
        run(
            ["sharp-search", "skill", "extra"],
            Mode::Human,
            &mut Vec::new()
        )
        .await
        .is_err()
    );
    assert!(
        run(["sharp-search", "skill"], Mode::Human, &mut FailingWriter)
            .await
            .is_err()
    );

    // completion scripts
    for shell in ["bash", "elvish", "fish", "powershell", "zsh"] {
        let mut buf = Vec::new();
        run(["sharp-search", "completion", shell], Mode::Human, &mut buf)
            .await
            .unwrap();
        assert!(!buf.is_empty(), "empty completion for {shell}");
    }

    // End-to-end CLI search & web search in human/agent/json modes, plus `help` subcommand and engine/searxng flags
    let mut help_sub = Vec::new();
    run(
        ["sharp-search", "help", "fetch"],
        Mode::Human,
        &mut help_sub,
    )
    .await
    .unwrap();
    assert!(String::from_utf8(help_sub).unwrap().contains("--offset"));
    assert!(
        run(
            ["sharp-search", "help", "no-such-cmd"],
            Mode::Human,
            &mut Vec::new()
        )
        .await
        .is_err()
    );

    let (searcher, fetcher) = make_backends(&base);
    let mut buf = Vec::new();
    run_with_backends(
        [
            "sharp-search",
            "search",
            "rust",
            "--limit",
            "3",
            "--engine",
            "duckduckgo,wikipedia",
            "--timeout",
            "10s",
        ],
        Mode::Human,
        &mut buf,
        Some(searcher.clone()),
        None,
    )
    .await
    .unwrap();
    assert!(String::from_utf8(buf).unwrap().contains("1. Example"));

    let mut buf = Vec::new();
    run_with_backends(
        ["sharp-search", "search", "rust", "--json"],
        Mode::Human,
        &mut buf,
        Some(searcher.clone()),
        None,
    )
    .await
    .unwrap();
    assert!(String::from_utf8(buf).unwrap().contains('\n'));

    // Real default searcher construction path via --searxng-url
    let mut buf = Vec::new();
    run(
        ["sharp-search", "search", "rust", "--searxng-url", &base],
        Mode::Human,
        &mut buf,
    )
    .await
    .unwrap();
    assert!(String::from_utf8(buf).unwrap().contains("1. Example"));

    let mut buf = Vec::new();
    run_with_backends(
        ["sharp-search", "web", "search", "rust", "--json"],
        Mode::Agent,
        &mut buf,
        Some(searcher.clone()),
        None,
    )
    .await
    .unwrap();
    let parsed: Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(parsed["results"][0]["title"], "Example");

    let mut buf = Vec::new();
    run_with_backends(
        ["sharp-search", "search", "rust"],
        Mode::Agent,
        &mut buf,
        Some(searcher),
        None,
    )
    .await
    .unwrap();
    assert!(
        String::from_utf8(buf)
            .unwrap()
            .contains("1\tExample\thttps://example.com/\tExample snippet")
    );

    // End-to-end CLI fetch & page fetch in text and json modes (human & agent)
    let long_url = format!("{base}/long");
    let mut buf = Vec::new();
    run_with_backends(
        [
            "sharp-search",
            "fetch",
            &long_url,
            "--max-chars",
            "50",
            "--no-fallbacks",
            "--timeout",
            "15s",
        ],
        Mode::Human,
        &mut buf,
        None,
        Some(fetcher.clone()),
    )
    .await
    .unwrap();
    assert!(String::from_utf8(buf).unwrap().contains("# One"));

    let mut buf = Vec::new();
    run_with_backends(
        [
            "sharp-search",
            "page",
            "fetch",
            &long_url,
            "--offset",
            "10",
            "--max-chars",
            "20",
            "--json",
        ],
        Mode::Human,
        &mut buf,
        None,
        Some(fetcher.clone()),
    )
    .await
    .unwrap();
    let parsed: Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(parsed["offset"], 10);
    assert_eq!(parsed["next_offset"], 30);

    let mut buf = Vec::new();
    run_with_backends(
        [
            "sharp-search",
            "fetch",
            &long_url,
            "--max-chars",
            "10",
            "--json",
        ],
        Mode::Agent,
        &mut buf,
        None,
        Some(fetcher.clone()),
    )
    .await
    .unwrap();
    assert_eq!(String::from_utf8(buf).unwrap().lines().count(), 1);

    // --format html prints the raw page HTML without the Markdown header
    let mut buf = Vec::new();
    run_with_backends(
        [
            "sharp-search",
            "fetch",
            &long_url,
            "--format",
            "html",
            "--max-chars",
            "0",
        ],
        Mode::Human,
        &mut buf,
        None,
        Some(fetcher.clone()),
    )
    .await
    .unwrap();
    let raw = String::from_utf8(buf).unwrap();
    assert!(
        raw.starts_with("<title>One</title><p>aaa"),
        "{}",
        &raw[..40]
    );
    assert!(!raw.contains("# One"));

    // Raw HTML chunks and JSON carry the HTML too
    let mut buf = Vec::new();
    run_with_backends(
        [
            "sharp-search",
            "fetch",
            &long_url,
            "--format",
            "html",
            "--max-chars",
            "18",
        ],
        Mode::Human,
        &mut buf,
        None,
        Some(fetcher.clone()),
    )
    .await
    .unwrap();
    assert_eq!(String::from_utf8(buf).unwrap(), "<title>One</title>");

    let mut buf = Vec::new();
    run_with_backends(
        [
            "sharp-search",
            "fetch",
            &long_url,
            "--format",
            "html",
            "--max-chars",
            "18",
            "--json",
        ],
        Mode::Agent,
        &mut buf,
        None,
        Some(fetcher.clone()),
    )
    .await
    .unwrap();
    let parsed: Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(parsed["text"], "<title>One</title>");
    assert_eq!(parsed["next_offset"], 18);

    // Invalid format values are rejected
    assert!(
        run_with_backends(
            ["sharp-search", "fetch", &long_url, "--format", "pdf"],
            Mode::Human,
            &mut Vec::new(),
            None,
            Some(fetcher),
        )
        .await
        .is_err()
    );

    // Non-public IP rejection via real default Fetcher path
    let err = run(
        ["sharp-search", "fetch", "http://127.0.0.1/"],
        Mode::Human,
        &mut Vec::new(),
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("is not a public address"));

    // Invalid arguments and duration parsing
    assert_eq!(parse_duration("15s").unwrap(), Duration::from_secs(15));
    assert!(parse_duration("").is_err());
    assert!(parse_duration("0s").is_err());
    assert!(parse_duration("notaduration").is_err());

    let err = run(
        ["sharp-search", "fetch", "ftp://example.com"],
        Mode::Human,
        &mut Vec::new(),
    )
    .await
    .unwrap_err();
    assert!(err.format_for_mode(Mode::Human).starts_with("[ERROR] "));
    assert!(err.format_for_mode(Mode::Agent).starts_with("ERR: "));

    // Home directory folding rules
    let home = Path::new("/home/dev");
    assert_eq!(fold_message("/home/dev", home), "~");
    assert_eq!(
        fold_message("failed at /home/dev/projects/app", home),
        "failed at ~/projects/app"
    );
    assert_eq!(
        fold_message("/home/developer/app", home),
        "/home/developer/app"
    );
    assert_eq!(fold_message("/etc/hosts", home), "/etc/hosts");

    handle.abort();
}

#[test]
fn skill_file_matches_live_command_interface() {
    let skill_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/sharp-search/SKILL.md");
    let skill = std::fs::read_to_string(&skill_path).expect("SKILL.md must exist");
    assert!(skill.contains("\nname: sharp-search\n"));
    let options = help_options();
    let missing = skill_omissions(&build_command(), &options, &skill);
    assert!(missing.is_empty(), "SKILL.md omissions: {missing:?}");

    // Also verify configured command builds cleanly in both modes
    let _ = configured_command(Mode::Human, &options);
    let _ = configured_command(Mode::Agent, &options);
}

#[test]
fn binary_entrypoint_executes_version_and_error() {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_sharp-search");

    // --version exits 0 with raw version
    let out = Command::new(bin).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("{VERSION}\n")
    );

    // Invalid invocation exits 1 with formatted stderr
    let out = Command::new(bin)
        .env("AGENT", "1")
        .args(["fetch", "ftp://example.com"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr).unwrap().starts_with("ERR: "));
}
