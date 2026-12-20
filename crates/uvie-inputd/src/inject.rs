//! Text injection through a uinput virtual keyboard.
//!
//! uinput emits key *codes*, not characters, and the active keymap belongs
//! to the compositor — accented Vietnamese output can't be typed directly.
//! Layered strategy (`InjectionMode`):
//!
//!   * ASCII fast path — look up the char in the keymap's reverse map
//!     (level-0 or Shift level-1) and emit the real key code.
//!   * `unicode_hex` — Ctrl+Shift+U hex sequence (GTK/IBus-aware fields).
//!   * `clipboard` — accumulate the string, then write it to the clipboard
//!     once per burst and emit Ctrl+V (espanso-style fallback). Per-
//!     keystroke pastes race: the app fetches the selection asynchronously
//!     and a fetch can land after the *next* set_text, serving the wrong
//!     string (observed as "đơợc" at ~30-50ms/keystroke). Batching makes
//!     the whole burst a single selection hand-off.

use std::collections::HashMap;
use std::io;
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};

use evdev::InputEvent;

use crate::vdev::Vdev;

use uvie_core::settings::{InjectionMode, RewriteMode};

use crate::keymap::{CharKey, Keymap};
use crate::keys_linux::*;

/// Name of the virtual input device — also used to recognize (and never
/// grab) our own device when scanning /dev/input.
pub const VIRTUAL_DEVICE_NAME: &str = "uvie virtual keyboard";

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;

/// Restore the user's clipboard this long after the last flush — the app
/// must have fetched the selection by then (espanso's trick).
const CLIPBOARD_RESTORE_DELAY: Duration = Duration::from_millis(400);
const CLIPBOARD_READ_BUDGET: Duration = Duration::from_millis(40);
/// Maximum time to accumulate text before flushing one selection.
const PASTE_FLUSH_DELAY: Duration = Duration::from_millis(150);
/// Only fast consecutive ASCII keys in X11 selection mode need a lookahead.
/// A single press stays immediate; the hard paste deadline still applies.
const BURST_GAP: Duration = Duration::from_millis(40);
/// Extra margin after emitting Ctrl+V before we may set_text again
/// (arboard/Wayland path only — on X11 we wait for the fetch itself).
const PASTE_SETTLE: Duration = Duration::from_millis(60);
/// How long `paste_owned` waits for the app to fetch the selection after
/// Ctrl+V before giving up (keeps input flowing on a stuck/slow app).
const PASTE_FETCH_WAIT: Duration = Duration::from_millis(250);
// GTK can spend over 400 ms per Shift+Left in a long field. Give only
// multi-character selections extra time, with a hard cap for stuck clients.
const SELECTION_STEP: Duration = Duration::from_millis(500);
/// Pause between key taps inside a burst. Multi-key plans (macro
/// expansion, unicode hex, backspace runs) otherwise emit ~4 evdev
/// events per tap in well under a millisecond — a 15-char expansion is
/// ~68 events. A reader that can't drain instantly overflows its
/// ~64-event client queue and the kernel keeps the NEWEST events, so
/// the app only sees the tail (observed end-to-end with a slow evdev
/// forwarder). 1ms per tap keeps every reader fed.
const TAP_PACING: Duration = Duration::from_millis(1);

/// An unresponsive selection owner can block arboard for several seconds.
/// Use one bounded reader, never one thread per keystroke. Each request
/// has its own reply channel so a late result cannot enter a newer burst.
struct ClipboardReader(SyncSender<SyncSender<Option<String>>>);

impl ClipboardReader {
    fn new() -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel::<SyncSender<Option<String>>>(1);
        std::thread::Builder::new()
            .name("uvie-clipboard".into())
            .spawn(move || {
                for reply in rx {
                    let text = arboard::Clipboard::new()
                        .and_then(|mut c| c.get_text())
                        .ok();
                    let _ = reply.send(text);
                }
            })
            .ok()?;
        Some(Self(tx))
    }

    fn read(&self, budget: Duration) -> Option<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.0.try_send(tx).ok()?;
        rx.recv_timeout(budget).ok()?
    }
}

