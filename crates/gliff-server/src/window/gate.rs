//! The rules for a window session's input: what reaches the window, what
//! waits for it to have focus, and what never goes out. Free of threads
//! and IPC, so the rules are unit-tested as they are.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hypr_input::{super_keys, InputCmd, KeySet, KEY_MAX};

use super::Geometry;

/// Held input older than this is dropped rather than replayed late.
const HOLD_FOR: Duration = Duration::from_secs(1);
/// At most one focus request this often while input waits for it.
const FOCUS_EVERY: Duration = Duration::from_millis(500);
/// Held input past this many events is dropped whole.
const MAX_HELD: usize = 256;

/// Decides what happens to each input event of a window session. Each
/// method adds the commands for the input thread to `send`, which the
/// caller keeps between events so that no event allocates one.
pub struct Gate {
    geometry: Geometry,
    /// The watch cannot read where the window is, so nothing reaches it
    /// until it can again.
    unreadable: bool,
    /// Input that waits for the window to be focused and shown, in order.
    held: VecDeque<(Instant, InputCmd)>,
    /// The client's last pointer position, in the window's logical space.
    pointer: Option<(f64, f64)>,
    focus_asked: Option<Instant>,
    /// The session's keymap text, and the keys that are Super in it.
    keymap: String,
    super_keys: KeySet,
    /// The Super keys the client holds. They are never sent: Super
    /// combinations are the remote compositor's shortcuts, which act on its
    /// desktop, not on the window.
    supers: KeySet,
    /// The keys and buttons that were sent down and not released since.
    /// Only their releases are sent.
    keys_down: KeySet,
    buttons_down: KeySet,
}

impl Gate {
    /// `keymap` is the client's keymap text, or empty for the default one,
    /// as the input thread takes it.
    pub fn new(geometry: Geometry, keymap: &str) -> Result<Self> {
        Ok(Self {
            geometry,
            unreadable: false,
            held: VecDeque::new(),
            pointer: None,
            focus_asked: None,
            keymap: keymap.to_owned(),
            super_keys: super_keys(keymap).context("read the session keymap")?,
            supers: KeySet::default(),
            keys_down: KeySet::default(),
            buttons_down: KeySet::default(),
        })
    }

    /// One input event from the client. Returns whether to ask for the
    /// window to be focused.
    pub fn on_input(&mut self, cmd: InputCmd, now: Instant, send: &mut Vec<InputCmd>) -> bool {
        self.expire(now);
        // No keyboard or pointer has such a code, and the sets hold none.
        if let InputCmd::Key { code, .. } | InputCmd::Button { button: code, .. } = cmd {
            if code > KEY_MAX {
                return false;
            }
        }
        if self.swallows(&cmd) {
            return false;
        }
        match cmd {
            InputCmd::Motion { x, y } => {
                self.pointer = Some((x, y));
                // The remote has one pointer, and moving it is input like
                // any other: on a locked session it would move over the
                // lock screen, and over a window without focus Hyprland
                // would give focus to whatever is under it, which a window
                // above this one can be. An output session has no such
                // limit, as the whole screen is the client's there. While
                // input waits, the pointer is put back with it instead.
                if self.takes_input() && self.held.is_empty() {
                    self.forward(cmd, send);
                }
                false
            }
            InputCmd::Key { .. } | InputCmd::Button { .. } | InputCmd::Axis { .. } => {
                self.on_action(cmd, now, send)
            }
            InputCmd::SetKeymap(keymap) => {
                self.set_keymap(keymap, send);
                false
            }
            // The session passes nothing else through here.
            cmd => {
                send.push(cmd);
                false
            }
        }
    }

    /// A key, a button or a scroll: sent on, or held until the window
    /// takes input. Returns whether to ask for focus.
    fn on_action(&mut self, cmd: InputCmd, now: Instant, send: &mut Vec<InputCmd>) -> bool {
        let acts = acts(&cmd);
        let aimed = aims(&cmd);
        // Without a position from the client, a click or scroll would land
        // wherever the remote pointer happens to be.
        if acts && aimed && self.pointer.is_none() {
            return false;
        }
        // A press or scroll waits for focus, and behind what waits already.
        // A release waits only behind its own held press.
        let waits = if acts {
            !(self.takes_input() && self.held.is_empty())
        } else {
            self.holds_press_for(&cmd)
        };
        if !waits {
            if acts && aimed {
                self.forward_pointer(send);
            }
            self.forward(cmd, send);
            return false;
        }
        if self.held.len() >= MAX_HELD {
            tracing::warn!(held = self.held.len(), "too much input held; dropped it");
            self.held.clear();
            return false;
        }
        // An aimed event waits with the position it was made at, which is
        // replayed with it.
        if aimed {
            let position = self.pointer.map(|(x, y)| InputCmd::Motion { x, y });
            self.held.extend(position.map(|position| (now, position)));
        }
        self.held.push_back((now, cmd));
        self.ask_focus(now)
    }

