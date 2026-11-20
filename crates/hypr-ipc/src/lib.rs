//! Raw access to the Hyprland IPC socket (`hyprctl` without the binary).
//!
//! Instance discovery works without `HYPRLAND_INSTANCE_SIGNATURE`, so a server
//! spawned by ssh can find the running compositor from `$XDG_RUNTIME_DIR`.

#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("XDG_RUNTIME_DIR is not set and /run/user/<uid> does not exist")]
    NoRuntimeDir,
    #[error("no Hyprland instance found under {0}")]
    NoInstance(PathBuf),
    #[error("Hyprland instance {0} does not exist")]
    UnknownInstance(String),
    #[error("lock file {0} has no Wayland socket name")]
    BadLockFile(PathBuf),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("hyprctl `{command}` failed: {response}")]
    Command { command: String, response: String },
}

pub type Result<T> = std::result::Result<T, Error>;

/// `$XDG_RUNTIME_DIR`, or `/run/user/<uid>` when the variable is not set and
/// that directory exists. Tailscale SSH, for one, starts commands without it.
pub fn runtime_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let dir = PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw()));
    if dir.is_dir() {
        Ok(dir)
    } else {
        Err(Error::NoRuntimeDir)
    }
}

/// A running Hyprland instance.
#[derive(Debug, Clone)]
pub struct Instance {
    pub signature: String,
    pub dir: PathBuf,
}

impl Instance {
    /// Locate an instance. Order: explicit signature, `HYPRLAND_INSTANCE_SIGNATURE`,
    /// then the newest instance under the [`runtime_dir`]'s `hypr` whose socket
    /// answers (a crashed compositor leaves its directory and socket behind).
    pub fn discover(explicit: Option<&str>) -> Result<Self> {
        let runtime_dir = runtime_dir()?;
        let from_env = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
        Self::discover_in(&runtime_dir, explicit.or(from_env.as_deref()))
    }

    /// Like [`discover`](Self::discover), but reads nothing from the environment.
    pub fn discover_in(runtime_dir: &Path, explicit: Option<&str>) -> Result<Self> {
        let hypr_dir = runtime_dir.join("hypr");
        if let Some(sig) = explicit.map(str::to_owned) {
            let dir = hypr_dir.join(&sig);
            if !dir.join(".socket.sock").exists() {
                return Err(Error::UnknownInstance(sig));
            }
            return Ok(Self {
                signature: sig,
                dir,
            });
        }
        let mut candidates: Vec<(std::time::SystemTime, String, PathBuf)> = Vec::new();
        for entry in
            std::fs::read_dir(&hypr_dir).map_err(|_| Error::NoInstance(hypr_dir.clone()))?
        {
            let entry = entry?;
            let dir = entry.path();
            if !dir.join(".socket.sock").exists() {
                continue;
            }
            let modified = entry.metadata()?.modified()?;
            candidates.push((
                modified,
                entry.file_name().to_string_lossy().into_owned(),
                dir,
            ));
        }
        candidates.sort();
        candidates
            .into_iter()
            .rev()
            .find(|(_, _, dir)| UnixStream::connect(dir.join(".socket.sock")).is_ok())
            .map(|(_, signature, dir)| Self { signature, dir })
            .ok_or(Error::NoInstance(hypr_dir))
    }

    pub fn socket_path(&self) -> PathBuf {
        self.dir.join(".socket.sock")
    }

    /// Wayland socket name (e.g. `wayland-1`) as recorded in `hyprland.lock`.
    pub fn wayland_display(&self) -> Result<String> {
        let lock = self.dir.join("hyprland.lock");
        let text = std::fs::read_to_string(&lock)?;
        text.lines()
            .nth(1)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or(Error::BadLockFile(lock))
    }

    /// Send one command and return the raw response.
    pub fn request(&self, command: &str) -> Result<String> {
        let mut stream = UnixStream::connect(self.socket_path())?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(command.as_bytes())?;
        stream.flush()?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        tracing::trace!(command, response = response.trim(), "hyprctl");
        Ok(response)
    }

    /// Send a command that must answer `ok`.
    pub fn dispatch(&self, command: &str) -> Result<()> {
        let response = self.request(command)?;
        if response.trim() == "ok" {
            Ok(())
        } else {
            Err(Error::Command {
                command: command.to_owned(),
                response: response.trim().to_owned(),
            })
        }
    }