struct Restore {
    saved: String,
    pasted: String,
    deadline: Instant,
}

pub struct Injector {
    vdev: Vdev,
    char_map: HashMap<char, CharKey>,
    mode: InjectionMode,
    rewrite: RewriteMode,
    /// Focused app is Chromium-based — force SelectOverwrite so synthetic
    /// backspaces actually land (omnibox drops/reorders them otherwise).
    chromium_app: bool,
    clipboard: Option<arboard::Clipboard>,
    /// Owned CLIPBOARD selection (X11) — unlike arboard we see the app's
    /// SelectionRequest fetches, so we can wait for the fetch before
    /// allowing the next set_text. `None` on Wayland / no DISPLAY.
    xsel: Option<crate::xsel::XSel>,
    target: Option<xcb::x::Window>,
    /// Unsent text starting with a clipboard rewrite, including its ASCII tail.
    pending_paste: String,
    /// Existing characters the next X11 paste will replace.
    pending_erase: usize,
    paste_deadline: Option<Instant>,
    last_ascii: Option<Instant>,
    ascii_deadline: Option<Instant>,
    reader: Option<ClipboardReader>,
    restore: Option<Restore>,
}

impl Injector {
    /// Create the virtual keyboard and build the char->key reverse map.
    pub fn new(keymap: &Keymap, mode: InjectionMode, rewrite: RewriteMode) -> io::Result<Self> {
        let vdev = Vdev::create(VIRTUAL_DEVICE_NAME)?;
        Ok(Self {
            vdev,
            char_map: keymap.char_map(),
            mode,
            rewrite,
            chromium_app: false,
            clipboard: arboard::Clipboard::new().ok(),
            xsel: crate::xsel::XSel::connect(),
            target: None,
            pending_paste: String::new(),
            pending_erase: 0,
            paste_deadline: None,
            last_ascii: None,
            ascii_deadline: None,
            reader: None,
            restore: None,
        })
    }

    /// Rebuild after settings/layout changes.
    pub fn configure(&mut self, keymap: &Keymap, mode: InjectionMode, rewrite: RewriteMode) {
        self.flush_pending();
        self.char_map = keymap.char_map();
        self.mode = mode;
        self.rewrite = rewrite;
    }

    /// Schedule both operations on the daemon thread so a stale restore
    /// can never race with the start of the next paste.
    pub fn paste_deadline(&self) -> Option<Instant> {
        self.paste_deadline
            .into_iter()
            .chain(self.ascii_deadline)
            .chain(self.restore.as_ref().map(|r| r.deadline))
            .min()
    }

    /// Flush a pending paste burst if its quiet-time deadline elapsed.
    pub fn flush_due(&mut self) {
        let now = Instant::now();
        if self.paste_deadline.is_some_and(|d| now >= d)
            || self.ascii_deadline.is_some_and(|d| now >= d)
        {
            self.flush_pending();
        }
        if self
            .restore
            .as_ref()
            .is_some_and(|r| Instant::now() >= r.deadline)
        {
            self.restore_clipboard();
        }
    }

    /// Serve any late selection requests (a user pasting our injected
    /// text manually, clipboard managers). Cheap; call each tick.
    pub fn pump_selection(&mut self) {
        if let Some(xsel) = self.xsel.as_mut() {
            xsel.pump();
        }
    }

    /// Forward one physical event verbatim (pass-through key, SYN, MSC...).
    /// Only flushes pending pastes before EV_KEY events — the SYN reports
    /// that terminate every event batch would otherwise flush the burst
    /// immediately and defeat batching.
    pub fn forward(&mut self, ev: &InputEvent) {
        if ev.event_type().0 == EV_KEY {
            self.flush_pending();
        }
        let _ = self.vdev.emit(ev.event_type().0, ev.code(), ev.value());
    }

