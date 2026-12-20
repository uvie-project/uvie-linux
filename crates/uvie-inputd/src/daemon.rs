//! The daemon loop: raw evdev events in, dispatch decisions out.
//!
//! One thread owns everything — the `uvie` engine session (via
//! `uvie_core::Dispatcher`), the `uinput` injector, and the xkb state —
//! so ordering is trivially correct. Reader threads and the tray feed in
//! through a single channel.

use std::collections::{HashMap, HashSet};
use std::process;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use evdev::{EventType, InputEvent};

const EV_KEY: u16 = 0x01;

use uvie_core::dispatcher::{Context, Dispatch, Dispatcher, InputLanguage};
use uvie_core::engine_session::{EngineOptions, EngineSession};
use uvie_core::settings::{LanguagePref, Settings};
use uvie_core::{KeyEvent, LanguageMemory, MacroTable};

use crate::config::{self, FileWatch};
use crate::devices::{DevMsg, DevicePool};
use crate::focus::Focus;
use crate::inject::Injector;
use crate::keymap::Keymap;
use crate::keys_linux;
use crate::tray::{TrayCmd, TrayState};

/// Everything the daemon loop consumes.
pub enum Msg {
    Dev(DevMsg),
    Tray(TrayCmd),
}

const HOUSEKEEPING_INTERVAL: Duration = Duration::from_millis(500);
const HOTPLUG_INTERVAL: u32 = 4; // every 4th housekeeping tick ≈ 2 s

#[derive(Clone, Copy, PartialEq, Eq)]
enum Press {
    Forwarded,
    Composing,
    Shortcut,
}

pub struct Daemon {
    dispatcher: Dispatcher,
    settings: Settings,
    injector: Injector,
    keymap: Keymap,
    focus: Focus,
    pool: DevicePool,
    /// A repeat belongs to the original press, even after its modifiers
    /// were released or the configured shortcut changed.
    held: HashMap<(usize, u16), Press>,
    /// Currently-held physical modifier key codes, per source device.
    pressed_mods: HashSet<(usize, u16)>,
    current_app: Option<String>,
    memory: LanguageMemory,
    watch_settings: FileWatch,
    watch_macros: FileWatch,
    tray_tx: Sender<TrayState>,
    housekeeping_tick: u32,
}

impl Daemon {
    pub fn new(tx: Sender<Msg>, tray_tx: Sender<TrayState>) -> std::io::Result<Self> {
        let settings = Settings::load(&config::settings_path());
        let macros = MacroTable::load(&config::macros_path());
        let memory = LanguageMemory::load(&config::memory_path());

        let Some(keymap) = Keymap::new() else {
            return Err(std::io::Error::other("could not compile an xkb keymap"));
        };
        let injector = Injector::new(&keymap, settings.injection_mode, settings.rewrite_mode)?;
        let mut dispatcher = Dispatcher::new(EngineSession::with_options(
            settings.input_method,
            engine_options(&settings),
        ));
        dispatcher.macro_enabled = settings.macro_enabled;
        dispatcher.auto_capitalize = settings.auto_capitalize;
        dispatcher.macros = macros;

        Ok(Self {
            dispatcher,
            settings,
            injector,
            keymap,
            focus: Focus::connect(),
            pool: DevicePool::new(tx),
            held: HashMap::new(),
            pressed_mods: HashSet::new(),
            current_app: None,
            memory,
            watch_settings: FileWatch::new(config::settings_path()),
            watch_macros: FileWatch::new(config::macros_path()),
            tray_tx,
            housekeeping_tick: 0,
        })
    }