    pub fn request_json<T: DeserializeOwned>(&self, command: &str) -> Result<T> {
        let response = self.request(&format!("j/{command}"))?;
        Ok(serde_json::from_str(&response)?)
    }

    pub fn monitors(&self) -> Result<Vec<Monitor>> {
        self.request_json("monitors all")
    }

    /// Every mapped window (`hyprctl clients`).
    pub fn clients(&self) -> Result<Vec<Client>> {
        self.request_json("clients")
    }

    /// The address of the window with keyboard focus, if any. Hyprland
    /// answers `{}` when nothing has focus.
    pub fn active_window(&self) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Active {
            #[serde(default)]
            address: Option<String>,
        }
        let active: Active = self.request_json("activewindow")?;
        Ok(active.address.filter(|a| !a.is_empty()))
    }

    /// Whether the session is locked: the lock screen then has the keyboard.
    /// `None` when this Hyprland has no `locked` request, which older
    /// releases answer with `unknown request`; any other failure is an
    /// error, so a caller never takes a query that failed for "unlocked".
    pub fn locked(&self) -> Result<Option<bool>> {
        #[derive(Deserialize)]
        struct Locked {
            locked: bool,
        }
        let response = self.request("j/locked")?;
        if response.trim() == "unknown request" {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str::<Locked>(&response)?.locked))
    }

    /// Connect to the event socket, on which Hyprland writes one line per
    /// event (`NAME>>DATA`).
    pub fn events(&self) -> Result<Events> {
        let stream = UnixStream::connect(self.dir.join(".socket2.sock"))?;
        Ok(Events {
            reader: BufReader::new(stream),
            line: Vec::new(),
        })
    }

    /// Give a window keyboard focus. Hyprland shows its workspace on the
    /// monitor it is on, but does not move or resize it. Like `set_dpms_if`,
    /// `allowed` is checked before each IPC request.
    pub fn focus_window_if(&self, address: &str, allowed: impl Fn() -> bool) -> Result<()> {
        self.dispatcher(
            &format!("focuswindow address:{address}"),
            &format!("hl.dsp.focus({{ window = \"address:{address}\" }})"),
            allowed,
        )
    }

    /// Run a dispatcher. A legacy (hyprlang) config takes `dispatch <name>
    /// <args>`; a Lua config reads `dispatch` as `hl.dispatch(...)`, rejects
    /// that form, and takes the `hl.dsp` call in `lua` instead.
    fn dispatcher(&self, legacy: &str, lua: &str, allowed: impl Fn() -> bool) -> Result<()> {
        if !allowed() {
            return Ok(());
        }
        match self.dispatch(&format!("dispatch {legacy}")) {
            Err(Error::Command { response, .. }) if response.contains("lua") => {
                if allowed() {
                    self.dispatch(&format!("dispatch {lua}"))
                } else {
                    Ok(())
                }
            }
            other => other,
        }
    }

    /// Switch one monitor's DPMS on or off, leaving the others alone.
    pub fn set_dpms(&self, monitor: &str, on: bool) -> Result<()> {
        self.set_dpms_if(monitor, on, || true)
    }

    /// Like `set_dpms`, but check cancellation before starting either IPC
    /// request. Teardown need only wait for an already-running request.
    pub fn set_dpms_if(&self, monitor: &str, on: bool, allowed: impl Fn() -> bool) -> Result<()> {
        let action = if on { "on" } else { "off" };
        self.dispatcher(
            &format!("dpms {action} {monitor}"),
            &format!("hl.dsp.dpms({{ action = \"{action}\", monitor = \"{monitor}\" }})"),
            allowed,
        )
    }

    pub fn get_option(&self, name: &str) -> Result<OptionValue> {
        self.request_json(&format!("getoption {name}"))
    }

    pub fn create_headless_output(&self, name: &str) -> Result<()> {
        self.dispatch(&format!("output create headless {name}"))
    }

    pub fn remove_output(&self, name: &str) -> Result<()> {
        self.dispatch(&format!("output remove {name}"))
    }

    /// Apply a monitor rule for `name`. A legacy (hyprlang) config takes the
    /// `monitor` keyword; a Lua config rejects keywords and takes the same
    /// rule through `eval hl.monitor`.
    pub fn set_monitor_mode(
        &self,
        name: &str,
        width: u32,
        height: u32,
        hz: u32,
        scale: f32,
    ) -> Result<()> {
        let keyword = format!("keyword monitor {name},{width}x{height}@{hz},auto,{scale}");
        match self.dispatch(&keyword) {
            Err(Error::Command { response, .. }) if response.contains("non-legacy") => {
                self.dispatch(&format!(
                    "eval hl.monitor({{ output = \"{name}\", mode = \"{width}x{height}@{hz}\", position = \"auto\", scale = {scale} }})"
                ))
            }
            other => other,
        }
    }
}

