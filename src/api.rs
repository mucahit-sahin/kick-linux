//! Thin layer that talks to Kick.com's public (unofficial) API.

use anyhow::{anyhow, bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

use crate::fmt;

pub const UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const BASE: &str = "https://kick.com";
/// Kick's web player API. `https://kick.com/api/v1` does not exist; the web
/// player uses `https://web.kick.com/api/v1` for the playback endpoints.
const WEB_V1: &str = "https://web.kick.com/api/v1";
/// Body the web player sends to `stream/{id}/playback`. Kick ignores it, but
/// it expects the fields to be present.
const PLAYBACK_BODY: &str = r#"{"video_player":{"player":{}},"video_session":{},"user_session":{"non_personalised_ads":true}}"#;

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .user_agent(UA)
            .build()
    })
}

fn request(url: &str) -> Result<ureq::Response> {
    // Note: we do not send a compression request (accept-encoding); Cloudflare
    // blocks the lowercase form of this header.
    match agent()
        .get(url)
        .set("Accept", "application/json, text/plain, */*")
        .set("Referer", "https://kick.com/")
        .set("Origin", "https://kick.com")
        .call()
    {
        Ok(r) => Ok(r),
        Err(ureq::Error::Status(404, _)) => bail!("not found (404)"),
        Err(ureq::Error::Status(429, _)) => {
            bail!("Kick rate limit reached (429), please wait a moment and try again")
        }
        Err(ureq::Error::Status(code, _)) => bail!("Kick API error (HTTP {code})"),
        Err(ureq::Error::Transport(t)) => bail!("connection error: {t}"),
    }
}

fn get_json<T: DeserializeOwned>(url: &str) -> Result<T> {
    let text = request(url)?.into_string()?;
    serde_json::from_str(&text).with_context(|| "Could not parse Kick response")
}

pub(crate) fn get_text(url: &str) -> Result<String> {
    Ok(request(url)?.into_string()?)
}

/// POST `body` as JSON to `url`, with the same Kick headers as `request`.
fn post_json(url: &str, body: &str) -> Result<String> {
    match agent()
        .post(url)
        .set("Accept", "application/json, text/plain, */*")
        .set("Content-Type", "application/json")
        .set("Referer", "https://kick.com/")
        .set("Origin", "https://kick.com")
        .send_string(body)
    {
        Ok(r) => Ok(r.into_string()?),
        Err(ureq::Error::Status(404, _)) => bail!("not found (404)"),
        Err(ureq::Error::Status(429, _)) => {
            bail!("Kick rate limit reached (429), please wait a moment and try again")
        }
        Err(ureq::Error::Status(code, _)) => bail!("Kick API error (HTTP {code})"),
        Err(ureq::Error::Transport(t)) => bail!("connection error: {t}"),
    }
}

/// Like `get_text`, but with an overall time bound so a hung upstream cannot
/// stall a local proxy request. `timeout` caps connect, read and total time.
pub(crate) fn get_text_with_timeout(url: &str, timeout: Duration) -> Result<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout(timeout)
        .user_agent(UA)
        .build();
    let response = agent
        .get(url)
        .set("Accept", "application/json, text/plain, */*")
        .set("Referer", "https://kick.com/")
        .set("Origin", "https://kick.com")
        .call()
        .map_err(|err| match err {
            ureq::Error::Status(404, _) => anyhow!("not found (404)"),
            ureq::Error::Status(429, _) => anyhow!("rate limited (429)"),
            ureq::Error::Status(code, _) => anyhow!("Kick API error (HTTP {code})"),
            ureq::Error::Transport(t) => anyhow!("connection error: {t}"),
        })?;
    Ok(response.into_string()?)
}

