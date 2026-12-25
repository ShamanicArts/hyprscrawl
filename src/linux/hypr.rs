//! Hyprland IPC: instance resolution, socket1 requests (`j/cursorpos`, `j/clients`, `eval`, …)
//! and the socket2 event stream.
//!
//! Shells (agents, terminals started before a re-login) can carry a stale
//! `HYPRLAND_INSTANCE_SIGNATURE`, so the instance is verified with a request and otherwise the
//! newest live one under `$XDG_RUNTIME_DIR/hypr` is used. `SCRAWL_HYPR_SIG` overrides both.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })))
}

fn hypr_dir() -> PathBuf {
    runtime_dir().join("hypr")
}

static SIG: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn probe(sig: &str) -> bool {
    request_on(sig, "version").is_ok_and(|r| r.contains("Hyprland"))
}

/// The live instance signature (cached; `reset()` after a connection error).
pub fn signature() -> Result<String> {
    let cell = SIG.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(sig) = guard.as_ref() {
        return Ok(sig.clone());
    }
    let mut candidates: Vec<String> = Vec::new();
    for var in ["SCRAWL_HYPR_SIG", "HYPRLAND_INSTANCE_SIGNATURE"] {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            candidates.push(v);
        }
    }
    // Each instance dir's `hyprland.lock` holds its pid and Wayland socket. Old sessions leave
    // dirs behind (dead pids), and a nested Hyprland has its own socket: prefer the live
    // instance serving this session's `$WAYLAND_DISPLAY`, then any live one, newest first.
    let wayland = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    let mut dirs: Vec<(bool, std::time::SystemTime, String)> = std::fs::read_dir(hypr_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join(".socket.sock").exists())
        .filter_map(|e| {
            let lock = std::fs::read_to_string(e.path().join("hyprland.lock")).unwrap_or_default();
            let mut lines = lock.lines();
            let pid: i32 = lines.next()?.trim().parse().ok()?;
            let socket = lines.next().unwrap_or("").trim().to_owned();
            if unsafe { libc::kill(pid, 0) } != 0 {
                return None;
            }
            let m = e.metadata().ok()?.modified().ok()?;
            Some((
                !wayland.is_empty() && socket == wayland,
                m,
                e.file_name().to_string_lossy().into_owned(),
            ))
        })
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let dirs: Vec<(std::time::SystemTime, String)> = dirs.into_iter().map(|(_, m, s)| (m, s)).collect();
    // An explicit override is final; otherwise prefer the env's instance, then the newest live.
    if let Ok(v) = std::env::var("SCRAWL_HYPR_SIG")
        && !v.is_empty()
    {
        *guard = Some(v.clone());
        return Ok(v);
    }
    candidates.extend(dirs.into_iter().map(|(_, s)| s));
    for sig in candidates {
        if probe(&sig) {
            *guard = Some(sig.clone());
            return Ok(sig);
        }
    }
    bail!("No running Hyprland instance found (is this a Hyprland session?)")
}

