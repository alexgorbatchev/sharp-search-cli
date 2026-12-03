use std::time::{Duration, Instant};

use sharp_search_cli::challenge::{
    ChallengeConfig, ChallengeNavigation, run_scripts, validate_navigation,
};

const BOT_CHECK: &str = r#"<form method="GET" action="/checked"><input type="hidden" name="solution"></form><script>document.cookie = "passed=1";document.addEventListener("DOMContentLoaded", async () => { const form = document.forms[0]; form.elements.namedItem("solution").value = await (async (e) => e + e)("ab"); form.requestSubmit() })</script>"#;

#[test]
fn solves_upstream_bot_check() {
    let nav = run_scripts(
        "https://site.test/checked",
        BOT_CHECK,
        ChallengeConfig::default(),
    )
    .expect("should solve bot check");
    assert_eq!(
        nav,
        ChallengeNavigation {
            method: "GET".to_string(),
            url: "https://site.test/checked?solution=abab".to_string(),
            body: None,
            content_type: None,
            cookie: Some("passed=1".to_string()),
        }
    );
}

#[test]
fn solves_post_form_and_timers_and_helpers() {
    let html = r##"
        <form id="f" method="POST" action="/verify">
            <input type="hidden" name="token" id="tok" value="">
            <input type="checkbox" name="opt" value="yes" checked>
            <input type="checkbox" name="unchecked" value="no">
            <input type="text" name="skip" value="x" disabled>
            <button type="submit">Go</button>
        </form>
        <script>
            const encoded = btoa("hello");
            const decoded = atob(encoded);
            const bytes = new TextEncoder().encode(decoded);
            const text = new TextDecoder().decode(bytes);
            document.cookie = "sid=abc123; Path=/";
            setTimeout(() => {
                document.getElementById("tok").value = text;
                document.querySelector("#f").submit();
            }, 10);
        </script>
    "##;

    let nav = run_scripts("https://site.test/start", html, ChallengeConfig::default())
        .expect("should submit POST form");
    assert_eq!(nav.method, "POST");
    assert_eq!(nav.url, "https://site.test/verify");
    assert_eq!(nav.body.as_deref(), Some("token=hello&opt=yes"));
    assert_eq!(
        nav.content_type.as_deref(),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(nav.cookie.as_deref(), Some("sid=abc123"));
}

#[test]
fn solves_location_redirect_and_meta_refresh() {
    let loc_html = r#"<script>const u = new URL("/next?a=1", location.href); location.replace(u.href);</script>"#;
    let nav = run_scripts(
        "https://site.test/gate",
        loc_html,
        ChallengeConfig::default(),
    )
    .expect("location.replace navigation");
    assert_eq!(nav.method, "GET");
    assert_eq!(nav.url, "https://site.test/next?a=1");

    let meta_html = r#"<html><head><meta http-equiv="refresh" content="0; url=/arrived"></head><body></body></html>"#;
    let nav = run_scripts(
        "https://site.test/gate",
        meta_html,
        ChallengeConfig::default(),
    )
    .expect("meta refresh navigation");
    assert_eq!(nav.method, "GET");
    assert_eq!(nav.url, "https://site.test/arrived");
}

#[test]
fn memory_is_limited_for_arrays_and_typed_arrays() {
    let cfg = ChallengeConfig {
        memory_limit: 16 * 1024 * 1024,
        stack_limit: 512 * 1024,
        timeout: Duration::from_secs(3),
    };
    for script in [
        "const kept = []; for (;;) kept.push(new Array(1e6).fill(Math.random()))",
        "const kept = []; for (;;) kept.push(new Uint8Array(5e7).fill(1))",
    ] {
        let html = format!("<script>{script}</script>");
        assert!(
            run_scripts("https://site.test/checked", &html, cfg).is_none(),
            "memory bomb should fail cleanly: {script}"
        );
    }
}

#[test]
fn time_is_limited_on_infinite_loop() {
    let cfg = ChallengeConfig {
        timeout: Duration::from_millis(300),
        ..ChallengeConfig::default()
    };
    let start = Instant::now();
    let res = run_scripts(
        "https://site.test/checked",
        "<script>for (;;);</script>",
        cfg,
    );
    assert!(res.is_none());
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[test]
fn no_file_or_network_access_after_escaping_scope() {
    let html = r#"<script>
        const host = document.constructor.constructor("return globalThis")();
        const tried = [];
        try {
            if (typeof host.Deno === "undefined" && typeof host.process === "undefined" && typeof host.require === "undefined") {
                tried.push("NotCapable");
            } else {
                tried.push("exposed");
            }
        } catch (e) { tried.push(e.name); }
        host.fetch("https://example.com/")
            .then(() => tried.push("fetched"), (e) => tried.push(e.name))
            .then(() => { location.href = "/?" + tried.join(","); });
    </script>"#;
    let nav = run_scripts(
        "https://site.test/checked",
        html,
        ChallengeConfig::default(),
    )
    .expect("should record sandbox denial");
    assert_eq!(nav.url, "https://site.test/?NotCapable,NotCapable");
}

#[test]
fn validate_navigation_enforces_same_origin_and_parses_cookies() {
    let ok = validate_navigation(
        "https://site.test/page",
        ChallengeNavigation {
            method: "post".to_string(),
            url: "https://site.test/next".to_string(),
            body: Some("a=1".to_string()),
            content_type: Some("application/x-www-form-urlencoded".to_string()),
            cookie: Some("a=1; b=two=2; ".to_string()),
        },
    )
    .expect("same origin allowed");
    assert_eq!(ok.method, "POST");
    assert_eq!(
        ok.cookies,
        vec![
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "two=2".to_string())
        ]
    );

    // Cross-origin rejected
    assert!(
        validate_navigation(
            "https://site.test/page",
            ChallengeNavigation {
                method: "GET".to_string(),
                url: "https://evil.test/steal".to_string(),
                body: None,
                content_type: None,
                cookie: None,
            }
        )
        .is_none()
    );

    // Non-http(s) rejected
    assert!(
        validate_navigation(
            "https://site.test/page",
            ChallengeNavigation {
                method: "GET".to_string(),
                url: "file:///etc/passwd".to_string(),
                body: None,
                content_type: None,
                cookie: None,
            }
        )
        .is_none()
    );
}
