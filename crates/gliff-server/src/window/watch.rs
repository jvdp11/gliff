//! The thread that follows a served window through Hyprland's sockets.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::mpsc::UnboundedSender;

use super::{Geometry, Located, Locator};

/// The Hyprland events after which the window may be somewhere else, have
/// gained or lost focus, or be gone. The watch reads its place after each.
const PLACE_EVENTS: &[&str] = &[
    "activewindow",
    "workspace",
    "focusedmon",
    "activespecial",
    "movewindow",
    "moveworkspace",
    "openwindow",
    "closewindow",
    "fullscreen",
    "changefloatingmode",
    "pin",
    "moveintogroup",
    "moveoutofgroup",
    "togglegroup",
    "monitoradded",
    "monitorremoved",
    "configreloaded",
];

/// When the watch reads what. Locking the session sends no event and puts
/// the lock screen where the keys go, so the lock state is read often, on
/// its own: one small request. A resize or a move within a workspace sends
/// no event either, but only moves where a click lands, so the whole place
/// (four requests) is read less often when nothing announces a change.
#[derive(Clone, Copy)]
struct Pace {
    /// How often the lock state is read.
    lock_every: Duration,
    /// The whole place is read with every this many lock readings.
    place_every: u32,
    /// How long a reading waits after an event for the rest of its burst:
    /// one change of focus or workspace sends several.
    settle: Duration,
}

const PACE: Pace = Pace {
    lock_every: Duration::from_millis(200),
    place_every: 5,
    settle: Duration::from_millis(25),
};

/// What the watch reports.
#[derive(Debug)]
pub enum Event {
    Moved(Geometry),
    /// The window's place could not be read; a `Moved` follows once it can.
    Unreadable,
    /// The window closed. Its address may come back as another window's,
    /// which a changed stable id shows.
    Closed,
}

/// Why the watch thread woke.
enum Wake {
    /// The session wants the window focused.
    Focus,
    /// One of [`PLACE_EVENTS`] arrived.
    Changed,
    /// The event socket closed: Hyprland is gone.
    Lost,
}

/// What the watch thread does next.
enum Step {
    /// The timer ran out with nothing announced.
    Tick,
    /// Read the window's place, after focusing it when `focus` is set.
    Read {
        focus: bool,
    },
    End,
}

/// Wait for the next thing to do.
fn next_step(wakes: &mpsc::Receiver<Wake>, pace: Pace) -> Step {
    match wakes.recv_timeout(pace.lock_every) {
        Ok(Wake::Focus) => Step::Read { focus: true },
        Ok(Wake::Changed) => {
            // Left in the queue, the rest of the burst would cause a
            // reading each. Input waits for a focus request, which is not
            // kept waiting.
            let settled = Instant::now() + pace.settle;
            loop {
                match wakes.recv_timeout(settled.saturating_duration_since(Instant::now())) {
                    Ok(Wake::Changed) => {}
                    Ok(Wake::Focus) => return Step::Read { focus: true },
                    Err(RecvTimeoutError::Timeout) => return Step::Read { focus: false },
                    Ok(Wake::Lost) | Err(RecvTimeoutError::Disconnected) => return Step::End,
                }
            }
        }
        Err(RecvTimeoutError::Timeout) => Step::Tick,
        Ok(Wake::Lost) | Err(RecvTimeoutError::Disconnected) => Step::End,
    }
}

/// A thread that follows the window and focuses it on request, keeping
/// the blocking IPC off the session's runtime. It reads the window's place
/// when Hyprland reports an event that can change it, and on a timer for
/// the changes that send none; see [`Pace`]. When it ends without reporting
/// [`Event::Closed`], its channel closes, which ends the session: input is
/// not let through on a place nobody follows any more.
pub struct Watch {
    /// Focus requests; `None` once dropped.
    wake: Option<mpsc::Sender<Wake>>,
    /// Set on drop, so the thread starts no request after it.
    cancelled: Arc<AtomicBool>,
    /// The event socket, shut down on drop to end the thread reading it.
    events: UnixStream,
    tasks: Vec<std::thread::JoinHandle<()>>,
}

