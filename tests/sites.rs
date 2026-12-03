use sharp_search_cli::markdown::page_text;
use sharp_search_cli::sites::{PARSERS, Reddit, SiteParser, host_is, parsers_for};
use url::Url;

const POST: &str = "https://www.reddit.com/r/test/comments/abc/video_post/";

fn player(attrs: &str) -> String {
    format!(
        r#"<html><body><main>
<h1>Video post</h1>
<shreddit-player {attrs}>
  <p>Player chrome text</p>
  <template slot="error"><p>Sorry, something went wrong when loading this video.</p></template>
</shreddit-player>
<template slot="error"><p>Sorry, something went wrong when loading this video.</p></template>
<p>Post body text.</p>
</main></body></html>"#
    )
}

const MEDIA_JSON: &str = "{&quot;playbackMp4s&quot;:{&quot;duration&quot;:30,&quot;permutations&quot;:[\
{&quot;source&quot;:{&quot;url&quot;:&quot;https://packaged-media.redd.it/v1/pb/m2-res_240p.mp4?s=a&quot;,&quot;dimensions&quot;:{&quot;width&quot;:480,&quot;height&quot;:240}}},\
{&quot;source&quot;:{&quot;url&quot;:&quot;https://packaged-media.redd.it/v1/pb/m2-res_640p.mp4?s=b&amp;e=1&quot;,&quot;dimensions&quot;:{&quot;width&quot;:1280,&quot;height&quot;:640}}},\
{&quot;source&quot;:{&quot;url&quot;:&quot;javascript:alert(1)&quot;,&quot;dimensions&quot;:{&quot;width&quot;:4000,&quot;height&quot;:4000}}}]}}";

const HLS: &str = "https://v.redd.it/v1/HLSPlaylist.m3u8?f=sd&amp;a=sig";

#[test]
fn reddit_player_renders_best_mp4_and_hls_links() {
    let html = player(&format!(
        r#"src="{HLS}" packaged-media-json="{MEDIA_JSON}""#
    ));
    let (_, text) = page_text(html.as_bytes(), POST, None);
    assert_eq!(
        text,
        "# Video post\n\n\
         [Video (MP4, 1280x640, 30s)](https://packaged-media.redd.it/v1/pb/m2-res_640p.mp4?s=b&e=1)\n\n\
         [Video stream (HLS)](https://v.redd.it/v1/HLSPlaylist.m3u8?f=sd&a=sig)\n\n\
         Post body text."
    );
}

#[test]
fn reddit_player_falls_back_to_hls_or_general_rules() {
    // Stream only: unparsable media JSON.
    let html = player(&format!(r#"src="{HLS}" packaged-media-json="not json""#));
    let (_, text) = page_text(html.as_bytes(), POST, None);
    assert!(
        text.contains("[Video (HLS)](https://v.redd.it/v1/HLSPlaylist.m3u8?f=sd&a=sig)"),
        "{text}"
    );
    assert!(!text.contains("Sorry"), "{text}");

    // MP4 without dimensions or duration.
    let bare = "{&quot;playbackMp4s&quot;:{&quot;permutations&quot;:[{&quot;source&quot;:{&quot;url&quot;:&quot;https://packaged-media.redd.it/v1/a.mp4&quot;}}]}}";
    let html = player(&format!(r#"packaged-media-json="{bare}""#));
    let (_, text) = page_text(html.as_bytes(), POST, None);
    assert!(
        text.contains("[Video (MP4)](https://packaged-media.redd.it/v1/a.mp4)"),
        "{text}"
    );
    assert!(!text.contains("HLS"), "{text}");

    // No usable media: the general converter renders the player's own text.
    let html = player(r#"src="javascript:void(0)" packaged-media-json="{}""#);
    let (_, text) = page_text(html.as_bytes(), POST, None);
    assert!(text.contains("Player chrome text"), "{text}");
    assert!(!text.contains("Sorry"), "{text}");
    assert!(!text.contains("[Video"), "{text}");
}

#[test]
fn reddit_parser_only_applies_to_reddit_hosts() {
    let html = player(&format!(
        r#"src="{HLS}" packaged-media-json="{MEDIA_JSON}""#
    ));
    let (_, text) = page_text(html.as_bytes(), "https://example.com/post", None);
    assert!(!text.contains("[Video"), "{text}");
    assert!(text.contains("Sorry, something went wrong"), "{text}");

    for (url, expected) in [
        ("https://reddit.com/r/x", true),
        ("https://old.reddit.com/r/x", true),
        ("https://www.REDDIT.com./r/x", true),
        ("https://notreddit.com/r/x", false),
        ("https://reddit.com.evil.test/r/x", false),
        ("https://example.com/r/x", false),
    ] {
        let parsed = Url::parse(url).unwrap();
        assert_eq!(Reddit.matches(&parsed), expected, "{url}");
        assert_eq!(
            parsers_for(Some(&parsed))
                .iter()
                .any(|p| p.name() == "reddit"),
            expected,
            "{url}"
        );
    }
    assert!(parsers_for(None).is_empty());
    assert!(!host_is(
        &Url::parse("file:///tmp/x").unwrap(),
        "reddit.com"
    ));
    assert!(PARSERS.iter().any(|p| p.name() == Reddit.name()));
}