    /// Forward a raw (type, code, value) triple. Key events get a trailing
    /// SYN_REPORT so each forwarded press/release is a complete frame even
    /// if the source frame's SYN never arrives (or arrives late).
    pub fn emit_raw(&mut self, type_: u16, code: u16, value: i32) {
        self.flush_pending();
        let _ = self.vdev.emit(type_, code, value);
        if type_ == EV_KEY {
            let _ = self.vdev.emit(EV_SYN, 0, 0);
        }
    }

    fn act_with(&mut self, action: &uvie_core::InputAction, overwrites: bool) {
        match action {
            uvie_core::InputAction::Backspace(n) => self.erase(*n, overwrites),
            uvie_core::InputAction::ForwardDelete(n) => self.forward_delete(*n),
            uvie_core::InputAction::Text(text) => self.type_str(text),
        }
    }

    /// Emit every action in a plan, in order. In `SelectOverwrite` mode a
    /// `Backspace` followed by non-empty `Text` selects and lets the text
    /// overwrite the selection; a trailing `Backspace` (nothing follows)
    /// selects and then deletes, or the characters would stay selected and
    /// survive.
    pub fn apply_plan(&mut self, plan: &[uvie_core::InputAction]) {
        // Editing a long field can leave whole words queued behind one
        // slow selection. Cancel their intermediate spellings in memory
        // rather than selecting them again in the application.
        if let [uvie_core::InputAction::Text(text)] = plan {
            if text.len() == 1
                && text.as_bytes()[0].is_ascii_alphanumeric()
                && self.effective_rewrite() == RewriteMode::SelectOverwrite
                && self.uses_x11_paste()
            {
                self.queue_paste(text);
                let now = Instant::now();
                if self
                    .last_ascii
                    .replace(now)
                    .is_none_or(|prev| now - prev >= BURST_GAP)
                {
                    self.ascii_deadline = None;
                }
                return;
            }
        }
        for (i, action) in plan.iter().enumerate() {
            let overwrites = plan[i + 1..]
                .iter()
                .any(|a| matches!(a, uvie_core::InputAction::Text(s) if !s.is_empty()));
            self.act_with(action, overwrites);
        }
    }

    /// Press or release a raw key code on the virtual device. Internal:
    /// does NOT flush pending pastes (the paste itself emits keys).
    pub fn key(&mut self, code: u16, down: bool) {
        let _ = self.vdev.emit_key(code, down);
    }

    /// Full press+release of a key code, paced (see TAP_PACING).
    pub fn tap(&mut self, code: u16) {
        self.key(code, true);
        self.key(code, false);
        std::thread::sleep(TAP_PACING);
    }

    /// An app name is not a caret identity: two windows can share WM_CLASS.
    /// Never merge a previous window's pending edit into this keystroke.
    pub fn focus_changed(&mut self) -> bool {
        let Some(window) = self.xsel.as_ref().and_then(|x| x.input_focus()) else {
            return false;
        };
        if self.target == Some(window) {
            return false;
        }
        self.target = Some(window);
        self.pending_paste.clear();
        self.pending_erase = 0;
        self.paste_deadline = None;
        self.ascii_deadline = None;
        self.last_ascii = None;
        true
    }

    /// Focused window is (or stopped being) a Chromium-based app.
    pub fn set_chromium_app(&mut self, is_chromium: bool) {
        self.chromium_app = is_chromium;
    }

    fn effective_rewrite(&self) -> RewriteMode {
        match self.rewrite {
            RewriteMode::SelectOverwrite => RewriteMode::SelectOverwrite,
            RewriteMode::Backspace if self.chromium_app => RewriteMode::SelectOverwrite,
            RewriteMode::Backspace => RewriteMode::Backspace,
        }
    }