/// Downloads the raw bytes of a URL using the same headers as the other API
/// calls. Used by the built-in HLS downloader for playlist segments.
pub fn fetch_bytes(url: &str) -> Result<Vec<u8>> {
    let response = request(url)?;
    let mut data = Vec::new();
    response.into_reader().read_to_end(&mut data)?;
    Ok(data)
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Channel {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub playback_url: Option<String>,
    #[serde(default)]
    pub followers_count: Option<serde_json::Value>,
    #[serde(default)]
    pub livestream: Option<Livestream>,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub vod_enabled: bool,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Livestream {
    #[serde(default)]
    pub session_title: Option<String>,
    #[serde(default)]
    pub viewer_count: Option<u64>,
    #[serde(default)]
    pub categories: Vec<Category>,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Category {
    #[serde(default)]
    pub name: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct User {
    #[serde(default)]
    pub username: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Vod {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub channel_id: Option<u64>,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub session_title: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    /// Milliseconds
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub views: Option<u64>,
    #[serde(default)]
    pub viewer_count: Option<u64>,
    #[serde(default)]
    pub is_live: bool,
}

impl Channel {
    pub fn display_name(&self) -> &str {
        match self.user.as_ref().map(|u| u.username.trim()) {
            Some(name) if !name.is_empty() => name,
            _ => &self.slug,
        }
    }

    pub fn is_live(&self) -> bool {
        self.livestream.is_some()
    }

    pub fn live_url(&self) -> Option<&str> {
        self.livestream
            .as_ref()
            .and_then(|_| self.playback_url.as_deref())
            .filter(|u| !u.is_empty())
    }

    pub fn stream_title(&self) -> &str {
        self.livestream
            .as_ref()
            .and_then(|l| l.session_title.as_deref())
            .unwrap_or("")
    }

    pub fn category(&self) -> &str {
        self.livestream
            .as_ref()
            .and_then(|l| l.categories.first())
            .map(|c| c.name.as_str())
            .unwrap_or("")
    }

    pub fn viewers(&self) -> u64 {
        self.livestream
            .as_ref()
            .and_then(|l| l.viewer_count)
            .unwrap_or(0)
    }

    pub fn followers(&self) -> u64 {
        match self.followers_count.as_ref() {
            Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0),
            Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
            _ => 0,
        }
    }
}

impl Vod {
    pub fn title(&self) -> &str {
        self.session_title.as_deref().unwrap_or("(untitled stream)")
    }

    pub fn url(&self) -> Option<&str> {
        self.source.as_deref().filter(|u| !u.is_empty())
    }

    /// Duration in seconds.
    pub fn duration_secs(&self) -> Option<f64> {
        self.duration.map(|ms| ms as f64 / 1000.0)
    }

    /// True for the still-running recording Kick writes while a channel is
    /// live. Kick marks it with `is_live`; the `source` is now empty and the
    /// `duration` unreliable (0, missing, or already filled in), so neither is
    /// part of the check.
    pub fn is_recording(&self) -> bool {
        self.is_live
    }

    /// Unix time of `created_at` (UTC), when Kick reports it.
    pub fn created_epoch(&self) -> Option<i64> {
        self.created_at.as_deref().and_then(fmt::parse_utc)
    }

    pub fn view_count(&self) -> u64 {
        self.views.or(self.viewer_count).unwrap_or(0)
    }
}

/// Stable identity of a replay for saved playback positions. Kick rotates the
/// signed playback URL (and now leaves `source` empty in the replay list), so
/// the URL cannot be used to find a saved position on the next launch. The v2
/// replay id together with the channel slug can.
pub fn vod_key(channel_slug: &str, vod: &Vod) -> String {
    let slug = channel_slug.trim().trim_start_matches('@').to_lowercase();
    if let Some(id) = vod.id {
        return format!("{slug}#{id}");
    }
    if let Some(video) = vod.slug.as_deref().filter(|s| !s.is_empty()) {
        return format!("{slug}:{video}");
    }
    format!(
        "{}:{}:{}",
        slug,
        vod.session_title.as_deref().unwrap_or(""),
        vod.created_at.as_deref().unwrap_or("")
    )
}

pub fn channel(slug: &str) -> Result<Channel> {
    let slug = slug.trim().trim_start_matches('@').to_lowercase();
    if slug.is_empty() {
        bail!("Channel name is empty");
    }
    let url = format!("{BASE}/api/v2/channels/{slug}");
    let mut ch: Channel =
        get_json(&url).with_context(|| format!("Could not get channel info: {slug}"))?;
    if ch.slug.is_empty() {
        ch.slug = slug;
    }
    Ok(ch)
}

pub fn vods(slug: &str) -> Result<Vec<Vod>> {
    let slug = slug.trim().trim_start_matches('@').to_lowercase();
    let url = format!("{BASE}/api/v2/channels/{slug}/videos");
    let list: Vec<Vod> =
        get_json(&url).with_context(|| format!("Could not get replays: {slug}"))?;
    Ok(list)
}

/// The ongoing recording of a live stream, if Kick has already created it.
///
/// Kick's web player rewinds a live stream by playing this recording instead of
/// the low-latency live playlist. While the channel is live the entry is the
/// newest item of the channel's VOD list.
///
/// Kick used to put the HLS master in the VOD's `source` field, but that field
/// is now empty. When `source` is empty we resolve the recording exactly like
/// Kick's web player: find the live VOD id in the v1 channel videos list, then
/// `POST /api/v1/stream/{id}/playback` and use `playback_url.vod` (falling back
/// to `playback_url.dvr`).
pub fn ongoing_recording(slug: &str) -> Option<Vod> {
    let slug = slug.trim().trim_start_matches('@').to_lowercase();
    let list = vods(&slug).ok()?;
    let mut recording = pick_recording(list)?;

    // Keep the old direct path when Kick still fills `source`.
    if recording.url().is_some() {
        return Some(recording);
    }

    let channel_id = recording
        .channel_id
        .or_else(|| channel(&slug).ok().and_then(|ch| ch.id))?;
    let playback_id = live_vod_playback_id(&channel_id.to_string())?;
    let url = resolve_vod_playback_url(&playback_id)?;
    recording.source = Some(url);
    Some(recording)
}

/// Newest ongoing recording in a VOD list. Split out for unit tests.
fn pick_recording(list: Vec<Vod>) -> Option<Vod> {
    list.into_iter()
        .filter(|vod| vod.is_live)
        .max_by_key(|vod| vod.created_epoch().unwrap_or(0))
}

/// Playback id of the broadcast currently on air, from Kick's v1 videos list.
///
/// The v1 `id` is a string UUID; the numeric v2 `id` and `video.uuid` are not
/// accepted by `stream/{id}/playback`. Only the `web.kick.com/api/v1` list is
/// queried here.
fn live_vod_playback_id(channel_id: &str) -> Option<String> {
    let url = format!("{WEB_V1}/channels/{channel_id}/videos");
    let text = get_text(&url).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    live_vod_playback_id_from_json(&value)
}

fn live_vod_playback_id_from_json(value: &serde_json::Value) -> Option<String> {
    let data = value.get("data")?.as_array()?;
    data.iter()
        .find(|item| {
            item.get("is_live")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
        .and_then(|item| item.get("id"))
        .and_then(json_string)
}

/// Signed VOD manifest for a live recording. `vod` is the EVENT playlist for a
/// still-growing stream; `dvr` is the fallback recording. Both are HLS masters
/// the local DVR proxy can rewrite.
fn resolve_vod_playback_url(playback_id: &str) -> Option<String> {
    let url = format!("{WEB_V1}/stream/{playback_id}/playback");
    let text = post_json(&url, PLAYBACK_BODY).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    playback_url_from_json(&value)
}

fn playback_url_from_json(value: &serde_json::Value) -> Option<String> {
    let urls = value.get("playback_url")?.as_object()?;
    ["vod", "dvr"]
        .into_iter()
        .find_map(|key| urls.get(key).and_then(json_string))
}

fn json_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The v1 video list for a channel, used to map a v2 replay onto the playback
/// id the signed playback endpoint expects.
fn v1_videos(channel_id: &str) -> Option<Vec<serde_json::Value>> {
    let url = format!("{WEB_V1}/channels/{channel_id}/videos");
    let text = get_text(&url).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("data")?.as_array().cloned()
}

/// Maps a v2 replay to the UUID of the same broadcast in the v1 video list.
/// The two APIs use different ids, but share the title and start time (the v2
/// `created_at` is a few seconds after the v1 `start_time`).
fn replay_playback_id(vod: &Vod, videos: &[serde_json::Value]) -> Option<String> {
    let title = vod.session_title.as_deref();
    let created = vod.created_epoch();
    videos
        .iter()
        .filter(|item| {
            !item
                .get("is_live")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
        .filter_map(|item| {
            let id = item.get("id").and_then(json_string)?;
            let same_title = item
                .get("title")
                .and_then(json_string)
                .is_some_and(|value| Some(value.as_str()) == title);
            let diff = created.and_then(|created| {
                item.get("start_time")
                    .and_then(json_string)
                    .and_then(|value| fmt::parse_utc(&value))
                    .map(|start| created.saturating_sub(start).abs())
            });
            if !same_title && !diff.is_some_and(|diff| diff <= 300) {
                return None;
            }
            // Exact title first, then the closest start time.
            Some((!same_title, diff.unwrap_or(i64::MAX), id))
        })
        .min_by_key(|(not_title, diff, _)| (*not_title, *diff))
        .map(|(_, _, id)| id)
}

/// Fills in a playable URL for a replay. Kick now leaves the v2 `source` field
/// empty, so resolve the signed manifest the same way its web player does.
/// Keeps the listing fast: callers resolve only the replay they want to play
/// or download. Returns `None` when no matching broadcast or manifest exists.
pub fn resolve_vod(vod: &Vod, channel_slug: Option<&str>) -> Option<Vod> {
    if vod.url().is_some() {
        return Some(vod.clone());
    }
    let channel_id = vod
        .channel_id
        .or_else(|| channel(channel_slug?).ok().and_then(|ch| ch.id))?;
    let videos = v1_videos(&channel_id.to_string())?;
    let playback_id = replay_playback_id(vod, &videos)?;
    let url = resolve_vod_playback_url(&playback_id)?;
    let mut resolved = vod.clone();
    resolved.source = Some(url);
    Some(resolved)
}

/// Finds a single replay in the channel's VOD list (when a VOD link is pasted).
pub fn find_vod(slug: &str, video: &str) -> Result<Vod> {
    let slug = slug.trim().trim_start_matches('@').to_lowercase();
    let list = vods(&slug)?;
    let found = list
        .into_iter()
        .find(|v| {
            v.slug.as_deref() == Some(video)
                || v.id.map(|id| id.to_string()) == Some(video.to_string())
        })
        .ok_or_else(|| anyhow!("Replay not found (the channel may have disabled VODs)"))?;
    Ok(resolve_vod(&found, Some(&slug)).unwrap_or(found))
}

#[derive(Clone, Debug)]
pub struct Variant {
    pub width: u32,
    pub height: u32,
    pub bandwidth: u64,
    pub url: String,
}

impl Variant {
    pub fn label(&self) -> String {
        if self.height > 0 {
            format!("{}p", self.height)
        } else if self.bandwidth > 0 {
            format!("{} kbps", self.bandwidth / 1000)
        } else {
            "Source".to_string()
        }
    }
}

/// Extracts quality variants from the HLS master list.
/// Returns an empty list for single-variant (media) lists; mpv then picks on its own.
pub fn hls_variants(master_url: &str) -> Result<Vec<Variant>> {
    let text = get_text(master_url).context("Could not get stream qualities")?;
    let mut out: Vec<Variant> = Vec::new();
    let mut pending: Option<(u32, u32, u64)> = None;

    for line in text.lines() {
        let line = line.trim();
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let mut width = 0;
            let mut height = 0;
            let mut bandwidth = 0;
            for part in attrs.split(',') {
                if let Some(v) = part.strip_prefix("RESOLUTION=") {
                    if let Some((w, h)) = v.split_once('x') {
                        width = w.parse().unwrap_or(0);
                        height = h.parse().unwrap_or(0);
                    }
                } else if let Some(v) = part.strip_prefix("BANDWIDTH=") {
                    bandwidth = v.parse().unwrap_or(0);
                }
            }
            pending = Some((width, height, bandwidth));
        } else if line.is_empty() || line.starts_with('#') {
            continue;
        } else if let Some((width, height, bandwidth)) = pending.take() {
            out.push(Variant {
                width,
                height,
                bandwidth,
                url: resolve_url(master_url, line),
            });
        }
    }

    out.sort_by(|a, b| b.height.cmp(&a.height).then(b.bandwidth.cmp(&a.bandwidth)));
    out.dedup_by(|a, b| a.width == b.width && a.height == b.height);
    Ok(out)
}

pub(crate) fn resolve_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    if rel.starts_with('/') {
        if let Some(scheme_end) = base.find("://") {
            let host_start = scheme_end + 3;
            if let Some(host_end) = base[host_start..].find('/') {
                return format!("{}{}", &base[..host_start + host_end], rel);
            }
        }
    }
    match base.rfind('/') {
        Some(i) => format!("{}{}", &base[..=i], rel),
        None => rel.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Channel(String),
    Vod { channel: String, video: String },
}

/// Resolves a channel name or Kick link entered by the user.
pub fn parse_target(input: &str) -> Option<Target> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_lowercase();
    if !(lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.contains("kick.com"))
    {
        let slug = raw
            .trim_start_matches('@')
            .trim()
            .trim_matches('/')
            .to_lowercase();
        if slug.is_empty() || slug.contains(char::is_whitespace) || slug.contains('/') {
            return None;
        }
        return Some(Target::Channel(slug));
    }

    let no_scheme = raw.split("://").nth(1).unwrap_or(raw);
    let host_end = no_scheme.find('/').unwrap_or(no_scheme.len());
    let host = no_scheme[..host_end].to_lowercase();
    if !(host == "kick.com" || host.ends_with(".kick.com")) {
        return None;
    }
    let rest = &no_scheme[host_end..];
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, q),
        None => (rest, ""),
    };
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let channel = segments
        .first()?
        .trim_start_matches('@')
        .trim()
        .to_lowercase();
    if channel.is_empty() {
        return None;
    }
    if let Some(video) = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("video="))
        .filter(|v| !v.is_empty())
    {
        return Some(Target::Vod {
            channel,
            video: video.to_string(),
        });
    }
    if segments.len() >= 3 && segments[1] == "videos" {
        return Some(Target::Vod {
            channel,
            video: segments[2].to_string(),
        });
    }
    Some(Target::Channel(channel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_targets() {
        assert_eq!(parse_target("xqc"), Some(Target::Channel("xqc".into())));
        assert_eq!(
            parse_target("https://kick.com/xQc"),
            Some(Target::Channel("xqc".into()))
        );
        assert_eq!(
            parse_target("https://kick.com/xqc?video=abc-123"),
            Some(Target::Vod {
                channel: "xqc".into(),
                video: "abc-123".into()
            })
        );
        assert_eq!(
            parse_target("https://kick.com/xqc/videos/abc-123"),
            Some(Target::Vod {
                channel: "xqc".into(),
                video: "abc-123".into()
            })
        );
        assert_eq!(parse_target("iki kelime"), None);
    }

    #[test]
    fn replay_key_survives_a_rotating_playback_url() {
        let mut replay = vod(42, None, "2026-12-01 10:00:00", false);
        replay.source = None;
        assert_eq!(vod_key("XQC", &replay), "xqc#42");
        replay.source = Some("https://cdn.example.com/new/master.m3u8".into());
        assert_eq!(vod_key("xqc", &replay), "xqc#42");

        let mut untagged = vod(1, None, "2026-12-01 10:00:00", false);
        untagged.id = None;
        untagged.slug = Some("clip-slug".into());
        assert_eq!(vod_key("@xqc", &untagged), "xqc:clip-slug");
    }

    #[test]
    fn resolves_relative_urls() {
        assert_eq!(
            resolve_url("https://a.b/c/master.m3u8", "v/720.m3u8"),
            "https://a.b/c/v/720.m3u8"
        );
        assert_eq!(
            resolve_url("https://a.b/c/master.m3u8", "/x/720.m3u8"),
            "https://a.b/x/720.m3u8"
        );
    }

    fn vod(id: u64, duration: Option<u64>, created: &str, live: bool) -> Vod {
        Vod {
            id: Some(id),
            duration,
            created_at: Some(created.into()),
            is_live: live,
            source: Some(format!(
                "https://stream.kick.com/{id}/media/hls/master.m3u8"
            )),
            ..Vod::default()
        }
    }

    #[test]
    fn recognises_the_ongoing_recording() {
        // Kick marks the running broadcast's VOD with is_live. Duration can be
        // 0, missing, or already non-zero — none of it matters.
        assert!(vod(1, Some(0), "2026-11-29 12:00:00", true).is_recording());
        assert!(vod(2, Some(3_600_000), "2026-11-29 12:00:00", true).is_recording());
        assert!(vod(3, None, "2026-11-29 12:00:00", true).is_recording());
        // A finished replay never counts, even with a usable source URL.
        assert!(!vod(4, Some(0), "2026-11-29 12:00:00", false).is_recording());
        // `source` is empty for every VOD now; a live one is still the recording.
        let mut no_source = vod(5, Some(0), "2026-11-29 12:00:00", true);
        no_source.source = None;
        assert!(no_source.is_recording());
    }

    #[test]
    fn picks_the_newest_recording() {
        let list = vec![
            vod(1, Some(3_600_000), "2026-11-29 10:00:00", false),
            vod(2, Some(0), "2026-11-29 12:00:00", true),
            vod(3, Some(0), "2026-11-28 12:00:00", true),
        ];
        assert_eq!(pick_recording(list).and_then(|vod| vod.id), Some(2));
        assert!(
            pick_recording(vec![vod(4, Some(3_600_000), "2026-11-29 10:00:00", false)]).is_none()
        );
    }

    #[test]
    fn picks_live_recording_even_when_source_is_empty() {
        // Kick now sends `"source": ""`; `ongoing_recording` resolves the
        // playlist separately. The recording must still be found.
        let mut live = vod(2, Some(0), "2026-11-29 12:00:00", true);
        live.source = Some(String::new());
        assert!(live.is_recording());
        let picked = pick_recording(vec![live]);
        assert_eq!(picked.and_then(|vod| vod.id), Some(2));
    }

    #[test]
    fn reads_v1_live_video_id_and_playback_urls() {
        let v1 = serde_json::json!({
            "data": [
                {"id": "old", "is_live": false},
                {"id": "01a22e69-2b30-77b4-bd96-cf08a2bb583a", "is_live": true}
            ]
        });
        assert_eq!(
            live_vod_playback_id_from_json(&v1).as_deref(),
            Some("01a22e69-2b30-77b4-bd96-cf08a2bb583a")
        );

        let playback = serde_json::json!({
            "playback_url": {
                "vod": "https://stream.kick.com/x/media/hls/master.m3u8",
                "dvr": "https://stream.kick.com/x/dvr/master.m3u8"
            }
        });
        assert_eq!(
            playback_url_from_json(&playback).as_deref(),
            Some("https://stream.kick.com/x/media/hls/master.m3u8")
        );

        let dvr_only = serde_json::json!({
            "playback_url": {"vod": "", "dvr": "https://stream.kick.com/x/dvr/master.m3u8"}
        });
        assert_eq!(
            playback_url_from_json(&dvr_only).as_deref(),
            Some("https://stream.kick.com/x/dvr/master.m3u8")
        );
    }

    #[test]
    fn matches_a_replay_to_its_v1_playback_id() {
        let videos = serde_json::json!([
            {"id": "live-id", "is_live": true, "title": "Hello", "start_time": "2026-11-29T12:30:00Z"},
            {"id": "other-id", "is_live": false, "title": "Different", "start_time": "2026-11-29T12:00:09Z"},
            {"id": "replay-id", "is_live": false, "title": "Hello", "start_time": "2026-11-29T12:00:04Z"},
        ]);
        let data = videos.as_array().unwrap();

        let mut replay = vod(1, Some(3600_000), "2026-11-29 12:00:10", false);
        replay.session_title = Some("Hello".into());
        // A slightly closer but differently titled entry must not win, and the
        // still-running broadcast is never a replay candidate.
        assert_eq!(
            replay_playback_id(&replay, data).as_deref(),
            Some("replay-id")
        );

        // Without a title match, a nearby start time is enough.
        replay.session_title = Some("Renamed".into());
        assert_eq!(
            replay_playback_id(&replay, data).as_deref(),
            Some("other-id")
        );

        // No title match and nothing near the start time: no playback id.
        replay.session_title = None;
        replay.created_at = Some("2026-11-28 12:00:10".into());
        assert!(replay_playback_id(&replay, data).is_none());
    }
}