impl Watch {
    pub fn start(locator: Locator, located: &Located, tx: UnboundedSender<Event>) -> Result<Self> {
        Self::start_with(locator, located, tx, PACE)
    }

    fn start_with(
        mut locator: Locator,
        located: &Located,
        tx: UnboundedSender<Event>,
        pace: Pace,
    ) -> Result<Self> {
        let mut events = locator
            .instance
            .events()
            .context("connect to the Hyprland event socket")?;
        let socket = events.socket()?;
        let (wake, wakes) = mpsc::channel();
        // The first reading is due at once: the window may have changed
        // between `located` and the event socket's connection.
        let _ = wake.send(Wake::Changed);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let stable_id = located.stable_id.clone();
        // `None` while the place cannot be read.
        let mut last = Some(located.geometry.clone());
        let mut lock_readings = 0;
        let follow = std::thread::Builder::new()
            .name("gliff-window-watch".into())
            .spawn(move || loop {
                let allowed = || !stop.load(Ordering::Acquire);
                let step = next_step(&wakes, pace);
                if !allowed() {
                    break;
                }
                let focus = match step {
                    Step::End => break,
                    Step::Read { focus } => focus,
                    Step::Tick => {
                        // Nothing announced a change: the lock state alone
                        // is read, unless the whole place is due, or the
                        // lock state changed or cannot be read.
                        lock_readings += 1;
                        let known = last.as_ref().map(|geometry| geometry.locked);
                        if lock_readings < pace.place_every && locator.locked().ok() == known {
                            continue;
                        }
                        false
                    }
                };
                lock_readings = 0;
                if focus {
                    if let Err(e) = locator.focus(allowed) {
                        tracing::warn!(error = %format!("{e:#}"), "could not focus the window");
                    }
                }
                let located = locator.locate(allowed);
                if !allowed() {
                    break;
                }
                let event = match located {
                    Ok(Some(now)) if now.stable_id != stable_id => Event::Closed,
                    Ok(Some(now)) if last.as_ref() == Some(&now.geometry) => continue,
                    Ok(Some(now)) => {
                        last = Some(now.geometry.clone());
                        Event::Moved(now.geometry)
                    }
                    Ok(None) => Event::Closed,
                    Err(e) => {
                        tracing::debug!(error = %format!("{e:#}"), "cannot read the window's place");
                        if last.take().is_none() {
                            continue;
                        }
                        Event::Unreadable
                    }
                };
                let closed = matches!(event, Event::Closed);
                if tx.send(event).is_err() || closed {
                    break;
                }
            })
            .context("start the window watch")?;
        let changed = wake.clone();
        let read = std::thread::Builder::new()
            .name("gliff-window-events".into())
            .spawn(move || loop {
                let wake = match events.next_name() {
                    Ok(Some(name)) if PLACE_EVENTS.contains(&name) => Wake::Changed,
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => Wake::Lost,
                };
                let lost = matches!(wake, Wake::Lost);
                if changed.send(wake).is_err() || lost {
                    break;
                }
            })
            .context("start the window event reader")?;
        Ok(Self {
            wake: Some(wake),
            cancelled,
            events: socket,
            tasks: vec![follow, read],
        })
    }