/// Hyprland's event socket; see [`Instance::events`].
pub struct Events {
    reader: BufReader<UnixStream>,
    line: Vec<u8>,
}

impl Events {
    /// Wait for the next event and return its name, the part before `>>`;
    /// `None` once the socket has closed. The data is not read as text: a
    /// window title in it need not be UTF-8.
    pub fn next_name(&mut self) -> Result<Option<&str>> {
        self.line.clear();
        if self.reader.read_until(b'\n', &mut self.line)? == 0 {
            return Ok(None);
        }
        let name = self
            .line
            .windows(2)
            .position(|pair| pair == b">>")
            .map_or(&self.line[..0], |at| &self.line[..at]);
        Ok(Some(std::str::from_utf8(name).unwrap_or_default()))
    }

    /// Another handle on the socket. Shutting it down ends a `next_name`
    /// that is waiting, from another thread.
    pub fn socket(&self) -> Result<UnixStream> {
        Ok(self.reader.get_ref().try_clone()?)
    }
}

/// Round a mode down until `scale` divides it into whole logical pixels.
/// Hyprland rejects a scale that leaves a fractional logical size ("Invalid
/// scale ... failed to find a clean divisor") and falls back to one of its
/// own, so a 1366x768 window at 1.25 would come up at scale 1. A scale of p/q
/// in lowest terms needs a mode that is a multiple of p; the result stays
/// even for the encoder. A scale with no small denominator is left alone.
pub fn clean_mode(width: u32, height: u32, scale: f32) -> (u32, u32) {
    let s = f64::from(scale);
    let Some(q) = (1..=8u32).find(|q| {
        let numerator = s * f64::from(*q);
        (numerator - numerator.round()).abs() < 1e-4
    }) else {
        return (width, height);
    };
    let p = (s * f64::from(q)).round() as u32;
    let step = if p.is_multiple_of(2) { p } else { 2 * p };
    let fit = |v: u32| (v - v % step).max(step);
    (fit(width), fit(height))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Monitor {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub refresh_rate: f64,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    #[serde(default = "one")]
    pub scale: f32,
    #[serde(default)]
    pub transform: i32,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub disabled: bool,
    /// False while DPMS has the monitor off; Hyprland does not render it.
    #[serde(default = "yes")]
    pub dpms_status: bool,
    #[serde(default)]
    pub active_workspace: WorkspaceRef,
    /// The special workspace shown over the active one; its name is empty
    /// when there is none.
    #[serde(default)]
    pub special_workspace: WorkspaceRef,
}

impl Monitor {
    /// Logical size: the mode divided by the scale, after the transform.
    pub fn logical_size(&self) -> (f64, f64) {
        let (w, h) = if self.transform & 1 != 0 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        let s = f64::from(self.scale).max(0.5);
        (f64::from(w) / s, f64::from(h) / s)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WorkspaceRef {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
}

/// One window, as `hyprctl clients` reports it. Positions and sizes are in
/// the layout's logical coordinates.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Client {
    /// `0x` and the hexadecimal address, e.g. `0x55fe7bfde8c0`.
    pub address: String,
    #[serde(default)]
    pub at: (i32, i32),
    #[serde(default)]
    pub size: (i32, i32),
    #[serde(default)]
    pub workspace: WorkspaceRef,
    /// The monitor id, as in [`Monitor::id`].
    #[serde(default)]
    pub monitor: i64,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    /// The identifier the window has in `ext-foreign-toplevel-list-v1`.
    /// Older Hyprland releases do not report it.
    #[serde(default)]
    pub stable_id: String,
}

impl Client {
    /// Whether the window is on the workspace its monitor shows: the
    /// special one while one is open over the active one, which then covers
    /// the active one's windows. A pinned window shows on every workspace;
    /// a hidden one (in a group behind another) shows on none.
    pub fn shown_on(&self, monitor: &Monitor) -> bool {
        if self.hidden || self.monitor != monitor.id {
            return false;
        }
        if self.pinned {
            return true;
        }
        match monitor.special_workspace.name.as_str() {
            "" => self.workspace.id == monitor.active_workspace.id,
            special => self.workspace.name == special,
        }
    }
}

/// The canonical form of a window address as `hyprctl` prints it
/// (`0x55fe7bfde8c0`), from that form, the bare hexadecimal, or the
/// `address:0x...` selector dispatchers take. `None` when it is not one.
pub fn window_address(text: &str) -> Option<String> {
    let text = text.trim();
    let text = text.strip_prefix("address:").unwrap_or(text);
    let hex = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if hex.is_empty() || hex.len() > 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let hex = hex.trim_start_matches('0');
    Some(format!("0x{}", if hex.is_empty() { "0" } else { hex }).to_ascii_lowercase())
}

/// A window's stable id as `hyprctl clients` prints it (`stableId`, e.g.
/// `18000010`), which is a number in hexadecimal. `None` when `text` is
/// not one.
pub fn window_stable_id(text: &str) -> Option<u64> {
    // Digits only: `from_str_radix` alone would take a sign.
    let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_hexdigit());
    u64::from_str_radix(text, 16).ok().filter(|_| digits)
}

fn yes() -> bool {
    true
}

fn one() -> f32 {
    1.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct OptionValue {
    pub option: String,
    #[serde(default)]
    pub set: bool,
    #[serde(default)]
    pub int: Option<i64>,
    #[serde(default)]
    pub float: Option<f64>,
    #[serde(default, rename = "str")]
    pub string: Option<String>,
    #[serde(default, rename = "bool")]
    pub boolean: Option<bool>,
}

impl OptionValue {
    pub fn as_bool(&self) -> Option<bool> {
        self.boolean.or_else(|| self.int.map(|i| i != 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_newest_live_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let hypr = tmp.path().join("hypr");
        let make = |name: &str, age: u64| {
            let dir = hypr.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let listener =
                std::os::unix::net::UnixListener::bind(dir.join(".socket.sock")).unwrap();
            std::fs::write(dir.join("hyprland.lock"), format!("123\nwayland-{age}\n")).unwrap();
            let t = std::time::SystemTime::now() - Duration::from_secs(age);
            std::fs::File::open(&dir).unwrap().set_modified(t).unwrap();
            listener
        };
        let _old = make("old_1_1", 20);
        let live = make("live_2_2", 10);
        // A dead instance keeps its socket file, but nothing answers it.
        drop(make("dead_3_3", 1));

        let inst = Instance::discover_in(tmp.path(), None).unwrap();
        assert_eq!(inst.signature, "live_2_2");
        assert_eq!(inst.wayland_display().unwrap(), "wayland-10");
        drop(live);
        let explicit = Instance::discover_in(tmp.path(), Some("old_1_1")).unwrap();
        assert_eq!(explicit.signature, "old_1_1");
        assert!(Instance::discover_in(tmp.path(), Some("missing")).is_err());
    }

    /// Run `call` against a socket that answers each connection with the next
    /// of `responses`, and return what it got back and the commands sent.
    fn against_socket<T>(
        responses: &'static [&'static str],
        call: impl FnOnce(&Instance) -> Result<T>,
    ) -> (Result<T>, Vec<String>) {
        let tmp = tempfile::tempdir().unwrap();
        let inst = Instance {
            signature: "test".into(),
            dir: tmp.path().to_path_buf(),
        };
        let listener = std::os::unix::net::UnixListener::bind(inst.socket_path()).unwrap();
        let mut responses = responses.iter().copied();
        let server = std::thread::spawn(move || {
            let mut commands = Vec::new();
            loop {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0; 512];
                let n = conn.read(&mut buf).unwrap();
                // An empty connection is the test hanging up.
                if n == 0 {
                    return commands;
                }
                commands.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                conn.write_all(responses.next().unwrap_or("unexpected").as_bytes())
                    .unwrap();
            }
        });
        let result = call(&inst);
        drop(UnixStream::connect(inst.socket_path()).unwrap());
        (result, server.join().unwrap())
    }

    #[test]
    fn set_dpms_falls_back_to_lua_only_when_asked() {
        let (result, commands) = against_socket(&["ok"], |i| i.set_dpms("gliff-7", false));
        assert!(result.is_ok());
        assert_eq!(commands, ["dispatch dpms off gliff-7"]);

        // What a Lua config answers the legacy form with.
        const LUA: &str = "error: [string \"return hl.dispatch(dpms on gliff-7)...\"]:1: ')' expected near 'on'\n\n \u{2192} Note: dispatch in lua is a shorthand for hl.dispatch(...), your syntax might need to be updated.";
        let (result, commands) = against_socket(&[LUA, "ok"], |i| i.set_dpms("gliff-7", true));
        assert!(result.is_ok());
        assert_eq!(
            commands,
            [
                "dispatch dpms on gliff-7",
                r#"dispatch hl.dsp.dpms({ action = "on", monitor = "gliff-7" })"#,
            ]
        );

        let (result, commands) =
            against_socket(&["monitor not found"], |i| i.set_dpms("gliff-7", true));
        assert!(
            matches!(result, Err(Error::Command { response, .. }) if response == "monitor not found")
        );
        assert_eq!(commands, ["dispatch dpms on gliff-7"]);
    }

    #[test]
    fn cancelled_keep_awake_does_not_start_or_retry_ipc() {
        let (result, commands) = against_socket(&[], |i| i.set_dpms_if("gliff-7", true, || false));
        assert!(result.is_ok());
        assert!(commands.is_empty());

        let calls = std::cell::Cell::new(0);
        let (result, commands) = against_socket(&["lua syntax error"], |i| {
            i.set_dpms_if("gliff-7", true, || {
                calls.set(calls.get() + 1);
                calls.get() == 1
            })
        });
        assert!(result.is_ok());
        assert_eq!(commands, ["dispatch dpms on gliff-7"]);
    }

    #[test]
    fn parses_dpms_status() {
        let m: Monitor =
            serde_json::from_str(r#"{"id": 0, "name": "DP-2", "width": 3440, "height": 1440}"#)
                .unwrap();
        assert!(m.dpms_status, "a monitor without the field counts as on");
        let m: Monitor = serde_json::from_str(
            r#"{"id": 1, "name": "gliff-1", "width": 1280, "height": 712, "dpmsStatus": false}"#,
        )
        .unwrap();
        assert!(!m.dpms_status);
    }

    #[test]
    fn window_addresses_take_every_form_hyprctl_uses() {
        let want = Some("0x55fe7bfde8c0".to_string());
        assert_eq!(window_address("0x55fe7bfde8c0"), want);
        assert_eq!(window_address("55fe7bfde8c0"), want);
        assert_eq!(window_address("address:0x55fe7bfde8c0"), want);
        assert_eq!(window_address(" 0X55FE7BFDE8C0\n"), want);
        assert_eq!(window_address("0x0055fe7bfde8c0"), want);
        assert_eq!(window_address(""), None);
        assert_eq!(window_address("0x"), None);
        assert_eq!(window_address("class:foot"), None);
        assert_eq!(window_address("0x55fe7bfde8c0; rm"), None);
        assert_eq!(window_address("0x123456789abcdef01"), None);
    }

    #[test]
    fn stable_ids_are_hexadecimal_numbers() {
        assert_eq!(window_stable_id("18000010"), Some(0x18000010));
        assert_eq!(window_stable_id("1800000B"), Some(0x1800000b));
        assert_eq!(window_stable_id(""), None);
        assert_eq!(window_stable_id("+18000010"), None);
        assert_eq!(window_stable_id("0x18000010"), None);
        assert_eq!(window_stable_id("18000010; rm"), None);
        assert_eq!(window_stable_id("123456789abcdef01"), None);
    }

    #[test]
    fn a_failed_lock_query_is_not_an_unlocked_session() {
        let ask = |responses| against_socket(responses, |i| i.locked()).0;
        assert!(matches!(ask(&["{\"locked\": true}"]), Ok(Some(true))));
        assert!(matches!(
            ask(&["{\n    \"locked\": false\n}\n"]),
            Ok(Some(false))
        ));
        // An older Hyprland has no such request.
        assert!(matches!(ask(&["unknown request\n"]), Ok(None)));
        assert!(matches!(ask(&["out of memory"]), Err(Error::Json(_))));
        assert!(matches!(ask(&[""]), Err(Error::Json(_))));
    }

    #[test]
    fn events_are_read_by_name_until_the_socket_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let inst = Instance {
            signature: "test".into(),
            dir: tmp.path().to_path_buf(),
        };
        let listener =
            std::os::unix::net::UnixListener::bind(tmp.path().join(".socket2.sock")).unwrap();
        let mut events = inst.events().unwrap();
        let (mut conn, _) = listener.accept().unwrap();
        conn.write_all(b"activewindowv2>>55fe7bfde8c0\nwindowtitlev2>>1,caf\xe9 >> x\nbroken\n")
            .unwrap();
        assert_eq!(events.next_name().unwrap(), Some("activewindowv2"));
        assert_eq!(events.next_name().unwrap(), Some("windowtitlev2"));
        assert_eq!(events.next_name().unwrap(), Some(""));
        // Shutting the other handle down ends a read that is waiting.
        let socket = events.socket().unwrap();
        let reader = std::thread::spawn(move || events.next_name().unwrap().map(str::to_owned));
        socket.shutdown(std::net::Shutdown::Both).unwrap();
        assert_eq!(reader.join().unwrap(), None);
    }

    #[test]
    fn parses_clients_and_tells_which_are_shown() {
        let monitor: Monitor = serde_json::from_str(
            r#"{"id": 1, "name": "DP-2", "width": 5120, "height": 1440, "x": 0, "y": 0,
                "scale": 1.25, "activeWorkspace": {"id": 2, "name": "2"},
                "specialWorkspace": {"id": 0, "name": ""}}"#,
        )
        .unwrap();
        assert_eq!(monitor.logical_size(), (4096.0, 1152.0));
        let clients: Vec<Client> = serde_json::from_str(
            r#"[{"address": "0x1", "at": [10, 20], "size": [800, 600],
                 "workspace": {"id": 2, "name": "2"}, "monitor": 1, "floating": true,
                 "hidden": false, "pinned": false, "class": "foot", "title": "t",
                 "stableId": "18000010", "pid": 7, "xwayland": false},
                {"address": "0x2", "at": [0, 0], "size": [10, 10],
                 "workspace": {"id": 3, "name": "3"}, "monitor": 1},
                {"address": "0x3", "workspace": {"id": -98, "name": "special:term"},
                 "monitor": 1}]"#,
        )
        .unwrap();
        assert_eq!(clients[0].at, (10, 20));
        assert_eq!(clients[0].stable_id, "18000010");
        assert!(clients[0].shown_on(&monitor));
        assert!(!clients[1].shown_on(&monitor));
        assert!(!clients[2].shown_on(&monitor));
        let mut special = monitor.clone();
        special.special_workspace.name = "special:term".into();
        assert!(clients[2].shown_on(&special));
        assert!(
            !clients[0].shown_on(&special),
            "an open special workspace covers the active one"
        );
        let pinned = Client {
            pinned: true,
            ..clients[1].clone()
        };
        assert!(pinned.shown_on(&monitor) && pinned.shown_on(&special));
        let mut other = monitor;
        other.id = 0;
        assert!(!clients[0].shown_on(&other));
    }

    #[test]
    fn parses_option_values() {
        let v: OptionValue =
            serde_json::from_str(r#"{"option": "x", "bool": false, "set": false }"#).unwrap();
        assert_eq!(v.as_bool(), Some(false));
        let v: OptionValue =
            serde_json::from_str(r#"{"option": "x", "str": "us", "set": true }"#).unwrap();
        assert_eq!(v.string.as_deref(), Some("us"));
    }

    #[test]
    fn clean_mode_divides_into_whole_logical_pixels() {
        // Already clean: unchanged.
        assert_eq!(clean_mode(1290, 1926, 3.0), (1290, 1926));
        assert_eq!(clean_mode(2560, 1440, 2.0), (2560, 1440));
        assert_eq!(clean_mode(1920, 1080, 1.0), (1920, 1080));
        // 1.25 = 5/4: multiples of 5, kept even.
        assert_eq!(clean_mode(1366, 768, 1.25), (1360, 760));
        // 3x with an odd leftover: multiples of 6.
        assert_eq!(clean_mode(1290, 1925, 3.0), (1290, 1920));
        // 1.5 = 3/2 and 2.5 = 5/2.
        assert_eq!(clean_mode(1001, 701, 1.5), (996, 696));
        assert_eq!(clean_mode(1083, 2341, 2.5), (1080, 2340));
        // f32 rounds these scales slightly below their exact fractions.
        assert_eq!(clean_mode(1366, 768, 1.4), (1358, 756));
        assert_eq!(clean_mode(1366, 768, 1.8), (1350, 756));
        for (w, h, s) in [(1366, 768, 1.25), (1290, 1925, 3.0), (1001, 701, 1.5)] {
            let (cw, ch) = clean_mode(w, h, s);
            assert_eq!((f64::from(cw) / f64::from(s)).fract(), 0.0);
            assert_eq!((f64::from(ch) / f64::from(s)).fract(), 0.0);
            assert!(cw.is_multiple_of(2) && ch.is_multiple_of(2));
        }
    }
}
