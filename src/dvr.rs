//! Rewind support for live streams (DVR / timeshift).
//!
//! Kick's web player can rewind a live stream because it does not play the
//! low-latency live playlist: it plays the *ongoing VOD recording* Kick writes
//! while the channel is live. That recording starts at the beginning of the
//! stream and grows with it.
//!
//! The upstream recording has two quirks that stop a normal HLS player from
//! using it as a growing timeline:
//!
//!  * every playlist refresh already ends with `#EXT-X-ENDLIST`, even though the
//!    recording keeps growing, so a player stops refreshing at the length it
//!    saw when it loaded the list, and
//!  * segment URIs are relative to the upstream origin, not to the playlist
//!    that is served locally.
//!
//! This module runs a tiny HTTP server on `127.0.0.1` that serves the master and
//! media playlists of the recording. Media playlists get absolute segment URIs,
//! and `#EXT-X-ENDLIST` is removed while the recording is still being written
//! (detected from the freshness of `#ID3-EQUIV-TDTG`). mpv can then seek from
//! the start of the stream to the live edge.

use crate::{api, fmt};
use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// How fresh the playlist's `#ID3-EQUIV-TDTG` timestamp must be for the
/// recording to count as still running.
const LIVE_WINDOW_SECS: i64 = 90;
/// Bounds for the rewritten `#EXT-X-TARGETDURATION` (playlist refresh rate).
const MIN_TARGET_DURATION: f64 = 5.0;
const MAX_TARGET_DURATION: f64 = 30.0;
/// Guard against unbounded request lines from a misbehaving client.
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const M3U8: &str = "application/vnd.apple.mpegurl";
const TEXT: &str = "text/plain; charset=utf-8";

/// Loopback proxy for one live recording.
#[derive(Debug)]
pub struct DvrProxy {
    addr: SocketAddr,
    /// Directory that contains the recording's `master.m3u8`.
    upstream_dir: String,
    upstream_master: String,
    stop: Arc<AtomicBool>,
    /// Unix time when the recording started (the VOD's `created_at`). Only a
    /// fallback: Kick's `created_at` can be ~15-30s ahead of the first segment,
    /// so wall-clock time is not a reliable length for the growing recording.
    started_at: i64,
    /// Length of the most recently fetched media playlist and when it was
    /// fetched. The recording keeps growing between playlist refreshes, so the
    /// usable edge is `seconds + (now - fetched_at)` (Xtra-Kick's model).
    playlist: Arc<Mutex<Option<PlaylistLength>>>,
    /// Wall-clock time (Unix seconds) of the recording's first segment, from
    /// `#EXT-X-PROGRAM-DATE-TIME`. Maps a playback position to real time so the
    /// player can land on the same moment when it hands off to live.
    first_pdt: Arc<Mutex<Option<i64>>>,
    /// Once a media playlist has been seen while the recording is growing,
    /// keep stripping `#EXT-X-ENDLIST` for the proxy's whole lifetime so a
    /// transient upstream gap cannot re-add it and freeze mpv's refreshes.
    live_latched: Arc<AtomicBool>,
}

impl DvrProxy {
    /// Starts the proxy after checking that the recording is reachable.
    pub fn start(master_url: &str, started_at: i64) -> Result<Arc<Self>> {
        let master_url = master_url.trim();
        if !(master_url.starts_with("http://") || master_url.starts_with("https://")) {
            bail!("invalid recording URL");
        }
        // Do not advertise DVR for a playlist that is not served yet. Bound
        // the check so a hung upstream cannot block DVR setup for ~30s.
        api::get_text_with_timeout(master_url, Duration::from_secs(8))
            .context("could not read the ongoing recording")?;

        let listener =
            TcpListener::bind(("127.0.0.1", 0)).context("could not bind the local DVR proxy")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;

        let playlist = Arc::new(Mutex::new(None));
        let first_pdt = Arc::new(Mutex::new(None));
        let proxy = Arc::new(Self {
            addr,
            upstream_dir: parent_dir(master_url),
            upstream_master: master_url.to_string(),
            stop: Arc::new(AtomicBool::new(false)),
            started_at,
            playlist: playlist.clone(),
            first_pdt: first_pdt.clone(),
            live_latched: Arc::new(AtomicBool::new(false)),
        });
        let upstream = Upstream {
            dir: proxy.upstream_dir.clone(),
            master: proxy.upstream_master.clone(),
            playlist,
            first_pdt,
        };
        let stop = proxy.stop.clone();
        let live_latched = proxy.live_latched.clone();
        thread::Builder::new()
            .name("kick-dvr".into())
            .spawn(move || serve(listener, upstream, stop, live_latched))
            .context("could not start the DVR proxy thread")?;
        Ok(proxy)
    }

