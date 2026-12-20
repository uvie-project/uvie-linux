//! StatusNotifierItem tray (ksni) — the KDE/GNOME-with-AppIndicator
//! counterpart of uvie-mac's menu-bar item and uvie-win's tray icon.
//!
//! Menu actions travel to the daemon loop over the shared `Msg` channel;
//! the daemon sends the resulting state back to the tray thread.

use std::sync::mpsc::{Receiver, Sender};
use std::sync::OnceLock;

use uvie_core::dispatcher::InputLanguage;
use uvie_core::InputMethod;

/// Commands the tray menu can send to the daemon.
pub enum TrayCmd {
    ToggleEnabled,
    ToggleLanguage,
    SetLanguage(InputLanguage),
    SetMethod(InputMethod),
    OpenSettings,
    Quit,
}

/// Snapshot of what the tray should display.
pub struct TrayState {
    pub enabled: bool,
    pub language: InputLanguage,
    pub method: InputMethod,
}

/// Tray icon: the UVie logo (org avatar) decoded at startup and
/// downscaled to 32x32 ARGB. Falls back to the drawn "V" icon when the
/// decode fails.
fn icon_pixmap() -> ksni::Icon {
    static ICON: OnceLock<ksni::Icon> = OnceLock::new();
    ICON.get_or_init(|| logo_pixmap().unwrap_or_else(drawn_pixmap))
        .clone()
}

fn logo_pixmap() -> Option<ksni::Icon> {
    let img = image::load_from_memory_with_format(
        include_bytes!("../../../assets/logo.png"),
        image::ImageFormat::Png,
    )
    .ok()?;
    let small = img
        .resize_exact(32, 32, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let mut data = vec![0u8; 32 * 32 * 4];
    for (i, px) in small.pixels().enumerate() {
        // ksni wants big-endian ARGB32: A R G B per pixel.
        data[i * 4] = px[3];
        data[i * 4 + 1] = px[0];
        data[i * 4 + 2] = px[1];
        data[i * 4 + 3] = px[2];
    }
    Some(ksni::Icon {
        width: 32,
        height: 32,
        data,
    })
}

/// 32x32 ARGB icon: blue rounded square with a white "V".
fn drawn_pixmap() -> ksni::Icon {
    let (w, h) = (32i32, 32i32);
    let mut data = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            // Rounded rect fill.
            let inset = (x >= 3 && x < w - 3 && y >= 3 && y < h - 3)
                || ((x - 3).abs() + (y - 3).abs() < 4)
                || ((x - (w - 4)).abs() + (y - 3).abs() < 4)
                || ((x - 3).abs() + (y - (h - 4)).abs() < 4)
                || ((x - (w - 4)).abs() + (y - (h - 4)).abs() < 4);
            if inset {
                // A R G B (big-endian ARGB32)
                data[i] = 255;
                data[i + 1] = 0x25;
                data[i + 2] = 0x63;
                data[i + 3] = 0xeb;
            }
            // White "V": two diagonals meeting at bottom center.
            let on_v = {
                let fx = x as f32;
                let fy = y as f32;
                let left_arm = (fx - (7.0 + fy * 0.31)).abs() < 1.2 && (9.0..=24.0).contains(&fy);
                let right_arm = (fx - (25.0 - fy * 0.31)).abs() < 1.2 && (9.0..=24.0).contains(&fy);
                left_arm || right_arm
            };
            if on_v {
                data[i] = 255;
                data[i + 1] = 255;
                data[i + 2] = 255;
                data[i + 3] = 255;
            }
        }
    }
    ksni::Icon {
        width: w,
        height: h,
        data,
    }
}

struct UvieTray {
    tx: Sender<crate::daemon::Msg>,
    state: TrayState,
}

impl ksni::Tray for UvieTray {
    fn id(&self) -> String {
        "uvie".into()
    }

