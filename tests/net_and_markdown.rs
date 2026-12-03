use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use sharp_search_cli::markdown::{count_links, decode_body, extract_charset, page_text};
use sharp_search_cli::net::{
    HostResolver, NetError, PinnedResolver, PublicIpPolicy, ResolveFuture, is_public_ip,
    parse_http_url, resolve_and_check,
};
use wreq::dns::{Name, Resolve};

#[derive(Debug)]
struct StaticResolver(Vec<IpAddr>);

impl HostResolver for StaticResolver {
    fn resolve_host(&self, _host: &str, _port: u16) -> ResolveFuture {
        let ips = self.0.clone();
        Box::pin(async move { Ok(ips) })
    }
}

#[derive(Debug)]
struct FailingResolver;

impl HostResolver for FailingResolver {
    fn resolve_host(&self, _host: &str, _port: u16) -> ResolveFuture {
        Box::pin(async move { Err(std::io::Error::other("dns failure")) })
    }
}

#[test]
fn rejects_non_public_ips() {
    let blocked = [
        "127.0.0.1",
        "10.0.0.1",
        "172.17.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "224.0.0.1",
        "240.0.0.1",
        "255.255.255.255",
        "0.0.0.0",
        "192.0.0.1",
        "192.0.2.1",
        "198.18.0.1",
        "198.51.100.1",
        "203.0.113.1",
        "::1",
        "::",
        "::ffff:127.0.0.1",
        "fe80::1",
        "fec0::1",
        "fc00::1",
        "fd12:3456::1",
        "ff02::1",
        "100::1",
        "2001:db8::1",
        "2001::1",
        "2001:2::1",
        "2002:c000:0201::1",
        "64:ff9b::7f00:1",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b:1::1",
    ];
    for raw in blocked {
        let ip: IpAddr = raw.parse().unwrap();
        assert!(!is_public_ip(ip), "{raw} should not be public");
    }
}

#[test]
fn accepts_public_ips() {
    let allowed = [
        "93.184.215.14",
        "8.8.8.8",
        "192.0.0.9",
        "192.0.0.10",
        "2606:4700:4700::1111",
        "::ffff:8.8.8.8",
        "64:ff9b::808:808",
        "2001:1::1",
        "2001:1::2",
        "2001:3::1",
        "2001:4:112::1",
        "2001:20::1",
        "2001:30::1",
    ];
    for raw in allowed {
        let ip: IpAddr = raw.parse().unwrap();
        assert!(is_public_ip(ip), "{raw} should be public");
    }
}

#[test]
fn rejects_non_http_urls() {
    for address in [
        "file:///etc/passwd",
        "ftp://example.com/",
        "example.com",
        "http:///path",
        "http://example.com:99999/",
        "",
    ] {
        let err = parse_http_url(address).unwrap_err();
        assert!(
            matches!(err, NetError::InvalidUrl(_)),
            "unexpected error for {address:?}: {err}"
        );
    }
}

#[tokio::test]
async fn resolve_and_check_prefers_ipv4_and_enforces_policy() {
    let policy = PublicIpPolicy;
    let resolver = StaticResolver(vec![
        IpAddr::V6("2606:4700:4700::1111".parse::<Ipv6Addr>().unwrap()),
        IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14)),
    ]);

    let (url, host, addr) = resolve_and_check("https://example.com/a", &resolver, &policy)
        .await
        .unwrap();
    assert_eq!(url.as_str(), "https://example.com/a");
    assert_eq!(host, "example.com");
    assert_eq!(
        addr,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14)), 443)
    );

    let err = resolve_and_check("http://127.0.0.1/", &resolver, &policy)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is not a public address"));

    let err = resolve_and_check("http://[64:ff9b::7f00:1]/", &resolver, &policy)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is not a public address"));

    let err = resolve_and_check("http://example.com/", &FailingResolver, &policy)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("could not resolve"));

    let err = resolve_and_check("http://example.com/", &StaticResolver(vec![]), &policy)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("could not resolve"));
}