    pub fn run(mut self, rx: Receiver<Msg>) -> ! {
        self.refresh_tray();
        let grabbed = self.pool.rescan();
        if grabbed == 0 {
            eprintln!(
                "[uvie-inputd] no keyboards grabbed — add yourself to the `input` \
                 group and install packaging/99-uvie.rules for /dev/uinput access"
            );
        }

        let mut next_housekeeping = Instant::now() + HOUSEKEEPING_INTERVAL;
        loop {
            // A busy device can keep recv_timeout from ever timing out.
            // Check deadlines between messages, not just on idle wakeups.
            self.injector.flush_due();
            if Instant::now() >= next_housekeeping {
                self.housekeeping();
                next_housekeeping = Instant::now() + HOUSEKEEPING_INTERVAL;
            }
            let message = match rx.try_recv() {
                Ok(msg) => Ok(msg),
                Err(_) => {
                    // Flush normal ASCII as soon as the input queue empties.
                    self.injector.flush_ascii();
                    let deadline = self
                        .injector
                        .paste_deadline()
                        .map_or(next_housekeeping, |paste| paste.min(next_housekeeping));
                    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                }
            };
            match message {
                Ok(Msg::Dev(DevMsg::Event(ev))) => self.on_event(ev.dev, &ev.event),
                Ok(Msg::Dev(DevMsg::Gone(id))) => {
                    self.pool.remove(id);
                    self.release_device_keys(id);
                }
                Ok(Msg::Tray(cmd)) => {
                    if self.on_tray(cmd) {
                        process::exit(0);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => process::exit(0),
            }
            // Serve queued CLIPBOARD requests on every iteration — a
            // non-blocking poll. Running it only inside housekeeping
            // starves the queue whenever input keeps recv_timeout fed.
            self.injector.pump_selection();
        }
    }

    // ------------------------------------------------------------------
    // Housekeeping: hotplug rescan, config reload, autostart file.
    // ------------------------------------------------------------------

    fn housekeeping(&mut self) {
        self.housekeeping_tick += 1;
        if self.housekeeping_tick % HOTPLUG_INTERVAL == 0 {
            self.pool.rescan();
        }
        if let Some(settings) = self.watch_settings.reload() {
            self.reload_settings(settings);
        }
        if let Some(macros) = self.watch_macros.reload() {
            self.dispatcher.macros = macros;
        }
        let _ = autostart_sync(&self.settings);
    }

    fn reload_settings(&mut self, new: Settings) {
        if new.enabled != self.settings.enabled || new.input_method != self.settings.input_method {
            self.dispatcher.reset();
        }
        self.dispatcher.session.set_input_method(new.input_method);
        self.dispatcher.session.apply_options(engine_options(&new));
        self.dispatcher.macro_enabled = new.macro_enabled;
        self.dispatcher.auto_capitalize = new.auto_capitalize;
        self.injector
            .configure(&self.keymap, new.injection_mode, new.rewrite_mode);
        self.settings = new;
        self.refresh_tray();
    }

    // ------------------------------------------------------------------
    // Event path
    // ------------------------------------------------------------------

    fn on_event(&mut self, dev: usize, ev: &InputEvent) {
        if ev.event_type() != EventType::KEY {
            // SYN/Misc/Rel/Abs events ride through untouched — ordering is
            // preserved because all events funnel through this one loop.
            self.injector.forward(ev);
            return;
        }
        match ev.value() {
            0 => self.on_release(dev, ev.code()),
            1 => self.on_press(dev, ev.code()),
            2 => match self.held.get(&(dev, ev.code())) {
                Some(Press::Forwarded) => self.injector.emit_raw(EV_KEY, ev.code(), 2),
                Some(Press::Composing) => {
                    // Never forward an orphan repeat if dispatch now passes.
                    self.dispatch_key(ev.code());
                }
                Some(Press::Shortcut) | None => {}
            },
            _ => self.injector.forward(ev),
        }
    }

    fn on_release(&mut self, dev: usize, code: u16) {
        let Some(press) = self.held.remove(&(dev, code)) else {
            return;
        };
        self.keymap.update(code, false);
        self.pressed_mods.remove(&(dev, code));
        // All physical keyboards feed a single virtual device.
        if press == Press::Forwarded && !self.forwarded_elsewhere(code) {
            self.injector.emit_raw(EV_KEY, code, 0);
        }
    }

    fn forwarded_elsewhere(&self, code: u16) -> bool {
        self.held
            .iter()
            .any(|(&(_, c), &press)| c == code && press == Press::Forwarded)
    }

    fn on_press(&mut self, dev: usize, code: u16) {
        if self.held.contains_key(&(dev, code)) {
            return;
        }
        // Update modifier/keymap state for this key before dispatching —
        // letters resolve against the already-held modifiers, so ordering
        // only matters for the modifiers themselves (which produce no char).
        self.keymap.update(code, true);
        if is_modifier(code) {
            self.pressed_mods.insert((dev, code));
        }

        // Toggle hotkey chord — exact modifiers only; an extra Super held
        // means the chord belongs to the WM, not to us.
        if self.settings.enabled
            && keys_linux::chord_matches(
                &self.settings.hotkey,
                code,
                self.ctrl(),
                self.alt(),
                self.shift(),
            )
            && !self.win()
        {
            self.track_focus();
            self.toggle_language();
            self.refresh_tray();
            self.held.insert((dev, code), Press::Shortcut);
            return;
        }

        let press = self.dispatch_key(code);
        if press == Press::Forwarded && !self.forwarded_elsewhere(code) {
            self.injector.emit_raw(EV_KEY, code, 1);
        }
        self.held.insert((dev, code), press);
    }

    fn dispatch_key(&mut self, code: u16) -> Press {
        if !self.settings.enabled {
            return Press::Forwarded;
        }

        self.track_focus();

        // Pointer buttons riding on a grabbed combo node: a click may have
        // moved the caret, so drop the composition + caret anchor like
        // uvie-mac's pointer-down.
        if keys_linux::is_pointer_button(code) {
            self.dispatcher.on_pointer_down();
        }

        let kind = keys_linux::classify(code, self.keymap.char_for(code));
        let key = KeyEvent {
            kind,
            ctrl: self.ctrl(),
            alt: self.alt(),
            shift: self.shift(),
            win: self.win(),
            injected: false,
        };
        let ctx = Context {
            language: None,
            app_excluded: self
                .current_app
                .as_deref()
                .map(|a| self.settings.is_excluded(a))
                .unwrap_or(false),
            non_latin_layout: false,
        };
        match self.dispatcher.handle(key, &ctx) {
            Dispatch::Pass(plan) => {
                self.injector.apply_plan(&plan);
                Press::Forwarded
            }
            Dispatch::Consume(plan) => {
                self.injector.apply_plan(&plan);
                Press::Composing
            }
        }
    }

    /// A device vanished (or its reader died): release every key the app
    /// still thinks is held and drop all bookkeeping for it.
    fn release_device_keys(&mut self, id: usize) {
        let mut held: Vec<u16> = self
            .held
            .keys()
            .filter(|(d, _)| *d == id)
            .map(|(_, c)| *c)
            .collect();
        held.sort_unstable();
        for code in held {
            // Balance xkb's key-down even for keys we never forwarded.
            self.on_release(id, code);
        }
    }

    // ------------------------------------------------------------------
    // Per-app state
    // ------------------------------------------------------------------

    /// Refresh the focused-app identity (X11 only) and swap in the
    /// remembered language when the focus actually changed.
    fn track_focus(&mut self) {
        let changed = self.injector.focus_changed();
        let app = self.focus.active_app(changed).map(|s| s.to_string());
        if app == self.current_app {
            if changed {
                self.dispatcher.reset();
            }
            return;
        }
        if let Some(prev) = self.current_app.take() {
            if self.settings.per_app_language {
                self.memory.remember(
                    &prev,
                    match self.dispatcher.language {
                        InputLanguage::Vietnamese => LanguagePref::Vietnamese,
                        InputLanguage::English => LanguagePref::English,
                    },
                );
                let _ = self.memory.save(&config::memory_path());
            }
        }
        self.current_app = app.clone();
        self.injector.set_chromium_app(
            app.as_deref()
                .map(|a| self.settings.is_chromium(a))
                .unwrap_or(false),
        );
        if self.settings.per_app_language {
            if let Some(app) = app.as_deref() {
                if let Some(lang) = self.memory.recall(app) {
                    self.dispatcher.set_language(match lang {
                        LanguagePref::Vietnamese => InputLanguage::Vietnamese,
                        LanguagePref::English => InputLanguage::English,
                    });
                    self.refresh_tray();
                }
            }
        }
        // A focus change drops the in-flight composition and swaps the
        // per-app sentence-start state, like uvie-mac.
        self.dispatcher.on_app_switch(app.as_deref().unwrap_or(""));
    }

    // ------------------------------------------------------------------
    // Modifier tracking + tray commands
    // ------------------------------------------------------------------

    fn ctrl(&self) -> bool {
        self.pressed_mods
            .iter()
            .any(|(_, c)| keys_linux::CTRL_KEYS.contains(c))
    }

    fn alt(&self) -> bool {
        self.pressed_mods
            .iter()
            .any(|(_, c)| keys_linux::ALT_KEYS.contains(c))
    }

    fn shift(&self) -> bool {
        self.pressed_mods
            .iter()
            .any(|(_, c)| keys_linux::SHIFT_KEYS.contains(c))
    }

    fn win(&self) -> bool {
        self.pressed_mods
            .iter()
            .any(|(_, c)| keys_linux::META_KEYS.contains(c))
    }

    fn toggle_language(&mut self) {
        let next = match self.dispatcher.language {
            InputLanguage::Vietnamese => InputLanguage::English,
            InputLanguage::English => InputLanguage::Vietnamese,
        };
        self.dispatcher.set_language(next);
    }

    fn on_tray(&mut self, cmd: TrayCmd) -> bool {
        match cmd {
            TrayCmd::ToggleEnabled => {
                self.settings.enabled = !self.settings.enabled;
                let _ = self.settings.save(&config::settings_path());
                self.dispatcher.reset();
            }
            TrayCmd::ToggleLanguage if self.settings.enabled => self.toggle_language(),
            TrayCmd::SetLanguage(lang) if self.settings.enabled => {
                self.dispatcher.set_language(lang);
            }
            TrayCmd::ToggleLanguage | TrayCmd::SetLanguage(_) => {}
            TrayCmd::SetMethod(m) => {
                if self.settings.input_method != m {
                    self.dispatcher.reset();
                }
                self.settings.input_method = m;
                let _ = self.settings.save(&config::settings_path());
                self.dispatcher.session.set_input_method(m);
            }
            TrayCmd::OpenSettings => {
                let exe = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("uvie-ui")))
                    .filter(|p| p.exists())
                    .unwrap_or_else(|| "uvie-ui".into());
                let _ = std::process::Command::new(exe).spawn();
            }
            TrayCmd::Quit => {
                let _ = self.memory.save(&config::memory_path());
                return true;
            }
        }
        self.refresh_tray();
        false
    }