    /// URL handed to mpv for the rewound playback.
    pub fn master_url(&self) -> String {
        format!("http://{}/master.m3u8", self.addr)
    }

    /// End of the seekable recording, in seconds from its start. The EVENT
    /// playlist is only refreshed every few seconds, so the length measured at
    /// fetch time is advanced by the time elapsed since then — exactly how
    /// Xtra-Kick's timeline works. Without this the timeline stops between
    /// refreshes while the broadcast keeps going.
    pub fn elapsed_secs(&self) -> f64 {
        let measured = self
            .playlist
            .lock()
            .ok()
            .and_then(|guard| *guard)
            .filter(|entry| entry.seconds.is_finite() && entry.seconds > 0.0);
        if let Some(entry) = measured {
            return advancing_length(&entry, fmt::now_epoch());
        }
        (fmt::now_epoch() - self.started_at).max(0) as f64
    }

    /// How far playback at `position` is behind the estimated recording edge.
    /// Unlike `lag_secs`, this measures the distance to the growing playlist's
    /// end rather than wall-clock time, so a viewer held at a stale snapshot
    /// still sees "behind live" increase while waiting for a refresh.
    pub fn behind_secs(&self, position: f64) -> f64 {
        (self.elapsed_secs() - position).max(0.0)
    }

    /// How far behind the live edge the content at `position` is, in seconds.
    /// The low-latency live edge sits close to wall-clock time, while a segment
    /// played at `position` was recorded at `first_pdt + position`. Used for a
    /// seamless handoff: seek back by this much after switching to live instead
    /// of skipping the gap.
    pub fn lag_secs(&self, position: f64) -> Option<f64> {
        let first = self.first_pdt.lock().ok().and_then(|guard| *guard)?;
        wall_lag(fmt::now_epoch(), first, position)
    }
}

/// Pure version of [`DvrProxy::lag_secs`], for testing the mapping.
fn wall_lag(now: i64, first_pdt: i64, position: f64) -> Option<f64> {
    let lag = now as f64 - (first_pdt as f64 + position);
    (lag.is_finite() && lag >= 0.0).then_some(lag)
}

impl Drop for DvrProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the accept loop so it sees the flag immediately.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
    }
}

/// A media playlist length measured at a point in time.
#[derive(Clone, Copy, Debug)]
struct PlaylistLength {
    seconds: f64,
    fetched_at: i64,
}

/// The recording keeps growing between playlist refreshes: advance the measured
/// length by the time elapsed since it was fetched.
fn advancing_length(entry: &PlaylistLength, now: i64) -> f64 {
    let grown = (now - entry.fetched_at).max(0) as f64;
    entry.seconds + grown
}

#[derive(Clone)]
struct Upstream {
    dir: String,
    master: String,
    /// Updated whenever a media playlist is served; shared with the proxy so
    /// `elapsed_secs()` can report the real, still-growing end.
    playlist: Arc<Mutex<Option<PlaylistLength>>>,
    first_pdt: Arc<Mutex<Option<i64>>>,
}