#[tokio::test]
async fn pinned_resolver_only_serves_pinned_host() {
    let addr: SocketAddr = "93.184.215.14:443".parse().unwrap();
    let pinned = PinnedResolver::new("example.com", addr);
    let mut addrs = pinned.resolve(Name::from("EXAMPLE.COM")).await.unwrap();
    assert_eq!(addrs.next(), Some(addr));
    assert_eq!(addrs.next(), None);

    let err = pinned.resolve(Name::from("other.test")).await;
    assert!(err.is_err());
}

#[test]
fn markdown_content_after_html_and_templates_with_undeclared_utf8() {
    let body = "<html><body><main><p>Post</p></main></body></html><template><p>A reply, sent after the page ✓</p></template>".as_bytes();
    let (_, text) = page_text(body, "https://site.test/", None);
    assert!(
        text.contains("A reply, sent after the page ✓"),
        "got: {text}"
    );
}

#[test]
fn markdown_templates_with_only_text_are_dropped() {
    let body = br#"<html><body><p>Docs</p><template id="config">{"theme": "dark", "name": "Docs"}</template></body></html>"#;
    assert_eq!(
        page_text(body, "https://site.test/", Some("utf-8")).1,
        "Docs"
    );
}

#[test]
fn markdown_react_streamed_content_rc_and_rs() {
    let rc_body = br#"<html><body><main><h1>Post</h1><!--$?--><template id="B:0"></template><p>Loading</p><!--/$--></main><div hidden id="S:0"><p>A reply</p></div><script>$RC("B:0","S:0")</script></body></html>"#;
    let (_, text) = page_text(rc_body, "https://site.test/", Some("utf-8"));
    assert_eq!(text.replace("\n\n", " / "), "# Post / A reply");

    let rs_body = br#"<html><body><main><h1>Title</h1><span id="P:0">Pending</span></main><template id="S:1"><p>Streamed segment</p></template><script>$RS("S:1","P:0")</script></body></html>"#;
    let (_, text) = page_text(rs_body, "https://site.test/", Some("utf-8"));
    assert_eq!(text, "# Title\n\nStreamed segment");

    // Nested suspense markers inside $RC fallback
    let nested = br#"<html><body><main><template id="B:1"></template><!--$--><p>Inner</p><!--/$--><p>Outer</p><!--/$--></main><div hidden id="S:2"><p>Done</p></div><script>$RC("B:1","S:2")</script></body></html>"#;
    let (_, text) = page_text(nested, "https://site.test/", Some("utf-8"));
    assert_eq!(text, "Done");
}

#[test]
fn markdown_links_formatting() {
    let long_ad = "x".repeat(600);
    let body = format!(
        r##"<html><body><p><a href="#details">Details</a> of this page, <a href="/other#top">another page</a>, <a href="//site.test//cdn.test/x">an odd one</a>, <a href="https://else.test/">another site</a> and <a href="/ad?t={long_ad}">an ad</a></p></body></html>"##
    );
    let (_, text) = page_text(body.as_bytes(), "https://site.test/page", Some("utf-8"));
    assert_eq!(
        text,
        "Details of this page, [another page](/other#top), [an odd one](https://site.test//cdn.test/x), [another site](https://else.test/) and an ad"
    );
}