    fn refresh_tray(&self) {
        let _ = self.tray_tx.send(TrayState {
            enabled: self.settings.enabled,
            language: self.dispatcher.language,
            method: self.dispatcher.session.input_method(),
        });
    }
}

fn is_modifier(code: u16) -> bool {
    keys_linux::CTRL_KEYS.contains(&code)
        || keys_linux::ALT_KEYS.contains(&code)
        || keys_linux::SHIFT_KEYS.contains(&code)
        || keys_linux::META_KEYS.contains(&code)
        || code == keys_linux::KEY_CAPSLOCK
}

fn engine_options(s: &Settings) -> EngineOptions {
    EngineOptions {
        quick_start: s.quick_start,
        quick_telex: s.quick_telex,
        modern_orthography: s.modern_orthography,
        relaxed_coda: s.relaxed_coda,
        english_override: s.english_override,
    }
}

fn autostart_sync(settings: &Settings) -> std::io::Result<()> {
    crate::autostart::sync(settings.launch_at_login, &config::autostart_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_modifier_covers_all_modifier_groups() {
        for code in keys_linux::CTRL_KEYS
            .iter()
            .chain(keys_linux::ALT_KEYS)
            .chain(keys_linux::SHIFT_KEYS)
            .chain(keys_linux::META_KEYS)
        {
            assert!(is_modifier(*code), "code {code}");
        }
        assert!(is_modifier(keys_linux::KEY_CAPSLOCK));
        for code in [30, 44, 1, 28, 57, 0x110] {
            assert!(!is_modifier(code), "code {code}");
        }
    }

    #[test]
    fn engine_options_maps_settings_flags_one_to_one() {
        let s = Settings::default();
        let o = engine_options(&s);
        assert_eq!(o.quick_start, s.quick_start);
        assert_eq!(o.quick_telex, s.quick_telex);
        assert_eq!(o.modern_orthography, s.modern_orthography);
        assert_eq!(o.relaxed_coda, s.relaxed_coda);
        assert_eq!(o.english_override, s.english_override);
        // Inverted flags map through too.
        let s = Settings {
            quick_start: true,
            quick_telex: true,
            modern_orthography: true,
            relaxed_coda: true,
            english_override: false,
            ..Default::default()
        };
        let o = engine_options(&s);
        assert!(o.quick_start);
        assert!(o.quick_telex);
        assert!(o.modern_orthography);
        assert!(o.relaxed_coda);
        assert!(!o.english_override);
    }
}
