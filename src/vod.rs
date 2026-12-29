//! Local proxy for replays: strips Kick's pre-roll ad from the HLS playlists.
//!
//! Kick prepends a short group of ad segments to every replay playlist, then
//! inserts an `EXT-X-DISCONTINUITY` before the actual recording. Seeking past
//! that boundary makes mpv stall (audio queues fill, no video frames arrive), so
//! the ad has to be removed from the playlist instead. An interrupted stream
//! also gets a discontinuity where it resumed — that one follows hours of
//! recording, not an ad, so only a first group shorter than 60s is stripped.
//!
//! The proxy serves a rewritten master whose variants point back to it, and a
//! rewritten media playlist per variant with the ad segments dropped and all
//! remaining segment URIs made absolute. Segment bytes are fetched straight
//! from Kick's CDN by the player; only playlists pass through this server.

use crate::api;
use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const MAX_REQUEST_BYTES: usize = 16 * 1024;
const M3U8: &str = "application/vnd.apple.mpegurl";
const TEXT: &str = "text/plain; charset=utf-8";

/// Loopback proxy for one replay.
#[derive(Debug)]
pub struct VodProxy {
    addr: SocketAddr,
    master: String,
    variants: Vec<String>,
    stop: Arc<AtomicBool>,
}

impl VodProxy {
    /// Starts the proxy after reading the master playlist and its variants.
    pub fn start(master_url: &str) -> Result<Arc<Self>> {
        let master_url = master_url.trim();
        if !(master_url.starts_with("http://") || master_url.starts_with("https://")) {
            bail!("invalid replay URL");
        }
        let text = api::get_text_with_timeout(master_url, Duration::from_secs(10))
            .context("could not read the replay playlist")?;
        let variants = variant_urls(master_url, &text);
        if variants.is_empty() {
            bail!("replay playlist has no quality variants");
        }

        let listener =
            TcpListener::bind(("127.0.0.1", 0)).context("could not bind the replay proxy")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let proxy = Arc::new(Self {
            addr,
            master: master_url.to_string(),
            variants,
            stop: stop.clone(),
        });
        let upstream = Upstream {
            addr: addr.to_string(),
            master: proxy.master.clone(),
            variants: proxy.variants.clone(),
        };
        thread::Builder::new()
            .name("kick-vod".into())
            .spawn(move || serve(listener, upstream, stop))
            .context("could not start the replay proxy thread")?;
        Ok(proxy)
    }

    /// URL handed to mpv for ad-free playback.
    pub fn master_url(&self) -> String {
        format!("http://{}/master.m3u8", self.addr)
    }
}

impl Drop for VodProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the accept loop so it sees the flag immediately.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
    }
}

#[derive(Clone)]
struct Upstream {
    addr: String,
    master: String,
    variants: Vec<String>,
}

fn serve(listener: TcpListener, upstream: Upstream, stop: Arc<AtomicBool>) {
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let upstream = upstream.clone();
                thread::spawn(move || {
                    let _ = handle_connection(stream, &upstream);
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(60));
            }
            Err(_) => thread::sleep(Duration::from_millis(60)),
        }
    }
}

fn handle_connection(mut stream: TcpStream, upstream: &Upstream) -> std::io::Result<()> {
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

    let (status, ctype, body) = route(target, upstream);
    respond(
        &mut stream,
        status,
        status_text(status),
        ctype,
        &body,
        head_only,
    )
}

