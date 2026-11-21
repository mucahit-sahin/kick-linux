//! Discord Rich Presence over Discord's local IPC socket.
//!
//! This speaks the small JSON IPC protocol directly with the `std` library, so
//! the app does not need the Discord Game SDK (a prebuilt C library) or an extra
//! crate. Discord exposes a Unix socket while the desktop client is running;
//! we connect to it, perform the handshake and send `SET_ACTIVITY` frames.

use serde_json::{json, Value};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Discord Application ID registered for Kick Lite at
/// https://discord.com/developers/applications
const CLIENT_ID: &str = "1573778019498197042";

/// Optional image key uploaded to the Discord application's Art Assets page.
/// If it is missing, Discord simply omits the image; the rest still works.
const LARGE_IMAGE: &str = "kicklite";

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;

/// How long to wait before trying the socket again after a failed connection.
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// The presence to display while media is playing.
pub struct Activity {
    pub details: String,
    pub state: String,
    pub large_text: String,
    pub small_text: String,
    pub start: Option<i64>,
    pub end: Option<i64>,
    /// Label for the "watch on Kick" button (only used when `url` is set).
    pub button_label: String,
    pub url: Option<String>,
}

/// A lightweight, stateful Rich Presence client.
///
/// All methods are non-blocking (the socket is put in non-blocking mode after
/// the handshake) so they are safe to call from the GTK main loop.
pub struct RichPresence {
    enabled: bool,
    stream: Option<UnixStream>,
    /// Signature of the last activity we sent, used to avoid duplicate frames.
    last_signature: Option<String>,
    nonce: u64,
    next_try: Option<Instant>,
}

impl RichPresence {
    pub fn new() -> Self {
        Self {
            enabled: false,
            stream: None,
            last_signature: None,
            nonce: 0,
            next_try: None,
        }
    }

    /// Turns the feature on or off. Disabling clears the presence immediately
    /// and closes the socket; enabling resets the retry/duplicate state so the
    /// next `update` reconnects and publishes the current activity.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if enabled {
            self.last_signature = None;
            self.next_try = None;
        } else {
            self.clear();
            self.disconnect();
        }
    }

    /// Publishes `activity`, or clears the presence when it is `None`.
    /// Does nothing while disabled.
    pub fn update(&mut self, activity: Option<&Activity>) {
        if !self.enabled {
            return;
        }
        let Some(activity) = activity else {
            self.clear();
            return;
        };

        if self.stream.is_none() {
            if self.next_try.is_some_and(|at| Instant::now() < at) {
                return;
            }
            if !self.connect() {
                self.next_try = Some(Instant::now() + RETRY_DELAY);
                return;
            }
            self.next_try = None;
        }

        self.drain();
        if self.stream.is_none() {
            return;
        }

        let signature = activity_value(activity).to_string();
        if self.last_signature.as_deref() == Some(signature.as_str()) {
            return;
        }
        let payload = command("SET_ACTIVITY", Some(activity), self.next_nonce());
        if self.send(OP_FRAME, &payload).is_ok() {
            self.last_signature = Some(signature);
        } else {
            self.disconnect();
            self.next_try = Some(Instant::now() + RETRY_DELAY);
        }
    }

    /// Clears the presence and closes the socket. Called on application exit.
    pub fn shutdown(&mut self) {
        self.clear();
        self.disconnect();
        self.enabled = false;
    }

    fn connect(&mut self) -> bool {
        let Some(path) = socket_path() else {
            return false;
        };
        let Ok(stream) = UnixStream::connect(path) else {
            return false;
        };
        // The handshake is tiny; write it before switching to non-blocking mode.
        let handshake = json!({ "v": 1, "client_id": CLIENT_ID }).to_string();
        if write_frame(&stream, OP_HANDSHAKE, &handshake).is_err() {
            return false;
        }
        if stream.set_nonblocking(true).is_err() {
            return false;
        }
        self.stream = Some(stream);
        self.last_signature = None;
        self.drain();
        true
    }

    fn clear(&mut self) {
        if self.stream.is_none() || self.last_signature.is_none() {
            return;
        }
        let payload = command("SET_ACTIVITY", None, self.next_nonce());
        if self.send(OP_FRAME, &payload).is_err() {
            self.disconnect();
        }
        self.last_signature = None;
    }

    fn disconnect(&mut self) {
        self.stream = None;
        self.last_signature = None;
    }

    /// Discards replies from Discord so they do not pile up in the socket.
    fn drain(&mut self) {
        let mut buffer = [0u8; 4096];
        let mut broken = false;
        if let Some(stream) = self.stream.as_mut() {
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => {
                        broken = true;
                        break;
                    }
                    Ok(_) => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        broken = true;
                        break;
                    }
                }
            }
        }
        if broken {
            self.disconnect();
        }
    }

    fn send(&mut self, opcode: u32, payload: &str) -> io::Result<()> {
        match self.stream.as_mut() {
            Some(stream) => write_frame(stream, opcode, payload),
            None => Err(io::Error::new(io::ErrorKind::NotConnected, "no Discord socket")),
        }
    }

    fn next_nonce(&mut self) -> String {
        self.nonce = self.nonce.wrapping_add(1);
        format!("kick-lite-{}", self.nonce)
    }
}