/// HTTP accept loop. Each connection gets its own thread: mpv keeps a playlist
/// connection open while segments are fetched from the upstream origin.
fn serve(
    listener: TcpListener,
    upstream: Upstream,
    stop: Arc<AtomicBool>,
    live_latched: Arc<AtomicBool>,
) {
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let upstream = upstream.clone();
                let live_latched = live_latched.clone();
                thread::spawn(move || {
                    let _ = handle_connection(stream, &upstream, &live_latched);
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(60));
            }
            Err(_) => thread::sleep(Duration::from_millis(60)),
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    upstream: &Upstream,
    live_latched: &Arc<AtomicBool>,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut request = Vec::new();
    let mut chunk = [0u8; 512];
    while request.len() < MAX_REQUEST_BYTES {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }

    let text = String::from_utf8_lossy(&request);
    let mut parts = text.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let head_only = method == "HEAD";
    if method != "GET" && !head_only {
        return respond(
            &mut stream,
            405,
            "Method Not Allowed",
            TEXT,
            b"method not allowed",
            false,
        );
    }

    let (status, ctype, body) = route(target, upstream, live_latched);
    respond(
        &mut stream,
        status,
        status_text(status),
        ctype,
        &body,
        head_only,
    )
}

fn route(
    target: &str,
    upstream: &Upstream,
    live_latched: &Arc<AtomicBool>,
) -> (u16, &'static str, Vec<u8>) {
    let path = target.split('?').next().unwrap_or(target);
    if path == "/master.m3u8" || path == "/master.m3u8/" {
        return match fetch_text_retry(&upstream.master) {
            Ok(text) => (
                200,
                M3U8,
                rewrite_master_playlist(&text, &upstream.master).into_bytes(),
            ),
            Err(err) => {
                eprintln!("dvr: master playlist could not be fetched: {err:#}");
                (502, TEXT, b"upstream error".to_vec())
            }
        };
    }

    if let Some(quality) = media_quality(path) {
        let media_url = format!("{}{quality}/playlist.m3u8", upstream.dir);
        return match fetch_text_retry(&media_url) {
            Ok(text) => {
                if let Some(length) = playlist_duration(&text) {
                    let entry = PlaylistLength {
                        seconds: length,
                        fetched_at: fmt::now_epoch(),
                    };
                    if let Ok(mut guard) = upstream.playlist.lock() {
                        *guard = Some(entry);
                    }
                }
                if let Some(stamp) = first_program_date(&text) {
                    if let Ok(mut guard) = upstream.first_pdt.lock() {
                        *guard = Some(stamp);
                    }
                }
                let fresh = playlist_is_live(&text, fmt::now_epoch());
                // Latch 'live' once: a transient >90s TDTG gap must not re-add
                // ENDLIST and freeze mpv's playlist refreshes.
                if fresh {
                    live_latched.store(true, Ordering::Relaxed);
                }
                let live = live_latched.load(Ordering::Relaxed) || fresh;
                (
                    200,
                    M3U8,
                    rewrite_media_playlist(&text, &media_url, live).into_bytes(),
                )
            }
            Err(err) => {
                eprintln!("dvr: media playlist could not be fetched: {err:#}");
                (502, TEXT, b"upstream error".to_vec())
            }
        };
    }

    (404, TEXT, b"not found".to_vec())
}

/// Total duration of a media playlist. Kick's IVS VOD reports it directly as
/// `#EXT-X-TWITCH-TOTAL-SECS`; fall back to summing `#EXTINF` values. Both give
/// the real end of the recording, unlike `now - created_at`.
fn playlist_duration(text: &str) -> Option<f64> {
    for line in text.lines() {
        if let Some(value) = line
            .trim()
            .strip_prefix("#EXT-X-TWITCH-TOTAL-SECS:")
            .and_then(|value| value.trim().parse::<f64>().ok())
        {
            if value.is_finite() && value > 0.0 {
                return Some(value);
            }
        }
    }
    let mut total = 0.0;
    let mut segments = 0;
    for line in text.lines() {
        let Some(value) = line.trim().strip_prefix("#EXTINF:") else {
            continue;
        };
        let Some(seconds) = value
            .split(',')
            .next()
            .and_then(|part| part.trim().parse::<f64>().ok())
        else {
            continue;
        };
        if !seconds.is_finite() || seconds < 0.0 {
            continue;
        }
        total += seconds;
        segments += 1;
    }
    (segments > 0 && total > 0.0).then_some(total)
}