    /// Put the remote pointer where the client has it.
    fn forward_pointer(&mut self, send: &mut Vec<InputCmd>) {
        if let Some((x, y)) = self.pointer {
            self.forward(InputCmd::Motion { x, y }, send);
        }
    }

    /// The watch saw the window change. Sends a rebinding when it moved to
    /// another monitor, a release of what is down when it stopped taking
    /// input, and held input once it takes input. Returns whether to ask
    /// for focus.
    pub fn on_geometry(
        &mut self,
        geometry: Geometry,
        now: Instant,
        send: &mut Vec<InputCmd>,
    ) -> bool {
        self.expire(now);
        let took = self.takes_input();
        let moved = geometry.monitor != self.geometry.monitor;
        let rescaled = geometry.monitor_extent != self.geometry.monitor_extent;
        self.geometry = geometry;
        self.unreadable = false;
        if moved {
            send.push(InputCmd::BindOutput(self.geometry.monitor.clone()));
        }
        if moved || rescaled {
            send.push(self.geometry.extent());
        }
        self.settle(took, now, send)
    }

    /// The watch could not read where the window is. Its last place may be
    /// stale, focus included, so the window takes no input until the next
    /// [`on_geometry`](Self::on_geometry).
    pub fn on_unreadable(&mut self, now: Instant, send: &mut Vec<InputCmd>) {
        self.expire(now);
        let took = self.takes_input();
        self.unreadable = true;
        self.settle(took, now, send);
    }

    fn takes_input(&self) -> bool {
        !self.unreadable && self.geometry.takes_input()
    }

    /// Act on a change in whether the window takes input; `took` is whether
    /// it did before. Returns whether to ask for focus.
    fn settle(&mut self, took: bool, now: Instant, send: &mut Vec<InputCmd>) -> bool {
        if self.takes_input() {
            while let Some((_, cmd)) = self.held.pop_front() {
                // The keymap may be another than when it began to wait.
                if !self.swallows(&cmd) {
                    self.forward(cmd, send);
                }
            }
            return false;
        }
        // Focus went elsewhere, or the session locked: a key or button
        // left down would repeat or drag in whatever has the input now,
        // and its release would land there too. `ReleaseAll` also resets
        // the virtual keyboard's modifiers, Caps Lock and Num Lock
        // included, so it is sent only when something is down.
        if took && !(self.keys_down.is_empty() && self.buttons_down.is_empty()) {
            self.keys_down = KeySet::default();
            self.buttons_down = KeySet::default();
            send.push(InputCmd::ReleaseAll);
        }
        !self.held.is_empty() && self.ask_focus(now)
    }

    /// Whether an event stays here because of Super: a Super key, its
    /// release, or anything pressed while one is held.
    fn swallows(&mut self, cmd: &InputCmd) -> bool {
        match *cmd {
            InputCmd::Key {
                code,
                pressed: true,
            } if self.super_keys.contains(code) => {
                self.supers.insert(code);
                true
            }
            // Only the release of a Super press that was swallowed is
            // swallowed, whatever the keymap says now.
            InputCmd::Key {
                code,
                pressed: false,
            } if self.supers.remove(code) => true,
            // A Super combination: dropped whole. Releases of what was
            // pressed before still go out.
            _ => acts(cmd) && !self.supers.is_empty(),
        }
    }