    /// Erase `n` characters left of the caret. Backspaces first eat into
    /// the not-yet-flushed pending paste (they were issued against screen
    /// text that includes it), then emit real backspaces for the rest.
    /// `overwrites` says a non-empty `Text` action follows, so a
    /// selection-based erase can leave the selection for that text to
    /// replace; without it the selection is deleted explicitly.
    pub fn erase(&mut self, n: usize, overwrites: bool) {
        let mut n = n;
        self.ascii_deadline = None;
        while n > 0 && !self.pending_paste.is_empty() {
            self.pending_paste.pop();
            n -= 1;
        }
        if self.pending_paste.is_empty() && self.pending_erase == 0 {
            self.paste_deadline = None;
        }
        // Keep an erase and its replacement together. An early Backspace
        // would delete the old letter even if a focus change cancels paste.
        if overwrites && self.uses_x11_paste() {
            self.pending_erase += n;
            return;
        }
        if n == 0 {
            if self.pending_paste.is_empty() && self.pending_erase != 0 {
                self.flush_pending();
            }
            return;
        }
        n += std::mem::take(&mut self.pending_erase);
        self.flush_pending();
        self.erase_visible(n, overwrites);
    }

    fn erase_visible(&mut self, n: usize, overwrites: bool) {
        if n == 0 {
            return;
        }
        match self.effective_rewrite() {
            RewriteMode::Backspace => {
                for _ in 0..n {
                    self.tap(KEY_BACKSPACE);
                }
            }
            RewriteMode::SelectOverwrite => {
                // Shift+Left selects the chars; the following typed text
                // overwrites the selection — workaround for fields that
                // drop synthetic backspaces (Chromium omnibox).
                self.select_left(n);
                if !overwrites {
                    self.tap(KEY_DELETE);
                }
            }
        }
    }

    fn uses_x11_paste(&self) -> bool {
        self.xsel.is_some() && self.effective_mode() == InjectionMode::Clipboard
    }

    fn select_left(&mut self, n: usize) {
        self.key(KEY_LEFTSHIFT, true);
        for _ in 0..n {
            self.tap(KEY_LEFT);
        }
        self.key(KEY_LEFTSHIFT, false);
    }

    /// Delete `n` characters right of the caret (mid-word edits).
    pub fn forward_delete(&mut self, n: usize) {
        self.flush_pending();
        for _ in 0..n {
            self.tap(KEY_DELETE);
        }
    }

    /// Type a whole string (one diff suffix).
    pub fn type_str(&mut self, text: &str) {
        // An ASCII continuation can itself be rewritten by the next tone.
        // Keep it in the same burst instead of spending a paste on every
        // intermediate spelling. Plain ASCII still takes the keycode path.
        if self.pending_erase != 0
            || !self.pending_paste.is_empty()
            || (!text.is_ascii() && self.effective_mode() == InjectionMode::Clipboard)
            || (self.effective_rewrite() == RewriteMode::SelectOverwrite
                && self.uses_x11_paste()
                && text.bytes().all(|c| c.is_ascii_alphanumeric()))
        {
            self.queue_paste(text);
            return;
        }
        self.flush_pending();
        for c in text.chars() {
            self.type_char(c);
        }
    }

    /// Resolve `Auto` to a concrete strategy: Ctrl+Shift+U hex only works
    /// in IBus-aware text fields; everywhere else it types literal garbage
    /// ("chaof" -> "che0<LF>o"), so fall back to clipboard pasting.
    fn effective_mode(&self) -> InjectionMode {
        if self.mode != InjectionMode::Auto {
            return self.mode;
        }
        let ibus = std::env::var_os("IBUS_ADDRESS").is_some()
            || ["GTK_IM_MODULE", "QT_IM_MODULE", "XMODIFIERS"]
                .iter()
                .filter_map(|k| std::env::var(k).ok())
                .any(|v| v.contains("ibus"));
        if ibus {
            InjectionMode::UnicodeHex
        } else {
            InjectionMode::Clipboard
        }
    }

