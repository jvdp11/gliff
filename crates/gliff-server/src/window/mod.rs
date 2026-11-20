//! Serving one window instead of a whole output (`--window`).
//!
//! The window is captured on its own (see `hypr_capture::CaptureConfig::
//! toplevel`) and stays where it is: same workspace, monitor, size and
//! tiling. Input is scoped to it. The client's pointer, in the window's
//! logical space, is clamped to the window and moved onto its monitor;
//! pointer motion, a press, a scroll or a key reaches the remote only while
//! the window has keyboard focus and its workspace is shown, so nothing
//! outside the window is clicked or typed into. Until then a press, a
//! scroll or a key is held, and the window is focused, which shows its
//! workspace on its own monitor without moving it. When the window stops
//! taking input, what was down in it is released. Super, and anything
//! pressed with it, never reaches the remote: Super combinations are the
//! remote compositor's shortcuts, which act on its desktop rather than the
//! window. Which keys are Super comes from the session's keymap.
//!
//! This module reads where a window is. [`Gate`] holds the rules for its
//! input, free of threads and IPC; a [`Watch`] thread follows the window
//! through Hyprland's sockets and reports what the gate needs to know.

mod gate;
mod watch;

use anyhow::{Context, Result};
use hypr_input::InputCmd;
use hypr_ipc::{Client, Instance, Monitor};

pub use gate::Gate;
pub use watch::{Event, Watch};

/// Where the window is, in logical pixels, and whether it can take input.
#[derive(Debug, Clone, PartialEq)]
pub struct Geometry {
    /// The monitor the window is on.
    pub monitor: String,
    /// That monitor's logical size, the extent the virtual pointer works in.
    pub monitor_extent: (u32, u32),
    pub monitor_scale: f32,
    /// The window's top-left corner relative to the monitor's.
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// Its workspace is the one its monitor shows.
    pub shown: bool,
    /// It has keyboard focus.
    pub focused: bool,
    /// The session is locked: the lock screen has the keyboard, though
    /// Hyprland still reports the window it had before as active.
    pub locked: bool,
}

impl Geometry {
    /// A point in the window's logical space, clamped to the window and
    /// moved onto its monitor.
    fn to_monitor(&self, x: f64, y: f64) -> (f64, f64) {
        let x = if x.is_finite() { x } else { 0.0 };
        let y = if y.is_finite() { y } else { 0.0 };
        (
            self.x + x.clamp(0.0, (self.width - 1.0).max(0.0)),
            self.y + y.clamp(0.0, (self.height - 1.0).max(0.0)),
        )
    }

    /// Input can land in the window: it is shown and has focus, and the
    /// session is not locked.
    fn takes_input(&self) -> bool {
        self.shown && self.focused && !self.locked
    }

    /// The pointer extent the input thread needs for this monitor.
    pub fn extent(&self) -> InputCmd {
        InputCmd::SetExtent {
            width: self.monitor_extent.0,
            height: self.monitor_extent.1,
        }
    }
}

/// A window found for a session: the identifier its capture uses, its
/// title and where it is now.
#[derive(Debug)]
pub struct Located {
    pub stable_id: String,
    pub title: String,
    pub geometry: Geometry,
}

/// Reads where the window at one address is.
pub struct Locator {
    instance: Instance,
    address: String,
    /// Cleared for good once Hyprland says it has no `locked` request, as
    /// older releases do; such a session counts as unlocked.
    asks_locked: bool,
}

impl Locator {
    pub fn new(instance: Instance, address: String) -> Self {
        Self {
            instance,
            address,
            asks_locked: true,
        }
    }

    /// Find the window and where it is; `None` when there is no window at
    /// the address. `allowed` is checked before each request, so a caller
    /// shutting down need not wait for all of them. A request that fails is
    /// an error, never a guess: the caller must not take the window for
    /// focused or the session for unlocked on the strength of it.
    pub fn locate(&mut self, allowed: impl Fn() -> bool) -> Result<Option<Located>> {
        let ask = || {
            anyhow::ensure!(allowed(), "cancelled");
            Ok(())
        };
        ask()?;
        let clients = self.instance.clients().context("list windows")?;
        let Some(client) = clients.iter().find(|c| c.address == self.address) else {
            return Ok(None);
        };
        ask()?;
        let monitors = self.instance.monitors().context("list monitors")?;
        ask()?;
        let locked = self.locked()?;
        ask()?;
        let active = self
            .instance
            .active_window()
            .context("read the focused window")?;
        let geometry = geometry(client, &monitors, active.as_deref(), locked)
            .with_context(|| format!("window {} is on no monitor", self.address))?;
        Ok(Some(Located {
            stable_id: client.stable_id.clone(),
            title: client.title.clone(),
            geometry,
        }))
    }