    /// Send an event on, keeping track of what is down. A release of
    /// something that is not down is dropped: it was released already when
    /// the window stopped taking input or the keymap changed, or its press
    /// never went out. A pointer position is moved onto the window where it
    /// is now, so a click lands where the client has it even when the
    /// window moved or the remote pointer was moved since.
    fn forward(&mut self, cmd: InputCmd, send: &mut Vec<InputCmd>) {
        let sent = match cmd {
            InputCmd::Key { code, pressed } => track(&mut self.keys_down, code, pressed),
            InputCmd::Button { button, pressed } => track(&mut self.buttons_down, button, pressed),
            InputCmd::Motion { x, y } => {
                let (x, y) = self.geometry.to_monitor(x, y);
                send.push(InputCmd::Motion { x, y });
                false
            }
            _ => true,
        };
        if sent {
            send.push(cmd);
        }
    }

    /// The client's keymap changed. The input thread presses the keys that
    /// are down again on the new keymap, so one that is Super there is
    /// released first; the client's own release of it is dropped later.
    fn set_keymap(&mut self, keymap: String, send: &mut Vec<InputCmd>) {
        // The input thread ignores a keymap it already has, and keeps the
        // one it has when the new one does not compile.
        if keymap != self.keymap {
            match super_keys(&keymap) {
                Ok(super_keys) => {
                    let down = self.keys_down;
                    for code in down.iter().filter(|code| super_keys.contains(*code)) {
                        self.keys_down.remove(code);
                        send.push(InputCmd::Key {
                            code,
                            pressed: false,
                        });
                    }
                    self.super_keys = super_keys;
                    self.keymap.clone_from(&keymap);
                }
                Err(e) => tracing::warn!(error = %e, "cannot read the new keymap"),
            }
        }
        send.push(InputCmd::SetKeymap(keymap));
    }

    /// Whether the press `cmd` releases is still held; the release then
    /// waits behind it.
    fn holds_press_for(&self, cmd: &InputCmd) -> bool {
        self.held.iter().any(|(_, held)| match (held, cmd) {
            (
                InputCmd::Key { code: a, .. },
                InputCmd::Key {
                    code: b,
                    pressed: false,
                },
            ) => a == b,
            (
                InputCmd::Button { button: a, .. },
                InputCmd::Button {
                    button: b,
                    pressed: false,
                },
            ) => a == b,
            _ => false,
        })
    }

    /// Give up on held input once some of it waited too long. Only presses,
    /// the releases of those presses and the positions they were made at
    /// wait, so dropping them all leaves nothing held on the remote.
    fn expire(&mut self, now: Instant) {
        if self
            .held
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= HOLD_FOR)
        {
            tracing::warn!(
                held = self.held.len(),
                "the window did not take focus in time; dropped held input"
            );
            self.held.clear();
        }
    }

    /// Whether to ask for focus now: not while the session is locked or
    /// the window cannot be read, where it cannot move, and at most every
    /// [`FOCUS_EVERY`].
    fn ask_focus(&mut self, now: Instant) -> bool {
        if self.geometry.locked
            || self.unreadable
            || self
                .focus_asked
                .is_some_and(|at| now.duration_since(at) < FOCUS_EVERY)
        {
            return false;
        }
        self.focus_asked = Some(now);
        true
    }
}

/// Note in `down` that `code` was pressed or released. False for a release
/// of what is not down.
fn track(down: &mut KeySet, code: u32, pressed: bool) -> bool {
    if pressed {
        down.insert(code);
        true
    } else {
        down.remove(code)
    }
}

/// Whether an input event does something in the window it reaches (a
/// press or a scroll).
fn acts(cmd: &InputCmd) -> bool {
    match cmd {
        InputCmd::Key { pressed, .. } | InputCmd::Button { pressed, .. } => *pressed,
        InputCmd::Axis { .. } => true,
        _ => false,
    }
}

/// Whether an event acts at the pointer, so the pointer must be where the
/// client has it first.
fn aims(cmd: &InputCmd) -> bool {
    matches!(cmd, InputCmd::Button { .. } | InputCmd::Axis { .. })
}

#[cfg(test)]
mod tests {
    use super::super::tests::geometry;
    use super::*;

    /// What the gate did with one event.
    struct Verdict {
        send: Vec<InputCmd>,
        focus: bool,
    }

    fn input(gate: &mut Gate, cmd: InputCmd, now: Instant) -> Verdict {
        let mut send = Vec::new();
        let focus = gate.on_input(cmd, now, &mut send);
        Verdict { send, focus }
    }

