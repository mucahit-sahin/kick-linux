//! Persistent state for followed channels and player settings.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Followed {
    pub slug: String,
    pub name: String,
}

/// Identity of a replay whose progress is remembered. Kick rotates the signed
/// playback URL, so it cannot be used as a long-lived key; the channel slug and
/// replay id are stable instead. The URL is only a hint for resolving playback.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ResumeVideo {
    /// Last known playback URL (may be empty when Kick omits `source`).
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub subtitle: String,
    pub position: f64,
    pub duration: Option<f64>,
    /// Stable key used in `resume_positions`.
    #[serde(default)]
    pub key: String,
    /// Channel slug, used to resolve a fresh playback URL when resuming.
    #[serde(default)]
    pub slug: String,
    /// Replay id in Kick's v2 video list, used to resolve a fresh URL.
    #[serde(default)]
    pub vod_id: Option<u64>,
}

/// Data attached to a playing replay so its position can be saved even when
/// playback goes through the local ad-stripping proxy.
#[derive(Clone, Debug)]
pub struct ResumeMeta {
    pub key: String,
    pub url: String,
    pub slug: String,
    pub vod_id: Option<u64>,
}

impl ResumeVideo {
    /// Key used by older versions, or by entries saved without an id.
    pub fn key(&self) -> String {
        if !self.key.is_empty() {
            self.key.clone()
        } else if !self.slug.is_empty() {
            if let Some(id) = self.vod_id {
                format!("{}#{}", self.slug, id)
            } else {
                self.url.clone()
            }
        } else {
            self.url.clone()
        }
    }

    pub fn resume_meta(&self) -> ResumeMeta {
        ResumeMeta {
            key: self.key(),
            url: self.url.clone(),
            slug: self.slug.clone(),
            vod_id: self.vod_id,
        }
    }
}

/// A replay that was downloaded for offline playback.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DownloadItem {
    /// Stable identifier, also used as the name of the storage directory.
    pub id: String,
    pub title: String,
    pub channel: String,
    pub channel_slug: String,
    pub subtitle: String,
    /// Human-readable quality label chosen at download time.
    pub quality: String,
    /// Original online master URL (used to avoid duplicate downloads).
    pub master: String,
    /// Directory under `downloads_dir()` holding the playlist and segments.
    pub dir: String,
    pub duration: Option<f64>,
    #[serde(default)]
    pub position: f64,
    /// Total number of bytes downloaded.
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub followed: Vec<Followed>,
    #[serde(default = "default_volume")]
    pub volume: f64,
    #[serde(default)]
    pub muted: bool,
    /// Automatically skip silent parts in VODs.
    #[serde(default)]
    pub skip_silence: bool,
    /// Derive the noise threshold from the audio instead of using a fixed value.
    #[serde(default)]
    pub auto_silence: bool,
    /// Audio level threshold (dB) below which audio counts as silence.
    #[serde(default = "default_silence_noise")]
    pub silence_noise_db: i32,
    /// Minimum silence duration to report (seconds).
    #[serde(default = "default_silence_duration")]
    pub silence_duration: f64,
    /// Show Discord Rich Presence while watching a stream or replay.
    /// Off by default.
    #[serde(default)]
    pub discord_rpc: bool,
    /// Quality tier chosen in the player (e.g. "720p"), reused for the next
    /// video or livestream. `None` means automatic (best available).
    #[serde(default)]
    pub quality: Option<String>,
    #[serde(default)]
    pub resume_positions: HashMap<String, f64>,
    #[serde(default)]
    pub resume_videos: Vec<ResumeVideo>,
    #[serde(default)]
    pub downloads: Vec<DownloadItem>,
}

fn default_volume() -> f64 {
    100.0
}

fn default_silence_noise() -> i32 {
    -35
}

fn default_silence_duration() -> f64 {
    0.5
}

impl Default for Config {
    fn default() -> Self {
        Self {
            followed: Vec::new(),
            language: "auto".to_string(),
            volume: default_volume(),
            muted: false,
            skip_silence: false,
            auto_silence: false,
            silence_noise_db: default_silence_noise(),
            silence_duration: default_silence_duration(),
            discord_rpc: false,
            quality: None,
            resume_positions: HashMap::new(),
            resume_videos: Vec::new(),
            downloads: Vec::new(),
        }
    }
}

impl Config {
    pub fn is_following(&self, slug: &str) -> bool {
        self.followed.iter().any(|f| f.slug == slug)
    }

    pub fn add(&mut self, slug: &str, name: &str) -> bool {
        if self.is_following(slug) {
            return false;
        }
        self.followed.push(Followed {
            slug: slug.to_string(),
            name: name.to_string(),
        });
        self.followed.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        true
    }

    pub fn remove(&mut self, slug: &str) -> bool {
        let before = self.followed.len();
        self.followed.retain(|f| f.slug != slug);
        before != self.followed.len()
    }
}

pub fn config_dir() -> PathBuf {
    gtk::glib::user_config_dir().join("kick-lite")
}

/// Where downloaded HLS playlists and their segments are stored.
/// Media files belong in the data directory, not next to the settings.
pub fn downloads_dir() -> PathBuf {
    gtk::glib::user_data_dir().join("kick-lite").join("downloads")
}

fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn load() -> Config {
    let path = config_path();
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
            eprintln!("Could not read settings file ({}): {err}", path.display());
            Config::default()
        }),
        Err(_) => Config::default(),
    }
}

pub fn save(cfg: &Config) -> Result<()> {
    let dir = config_dir();
    fs::create_dir_all(&dir)?;
    let tmp = dir.join("config.json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(cfg)?)?;
    fs::rename(tmp, config_path())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn discord_rich_presence_is_off_by_default() {
        assert!(!Config::default().discord_rpc);
    }

    #[test]
    fn discord_rich_presence_defaults_to_off_when_missing_from_json() {
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(!cfg.discord_rpc);
    }

    #[test]
    fn remembered_quality_defaults_to_auto() {
        assert_eq!(Config::default().quality, None);
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.quality, None);
    }

    #[test]
    fn resume_entries_without_a_key_use_the_old_url_key() {
        let legacy: super::ResumeVideo = serde_json::from_str(
            r#"{"url":"https://cdn.example.com/old.m3u8","title":"Show","position":12.5,"duration":100.0}"#,
        )
        .unwrap();
        assert_eq!(legacy.key(), "https://cdn.example.com/old.m3u8");
        assert_eq!(legacy.resume_meta().url, "https://cdn.example.com/old.m3u8");
        assert!(legacy.resume_meta().slug.is_empty());

        let current: super::ResumeVideo = serde_json::from_str(
            r#"{"url":"","title":"Show","position":12.5,"duration":100.0,"key":"xqc#42","slug":"xqc","vod_id":42}"#,
        )
        .unwrap();
        assert_eq!(current.key(), "xqc#42");
        assert_eq!(current.resume_meta().vod_id, Some(42));
    }

    #[test]
    fn remembered_quality_survives_a_config_round_trip() {
        let cfg: Config = serde_json::from_str(r#"{"quality":"720p"}"#).unwrap();
        assert_eq!(cfg.quality.as_deref(), Some("720p"));
        let json = serde_json::to_string(&cfg).unwrap();
        let restored: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.quality.as_deref(), Some("720p"));
    }
}