#[test]
fn markdown_elements_and_tables_and_forms() {
    let body = b"<html><title>T</title><nav>Menu</nav><h2>Steps</h2><ul><li>One</li><li>Two</li></ul><table><tr><td>a</td><td>b</td></tr></table><pre>x  = 1\n  y</pre><footer>Legal</footer></html>";
    assert_eq!(
        page_text(body, "https://site.test/", Some("utf-8")),
        (
            "T".to_string(),
            "## Steps\n\n- One\n- Two\n\n| a | b\n\n```\nx  = 1\n  y\n```".to_string()
        )
    );

    let table_body = br#"<html><body><table><tr><th><p>Name</p></th><th>Size<br>(MB)</th></tr><tr><td></td><td> </td></tr><tr><td><ul><li>a</li><li>b</li></ul></td><td><a href="/x">1</a></td></tr></table></body></html>"#;
    assert_eq!(
        page_text(table_body, "https://site.test/", Some("utf-8")).1,
        "| Name | Size (MB)\n| - a - b | [1](/x)"
    );

    let long_text = "word ".repeat(300);
    let layout_table = format!(
        "<html><body><table><tr><td>Menu</td><td><table><tr><td>a</td><td>b</td></tr></table></td></tr><tr><td>1<br>2</td><td><pre>x  = 1\n  y</pre></td></tr><tr><td><p>{long_text}</p><p>End</p></td></tr></table></body></html>"
    );
    assert_eq!(
        page_text(layout_table.as_bytes(), "https://site.test/", Some("utf-8")).1,
        format!(
            "Menu\n\n| a | b\n\n1\n2\n\n```\nx  = 1\n  y\n```\n\n{}\n\nEnd",
            long_text.trim()
        )
    );

    let form_body = br#"<html><body>Shop<form><h1>Board</h1><label>Price <b>10</b></label><input value="1"><select><option>IT</option></select><textarea>Note</textarea><button>Buy</button></form></body></html>"#;
    assert_eq!(
        page_text(form_body, "https://site.test/", Some("utf-8")).1,
        "Shop\n\n# Board\n\nPrice 10"
    );

    // Article selection and dropped roles / aria-hidden
    let article_body = br#"<html><body><div role="banner">Top</div><div aria-hidden="true">Hidden</div><article><h3>Headline</h3><h4>Sub</h4><h5>Five</h5><h6>Six</h6><p>Substantial body text inside article.</p></article></body></html>"#;
    assert_eq!(
        page_text(article_body, "https://site.test/", Some("utf-8")).1,
        "### Headline\n\n#### Sub\n\n##### Five\n\n###### Six\n\nSubstantial body text inside article."
    );
}

#[test]
fn markdown_charset_and_link_counting() {
    assert_eq!(
        extract_charset(Some("text/html; charset=\"ISO-8859-1\"")),
        Some("ISO-8859-1".to_string())
    );
    assert_eq!(extract_charset(Some("text/html")), None);

    // Truncated multi-byte UTF-8 tail is still decoded as UTF-8
    let mut bytes = "Hello ✓".as_bytes().to_vec();
    bytes.push(0xE2); // Incomplete UTF-8 lead byte at MAX_BYTES boundary
    let decoded = decode_body(&bytes, None);
    assert!(decoded.starts_with("Hello ✓"));

    // Meta charset sniffing for non-UTF-8 bytes (Windows-1252 / Latin-1)
    let latin = b"<meta charset=\"windows-1252\"><p>caf\xe9</p>";
    assert!(decode_body(latin, None).contains("café"));

    // Fallback to Windows-1252 when neither declared nor valid UTF-8 nor meta
    let raw_latin = b"<p>caf\xe9</p>";
    assert!(decode_body(raw_latin, None).contains("café"));

    let links_html = br##"<a href="/a">A</a><a href="#top">Top</a><a href=" ">None</a><a>None</a><a href="mailto:a@site.test">Mail</a><a href="tel:123">Tel</a><a href="javascript:void(0)">JS</a>"##;
    assert_eq!(count_links(links_html), 1);

    // Exercise HTML5 parser edge cases (foster parenting, adoption agency, PIs, MathML integration, duplicate root attrs, doctype)
    let messy = br#"<!DOCTYPE html><?xml version="1.0"?><html lang="en"><html lang="fr"><body class="a"><body class="b"><table>foster<b><i>nested</b></i><tr><td>cell</td></tr></table><math><annotation-xml encoding="text/html"><p>inside</p></annotation-xml></math></body></html>"#;
    let (_, text) = page_text(messy, "https://site.test/", Some("utf-8"));
    assert!(text.contains("foster"));
    assert!(text.contains("cell"));
    assert!(text.contains("inside"));
}

#[tokio::test]
async fn system_host_resolver_resolves_localhost() {
    use sharp_search_cli::net::SystemHostResolver;
    let resolver = SystemHostResolver;
    let ips = resolver.resolve_host("localhost", 80).await.unwrap();
    assert!(!ips.is_empty());
}