    fn type_char(&mut self, c: char) {
        if let Some(ck) = self.char_map.get(&c).copied() {
            if ck.shift {
                self.key(KEY_LEFTSHIFT, true);
            }
            self.tap(ck.code);
            if ck.shift {
                self.key(KEY_LEFTSHIFT, false);
            }
        } else {
            self.unicode_char(c);
        }
    }

    /// Ctrl+Shift+U + hex + Enter — the IBus/GTK unicode input sequence.
    fn unicode_seq(&mut self, c: char) {
        self.key(KEY_LEFTCTRL, true);
        self.key(KEY_LEFTSHIFT, true);
        self.tap(22); // KEY_U
        self.key(KEY_LEFTSHIFT, false);
        self.key(KEY_LEFTCTRL, false);
        for d in format!("{:x}", c as u32).chars() {
            if let Some(ck) = self.char_map.get(&d) {
                self.tap(ck.code);
            }
        }
        self.tap(KEY_ENTER);
    }

    fn unicode_char(&mut self, c: char) {
        match self.effective_mode() {
            InjectionMode::Clipboard => self.queue_paste(&c.to_string()),
            _ => self.unicode_seq(c),
        }
    }

    /// A continuous stream must not keep pushing the deadline back.
    fn queue_paste(&mut self, text: &str) {
        self.pending_paste.push_str(text);
        // Backspace can turn the buffered "ao" + f back into ASCII.
        // Keep that intermediate spelling editable for a quick retype.
        self.ascii_deadline = (self.effective_rewrite() == RewriteMode::SelectOverwrite
            && self.pending_paste.is_ascii()
            && self.xsel.is_some())
        .then(|| Instant::now() + BURST_GAP);
        self.paste_deadline
            .get_or_insert_with(|| Instant::now() + PASTE_FLUSH_DELAY);
    }

    pub fn flush_ascii(&mut self) {
        if self.ascii_deadline.is_none()
            && !self.pending_paste.is_empty()
            && self.pending_paste.is_ascii()
            && (self.pending_erase == 0 || self.effective_rewrite() == RewriteMode::Backspace)
        {
            self.flush_pending();
        }
    }

    /// Paste the accumulated burst via the clipboard, then schedule the
    /// delayed restore of the user's previous clipboard contents.
    fn flush_pending(&mut self) {
        let text = std::mem::take(&mut self.pending_paste);
        let erase = std::mem::take(&mut self.pending_erase);
        self.paste_deadline = None;
        self.ascii_deadline = None;
        if text.is_empty() && erase == 0 {
            return;
        }
        // Do not claim CLIPBOARD for an edit whose window already lost
        // focus. Invalidate the old composition even if focus returns.
        if let Some(xsel) = &self.xsel {
            if (erase != 0 || !text.is_ascii()) && xsel.input_focus() != self.target {
                self.target = None;
                return;
            }
        }
        if text.is_ascii() && text.chars().all(|ch| self.char_map.contains_key(&ch)) {
            self.erase_visible(erase, !text.is_empty());
            for ch in text.chars() {
                self.type_char(ch);
            }
            return;
        }
        let saved = self.capture_clipboard();
        if let Some(mut xsel) = self.xsel.take() {
            let submitted = self.paste_owned(&mut xsel, &text, erase);
            self.xsel = Some(xsel);
            self.schedule_restore(saved, text);
            if !submitted {
                self.restore_clipboard();
            }
            return;
        }
        let Some(clip) = self.clipboard.as_mut() else {
            // No clipboard available (headless) — fall back to hex input.
            for c in text.chars() {
                self.unicode_seq(c);
            }
            return;
        };
        if clip.set_text(&text).is_err() {
            for c in text.chars() {
                self.unicode_seq(c);
            }
            return;
        }
        self.key(KEY_LEFTCTRL, true);
        self.tap(47); // KEY_V
        self.key(KEY_LEFTCTRL, false);
        self.schedule_restore(saved, text);
        // Give the app a window to actually read the selection before the
        // next flush's set_text could overwrite it (arboard path only —
        // the owned-selection path already waited for the fetch).
        std::thread::sleep(PASTE_SETTLE);
    }