    fn change(gate: &mut Gate, geometry: Geometry, now: Instant) -> Verdict {
        let mut send = Vec::new();
        let focus = gate.on_geometry(geometry, now, &mut send);
        Verdict { send, focus }
    }

    fn unreadable(gate: &mut Gate, now: Instant) -> Vec<InputCmd> {
        let mut send = Vec::new();
        gate.on_unreadable(now, &mut send);
        send
    }

    fn gate(geometry: Geometry) -> Gate {
        Gate::new(geometry, "").unwrap()
    }

    fn key(pressed: bool) -> InputCmd {
        InputCmd::Key { code: 30, pressed }
    }

    fn click(pressed: bool) -> InputCmd {
        InputCmd::Button {
            button: 0x110,
            pressed,
        }
    }

    fn describe(cmds: &[InputCmd]) -> Vec<String> {
        cmds.iter().map(|c| format!("{c:?}")).collect()
    }

    #[test]
    fn a_focused_shown_window_gets_input_at_once() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        let v = input(&mut gate, InputCmd::Motion { x: 10.0, y: 20.0 }, now);
        assert_eq!(describe(&v.send), ["Motion { x: 110.0, y: 70.0 }"]);
        let v = input(&mut gate, click(true), now);
        assert_eq!(
            describe(&v.send),
            [
                "Motion { x: 110.0, y: 70.0 }",
                "Button { button: 272, pressed: true }"
            ]
        );
        assert!(!v.focus);
        let v = input(&mut gate, key(true), now);
        assert_eq!(describe(&v.send), ["Key { code: 30, pressed: true }"]);
    }

    #[test]
    fn a_click_lands_in_the_window_where_it_is_now() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        input(&mut gate, InputCmd::Motion { x: 10.0, y: 20.0 }, now);
        let mut moved = geometry(true, true);
        moved.x = 300.0;
        moved.width = 5.0;
        assert!(change(&mut gate, moved, now).send.is_empty());
        let v = input(&mut gate, click(true), now);
        assert_eq!(
            describe(&v.send),
            [
                "Motion { x: 304.0, y: 70.0 }",
                "Button { button: 272, pressed: true }"
            ]
        );
    }

    #[test]
    fn a_hidden_window_gets_no_pointer_motion() {
        let now = Instant::now();
        let mut gate = gate(geometry(false, false));
        let v = input(&mut gate, InputCmd::Motion { x: 10.0, y: 20.0 }, now);
        assert!(v.send.is_empty());
        assert!(!v.focus);
    }

    #[test]
    fn the_pointer_moves_only_in_a_window_that_takes_input() {
        let now = Instant::now();
        let motion = || InputCmd::Motion { x: 10.0, y: 20.0 };
        // Shown without focus: moving the remote pointer there would focus
        // whatever is under it.
        let mut gate = gate(geometry(true, false));
        let v = input(&mut gate, motion(), now);
        assert!(v.send.is_empty());
        assert!(!v.focus, "hovering asks for no focus");
        assert_eq!(change(&mut gate, geometry(true, true), now).send.len(), 0);
        assert_eq!(input(&mut gate, motion(), now).send.len(), 1);
        // Locked: it would move over the lock screen.
        let mut locked = geometry(true, true);
        locked.locked = true;
        change(&mut gate, locked, now);
        assert!(input(&mut gate, motion(), now).send.is_empty());
    }

    #[test]
    fn what_is_down_is_released_when_the_window_stops_taking_input() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        // Nothing down: nothing to release.
        assert!(change(&mut gate, geometry(true, false), now)
            .send
            .is_empty());
        change(&mut gate, geometry(true, true), now);
        input(&mut gate, InputCmd::Motion { x: 1.0, y: 1.0 }, now);
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
        assert_eq!(input(&mut gate, click(true), now).send.len(), 2);
        let v = change(&mut gate, geometry(true, false), now);
        assert_eq!(describe(&v.send), ["ReleaseAll"]);
        assert!(!v.focus);
        // Once is enough, and the client's own releases end nothing.
        assert!(change(&mut gate, geometry(false, false), now)
            .send
            .is_empty());
        assert!(input(&mut gate, key(false), now).send.is_empty());
        assert!(input(&mut gate, click(false), now).send.is_empty());
        // The same when the session locks.
        change(&mut gate, geometry(true, true), now);
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
        let mut locked = geometry(true, true);
        locked.locked = true;
        let v = change(&mut gate, locked, now);
        assert_eq!(describe(&v.send), ["ReleaseAll"]);
    }

    #[test]
    fn a_window_that_cannot_be_read_takes_no_input_until_it_can() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
        assert_eq!(describe(&unreadable(&mut gate, now)), ["ReleaseAll"]);
        let ctrl = |pressed| InputCmd::Key { code: 29, pressed };
        let v = input(&mut gate, ctrl(true), now);
        assert!(v.send.is_empty());
        assert!(!v.focus, "no focus request on a place that is not known");
        assert!(input(&mut gate, InputCmd::Motion { x: 1.0, y: 1.0 }, now)
            .send
            .is_empty());
        // The same place read again lets the held press through.
        let v = change(&mut gate, geometry(true, true), now);
        assert_eq!(describe(&v.send), ["Key { code: 29, pressed: true }"]);
    }

    #[test]
    fn presses_wait_for_focus_then_replay_in_order_where_they_were_made() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, false));
        assert!(input(&mut gate, InputCmd::Motion { x: 5.0, y: 5.0 }, now)
            .send
            .is_empty());
        let v = input(&mut gate, click(true), now);
        assert!(v.send.is_empty());
        assert!(v.focus, "the first held press asks for focus");
        // A drag: the release must not overtake its press, and is replayed
        // where it was made.
        assert!(input(&mut gate, InputCmd::Motion { x: 7.0, y: 9.0 }, now)
            .send
            .is_empty());
        assert!(input(&mut gate, click(false), now).send.is_empty());
        let v = input(&mut gate, key(true), now);
        assert!(!v.focus, "focus is asked at most every 500 ms");
        // Not yet focused: still waiting, and asking again after a while.
        let later = now + Duration::from_millis(600);
        let v = change(&mut gate, geometry(true, false), later);
        assert!(v.send.is_empty());
        assert!(v.focus);
        let v = change(&mut gate, geometry(true, true), later);
        assert_eq!(
            describe(&v.send),
            [
                "Motion { x: 105.0, y: 55.0 }",
                "Button { button: 272, pressed: true }",
                "Motion { x: 107.0, y: 59.0 }",
                "Button { button: 272, pressed: false }",
                "Key { code: 30, pressed: true }",
            ]
        );
        assert!(input(&mut gate, key(false), later).send.len() == 1);
    }

    #[test]
    fn a_release_waits_only_behind_its_own_press() {
        let now = Instant::now();
        let mut gate = gate(geometry(false, false));
        assert!(input(&mut gate, key(true), now).send.is_empty());
        // Control and the button were released when focus moved away, or
        // never went down: their releases neither wait nor go out.
        let ctrl_up = InputCmd::Key {
            code: 29,
            pressed: false,
        };
        assert!(input(&mut gate, ctrl_up, now).send.is_empty());
        assert!(input(&mut gate, click(false), now).send.is_empty());
        assert_eq!(gate.held.len(), 1);
        assert!(input(&mut gate, key(false), now).send.is_empty());
        let v = change(&mut gate, geometry(true, true), now);
        assert_eq!(
            describe(&v.send),
            [
                "Key { code: 30, pressed: true }",
                "Key { code: 30, pressed: false }"
            ]
        );
    }

    #[test]
    fn input_held_too_long_is_dropped_whole() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, false));
        input(&mut gate, key(true), now);
        input(&mut gate, key(false), now);
        input(&mut gate, click(true), now + Duration::from_millis(900));
        // Still not focused a second after the first press: the presses and
        // their releases are given up together, so nothing stays held.
        let late = now + HOLD_FOR;
        assert!(change(&mut gate, geometry(true, false), late)
            .send
            .is_empty());
        let v = change(&mut gate, geometry(true, true), late);
        assert!(v.send.is_empty(), "{:?}", describe(&v.send));
        assert!(input(&mut gate, click(false), late).send.is_empty());
    }

    #[test]
    fn super_and_what_is_pressed_with_it_never_reach_the_remote() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        let super_key = |pressed| InputCmd::Key { code: 125, pressed };
        input(&mut gate, InputCmd::Motion { x: 1.0, y: 1.0 }, now);
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
        assert!(input(&mut gate, super_key(true), now).send.is_empty());
        // Super+drag, Super+W, Super+scroll: nothing goes out.
        assert!(input(&mut gate, click(true), now).send.is_empty());
        let w = InputCmd::Key {
            code: 17,
            pressed: true,
        };
        assert!(input(&mut gate, w, now).send.is_empty());
        let scroll = InputCmd::Axis {
            axis: hypr_input::Axis::Vertical,
            value: 15.0,
            discrete: Some(1),
            stop: false,
        };
        assert!(input(&mut gate, scroll, now).send.is_empty());
        // The key pressed before Super is still released.
        assert_eq!(
            describe(&input(&mut gate, key(false), now).send),
            ["Key { code: 30, pressed: false }"]
        );
        assert!(input(&mut gate, super_key(false), now).send.is_empty());
        assert_eq!(input(&mut gate, click(true), now).send.len(), 2);
    }

    #[test]
    fn super_follows_the_session_keymap() {
        const CAPS: u32 = 58;
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        let caps = |pressed| InputCmd::Key {
            code: CAPS,
            pressed,
        };
        assert_eq!(input(&mut gate, caps(true), now).send.len(), 1);
        assert_eq!(input(&mut gate, caps(false), now).send.len(), 1);
        let keymap = hypr_input::keymap_from_names(&hypr_input::KeymapNames {
            layout: "us".into(),
            options: Some("caps:super".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            input(&mut gate, InputCmd::SetKeymap(keymap), now)
                .send
                .len(),
            1
        );
        assert!(input(&mut gate, caps(true), now).send.is_empty());
        assert!(input(&mut gate, click(true), now).send.is_empty());
        assert!(input(&mut gate, caps(false), now).send.is_empty());
    }

    #[test]
    fn a_keymap_change_cannot_leave_super_down() {
        const CAPS: u32 = 58;
        let now = Instant::now();
        let caps_super = hypr_input::keymap_from_names(&hypr_input::KeymapNames {
            layout: "us".into(),
            options: Some("caps:super".into()),
            ..Default::default()
        })
        .unwrap();
        let us = hypr_input::keymap_from_names(&hypr_input::KeymapNames {
            layout: "us".into(),
            ..Default::default()
        })
        .unwrap();
        let caps = |pressed| InputCmd::Key {
            code: CAPS,
            pressed,
        };
        // Held as Super, then the keymap makes it Caps Lock again: its
        // release is still swallowed, and Super is no longer held.
        let mut gate = Gate::new(geometry(true, true), &caps_super).unwrap();
        assert!(input(&mut gate, caps(true), now).send.is_empty());
        assert_eq!(input(&mut gate, InputCmd::SetKeymap(us), now).send.len(), 1);
        assert!(input(&mut gate, caps(false), now).send.is_empty());
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
        // Sent down as Caps Lock, then the keymap makes it Super: it is
        // released before the input thread can press it again as Super, and
        // the client's own release ends nothing. Other keys stay down.
        let mut gate = self::gate(geometry(true, true));
        assert_eq!(input(&mut gate, caps(true), now).send.len(), 1);
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
        let v = input(&mut gate, InputCmd::SetKeymap(caps_super.clone()), now);
        assert_eq!(describe(&v.send[..1]), ["Key { code: 58, pressed: false }"]);
        assert!(matches!(&v.send[1..], [InputCmd::SetKeymap(text)] if *text == caps_super));
        assert!(input(&mut gate, caps(false), now).send.is_empty());
        assert_eq!(input(&mut gate, key(false), now).send.len(), 1);
        // From here on the key is Super.
        assert!(input(&mut gate, caps(true), now).send.is_empty());
        assert!(input(&mut gate, key(true), now).send.is_empty());
        assert!(input(&mut gate, caps(false), now).send.is_empty());
        // The keymap the input thread already has releases nothing.
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
        let v = input(&mut gate, InputCmd::SetKeymap(caps_super), now);
        assert_eq!(v.send.len(), 1);
        assert_eq!(input(&mut gate, key(false), now).send.len(), 1);
    }

    #[test]
    fn codes_no_keyboard_or_pointer_has_are_dropped() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        input(&mut gate, InputCmd::Motion { x: 1.0, y: 1.0 }, now);
        for pressed in [true, false] {
            let code = hypr_input::KEY_MAX + 1;
            assert!(input(&mut gate, InputCmd::Key { code, pressed }, now)
                .send
                .is_empty());
            let button = u32::MAX;
            assert!(input(&mut gate, InputCmd::Button { button, pressed }, now)
                .send
                .is_empty());
        }
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
    }

    #[test]
    fn super_is_decided_again_when_a_held_key_goes_out() {
        const CAPS: u32 = 58;
        let now = Instant::now();
        let caps_super = hypr_input::keymap_from_names(&hypr_input::KeymapNames {
            layout: "us".into(),
            options: Some("caps:super".into()),
            ..Default::default()
        })
        .unwrap();
        let caps = |pressed| InputCmd::Key {
            code: CAPS,
            pressed,
        };
        // Pressed as Caps Lock while the window has no focus, and Super by
        // the time it gets it.
        let mut gate = gate(geometry(true, false));
        assert!(input(&mut gate, caps(true), now).send.is_empty());
        assert_eq!(gate.held.len(), 1);
        input(&mut gate, InputCmd::SetKeymap(caps_super), now);
        assert!(input(&mut gate, key(true), now).send.is_empty());
        let v = change(&mut gate, geometry(true, true), now);
        assert!(v.send.is_empty(), "{:?}", describe(&v.send));
        assert!(input(&mut gate, key(false), now).send.is_empty());
        assert!(input(&mut gate, caps(false), now).send.is_empty());
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
    }

    #[test]
    fn no_click_or_scroll_before_the_pointer_is_known() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        assert!(input(&mut gate, click(true), now).send.is_empty());
        assert_eq!(input(&mut gate, key(true), now).send.len(), 1);
        input(&mut gate, InputCmd::Motion { x: 1.0, y: 1.0 }, now);
        assert_eq!(input(&mut gate, click(true), now).send.len(), 2);
    }

    #[test]
    fn held_input_is_capped_and_waits_for_no_focus_while_locked() {
        let now = Instant::now();
        let mut locked = geometry(true, true);
        locked.locked = true;
        let mut gate = gate(locked);
        let v = input(&mut gate, key(true), now);
        assert!(v.send.is_empty());
        assert!(!v.focus, "focus cannot move while locked");
        for _ in 1..MAX_HELD {
            input(&mut gate, key(true), now);
        }
        assert_eq!(gate.held.len(), MAX_HELD);
        input(&mut gate, key(true), now);
        assert!(gate.held.is_empty(), "past the cap the queue is dropped");
    }

    #[test]
    fn copy_and_paste_combinations_reach_the_window() {
        const CTRL: u32 = 29;
        const SHIFT: u32 = 42;
        const C: u32 = 46;
        const V: u32 = 47;
        const INSERT: u32 = 110;
        const SUPER: u32 = 125;
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        let mut tap = |codes: &[u32]| {
            let mut sent = 0;
            for &code in codes {
                sent += input(
                    &mut gate,
                    InputCmd::Key {
                        code,
                        pressed: true,
                    },
                    now,
                )
                .send
                .len();
            }
            for &code in codes.iter().rev() {
                sent += input(
                    &mut gate,
                    InputCmd::Key {
                        code,
                        pressed: false,
                    },
                    now,
                )
                .send
                .len();
            }
            sent
        };
        // Ctrl+C, Ctrl+Shift+V, Shift+Insert, Ctrl+Insert: every key goes out.
        assert_eq!(tap(&[CTRL, C]), 4);
        assert_eq!(tap(&[CTRL, SHIFT, V]), 6);
        assert_eq!(tap(&[SHIFT, INSERT]), 4);
        assert_eq!(tap(&[CTRL, INSERT]), 4);
        // Super+V: nothing goes out.
        assert_eq!(tap(&[SUPER, V]), 0);
    }

    #[test]
    fn moving_to_another_monitor_rebinds_the_pointer() {
        let now = Instant::now();
        let mut gate = gate(geometry(true, true));
        let mut moved = geometry(true, true);
        moved.monitor = "HDMI-A-1".into();
        moved.monitor_extent = (1920, 1080);
        let mut shifted = moved.clone();
        let v = change(&mut gate, moved, now);
        assert_eq!(
            describe(&v.send),
            [
                "BindOutput(\"HDMI-A-1\")",
                "SetExtent { width: 1920, height: 1080 }"
            ]
        );
        shifted.x += 10.0;
        assert!(change(&mut gate, shifted, now).send.is_empty());
    }
}