fn route(target: &str, upstream: &Upstream) -> (u16, &'static str, Vec<u8>) {
    let path = target.split('?').next().unwrap_or(target);
    if path == "/master.m3u8" || path == "/master.m3u8/" {
        return match api::get_text_with_timeout(&upstream.master, Duration::from_secs(10)) {
            Ok(text) => (
                200,
                M3U8,
                rewrite_master(&text, &upstream.master, &upstream.addr).into_bytes(),
            ),
            Err(err) => {
                eprintln!("vod: master playlist could not be fetched: {err:#}");
                (502, TEXT, b"upstream error".to_vec())
            }
        };
    }

    if let Some(index) = media_index(path) {
        return match upstream.variants.get(index) {
            Some(url) => match api::get_text_with_timeout(url, Duration::from_secs(10)) {
                Ok(text) => (200, M3U8, strip_ad(&text, url).into_bytes()),
                Err(err) => {
                    eprintln!("vod: media playlist could not be fetched: {err:#}");
                    (502, TEXT, b"upstream error".to_vec())
                }
            },
            None => (404, TEXT, b"not found".to_vec()),
        };
    }

    (404, TEXT, b"not found".to_vec())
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

/// Variant URLs of an HLS master, in playlist order.
fn variant_urls(base: &str, text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| api::resolve_url(base, line))
        .collect()
}

/// `/v/{index}.m3u8` -> index. Rejects traversal and any other path.
fn media_index(path: &str) -> Option<usize> {
    let rest = path.strip_prefix("/v/")?.strip_suffix(".m3u8")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// Keeps the master's tags, resolves subtitle URIs upstream, and points every
/// variant at this proxy so its playlist can be cleaned before mpv sees it.
fn rewrite_master(text: &str, base: &str, addr: &str) -> String {
    let mut out = String::with_capacity(text.len() + 128);
    let mut index = 0;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            out.push('\n');
        } else if line.starts_with('#') {
            out.push_str(&rewrite_tag_uris(line, base));
            out.push('\n');
        } else {
            out.push_str(&format!("http://{addr}/v/{index}.m3u8\n"));
            index += 1;
        }
    }
    out
}

/// A first segment group at least this long is recording, not a pre-roll ad
/// (real ads run ~30s). Interrupted streams carry an `EXT-X-DISCONTINUITY`
/// where playback resumed, hours into the playlist.
const MAX_AD_SECS: f64 = 60.0;

/// Lines occupied by the pre-roll ad: from the first segment tag up to (but
/// not including) the `EXT-X-DISCONTINUITY` that precedes the real content.
/// Only returned when that first group totals under [`MAX_AD_SECS`]; a longer
/// group is the recording itself and nothing is stripped. Shared with the
/// downloader so offline replays are ad-free too.
pub fn ad_range(text: &str) -> Option<(usize, usize)> {
    let lines: Vec<&str> = text.lines().collect();
    let first_inf = lines
        .iter()
        .position(|line| line.trim().starts_with("#EXTINF:"))?;
    let mut segments = 0;
    let mut duration = 0.0;
    for (index, line) in lines.iter().enumerate().skip(first_inf) {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            segments += 1;
            let seconds = rest
                .split(',')
                .next()
                .and_then(|part| part.trim().parse::<f64>().ok());
            // An unparsable duration cannot prove a short ad; keep everything.
            match seconds {
                Some(seconds) if seconds.is_finite() && seconds >= 0.0 => duration += seconds,
                _ => return None,
            }
        } else if line == "#EXT-X-DISCONTINUITY" && segments > 0 {
            return (duration < MAX_AD_SECS).then_some((first_inf, index));
        }
    }
    None
}

/// Drops the ad segment group at the start of a media playlist. The content
/// begins at the first `EXT-X-DISCONTINUITY`, unless that group is too long
/// to be an ad (see [`ad_range`]), in which case the playlist is kept whole.
fn strip_ad(text: &str, base: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let Some((first_inf, cut)) = ad_range(text) else {
        return rewrite_all(&lines, base);
    };

    let mut out = String::with_capacity(text.len());
    // Playlist tags before the first segment (version, target duration, ...),
    // then the discontinuity and everything from the real recording onward.
    for line in lines[..first_inf]
        .iter()
        .chain(lines[cut..].iter())
    {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            out.push('\n');
        } else if line.starts_with('#') {
            out.push_str(&rewrite_tag_uris(line, base));
            out.push('\n');
        } else {
            out.push_str(&api::resolve_url(base, line));
            out.push('\n');
        }
    }
    out
}