pub fn reset() {
    if let Some(cell) = SIG.get() {
        *cell.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

fn socket(sig: &str, name: &str) -> PathBuf {
    hypr_dir().join(sig).join(name)
}

fn request_on(sig: &str, cmd: &str) -> Result<String> {
    let mut s = UnixStream::connect(socket(sig, ".socket.sock"))
        .with_context(|| format!("Could not connect to Hyprland {sig}"))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.write_all(cmd.as_bytes())?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    Ok(out)
}

/// One socket1 request (`hyprctl`'s wire format, e.g. `j/clients`), retried once on a fresh
/// instance lookup.
pub fn request(cmd: &str) -> Result<String> {
    let sig = signature()?;
    match request_on(&sig, cmd) {
        Ok(r) => Ok(r),
        Err(_) => {
            reset();
            request_on(&signature()?, cmd)
        }
    }
}

pub fn json<T: for<'de> Deserialize<'de>>(cmd: &str) -> Result<T> {
    let raw = request(&format!("j/{cmd}"))?;
    serde_json::from_str(&raw).with_context(|| format!("Bad Hyprland reply to {cmd}: {raw:.200}"))
}

/// Runs Lua in the compositor (`hyprctl eval`). Errors come back as text starting `error`.
pub fn eval(lua: &str) -> Result<String> {
    let reply = request(&format!("eval {lua}"))?;
    if reply.trim_start().starts_with("error") {
        bail!("hyprctl eval: {}", reply.trim());
    }
    Ok(reply)
}

/// Runs a Lua chunk that `return`s a value and gives back that value as text. `eval` itself only
/// ever answers "ok", so the chunk writes its value to a file for the answer.
pub fn eval_value(lua: &str) -> Result<String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = crate::linux::gsr::runtime_dir();
    std::fs::create_dir_all(&dir)?;
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = dir.join(format!("eval-{}-{n}.out", std::process::id()));
    let chunk = format!(
        "local scrawl_result = tostring((function()\n{lua}\nend)())\nlocal f = io.open({}, \"w\")\nif f then f:write(scrawl_result); f:close() end",
        lua_str(&path.display().to_string())
    );
    let ran = eval(&chunk);
    let value = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    ran?;
    value.context("the Lua chunk gave no result")
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct CursorPos {
    pub x: f64,
    pub y: f64,
}

/// A persistent socket1 connection is not supported (Hyprland closes after each reply), but a
/// connect + `j/cursorpos` costs ~30 µs, so a 120 Hz sampler is cheap.
pub fn cursor() -> Option<CursorPos> {
    json("cursorpos").ok()
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Monitor {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub width: f64,
    pub height: f64,
    pub x: f64,
    pub y: f64,
    pub scale: f64,
    #[serde(default)]
    pub transform: i64,
    #[serde(default)]
    pub focused: bool,
    #[serde(rename = "activeWorkspace", default)]
    pub active_workspace: WorkspaceRef,
    #[serde(rename = "specialWorkspace", default)]
    pub special_workspace: Option<WorkspaceRef>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct WorkspaceRef {
    /// Present on all workspaces in Hyprland ≤ 0.56, and only on numbered workspaces in ≥ 0.57
    /// (empty, special, and named workspaces omit `id` and use `address` + `type`).
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub address: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub name: String,
}

impl WorkspaceRef {
    /// True for an unset `specialWorkspace` slot (`{"id": 0, "name": ""}` on ≤ 0.56, or
    /// `{"address": "", "type": "", "name": ""}` on ≥ 0.57).
    pub fn is_empty(&self) -> bool {
        self.address.is_empty() && self.name.is_empty() && self.id.is_none_or(|id| id == 0)
    }

    pub fn is_special(&self) -> bool {
        if !self.kind.is_empty() {
            self.kind == "special"
        } else {
            self.name.starts_with("special:") || self.id.is_some_and(|id| id < 0)
        }
    }

    pub fn same_as(&self, other: &Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        if !self.address.is_empty() && !other.address.is_empty() {
            return self.address == other.address;
        }
        if let (Some(a), Some(b)) = (self.id, other.id)
            && a != 0
            && b != 0
        {
            return a == b;
        }
        !self.name.is_empty() && self.name == other.name
    }
}

impl Monitor {
    /// Size in layout px (what cursor positions and window geometry use).
    pub fn logical_size(&self) -> (f64, f64) {
        let (w, h) = if self.transform % 2 == 1 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        let s = if self.scale > 0.0 { self.scale } else { 1.0 };
        ((w / s).round(), (h / s).round())
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        let (w, h) = self.logical_size();
        x >= self.x && x < self.x + w && y >= self.y && y < self.y + h
    }
}

pub fn monitors() -> Result<Vec<Monitor>> {
    json("monitors")
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Client {
    pub address: String,
    #[serde(default)]
    pub mapped: bool,
    #[serde(default)]
    pub hidden: bool,
    pub at: [f64; 2],
    pub size: [f64; 2],
    pub workspace: WorkspaceRef,
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub fullscreen: serde_json::Value,
    #[serde(default)]
    pub monitor: i64,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pid: i32,
    #[serde(rename = "focusHistoryID", default)]
    pub focus_history_id: i64,
}

impl Client {
    /// The low 32 bits of the window's address: stable for its lifetime and unique enough.
    pub fn id(&self) -> u32 {
        u64::from_str_radix(self.address.trim_start_matches("0x"), 16).unwrap_or(0) as u32
    }
}

pub fn clients() -> Result<Vec<Client>> {
    json("clients")
}

/// Mapped windows on the visible workspaces, front to back (fullscreen, then special, then
/// pinned/floating, then tiled; most recently focused first within each).
pub fn visible_clients() -> Result<Vec<Client>> {
    Ok(filter_visible_clients(&monitors()?, clients()?))
}

fn filter_visible_clients(mons: &[Monitor], clients: Vec<Client>) -> Vec<Client> {
    let visible: Vec<&WorkspaceRef> = mons
        .iter()
        .flat_map(|m| {
            let mut v = Vec::new();
            if !m.active_workspace.is_empty() {
                v.push(&m.active_workspace);
            }
            if let Some(s) = &m.special_workspace
                && !s.is_empty()
            {
                v.push(s);
            }
            v
        })
        .collect();
    let mut cs: Vec<Client> = clients
        .into_iter()
        .filter(|c| {
            c.mapped
                && !c.hidden
                && (c.pinned || visible.iter().any(|w| w.same_as(&c.workspace)))
        })
        .collect();
    let fs = |c: &Client| c.fullscreen.as_i64().unwrap_or(0) > 0 || c.fullscreen.as_bool() == Some(true);
    let special = |c: &Client| c.workspace.is_special();
    cs.sort_by_key(|c| {
        (
            !fs(c),
            !special(c),
            !(c.floating || c.pinned),
            c.focus_history_id,
        )
    });
    cs
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ActiveWindow {
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pid: i32,
}

pub fn active_window() -> Option<ActiveWindow> {
    json::<ActiveWindow>("activewindow").ok().filter(|w| w.pid > 0)
}

/// The socket2 event stream: calls `on_event(name, data)` for each `name>>data` line until the
/// callback returns `false` or the connection drops (then returns).
pub fn events(mut on_event: impl FnMut(&str, &str) -> bool) -> Result<()> {
    let sig = signature()?;
    let stream = UnixStream::connect(socket(&sig, ".socket2.sock"))
        .context("Could not connect to Hyprland's event socket")?;
    for line in BufReader::new(stream).lines() {
        let line = line?;
        if let Some((name, data)) = line.split_once(">>")
            && !on_event(name, data)
        {
            break;
        }
    }
    Ok(())
}

/// Quotes a string as a Lua literal.
pub fn lua_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyprland_057_workspaces_without_id() {
        let mons: Vec<Monitor> = serde_json::from_str(
            r#"[
              {
                "id": 0, "name": "DP-2", "width": 1920, "height": 1080, "x": 0, "y": 0, "scale": 1,
                "activeWorkspace": { "address": "2", "id": 2, "type": "normal", "name": "2" },
                "specialWorkspace": { "address": "", "type": "", "name": "" }
              },
              {
                "id": 1, "name": "HDMI-A-2", "width": 2560, "height": 1440, "x": 1920, "y": 0, "scale": 1,
                "activeWorkspace": { "address": "name:work", "type": "named", "name": "work" },
                "specialWorkspace": { "address": "special:quake", "type": "special", "name": "special:quake" }
              }
            ]"#,
        )
        .expect("0.57 monitors JSON");

        let clients: Vec<Client> = serde_json::from_str(
            r#"[
              { "address": "0x1", "mapped": true, "hidden": false, "at": [0, 0], "size": [100, 100],
                "workspace": { "address": "2", "id": 2, "type": "normal", "name": "2" }, "class": "normal-vis" },
              { "address": "0x2", "mapped": true, "hidden": false, "at": [0, 0], "size": [100, 100],
                "workspace": { "address": "name:work", "type": "named", "name": "work" }, "class": "named-vis" },
              { "address": "0x3", "mapped": true, "hidden": false, "at": [0, 0], "size": [100, 100],
                "workspace": { "address": "special:quake", "type": "special", "name": "special:quake" }, "class": "special-vis" },
              { "address": "0x4", "mapped": true, "hidden": false, "at": [0, 0], "size": [100, 100],
                "workspace": { "address": "special:other", "type": "special", "name": "special:other" }, "class": "special-hidden" },
              { "address": "0x5", "mapped": true, "hidden": false, "at": [0, 0], "size": [100, 100],
                "workspace": { "address": "9", "id": 9, "type": "normal", "name": "9" }, "class": "other-ws" }
            ]"#,
        )
        .expect("0.57 clients JSON");

        let vis = filter_visible_clients(&mons, clients);
        let classes: Vec<&str> = vis.iter().map(|c| c.class.as_str()).collect();
        // Special workspace sorts in front of normal/named workspaces; non-visible workspaces are excluded.
        assert_eq!(classes, vec!["special-vis", "normal-vis", "named-vis"]);
    }

    #[test]
    fn parses_hyprland_056_workspaces_with_numeric_ids() {
        let mons: Vec<Monitor> = serde_json::from_str(
            r#"[
              {
                "id": 0, "name": "DP-2", "width": 1920, "height": 1080, "x": 0, "y": 0, "scale": 1,
                "activeWorkspace": { "id": 2, "name": "2" },
                "specialWorkspace": { "id": 0, "name": "" }
              },
              {
                "id": 1, "name": "HDMI-A-2", "width": 2560, "height": 1440, "x": 1920, "y": 0, "scale": 1,
                "activeWorkspace": { "id": 3, "name": "3" },
                "specialWorkspace": { "id": -98, "name": "special:magic" }
              }
            ]"#,
        )
        .expect("0.56 monitors JSON");

        let clients: Vec<Client> = serde_json::from_str(
            r#"[
              { "address": "0x1", "mapped": true, "hidden": false, "at": [0, 0], "size": [100, 100],
                "workspace": { "id": 2, "name": "2" }, "class": "ws2" },
              { "address": "0x2", "mapped": true, "hidden": false, "at": [0, 0], "size": [100, 100],
                "workspace": { "id": -98, "name": "special:magic" }, "class": "magic" },
              { "address": "0x3", "mapped": true, "hidden": false, "at": [0, 0], "size": [100, 100],
                "workspace": { "id": -99, "name": "special:other" }, "class": "other-special" }
            ]"#,
        )
        .expect("0.56 clients JSON");

        let vis = filter_visible_clients(&mons, clients);
        let classes: Vec<&str> = vis.iter().map(|c| c.class.as_str()).collect();
        assert_eq!(classes, vec!["magic", "ws2"]);
    }
}