/// Fetches `url`, retrying once after a short pause so a single transient
/// network hiccup does not break playlist refreshes. Total time is bounded so a
/// hung upstream cannot stall mpv's request (~10s, then a quick 502).
fn fetch_text_retry(url: &str) -> Result<String> {
    match api::get_text_with_timeout(url, Duration::from_secs(8)) {
        Ok(text) => Ok(text),
        Err(first) => {
            thread::sleep(Duration::from_millis(150));
            match api::get_text_with_timeout(url, Duration::from_secs(2)) {
                Ok(text) => Ok(text),
                Err(second) => {
                    eprintln!("dvr: retry after error: {first:#}");
                    Err(second)
                }
            }
        }
    }
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    ctype: &str,
    body: &[u8],
    head_only: bool,
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {ctype}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-cache, no-store, must-revalidate\r\n\
         Pragma: no-cache\r\n\
         Expires: 0\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        502 => "Bad Gateway",
        _ => "Error",
    }
}

fn parent_dir(url: &str) -> String {
    match url.rfind('/') {
        Some(index) => url[..=index].to_string(),
        None => String::new(),
    }
}

/// Extracts the quality name from `/<quality>/playlist.m3u8`.
/// `None` for any other path, including attempts to escape the upstream
/// directory (`/../playlist.m3u8`).
pub fn media_quality(path: &str) -> Option<&str> {
    let path = path.trim_start_matches('/');
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() < 2 || parts[parts.len() - 1] != "playlist.m3u8" {
        return None;
    }
    let quality = parts[parts.len() - 2];
    let valid = !quality.is_empty()
        && quality.len() <= 32
        && quality
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    valid.then_some(quality)
}

/// Master playlists are served unchanged except for subtitle `URI=` values,
/// which are resolved against the upstream origin. Variant lines stay
/// relative, so the player requests them from this proxy again.
pub fn rewrite_master_playlist(text: &str, base_url: &str) -> String {
    let mut out = String::with_capacity(text.len() + 128);
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.starts_with('#') && line.contains("URI=\"") {
            out.push_str(&rewrite_tag_uris(line, base_url));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// Rewrites a media playlist for the proxy.
///
/// * segment (and `EXT-X-MAP`/`EXT-X-KEY`) URIs become absolute upstream URLs;
/// * `#EXT-X-ENDLIST` is dropped while `live` is true;
/// * `#EXT-X-TARGETDURATION` is clamped so playlist refreshes stay reasonable.
pub fn rewrite_media_playlist(text: &str, base_url: &str, live: bool) -> String {
    let mut out = String::with_capacity(text.len() + 1024);
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            out.push('\n');
            continue;
        }
        if line.starts_with("#EXT-X-ENDLIST") {
            if !live {
                out.push_str(line);
                out.push('\n');
            }
            continue;
        }
        if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            let seconds = value.trim().parse::<f64>().unwrap_or(MAX_TARGET_DURATION);
            let seconds = seconds.clamp(MIN_TARGET_DURATION, MAX_TARGET_DURATION);
            out.push_str(&format!(
                "#EXT-X-TARGETDURATION:{}\n",
                seconds.round() as u32
            ));
            continue;
        }
        if line.starts_with('#') {
            out.push_str(&rewrite_tag_uris(line, base_url));
            out.push('\n');
            continue;
        }
        out.push_str(&api::resolve_url(base_url, line));
        out.push('\n');
    }
    out
}