fn rewrite_all(lines: &[&str], base: &str) -> String {
    let mut out = String::new();
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            out.push('\n');
        } else if line.starts_with('#') {
            out.push_str(&rewrite_tag_uris(line, base));
            out.push('\n');
        } else {
            out.push_str(&api::resolve_url(base, line));
            out.push('\n');
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_the_ad_and_keeps_the_content() {
        let playlist = "#EXTM3U\n\
            #EXT-X-VERSION:3\n\
            #EXT-X-DISCONTINUITY\n\
            #EXTINF:2.0,\nad/0.ts\n\
            #EXTINF:2.0,\nad/1.ts\n\
            #EXT-X-DISCONTINUITY\n\
            #EXTINF:10.0,\ncontent/0.ts\n\
            #EXTINF:10.0,\ncontent/1.ts\n";
        let out = strip_ad(playlist, "https://cdn.example.com/v/0.m3u8");
        assert!(out.contains("#EXT-X-VERSION:3"));
        assert!(!out.contains("ad/"));
        assert!(out.contains("https://cdn.example.com/v/content/0.ts"));
        assert_eq!(out.matches("#EXTINF:").count(), 2);
        assert!(out.matches("#EXT-X-DISCONTINUITY\n").count() >= 1);
    }

    #[test]
    fn keeps_a_long_first_group_before_a_discontinuity() {
        // Interrupted stream: the discontinuity marks where it resumed, hours
        // in — not an ad boundary. Nothing may be dropped.
        let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
        for i in 0..7 {
            playlist.push_str(&format!("#EXTINF:10.0,\ncontent/{i}.ts\n"));
        }
        playlist.push_str("#EXT-X-DISCONTINUITY\n#EXTINF:10.0,\ncontent/7.ts\n");
        let out = strip_ad(&playlist, "https://cdn.example.com/v/0.m3u8");
        assert_eq!(out.matches("#EXTINF:").count(), 8);
        assert!(out.contains("https://cdn.example.com/v/content/0.ts"));
        assert!(out.contains("https://cdn.example.com/v/content/7.ts"));
        assert_eq!(ad_range(&playlist), None);
    }

    #[test]
    fn keeps_a_first_group_of_exactly_sixty_seconds() {
        let playlist = "#EXTM3U\n\
            #EXTINF:30.0,\ncontent/0.ts\n#EXTINF:30.0,\ncontent/1.ts\n\
            #EXT-X-DISCONTINUITY\n#EXTINF:10.0,\ncontent/2.ts\n";
        assert_eq!(ad_range(playlist), None);
        let out = strip_ad(playlist, "https://cdn.example.com/v/0.m3u8");
        assert_eq!(out.matches("#EXTINF:").count(), 3);
    }

    #[test]
    fn keeps_a_playlist_without_an_ad_group() {
        let playlist = "#EXTM3U\n#EXTINF:10.0,\ncontent/0.ts\n#EXTINF:10.0,\ncontent/1.ts\n";
        let out = strip_ad(playlist, "https://cdn.example.com/v/0.m3u8");
        assert_eq!(out.matches("#EXTINF:").count(), 2);
        assert!(out.contains("https://cdn.example.com/v/content/0.ts"));
    }

    #[test]
    fn maps_variants_to_proxy_paths() {
        let master = "#EXTM3U\n\
            #EXT-X-STREAM-INF:RESOLUTION=1280x720\nhttps://cdn.example.com/720.m3u8\n\
            #EXT-X-STREAM-INF:RESOLUTION=1920x1080\nhttps://cdn.example.com/1080.m3u8\n";
        let out = rewrite_master(master, "https://kick.example/master.m3u8", "127.0.0.1:1234");
        assert!(out.contains("http://127.0.0.1:1234/v/0.m3u8"));
        assert!(out.contains("http://127.0.0.1:1234/v/1.m3u8"));
        assert_eq!(media_index("/v/1.m3u8"), Some(1));
        assert_eq!(media_index("/v/../master.m3u8"), None);
    }
}
