//! Reddit: render `<shreddit-player>` video posts as direct video links.

use serde::Deserialize;
use url::Url;

use super::{Element, SiteParser, host_is};

pub struct Reddit;

impl SiteParser for Reddit {
    fn name(&self) -> &'static str {
        "reddit"
    }

    fn matches(&self, url: &Url) -> bool {
        host_is(url, "reddit.com")
    }

    fn render_element(&self, element: &Element<'_>) -> Option<String> {
        // The player's error fallback ("Sorry, something went wrong when loading this video.")
        // is static HTML that every non-browser client sees; the links below replace it.
        if element.tag() == "template" && element.attr("slot") == Some("error") {
            return Some(String::new());
        }
        if element.tag() != "shreddit-player" {
            return None;
        }
        let stream = element
            .attr("src")
            .filter(|src| is_http_url(src))
            .map(str::to_string);
        let mp4 = element.attr("packaged-media-json").and_then(best_mp4);

        let mut lines = Vec::new();
        if let Some(mp4) = &mp4 {
            lines.push(format!("[{}]({})", mp4.label, mp4.url));
        }
        if let Some(stream) = stream {
            let label = if mp4.is_some() {
                "Video stream (HLS)"
            } else {
                "Video (HLS)"
            };
            lines.push(format!("[{label}]({stream})"));
        }
        if lines.is_empty() {
            return None;
        }
        Some(format!("\n\n{}\n\n", lines.join("\n\n")))
    }
}

struct Mp4 {
    url: String,
    label: String,
}

#[derive(Deserialize)]
struct PackagedMedia {
    #[serde(rename = "playbackMp4s")]
    playback_mp4s: Option<PlaybackMp4s>,
}

#[derive(Deserialize)]
struct PlaybackMp4s {
    duration: Option<f64>,
    #[serde(default)]
    permutations: Vec<Permutation>,
}

#[derive(Deserialize)]
struct Permutation {
    source: Source,
}

#[derive(Deserialize)]
struct Source {
    url: String,
    dimensions: Option<Dimensions>,
}

#[derive(Deserialize)]
struct Dimensions {
    width: u32,
    height: u32,
}

/// Picks the highest-resolution MP4 (video with audio) from `packaged-media-json`.
fn best_mp4(json: &str) -> Option<Mp4> {
    let media: PackagedMedia = serde_json::from_str(json).ok()?;
    let mp4s = media.playback_mp4s?;
    let best = mp4s
        .permutations
        .into_iter()
        .map(|p| p.source)
        .filter(|source| is_http_url(&source.url))
        .max_by_key(|source| {
            source
                .dimensions
                .as_ref()
                .map_or(0, |d| u64::from(d.width) * u64::from(d.height))
        })?;

    let mut details = Vec::new();
    if let Some(d) = &best.dimensions {
        details.push(format!("{}x{}", d.width, d.height));
    }
    if let Some(seconds) = mp4s.duration.filter(|s| s.is_finite() && *s > 0.0) {
        details.push(format!("{}s", seconds.round()));
    }
    let label = if details.is_empty() {
        "Video (MP4)".to_string()
    } else {
        format!("Video (MP4, {})", details.join(", "))
    };
    Some(Mp4 {
        url: best.url,
        label,
    })
}

fn is_http_url(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}