/// Resolves every `URI="..."` attribute of an HLS tag against `base`.
fn rewrite_tag_uris(line: &str, base: &str) -> String {
    let mut out = String::with_capacity(line.len() + 64);
    let mut rest = line;
    while let Some(start) = rest.find("URI=\"") {
        let (before, after) = rest.split_at(start + 5);
        out.push_str(before);
        let Some(end) = after.find('"') else {
            out.push_str(after);
            return out;
        };
        out.push_str(&api::resolve_url(base, &after[..end]));
        out.push('"');
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Whether a media playlist belongs to a recording that is still growing.
///
/// Upstream adds `#EXT-X-ENDLIST` on every refresh even while the recording is
/// running, so the end marker alone cannot be trusted. A fresh
/// `#ID3-EQUIV-TDTG` timestamp is the reliable signal.
pub fn playlist_is_live(text: &str, now: i64) -> bool {
    let has_endlist = text
        .lines()
        .any(|line| line.trim_start().starts_with("#EXT-X-ENDLIST"));
    if !has_endlist {
        return true;
    }
    // A timestamp in the future (clock skew) is treated as fresh.
    last_freshness_stamp(text).is_some_and(|stamp| now.saturating_sub(stamp) <= LIVE_WINDOW_SECS)
}

/// `#ID3-EQUIV-TDTG` (what Kick adds on refresh) or, failing that, the last
/// `#EXT-X-PROGRAM-DATE-TIME`, as Unix time.
fn last_freshness_stamp(text: &str) -> Option<i64> {
    tdtg_epoch(text).or_else(|| last_program_date(text))
}

/// Timestamp of the first `#EXT-X-PROGRAM-DATE-TIME`, as Unix time. This is the
/// recording's timeline origin; adding a playback position to it gives the real
/// time at which that frame was broadcast.
fn first_program_date(text: &str) -> Option<i64> {
    for line in text.lines() {
        if let Some(value) = line.trim().strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            if let Some(stamp) = fmt::parse_utc(value.trim()) {
                return Some(stamp);
            }
        }
    }
    None
}

/// Timestamp of the last `#EXT-X-PROGRAM-DATE-TIME`, as Unix time.
fn last_program_date(text: &str) -> Option<i64> {
    let mut last = None;
    for line in text.lines() {
        if let Some(value) = line.trim().strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            if let Some(stamp) = fmt::parse_utc(value.trim()) {
                last = Some(stamp);
            }
        }
    }
    last
}