    /// Paste through our own X selection and wait until a fetch has been
    /// served after Ctrl+V — ordering-safe on X11. Clipboard managers
    /// (Klipper) fetch right on ownership change, so we drain those
    /// requests BEFORE emitting Ctrl+V; a conversion arriving after V is
    /// likely to be the app's paste.
    fn paste_owned(&mut self, xsel: &mut crate::xsel::XSel, text: &str, erase: usize) -> bool {
        if xsel.set_text(text) {
            // Only a new owner announcement triggers a history fetch.
            xsel.wait_fetched(Duration::from_millis(40));
            xsel.reset_fetched();
        }
        // The deadline, clipboard read and manager fetch can all outlive
        // the target. Restore the clipboard but never edit a new field.
        if xsel.input_focus() != self.target || xsel.owns_clipboard() != Some(true) {
            self.target = None;
            return false;
        }
        self.erase_visible(erase, true);
        self.key(KEY_LEFTCTRL, true);
        self.tap(47); // KEY_V
        self.key(KEY_LEFTCTRL, false);
        // Wait for the app's fetch; bounded — a very slow app degrades to
        // the old timing rather than freezing input.
        let budget = if self.effective_rewrite() == RewriteMode::SelectOverwrite {
            PASTE_FETCH_WAIT + SELECTION_STEP * erase.min(2) as u32
        } else {
            PASTE_FETCH_WAIT
        };
        if xsel.wait_fetched(budget) {
            // Pace the completed paste like a key tap. GTK dispatches the
            // text insertion asynchronously after the selection reply.
            std::thread::sleep(TAP_PACING);
        }
        true
    }

    fn capture_clipboard(&mut self) -> Option<String> {
        self.clipboard.as_ref()?;
        let deadline = Instant::now() + CLIPBOARD_READ_BUDGET;
        if let Some(xsel) = &self.xsel {
            // Never ask arboard to fetch a selection only this thread can serve.
            if xsel.owns_clipboard()? {
                return self.restore.take().map(|r| r.saved);
            }
            let text = xsel.read_utf8(deadline);
            if text.is_some() || Instant::now() >= deadline {
                return text;
            }
        }
        if self.reader.is_none() {
            self.reader = ClipboardReader::new();
        }
        let current = self
            .reader
            .as_ref()?
            .read(deadline.saturating_duration_since(Instant::now()));
        if self.xsel.is_none() {
            if let Some(previous) = &self.restore {
                if current.as_ref() == Some(&previous.pasted) {
                    return self.restore.take().map(|r| r.saved);
                }
            }
        }
        current
    }

    fn schedule_restore(&mut self, saved: Option<String>, pasted: String) {
        self.restore = saved.map(|saved| Restore {
            saved,
            pasted,
            deadline: Instant::now() + CLIPBOARD_RESTORE_DELAY,
        });
    }

    fn restore_clipboard(&mut self) {
        let Some(restore) = self.restore.take() else {
            return;
        };
        // A newer user copy always wins. Wayland has no X11 owner ID.
        let unchanged = match &self.xsel {
            Some(xsel) => xsel.owns_clipboard() == Some(true),
            None => {
                self.reader
                    .as_ref()
                    .and_then(|r| r.read(CLIPBOARD_READ_BUDGET))
                    == Some(restore.pasted)
            }
        };
        if unchanged {
            if let Some(clip) = &mut self.clipboard {
                let _ = clip.set_text(restore.saved);
            }
        }
    }
}
