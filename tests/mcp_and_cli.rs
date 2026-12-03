use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::header::{ALLOW, CONTENT_TYPE, ORIGIN};
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use cli_command_kit::{Mode, fold_message, skill_omissions};
use serde_json::{Value, json};
use sharp_search_cli::cli::{
    VERSION, build_command, configured_command, help_options, parse_duration, run,
    run_with_backends,
};
use sharp_search_cli::fetch::{FetchOptions, Fetcher};
use sharp_search_cli::mcp::McpServer;
use sharp_search_cli::net::{IpPolicy, SystemHostResolver};
use sharp_search_cli::search::{SearchConfig, Searcher};
use tower::ServiceExt;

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

async fn spawn_fixture_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();

    let app = Router::new()
        .route(
            "/long",
            get(move || {
                let hits = hits_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let body = format!("<title>One</title><p>{}</p>", "a".repeat(40_010));
                    let mut resp = (StatusCode::OK, body).into_response();
                    resp.headers_mut()
                        .insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
                    resp
                }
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
    (format!("http://127.0.0.1:{port}"), hits, handle)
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
async fn mcp_protocol_tools_chunks_stdio_and_http() {
    let (base, hits, handle) = spawn_fixture_server().await;
    let (searcher, fetcher) = make_backends(&base);
    let server = McpServer::new(searcher, fetcher);

    // initialize, notifications, unknown method, ping, parse error, invalid request
    let init = server
        .answer(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-11-25"}
        }))
        .await
        .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(init["result"]["serverInfo"]["name"], "sharp-search");

    assert!(
        server
            .answer(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await
            .is_none()
    );
    assert_eq!(
        server
            .answer(&json!({"jsonrpc": "2.0", "id": "a", "method": "server/discover"}))
            .await
            .unwrap()["error"]["code"],
        -32601
    );
    assert_eq!(
        server
            .answer(&json!({"jsonrpc": "2.0", "id": 0, "method": "ping"}))
            .await
            .unwrap(),
        json!({"jsonrpc": "2.0", "id": 0, "result": {}})
    );
    assert_eq!(
        server.answer_line(b"{").await.unwrap()["error"]["code"],
        -32700
    );
    assert_eq!(
        server.answer_line(b"[]").await.unwrap()["error"]["code"],
        -32600
    );

    // tools/list and unknown tool
    let tools = server
        .answer(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .await
        .unwrap()["result"]["tools"]
        .clone();
    assert_eq!(tools[0]["name"], "search");
    assert_eq!(tools[1]["name"], "fetch");
    assert_eq!(tools[0]["inputSchema"]["required"], json!(["query"]));
    assert_eq!(
        tools[1]["inputSchema"]["properties"]["offset"]["type"],
        "number"
    );

    let unknown = server
        .answer(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "delete", "arguments": {}}
        }))
        .await
        .unwrap()["result"]
        .clone();
    assert_eq!(unknown["content"][0]["text"], "Unknown tool: delete");
    assert_eq!(unknown["isError"], true);

    // Chunks + LRU cache
    let long_url = format!("{base}/long");
    let first = server
        .answer(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "fetch", "arguments": {"url": format!(" {long_url} ")}}
        }))
        .await
        .unwrap()["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(first.starts_with(&format!("# One\n{long_url}\n\naaa")));
    assert!(first.ends_with("[Characters 0-40000 of 40010. Use offset=40000 to continue]"));

    let rest = server
        .answer(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "fetch", "arguments": {"url": &long_url, "offset": 40000.0}}
        }))
        .await
        .unwrap()["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(rest, "a".repeat(10));

    let past = server
        .answer(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {"name": "fetch", "arguments": {"url": &long_url, "offset": 50000}}
        }))
        .await
        .unwrap()["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(past, "(offset is past the end of the page)");

    // offset=0 refetches; cached offsets did not trigger extra fetches
    let _again = server
        .answer(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "fetch", "arguments": {"url": &long_url}}
        }))
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Stdio streams: concurrent lines and EOF drain
    let input = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":10,"method":"ping"}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"search","arguments":{"query":"test","limit":2}}})
    );
    let mut out_buf: Vec<u8> = Vec::new();
    let (mut client_w, server_r) = tokio::io::duplex(4096);
    let (server_w, mut client_r) = tokio::io::duplex(4096);
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let srv_clone = server.clone();
    let srv_task = tokio::spawn(async move {
        srv_clone
            .serve_streams(tokio::io::BufReader::new(server_r), server_w)
            .await
            .unwrap();
    });
    client_w.write_all(input.as_bytes()).await.unwrap();
    drop(client_w);
    client_r.read_to_end(&mut out_buf).await.unwrap();
    srv_task.await.unwrap();
    let stdio_out = String::from_utf8(out_buf).unwrap();
    assert_eq!(stdio_out.lines().count(), 2);
    assert!(stdio_out.contains("Example snippet"));

    // Streamable HTTP transport checks
    let router = server.http_router();

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(ORIGIN, "http://localhost:3000")
                .body(Body::from(
                    json!({"jsonrpc":"2.0","id":1,"method":"ping"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Notification returns 202
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .body(Body::from(
                    json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    // GET returns 405 with Allow: POST
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/mcp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(resp.headers().get(ALLOW).unwrap(), "POST");

    // Cross-origin and malformed origin return 403
    for bad_origin in ["https://site.example", "not a url"] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(ORIGIN, bad_origin)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    // Unknown path returns 404
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/other")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Empty body and malformed JSON return 400
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    handle.abort();
}

#[tokio::test]
async fn cli_commands_modes_skill_and_errors() {
    let (base, _, handle) = spawn_fixture_server().await;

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
        vec!["sharp-search", "mcp", "--help"],
        vec!["sharp-search", "mcp", "serve", "--help"],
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
        ["sharp-search", "help", "mcp", "serve"],
        Mode::Human,
        &mut help_sub,
    )
    .await
    .unwrap();
    assert!(String::from_utf8(help_sub).unwrap().contains("--http"));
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
        Some(fetcher),
    )
    .await
    .unwrap();
    assert_eq!(String::from_utf8(buf).unwrap().lines().count(), 1);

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
fn binary_entrypoint_executes_version_error_and_mcp_stdio() {
    use std::io::Write;
    use std::process::{Command, Stdio};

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

    // mcp serve over stdio handles initialize + ping and exits cleanly at EOF
    let mut child = Command::new(bin)
        .args(["mcp", "serve", "--no-fallbacks"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}})
        )
        .unwrap();
        writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":2,"method":"ping"})).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("\"sharp-search\""));
    assert_eq!(stdout.lines().count(), 2);
}

#[tokio::test]
async fn mcp_serve_http_binds_and_serves_real_socket() {
    // Pick an available port then start `mcp serve --http` in a task and ping it
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let port_str = port.to_string();
    let task = tokio::spawn(async move {
        let mut sink = Vec::new();
        let _ = run(
            [
                "sharp-search",
                "mcp",
                "serve",
                "--http",
                "--host",
                "127.0.0.1",
                "--port",
                &port_str,
            ],
            Mode::Human,
            &mut sink,
        )
        .await;
    });

    let client = wreq::Client::new();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let mut ok = false;
    for _ in 0..30 {
        if let Ok(resp) = client
            .post(&url)
            .body(json!({"jsonrpc":"2.0","id":1,"method":"ping"}).to_string())
            .send()
            .await
        {
            if resp.status() == StatusCode::OK {
                ok = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    task.abort();
    assert!(ok, "MCP HTTP server failed to answer ping");
}