    fn title(&self) -> String {
        match (self.state.enabled, self.state.language) {
            (false, _) => "UVie - Tắt",
            (true, InputLanguage::Vietnamese) => "UVie - Tiếng Việt",
            (true, InputLanguage::English) => "UVie - Tiếng Anh",
        }
        .into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.title(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        if self.state.enabled {
            let _ = self
                .tx
                .send(crate::daemon::Msg::Tray(TrayCmd::ToggleLanguage));
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![icon_pixmap()]
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        vec![
            StandardItem {
                label: self.title(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: "Bật UVie".into(),
                checked: self.state.enabled,
                activate: Box::new(|this: &mut Self| {
                    let _ = this
                        .tx
                        .send(crate::daemon::Msg::Tray(TrayCmd::ToggleEnabled));
                }),
                ..Default::default()
            }
            .into(),
            RadioGroup {
                selected: match self.state.language {
                    InputLanguage::Vietnamese => 0,
                    InputLanguage::English => 1,
                },
                select: Box::new(|this: &mut Self, index| {
                    let lang = if index == 0 {
                        InputLanguage::Vietnamese
                    } else {
                        InputLanguage::English
                    };
                    let _ = this
                        .tx
                        .send(crate::daemon::Msg::Tray(TrayCmd::SetLanguage(lang)));
                }),
                options: vec![
                    RadioItem {
                        label: "Tiếng Việt".into(),
                        enabled: self.state.enabled,
                        ..Default::default()
                    },
                    RadioItem {
                        label: "Tiếng Anh".into(),
                        enabled: self.state.enabled,
                        ..Default::default()
                    },
                ],
            }
            .into(),
            SubMenu {
                label: "Kiểu gõ".into(),
                submenu: vec![RadioGroup {
                    selected: match self.state.method {
                        InputMethod::Telex => 0,
                        InputMethod::Vni => 1,
                        InputMethod::SimpleTelex => 2,
                    },
                    select: Box::new(|this: &mut Self, i| {
                        let m = match i {
                            1 => InputMethod::Vni,
                            2 => InputMethod::SimpleTelex,
                            _ => InputMethod::Telex,
                        };
                        let _ = this
                            .tx
                            .send(crate::daemon::Msg::Tray(TrayCmd::SetMethod(m)));
                    }),
                    options: vec![
                        RadioItem {
                            label: "Telex".into(),
                            ..Default::default()
                        },
                        RadioItem {
                            label: "VNI".into(),
                            ..Default::default()
                        },
                        RadioItem {
                            label: "Simple Telex".into(),
                            ..Default::default()
                        },
                    ],
                }
                .into()],
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Cài đặt…".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this
                        .tx
                        .send(crate::daemon::Msg::Tray(TrayCmd::OpenSettings));
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Thoát".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(crate::daemon::Msg::Tray(TrayCmd::Quit));
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Spawn the SNI service on a dedicated thread (async-io executor). Safe to call when no
/// StatusNotifierWatcher exists — the daemon still works; the tray just
/// doesn't appear (e.g. stock GNOME without the AppIndicator extension).
pub fn spawn_tray(tx: Sender<crate::daemon::Msg>, updates: Receiver<TrayState>) {
    std::thread::Builder::new()
        .name("uvie-tray".into())
        .spawn(move || {
            let Ok(state) = updates.recv() else { return };
            let tray = UvieTray { tx, state };
            let handle = match futures_lite::future::block_on(ksni::TrayMethods::spawn(tray)) {
                Ok(handle) => handle,
                Err(e) => {
                    eprintln!("[uvie-inputd] tray unavailable: {e}");
                    return;
                }
            };
            // ksni only notifies the desktop after handle.update. Keep D-Bus
            // off the input thread, including when the panel is slow to reply.
            for state in updates {
                if futures_lite::future::block_on(handle.update(|tray| tray.state = state))
                    .is_none()
                {
                    break;
                }
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Msg;
    use ksni::Tray;
    use std::sync::mpsc;

    #[test]
    fn selecting_the_current_language_does_not_toggle_it() {
        let (tx, rx) = mpsc::channel();
        let mut tray = UvieTray {
            tx,
            state: TrayState {
                enabled: true,
                language: InputLanguage::Vietnamese,
                method: InputMethod::Telex,
            },
        };
        let group = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                ksni::MenuItem::RadioGroup(group) => Some(group),
                _ => None,
            })
            .unwrap();
        for index in [0, 0, 1] {
            (group.select)(&mut tray, index);
        }
        for expected in [
            InputLanguage::Vietnamese,
            InputLanguage::Vietnamese,
            InputLanguage::English,
        ] {
            assert!(matches!(
                rx.try_recv(),
                Ok(Msg::Tray(TrayCmd::SetLanguage(lang))) if lang == expected
            ));
        }
    }
}
