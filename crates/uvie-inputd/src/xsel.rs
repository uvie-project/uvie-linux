//! X11 CLIPBOARD selection ownership with fetch acknowledgment.
//!
//! arboard serves selection requests on a hidden internal thread — we can
//! never observe *when* the target app actually fetched our pasted text,
//! which is the root cause of the clipboard-paste race (a fetch landing
//! after the next `set_text` serves the wrong string). Owning the
//! selection ourselves through xcb exposes `SelectionRequest` events, so
//! `paste` can wait until a fetch has actually been served.
//!
//! X11 only — under XWayland the X selection doesn't reach native Wayland
//! apps, so Wayland sessions keep the arboard path.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// A hidden X window that owns CLIPBOARD and serves conversion requests.
pub struct XSel {
    conn: xcb::Connection,
    win: xcb::x::Window,
    atom_clipboard: xcb::x::Atom,
    atom_targets: xcb::x::Atom,
    atom_utf8: xcb::x::Atom,
    atom_text: xcb::x::Atom,
    atom_string: xcb::x::Atom,
    content: Vec<u8>,
    /// At least one conversion has been served since the last `set_text`.
    fetched: bool,
}

impl XSel {
    /// Connect when running a real X11 session; `None` elsewhere.
    pub fn connect() -> Option<Self> {
        let is_x11 = match std::env::var("XDG_SESSION_TYPE") {
            Ok(v) => v == "x11",
            Err(_) => {
                std::env::var_os("DISPLAY").is_some()
                    && std::env::var_os("WAYLAND_DISPLAY").is_none()
            }
        };
        if !is_x11 {
            return None;
        }
        let (conn, screen_idx) = xcb::Connection::connect(None).ok()?;
        let root = conn.get_setup().roots().nth(screen_idx as usize)?.root();
        let win = input_window(&conn, root)?;
        let atom_clipboard = intern(&conn, b"CLIPBOARD")?;
        let atom_targets = intern(&conn, b"TARGETS")?;
        let atom_utf8 = intern(&conn, b"UTF8_STRING")?;
        let atom_text = intern(&conn, b"TEXT")?;
        let atom_string = intern(&conn, b"STRING")?;
        Some(Self {
            conn,
            win,
            atom_clipboard,
            atom_targets,
            atom_utf8,
            atom_text,
            atom_string,
            content: Vec::new(),
            fetched: false,
        })
    }

    pub fn input_focus(&self) -> Option<xcb::x::Window> {
        let cookie = self.conn.send_request(&xcb::x::GetInputFocus {});
        self.conn
            .wait_for_reply(cookie)
            .ok()
            .map(|reply| reply.focus())
    }

    /// Check the server, not a cached SelectionClear event: the user may
    /// have copied something while the daemon was waiting for input.
    pub fn owns_clipboard(&self) -> Option<bool> {
        let request = self.conn.send_request(&xcb::x::GetSelectionOwner {
            selection: self.atom_clipboard,
        });
        self.conn
            .wait_for_reply(request)
            .ok()
            .map(|reply| reply.owner() == self.win)
    }

    /// Use a fresh requestor so a timed-out owner cannot answer a later
    /// capture. Unlike arboard this leaves no reader blocked for seconds.
    pub fn read_utf8(&self, deadline: Instant) -> Option<String> {
        let requestor = input_window(&self.conn, self.win)?;
        self.conn.send_request(&xcb::x::ConvertSelection {
            requestor,
            selection: self.atom_clipboard,
            target: self.atom_utf8,
            property: self.atom_utf8,
            time: xcb::x::CURRENT_TIME,
        });
        let text = self.read_reply(requestor, deadline);
        self.conn
            .send_request(&xcb::x::DestroyWindow { window: requestor });
        let _ = self.conn.flush();
        text
    }

    fn read_reply(&self, requestor: xcb::x::Window, deadline: Instant) -> Option<String> {
        self.conn.flush().ok()?;
        while Instant::now() < deadline {
            match self.conn.poll_for_event().ok()? {
                Some(xcb::Event::X(xcb::x::Event::SelectionNotify(reply)))
                    if reply.requestor() == requestor
                        && reply.selection() == self.atom_clipboard =>
                {
                    if reply.property() != self.atom_utf8 {
                        return None;
                    }
                    let cookie = self.conn.send_request(&xcb::x::GetProperty {
                        delete: true,
                        window: requestor,
                        property: self.atom_utf8,
                        r#type: self.atom_utf8,
                        long_offset: 0,
                        long_length: 1024 * 1024,
                    });
                    let data = self.conn.wait_for_reply(cookie).ok()?;
                    // Delegate legacy formats and incremental transfers to arboard.
                    if data.format() != 8 || data.bytes_after() != 0 {
                        return None;
                    }
                    return String::from_utf8(data.value::<u8>().to_vec()).ok();
                }
                None if !self.wait_readable(deadline) => return None,
                _ => {}
            }
        }
        None
    }