fn tdtg_epoch(text: &str) -> Option<i64> {
    // A live recording can carry one TDTG per segment; the most recent one
    // reflects freshness, not the first.
    let mut last = None;
    for line in text.lines() {
        if let Some(value) = line.trim().strip_prefix("#ID3-EQUIV-TDTG:") {
            if let Some(stamp) = fmt::parse_utc(value.trim()) {
                last = Some(stamp);
            }
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://stream.kick.com/abc/ivs/v1/1/ch/media/hls/480p30/playlist.m3u8";

    fn playlist(endlist: bool) -> String {
        let end = if endlist { "#EXT-X-ENDLIST\n" } else { "" };
        format!(
            "#EXTM3U\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-TARGETDURATION:14\n\
             #EXT-X-PLAYLIST-TYPE:EVENT\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXTINF:12.500,\n\
             0.ts\n\
             #EXTINF:12.500,\n\
             1.ts\n\
             {end}"
        )
    }

    #[test]
    fn makes_segment_uris_absolute_and_drops_endlist_while_live() {
        let out = rewrite_media_playlist(&playlist(true), BASE, true);
        assert!(out.contains("https://stream.kick.com/abc/ivs/v1/1/ch/media/hls/480p30/0.ts"));
        assert!(out.contains("https://stream.kick.com/abc/ivs/v1/1/ch/media/hls/480p30/1.ts"));
        assert!(!out.contains("#EXT-X-ENDLIST"));
        assert!(out.contains("#EXT-X-TARGETDURATION:14"));
    }

    #[test]
    fn keeps_endlist_for_a_finished_recording() {
        let out = rewrite_media_playlist(&playlist(true), BASE, false);
        assert!(out.contains("#EXT-X-ENDLIST"));
    }

    #[test]
    fn clamps_target_duration() {
        let fast = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n";
        assert!(rewrite_media_playlist(fast, BASE, true).contains("#EXT-X-TARGETDURATION:5"));

        let slow = "#EXTM3U\n#EXT-X-TARGETDURATION:120\n";
        assert!(rewrite_media_playlist(slow, BASE, true).contains("#EXT-X-TARGETDURATION:30"));
    }

    #[test]
    fn maps_a_recording_position_to_its_live_lag() {
        let text = "#EXTM3U\n\
                    #EXT-X-PROGRAM-DATE-TIME:2027-01-15T08:00:00\n\
                    #EXTINF:10.0,\n0.ts\n";
        let first = first_program_date(text);
        assert_eq!(first, fmt::parse_utc("2027-01-15T08:00:00"));
        let first = first.unwrap();
        // The frame at position 100 was broadcast at first+100; now is +130.
        assert_eq!(wall_lag(first + 130, first, 100.0), Some(30.0));
        assert_eq!(wall_lag(first + 90, first, 100.0), None);
    }

    #[test]
    fn reads_the_playlists_total_length() {
        assert_eq!(playlist_duration(&playlist(true)), Some(25.0));
        assert_eq!(playlist_duration("#EXTM3U\n#EXTINF:2.5,\n0.ts\n"), Some(2.5));
        assert_eq!(playlist_duration("#EXTM3U\n"), None);
        // Kick's IVS VOD publishes the length directly; prefer that.
        let kick = "#EXTM3U\n#EXT-X-TWITCH-TOTAL-SECS:24721.630\n\
                    #EXTINF:10.0,\n0.ts\n";
        assert_eq!(playlist_duration(kick), Some(24721.63));
    }

    #[test]
    fn edge_advances_between_playlist_refreshes() {
        let now = 1_800_000_000;
        let entry = PlaylistLength {
            seconds: 100.0,
            fetched_at: now - 30,
        };
        // The playlist said 100s 30s ago; the recording is now ~130s long.
        assert_eq!(advancing_length(&entry, now), 130.0);
        assert_eq!(advancing_length(&entry, now - 100), 100.0);
    }

    #[test]
    fn rewrites_map_and_key_uris() {
        let text = "#EXTM3U\n\
                    #EXT-X-MAP:URI=\"init.mp4\"\n\
                    #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n";
        let out = rewrite_media_playlist(text, BASE, true);
        assert!(out
            .contains("URI=\"https://stream.kick.com/abc/ivs/v1/1/ch/media/hls/480p30/init.mp4\""));
        assert!(out
            .contains("URI=\"https://stream.kick.com/abc/ivs/v1/1/ch/media/hls/480p30/key.bin\""));
    }

    #[test]
    fn master_uris_are_resolved_but_variants_stay_relative() {
        let text = "#EXTM3U\n\
                    #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",URI=\"subtitles/en/playlist.m3u8\"\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=640x360\n\
                    360p30/playlist.m3u8\n";
        let out = rewrite_master_playlist(
            text,
            "https://stream.kick.com/abc/ivs/v1/1/ch/media/hls/master.m3u8",
        );
        assert!(out.contains(
            "URI=\"https://stream.kick.com/abc/ivs/v1/1/ch/media/hls/subtitles/en/playlist.m3u8\""
        ));
        assert!(out.contains("\n360p30/playlist.m3u8\n"));
    }

    #[test]
    fn detects_a_running_recording_from_tdtg() {
        let now = 1_800_000_000;
        let fresh = format!(
            "#EXTM3U\n#ID3-EQUIV-TDTG:2027-01-15T08:00:00\n{end}",
            end = "#EXT-X-ENDLIST\n"
        );
        // 2027-01-15 08:00:00 UTC = 1800000000
        assert_eq!(fmt::parse_utc("2027-01-15T08:00:00"), Some(now));
        assert!(playlist_is_live(&fresh, now));
        assert!(playlist_is_live(&fresh, now + 60));
        assert!(!playlist_is_live(&fresh, now + 120));
        assert!(playlist_is_live("#EXTM3U\n#EXTINF:1,\n0.ts\n", now));
        assert!(!playlist_is_live("#EXTM3U\n#EXT-X-ENDLIST\n", now));
    }

    #[test]
    fn uses_the_most_recent_tdtg() {
        let now = 1_800_000_000;
        // first TDTG is stale, last is fresh -> still live
        let text = "#EXTM3U\n#ID3-EQUIV-TDTG:2020-01-01T00:00:00\n#EXTINF:1,\n0.ts\n#ID3-EQUIV-TDTG:2027-01-15T08:00:00\n#EXT-X-ENDLIST\n";
        assert_eq!(fmt::parse_utc("2027-01-15T08:00:00"), Some(now));
        assert!(playlist_is_live(text, now));
    }

    #[test]
    fn extracts_only_safe_quality_paths() {
        assert_eq!(media_quality("/480p30/playlist.m3u8"), Some("480p30"));
        assert_eq!(media_quality("/media/720p60/playlist.m3u8"), Some("720p60"));
        assert_eq!(media_quality("/480p30/0.ts"), None);
        assert_eq!(media_quality("/../playlist.m3u8"), None);
        assert_eq!(media_quality("/a%2f..%2f/playlist.m3u8"), None);
        assert_eq!(media_quality("/master.m3u8"), None);
    }

    // ---- end-to-end: proxy against a local mock origin ----

    const MASTER: &str = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360\n\
        480p30/playlist.m3u8\n";

    // A timestamp far in the future keeps the playlist "live" without relying
    // on the wall clock.
    const MEDIA: &str = "#EXTM3U\n\
        #EXT-X-VERSION:3\n\
        #EXT-X-TARGETDURATION:14\n\
        #ID3-EQUIV-TDTG:2099-01-01T00:00:00\n\
        #EXT-X-PLAYLIST-TYPE:EVENT\n\
        #EXT-X-MEDIA-SEQUENCE:0\n\
        #EXTINF:12.500,\n\
        0.ts\n\
        #EXTINF:12.500,\n\
        1.ts\n\
        #EXT-X-ENDLIST\n";

    fn mock_origin() -> (String, Arc<AtomicBool>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buf = [0u8; 4096];
                        let read = stream.read(&mut buf).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..read]);
                        let body = if request.contains("/master.m3u8") {
                            MASTER
                        } else {
                            MEDIA
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        (format!("http://{addr}/abc/media/hls/master.m3u8"), stop)
    }

    fn http_get(url: &str) -> String {
        let rest = url.strip_prefix("http://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        let mut stream = TcpStream::connect(host).unwrap();
        stream
            .write_all(
                format!("GET /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
            .split("\r\n\r\n")
            .nth(1)
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn proxy_serves_rewritten_playlists() {
        let (master, stop) = mock_origin();
        let proxy = DvrProxy::start(&master, fmt::now_epoch()).unwrap();

        let served_master = http_get(&proxy.master_url());
        assert!(served_master.contains("480p30/playlist.m3u8"));

        let served_media = http_get(&format!("http://{}/480p30/playlist.m3u8", proxy.addr));
        assert!(!served_media.contains("#EXT-X-ENDLIST"));
        assert!(served_media.contains("/abc/media/hls/480p30/0.ts"));
        assert!(served_media.starts_with("#EXTM3U"));

        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn elapsed_secs_uses_the_real_playlist_length() {
        let (master, stop) = mock_origin();
        // Start long ago so the wall-clock fallback would be huge.
        let proxy = DvrProxy::start(&master, fmt::now_epoch() - 3600).unwrap();
        assert!(proxy.elapsed_secs() > 3500.0);

        let served = http_get(&format!("http://{}/480p30/playlist.m3u8", proxy.addr));
        assert!(served.starts_with("#EXTM3U"));
        // The mock media playlist has two 12.5s segments; the estimated edge
        // then advances in real time from that measured length.
        let edge = proxy.elapsed_secs();
        assert!((25.0..=26.0).contains(&edge), "unexpected edge: {edge}");
        assert_eq!(proxy.behind_secs(edge - 5.0), 5.0);

        stop.store(true, Ordering::Relaxed);
    }

    // Proxy lifetime: shared `Arc`. Two holders; dropping one keeps serving;
    // dropping the last closes the listener.
    #[test]
    fn proxy_lives_with_arc_holders() {
        let (master, stop) = mock_origin();
        let proxy = DvrProxy::start(&master, fmt::now_epoch()).unwrap();
        let proxy_addr = proxy.addr;
        let second = proxy.clone(); // e.g. `Media.dvr` + a page/player clone

        drop(proxy); // one holder dropped
        // still served by the remaining holder
        let served = http_get(&second.master_url());
        assert!(served.starts_with("#EXTM3U"));

        drop(second); // last holder dropped -> proxy dropped
        // give the accept thread a moment to observe `stop` and close
        std::thread::sleep(Duration::from_millis(200));
        // listener is closed; connecting fails
        assert!(std::net::TcpStream::connect(proxy_addr).is_err());

        stop.store(true, Ordering::Relaxed);
    }
}