    /// Whether the session is locked: one small request, or none on a
    /// Hyprland without it.
    fn locked(&mut self) -> Result<bool> {
        if !self.asks_locked {
            return Ok(false);
        }
        let locked = self.instance.locked().context("read the lock state")?;
        self.asks_locked = locked.is_some();
        Ok(locked.unwrap_or(false))
    }

    /// Give the window keyboard focus, unless the session is locked. The
    /// lock state is read here, not taken from the last reading: under a
    /// lock screen the request would still move focus and switch
    /// workspaces behind it.
    fn focus(&mut self, allowed: impl Fn() -> bool) -> Result<()> {
        if !allowed() || self.locked()? {
            return Ok(());
        }
        Ok(self.instance.focus_window_if(&self.address, allowed)?)
    }
}

/// Whether the window at `address` is still the one with `stable_id`:
/// Hyprland gives a closed window's address to a later one.
pub fn is_open(instance: &Instance, address: &str, stable_id: &str) -> Result<bool> {
    let clients = instance.clients().context("list windows")?;
    Ok(clients
        .iter()
        .any(|c| c.address == address && c.stable_id == stable_id))
}

/// The window's geometry relative to its monitor, or `None` when the
/// monitor it names is not there.
fn geometry(
    client: &Client,
    monitors: &[Monitor],
    active: Option<&str>,
    locked: bool,
) -> Option<Geometry> {
    let monitor = monitors.iter().find(|m| m.id == client.monitor)?;
    let (lw, lh) = monitor.logical_size();
    Some(Geometry {
        monitor: monitor.name.clone(),
        monitor_extent: (lw.round().max(1.0) as u32, lh.round().max(1.0) as u32),
        monitor_scale: monitor.scale,
        x: f64::from(client.at.0) - f64::from(monitor.x),
        y: f64::from(client.at.1) - f64::from(monitor.y),
        width: f64::from(client.size.0.max(1)),
        height: f64::from(client.size.1.max(1)),
        shown: client.shown_on(monitor),
        focused: active == Some(client.address.as_str()),
        locked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window on `DP-1`, for the tests of this module and its children.
    pub(super) fn geometry(shown: bool, focused: bool) -> Geometry {
        Geometry {
            monitor: "DP-1".into(),
            monitor_extent: (2048, 1152),
            monitor_scale: 1.25,
            x: 100.0,
            y: 50.0,
            width: 800.0,
            height: 600.0,
            shown,
            focused,
            locked: false,
        }
    }

    #[test]
    fn pointer_is_clamped_to_the_window_and_moved_onto_its_monitor() {
        let g = geometry(true, true);
        assert_eq!(g.to_monitor(0.0, 0.0), (100.0, 50.0));
        assert_eq!(g.to_monitor(400.5, 300.0), (500.5, 350.0));
        assert_eq!(g.to_monitor(-20.0, 9000.0), (100.0, 649.0));
        assert_eq!(g.to_monitor(f64::NAN, f64::INFINITY), (100.0, 50.0));
    }

    #[test]
    fn geometry_is_relative_to_the_window_monitor() {
        let monitors: Vec<Monitor> = serde_json::from_str(
            r#"[{"id": 0, "name": "eDP-1", "width": 2880, "height": 1800, "x": 0, "y": 0,
                 "scale": 2.0, "activeWorkspace": {"id": 1, "name": "1"}},
                {"id": 1, "name": "DP-2", "width": 5120, "height": 1440, "x": 1440, "y": -200,
                 "scale": 1.25, "activeWorkspace": {"id": 4, "name": "4"}}]"#,
        )
        .unwrap();
        let client: Client = serde_json::from_str(
            r#"{"address": "0xabc", "at": [1500, -150], "size": [1100, 760],
                "workspace": {"id": 4, "name": "4"}, "monitor": 1, "title": "editor",
                "stableId": "18000010"}"#,
        )
        .unwrap();
        let g = super::geometry(&client, &monitors, Some("0xabc"), false).unwrap();
        assert_eq!(g.monitor, "DP-2");
        assert_eq!(g.monitor_extent, (4096, 1152));
        assert_eq!((g.x, g.y, g.width, g.height), (60.0, 50.0, 1100.0, 760.0));
        assert!(g.shown && g.focused);
        let g = super::geometry(&client, &monitors, Some("0xdef"), false).unwrap();
        assert!(!g.focused);
        let lost = Client {
            monitor: 7,
            ..client
        };
        assert!(super::geometry(&lost, &monitors, None, false).is_none());
    }
}