    /// A burst offers the same text targets until restore. Reclaiming
    /// ownership for every word needlessly wakes clipboard history clients.
    pub fn set_text(&mut self, text: &str) -> bool {
        self.pump();
        self.content.clear();
        self.content.extend_from_slice(text.as_bytes());
        self.fetched = false;
        if self.owns_clipboard() == Some(true) {
            return false;
        }
        let _ = self.conn.send_request(&xcb::x::SetSelectionOwner {
            owner: self.win,
            selection: self.atom_clipboard,
            time: xcb::x::CURRENT_TIME,
        });
        let _ = self.conn.flush();
        true
    }

    /// Serve pending selection requests for up to `budget`, returning true
    /// as soon as one UTF8 conversion has been served (i.e. someone
    /// fetched our text).
    pub fn wait_fetched(&mut self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            let drained = self.serve_queued();
            if self.fetched {
                return true;
            }
            if drained && !self.wait_readable(deadline) {
                break;
            }
        }
        false
    }

    fn wait_readable(&self, deadline: Instant) -> bool {
        let mut socket = libc::pollfd {
            fd: self.conn.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            // XCB can already have buffered a request. Only wait on the
            // connection after draining it, with the original deadline.
            let timeout = left.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
            let ready = unsafe { libc::poll(&mut socket, 1, timeout) };
            if ready < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            return ready > 0 && socket.revents & libc::POLLIN != 0;
        }
    }

    /// Forget that a fetch was served — used between the pre-Ctrl+V
    /// drain (clipboard-manager requests) and the post-Ctrl+V wait so
    /// only the app's own fetch counts.
    pub fn reset_fetched(&mut self) {
        self.fetched = false;
    }

    /// Drain whatever requests are queued right now (housekeeping — lets
    /// a later manual paste of our text keep working).
    pub fn pump(&mut self) {
        self.serve_queued();
    }

    fn serve_queued(&mut self) -> bool {
        // A busy clipboard manager must not starve the key queue.
        for _ in 0..32 {
            let ev = match self.conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                _ => return true,
            };
            let xcb::Event::X(xcb::x::Event::SelectionRequest(req)) = ev else {
                continue;
            };
            let target = req.target();
            let property = if req.property() == xcb::x::ATOM_NONE {
                target // obsolete clients may send NONE — answer on target
            } else {
                req.property()
            };
            let text_request =
                target == self.atom_utf8 || target == self.atom_text || target == self.atom_string;
            let served = if target == self.atom_targets {
                let atoms = [self.atom_utf8, self.atom_text, self.atom_string];
                self.conn
                    .send_and_check_request(&xcb::x::ChangeProperty {
                        mode: xcb::x::PropMode::Replace,
                        window: req.requestor(),
                        property,
                        r#type: xcb::x::ATOM_ATOM,
                        data: &atoms,
                    })
                    .is_ok()
            } else if text_request {
                self.conn
                    .send_and_check_request(&xcb::x::ChangeProperty {
                        mode: xcb::x::PropMode::Replace,
                        window: req.requestor(),
                        property,
                        r#type: target,
                        data: &self.content,
                    })
                    .is_ok()
            } else {
                false
            };
            let notify = xcb::x::SelectionNotifyEvent::new(
                req.time(),
                req.requestor(),
                req.selection(),
                target,
                if served { property } else { xcb::x::ATOM_NONE },
            );
            let sent = self.conn.send_request_checked(&xcb::x::SendEvent {
                propagate: false,
                destination: xcb::x::SendEventDest::Window(req.requestor()),
                event_mask: xcb::x::EventMask::NO_EVENT,
                event: &notify,
            });
            // A queued SelectionNotify is not yet a delivered paste. Fence
            // it at the X server before the next uinput key (often Space).
            if self.conn.check_request(sent).is_ok() && served && text_request {
                self.fetched = true;
            }
        }
        false
    }
}

fn input_window(conn: &xcb::Connection, parent: xcb::x::Window) -> Option<xcb::x::Window> {
    let wid = conn.generate_id();
    conn.send_and_check_request(&xcb::x::CreateWindow {
        depth: 0,
        wid,
        parent,
        x: 0,
        y: 0,
        width: 1,
        height: 1,
        border_width: 0,
        class: xcb::x::WindowClass::InputOnly,
        visual: 0,
        value_list: &[],
    })
    .ok()?;
    Some(wid)
}

fn intern(conn: &xcb::Connection, name: &[u8]) -> Option<xcb::x::Atom> {
    conn.wait_for_reply(conn.send_request(&xcb::x::InternAtom {
        only_if_exists: false,
        name,
    }))
    .ok()
    .map(|r| r.atom())
}