impl Default for RichPresence {
    fn default() -> Self {
        Self::new()
    }
}

/// Writes one IPC frame: 4-byte opcode + 4-byte payload length (little endian)
/// followed by the JSON payload.
fn write_frame(stream: &UnixStream, opcode: u32, payload: &str) -> io::Result<()> {
    let bytes = payload.as_bytes();
    let mut header = [0u8; 8];
    header[..4].copy_from_slice(&opcode.to_le_bytes());
    header[4..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    let mut stream = stream;
    stream.write_all(&header)?;
    stream.write_all(bytes)?;
    stream.flush()
}

/// Builds the `activity` object used in a `SET_ACTIVITY` command.
fn activity_value(activity: &Activity) -> Value {
    let mut timestamps = serde_json::Map::new();
    if let Some(start) = activity.start {
        timestamps.insert("start".into(), json!(start));
    }
    if let Some(end) = activity.end {
        timestamps.insert("end".into(), json!(end));
    }

    let mut assets = serde_json::Map::new();
    assets.insert("large_image".into(), json!(LARGE_IMAGE));
    assets.insert("large_text".into(), json!(activity.large_text));
    assets.insert("small_text".into(), json!(activity.small_text));

    let buttons: Vec<Value> = activity
        .url
        .iter()
        .map(|url| {
            json!({
                "label": activity.button_label,
                "url": url,
            })
        })
        .collect();

    json!({
        "details": activity.details,
        "state": activity.state,
        "type": 3, // WATCHING
        "timestamps": timestamps,
        "assets": assets,
        "buttons": buttons,
    })
}

fn command(cmd: &str, activity: Option<&Activity>, nonce: String) -> String {
    let activity = activity.map(activity_value);
    json!({
        "cmd": cmd,
        "args": {
            "pid": std::process::id(),
            "activity": activity,
        },
        "nonce": nonce,
    })
    .to_string()
}

/// Finds the Discord IPC socket. Discord creates `discord-ipc-0` .. `-9` in the
/// runtime directory; distributions differ on whether that is XDG_RUNTIME_DIR
/// or /run/user/<uid>, so both are checked along with /tmp as a fallback.
fn socket_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("DISCORD_IPC_SOCKET") {
        let path = PathBuf::from(path);
        if path.exists() {
            return Some(path);
        }
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    if let Ok(uid) = std::env::var("UID") {
        dirs.push(PathBuf::from(format!("/run/user/{uid}")));
    } else {
        // std has no getuid; read it from the standard proc file.
        if let Ok(contents) = std::fs::read_to_string("/proc/self/status") {
            if let Some(line) = contents.lines().find(|line| line.starts_with("Uid:")) {
                if let Some(uid) = line.split_whitespace().nth(1) {
                    dirs.push(PathBuf::from(format!("/run/user/{uid}")));
                }
            }
        }
    }
    dirs.push(PathBuf::from("/tmp"));

    for dir in dirs {
        for i in 0..10 {
            let path = dir.join(format!("discord-ipc-{i}"));
            if path.exists() {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_activity() -> Activity {
        Activity {
            details: "Stream title".into(),
            state: "Canlı · kanal".into(),
            large_text: "Stream title".into(),
            small_text: "Kick Lite".into(),
            start: Some(100),
            end: Some(200),
            button_label: "Kick'te İzle".into(),
            url: Some("https://kick.com/kanal".into()),
        }
    }

    #[test]
    fn frame_has_little_endian_opcode_and_length() {
        let (sender, mut receiver) = UnixStream::pair().unwrap();
        let payload = r#"{"v":1}"#;
        write_frame(&sender, OP_HANDSHAKE, payload).unwrap();

        let mut header = [0u8; 8];
        receiver.read_exact(&mut header).unwrap();
        assert_eq!(&header[..4], &OP_HANDSHAKE.to_le_bytes());
        assert_eq!(&header[4..], &(payload.len() as u32).to_le_bytes());

        let mut body = vec![0u8; payload.len()];
        receiver.read_exact(&mut body).unwrap();
        assert_eq!(body, payload.as_bytes());
    }

    #[test]
    fn activity_payload_contains_presence_fields() {
        let value = activity_value(&sample_activity());
        assert_eq!(value["details"], "Stream title");
        assert_eq!(value["state"], "Canlı · kanal");
        assert_eq!(value["type"], 3);
        assert_eq!(value["timestamps"]["start"], 100);
        assert_eq!(value["timestamps"]["end"], 200);
        assert_eq!(value["assets"]["large_image"], LARGE_IMAGE);
        assert_eq!(value["buttons"][0]["label"], "Kick'te İzle");
        assert_eq!(value["buttons"][0]["url"], "https://kick.com/kanal");
    }

    #[test]
    fn activity_without_url_has_no_buttons() {
        let mut activity = sample_activity();
        activity.url = None;
        let value = activity_value(&activity);
        assert_eq!(value["buttons"].as_array().unwrap().len(), 0);
        assert_eq!(value["timestamps"]["end"], 200);
    }

    #[test]
    fn clear_command_sends_null_activity() {
        let payload: Value = serde_json::from_str(&command("SET_ACTIVITY", None, "n".into())).unwrap();
        assert_eq!(payload["cmd"], "SET_ACTIVITY");
        assert!(payload["args"]["activity"].is_null());
        assert_eq!(payload["nonce"], "n");
    }

    #[test]
    fn disabled_client_never_sends_a_frame() {
        let mut rpc = RichPresence::new();
        // No Discord socket exists in tests, but being disabled must be a
        // no-op regardless (no connection attempt, no state change).
        rpc.update(Some(&sample_activity()));
        assert!(rpc.stream.is_none());
        assert!(rpc.last_signature.is_none());
    }

    fn read_frame(stream: &mut UnixStream) -> (u32, Value) {
        let mut header = [0u8; 8];
        stream.read_exact(&mut header).unwrap();
        let opcode = u32::from_le_bytes(header[..4].try_into().unwrap());
        let len = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).unwrap();
        (opcode, serde_json::from_slice(&body).unwrap())
    }

    #[test]
    fn handshake_activity_and_clear_are_sent_in_order() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("kick-lite-rpc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("discord-ipc-0");
        let listener = UnixListener::bind(&socket).unwrap();

        std::env::remove_var("DISCORD_IPC_SOCKET");
        std::env::set_var("XDG_RUNTIME_DIR", &dir);

        let mut rpc = RichPresence::new();
        rpc.set_enabled(true);
        rpc.update(Some(&sample_activity()));
        // Updating with the same activity must not send another frame.
        rpc.update(Some(&sample_activity()));
        rpc.set_enabled(false);

        let (mut server, _) = listener.accept().unwrap();
        let (opcode, handshake) = read_frame(&mut server);
        assert_eq!(opcode, OP_HANDSHAKE);
        assert_eq!(handshake["client_id"], CLIENT_ID);
        assert_eq!(handshake["v"], 1);

        let (opcode, first) = read_frame(&mut server);
        assert_eq!(opcode, OP_FRAME);
        assert_eq!(first["cmd"], "SET_ACTIVITY");
        assert_eq!(first["args"]["activity"]["details"], "Stream title");

        let (opcode, clear) = read_frame(&mut server);
        assert_eq!(opcode, OP_FRAME);
        assert_eq!(clear["cmd"], "SET_ACTIVITY");
        assert!(clear["args"]["activity"].is_null());

        // No duplicate frame from the second, identical update. The client has
        // disconnected by now, so we expect a clean EOF (or a WouldBlock).
        server.set_nonblocking(true).unwrap();
        let mut buffer = [0u8; 8];
        match server.read(&mut buffer) {
            Ok(0) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            other => panic!("unexpected extra frame: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