    /// Ask for the window to get keyboard focus.
    pub fn focus(&self) {
        if let Some(wake) = &self.wake {
            let _ = wake.send(Wake::Focus);
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        // The reader sees the socket close and wakes the watch with it.
        let _ = self.events.shutdown(Shutdown::Both);
        drop(self.wake.take());
        // A request that is under way is waited for, as the keep-awake
        // requests are: on a Hyprland that does not answer, that is up to
        // the five seconds a request may take.
        for task in self.tasks.drain(..) {
            let _ = task.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::is_open;
    use super::*;
    use hypr_ipc::Instance;

    /// The last request of a reading of the window's place.
    const READ: &str = "j/activewindow";
    const LOCKED: &str = r#"{"locked": true}"#;
    const UNLOCKED: &str = r#"{"locked": false}"#;
    const ELSEWHERE: &str = r#"{"address": "0xdef"}"#;

    /// Readings on events alone: the timer is far beyond any test.
    const ON_EVENTS: Pace = Pace {
        lock_every: Duration::from_secs(3600),
        place_every: 1,
        settle: Duration::ZERO,
    };
    /// Readings on the timer, which runs fast.
    const ON_TIMER: Pace = Pace {
        lock_every: Duration::from_millis(2),
        place_every: 5,
        settle: Duration::ZERO,
    };

    /// A stand-in for Hyprland's two sockets: one window at `0xabc` on one
    /// monitor, with the answers a test sets.
    struct FakeHyprland {
        dir: tempfile::TempDir,
        state: Arc<std::sync::Mutex<FakeState>>,
        /// The event socket's server end, once the watch has connected.
        events: std::os::unix::net::UnixListener,
    }

    struct FakeState {
        stable_id: &'static str,
        active: &'static str,
        locked: &'static str,
        /// Every request received, in order.
        requests: Vec<String>,
    }

    impl FakeHyprland {
        fn start() -> Self {
            use std::io::{Read, Write};
            use std::os::unix::net::UnixListener;
            let dir = tempfile::tempdir().unwrap();
            let state = Arc::new(std::sync::Mutex::new(FakeState {
                stable_id: "18000010",
                active: r#"{"address": "0xabc"}"#,
                locked: r#"{"locked": false}"#,
                requests: Vec::new(),
            }));
            let requests = UnixListener::bind(dir.path().join(".socket.sock")).unwrap();
            let events = UnixListener::bind(dir.path().join(".socket2.sock")).unwrap();
            let answers = state.clone();
            // Ends with the test process; a request socket has no shutdown.
            std::thread::spawn(move || {
                for conn in requests.incoming() {
                    let mut conn = conn.unwrap();
                    let mut buf = [0; 256];
                    let n = conn.read(&mut buf).unwrap();
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let mut state = answers.lock().unwrap();
                    let answer = match request.as_str() {
                        "j/clients" => format!(
                            r#"[{{"address": "0xabc", "at": [100, 50], "size": [800, 600],
                                "workspace": {{"id": 1, "name": "1"}}, "monitor": 0,
                                "title": "editor", "stableId": "{}"}}]"#,
                            state.stable_id
                        ),
                        "j/monitors all" => r#"[{"id": 0, "name": "DP-1", "width": 1920,
                            "height": 1080, "activeWorkspace": {"id": 1, "name": "1"}}]"#
                            .to_string(),
                        "j/locked" => state.locked.to_string(),
                        "j/activewindow" => state.active.to_string(),
                        _ => "ok".to_string(),
                    };
                    state.requests.push(request);
                    drop(state);
                    let _ = conn.write_all(answer.as_bytes());
                }
            });
            Self { dir, state, events }
        }

        fn set(&self, change: impl FnOnce(&mut FakeState)) {
            change(&mut self.state.lock().unwrap());
        }

        fn locator(&self) -> Locator {
            let instance = Instance {
                signature: "test".into(),
                dir: self.dir.path().to_path_buf(),
            };
            Locator::new(instance, "0xabc".into())
        }

        /// Wait until `done` holds.
        fn wait_for(&self, done: impl Fn(&FakeState) -> bool) {
            let give_up = Instant::now() + Duration::from_secs(10);
            while !done(&self.state.lock().unwrap()) {
                assert!(Instant::now() < give_up, "Hyprland is not asked");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn count(&self, request: &str) -> usize {
            self.state.lock().unwrap().count(request)
        }

        /// Start a watch on the window as it is now and let it make its
        /// first reading. Returns it with what it reports and the server
        /// end of its event socket.
        fn watch(
            &self,
            pace: Pace,
        ) -> (
            Watch,
            tokio::sync::mpsc::UnboundedReceiver<Event>,
            UnixStream,
        ) {
            let mut locator = self.locator();
            let located = locator.locate(|| true).unwrap().unwrap();
            let before = self.count(READ);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let watch = Watch::start_with(locator, &located, tx, pace).unwrap();
            let (events, _) = self.events.accept().unwrap();
            self.wait_for(|s| s.count(READ) > before);
            (watch, rx, events)
        }
    }

    impl FakeState {
        fn count(&self, request: &str) -> usize {
            self.requests.iter().filter(|r| *r == request).count()
        }
    }

    /// The watch's next report, or `None` when its channel closed.
    fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Event>) -> Option<Event> {
        let give_up = Instant::now() + Duration::from_secs(10);
        loop {
            match rx.try_recv() {
                Ok(event) => return Some(event),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return None,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    assert!(Instant::now() < give_up, "the watch reports nothing");
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }

    #[test]
    fn a_failed_request_is_an_error_and_a_missing_lock_request_is_asked_once() {
        let hyprland = FakeHyprland::start();
        let mut locator = hyprland.locator();
        let located = locator.locate(|| true).unwrap().unwrap();
        assert_eq!(located.stable_id, "18000010");
        assert!(located.geometry.takes_input());
        assert!(is_open(&locator.instance, "0xabc", "18000010").unwrap());
        assert!(!is_open(&locator.instance, "0xabc", "18000011").unwrap());
        assert!(!is_open(&locator.instance, "0xdef", "18000010").unwrap());
        // A lock state that cannot be read is not "unlocked".
        hyprland.set(|s| s.locked = "");
        assert!(locator.locate(|| true).is_err());
        hyprland.set(|s| s.locked = LOCKED);
        assert!(locator.locate(|| true).unwrap().unwrap().geometry.locked);
        // An older Hyprland has no such request: unlocked, and not asked again.
        hyprland.set(|s| s.locked = "unknown request");
        assert!(!locator.locate(|| true).unwrap().unwrap().geometry.locked);
        hyprland.set(|s| s.requests.clear());
        locator.locate(|| true).unwrap().unwrap();
        assert_eq!(hyprland.count("j/locked"), 0);
        // A cancelled caller starts no request.
        assert!(locator.locate(|| false).is_err());
        hyprland.set(|s| assert_eq!(s.requests.len(), 3));
    }

    #[test]
    fn the_window_is_focused_on_request_but_never_under_a_lock_screen() {
        const FOCUS: &str = "dispatch focuswindow address:0xabc";
        let hyprland = FakeHyprland::start();
        // Locked since the last reading, which the gate has not heard of.
        let mut locator = hyprland.locator();
        hyprland.set(|s| s.locked = LOCKED);
        locator.focus(|| true).unwrap();
        assert_eq!(hyprland.count(FOCUS), 0);
        // Nor when the lock state cannot be read.
        hyprland.set(|s| s.locked = "busy");
        assert!(locator.focus(|| true).is_err());
        assert_eq!(hyprland.count(FOCUS), 0);
        hyprland.set(|s| s.locked = UNLOCKED);
        locator.focus(|| false).unwrap();
        assert_eq!(hyprland.count(FOCUS), 0);
        locator.focus(|| true).unwrap();
        assert_eq!(hyprland.count(FOCUS), 1);
        // The watch does it when the session asks.
        let (watch, _rx, _events) = hyprland.watch(ON_EVENTS);
        watch.focus();
        hyprland.wait_for(|s| s.count(FOCUS) == 2);
    }

    #[test]
    fn the_watch_reads_the_window_at_once_when_it_starts() {
        let hyprland = FakeHyprland::start();
        let mut locator = hyprland.locator();
        let located = locator.locate(|| true).unwrap().unwrap();
        // The session locks while the session is still being set up.
        hyprland.set(|s| s.locked = LOCKED);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _watch = Watch::start_with(locator, &located, tx, ON_EVENTS).unwrap();
        assert!(matches!(next(&mut rx), Some(Event::Moved(g)) if g.locked));
    }

    #[test]
    fn the_watch_reads_the_window_when_an_event_can_have_moved_it() {
        use std::io::Write;
        let hyprland = FakeHyprland::start();
        let (_watch, mut rx, mut events) = hyprland.watch(ON_EVENTS);
        let before = hyprland.count(READ);
        // Events that cannot move the window are passed over.
        hyprland.set(|s| s.active = ELSEWHERE);
        events
            .write_all(b"windowtitle>>abc\nopenlayer>>launcher\n")
            .unwrap();
        events.write_all(b"activewindow>>foot,shell\n").unwrap();
        let Some(Event::Moved(geometry)) = next(&mut rx) else {
            panic!("the window lost focus");
        };
        assert!(!geometry.focused);
        assert_eq!(hyprland.count(READ), before + 1);
    }

    #[test]
    fn a_burst_of_events_causes_one_reading() {
        use std::io::Write;
        let hyprland = FakeHyprland::start();
        let pace = Pace {
            settle: Duration::from_millis(100),
            ..ON_EVENTS
        };
        let (_watch, mut rx, mut events) = hyprland.watch(pace);
        let before = hyprland.count(READ);
        events
            .write_all(b"workspace>>2\nactivewindow>>foot,shell\nactivewindowv2>>abc\nfocusedmon>>DP-1,2\n")
            .unwrap();
        hyprland.wait_for(|s| s.count(READ) > before);
        // One more event and what it brings: two readings in all.
        hyprland.set(|s| s.active = ELSEWHERE);
        events.write_all(b"activewindow>>foot,shell\n").unwrap();
        assert!(matches!(next(&mut rx), Some(Event::Moved(g)) if !g.focused));
        assert_eq!(hyprland.count(READ), before + 2);
    }

    #[test]
    fn the_timer_finds_what_no_event_announces() {
        let hyprland = FakeHyprland::start();
        let (_watch, mut rx, _events) = hyprland.watch(ON_TIMER);
        // A lock, from the lock state alone.
        hyprland.set(|s| s.locked = LOCKED);
        assert!(matches!(next(&mut rx), Some(Event::Moved(g)) if g.locked));
        // Anything else, from the whole place, which is read less often:
        // most timer readings ask for the lock state and nothing more.
        hyprland.set(|s| s.requests.clear());
        hyprland.set(|s| s.active = ELSEWHERE);
        assert!(matches!(next(&mut rx), Some(Event::Moved(g)) if !g.focused));
        hyprland.wait_for(|s| s.count("j/clients") >= 3);
        let every = ON_TIMER.place_every as usize;
        hyprland.set(|s| assert!(s.count("j/locked") >= (s.count("j/clients") - 1) * every));
    }

    #[test]
    fn the_watch_says_when_the_window_cannot_be_read_and_when_it_can_again() {
        use std::io::Write;
        let hyprland = FakeHyprland::start();
        let (_watch, mut rx, mut events) = hyprland.watch(ON_EVENTS);
        hyprland.set(|s| s.active = "busy");
        events.write_all(b"activewindow>>,\n").unwrap();
        assert!(matches!(next(&mut rx), Some(Event::Unreadable)));
        // The same place as before is still reported, to let input through.
        hyprland.set(|s| s.active = r#"{"address": "0xabc"}"#);
        events.write_all(b"activewindow>>,\n").unwrap();
        let Some(Event::Moved(geometry)) = next(&mut rx) else {
            panic!("the window is readable again");
        };
        assert!(geometry.takes_input());
        // Another window at the address is the end of this one.
        hyprland.set(|s| s.stable_id = "18000011");
        events.write_all(b"openwindow>>abc,1,foot,foot\n").unwrap();
        assert!(matches!(next(&mut rx), Some(Event::Closed)));
        assert!(next(&mut rx).is_none());
    }

    #[test]
    fn the_watch_ends_when_hyprland_goes_and_when_it_is_dropped() {
        let hyprland = FakeHyprland::start();
        let (watch, mut rx, events) = hyprland.watch(ON_EVENTS);
        // The event socket closing closes the channel, which ends the session.
        drop(events);
        assert!(next(&mut rx).is_none());
        drop(watch);
        // Dropping wakes a watch that waits for its timer.
        let (watch, mut rx, _events) = hyprland.watch(ON_EVENTS);
        drop(watch);
        assert!(next(&mut rx).is_none());
    }
}
