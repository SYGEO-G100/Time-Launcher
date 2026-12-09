// game-module-cfg: target_os = "android"
//! Android: on demand, offer to keep the game folder in shared storage (a Starling folder any file
//! manager opens). Android's "all files" setting does the allowing, in a task of its own; once
//! allowed, a restart moves the player's files (android.rs `game_folder`).
use super::Game;
use horizon_client::{
    hud::HudBatch,
    ui_theme::{Face, Ui, color},
};
use std::cell::Cell;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use winit::event::{Touch, TouchPhase};

/// How often the setting is looked at while the player is away in it.
const CHECK: Duration = Duration::from_millis(700);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    /// What the folder is for, and the way to allow it.
    Ask,
    /// Sent to the setting; asked again if they come back without allowing.
    Waiting,
    /// Allowed: a restart moves the files.
    Restart,
}

/// On-demand Android folder-access prompt.
#[derive(Default)]
pub(super) struct FilesOffer {
    stage: Option<Stage>,
    /// Made again from a folder button (Open Pack Folder...): it shows over any screen.
    asked: bool,
    checked: Option<Instant>,
    /// The buttons as last drawn (UI units): the primary's and the other's rectangles.
    buttons: Cell<[[f32; 4]; 2]>,
}

/// Written when the player turns down the setup offer; it is not shown again there.
pub(super) fn declined() -> PathBuf {
    horizon_client::logging::private_home().join("files-offer-declined")
}

pub(super) fn texts(stage: Stage) -> [&'static str; 4] {
    match stage {
        Stage::Ask => [
            "Keep your files where you can reach them",
            "Time Launcher can keep your worlds, packs, mods and screenshots in a shared folder on \
             your phone's storage, which any file manager (and a computer over USB) opens. \
             Android will ask you to allow access to files for that.",
            "Set up",
            "Not now",
        ],
        Stage::Waiting => [
            "Allow access to files",
            "Turn on the switch for Time Launcher in the screen that opened, then come back here.",
            "Open it again",
            "Not now",
        ],
        Stage::Restart => [
            "All set",
            "Restart Time Launcher to move your worlds, packs and settings into the shared folder. \
             It copies them first: nothing is lost.",
            "Restart now",
            "Later",
        ],
    }
}

/// The UI's scale for a window of `w` x `h` pixels (as `Ui::new`).
fn density(w: f32, h: f32) -> f32 {
    (w / 1040.0).min(h / 700.0).clamp(1.0, 4.0)
}

impl Game<'_> {
    /// While a requested storage setting is open.
    pub(super) fn poll_files_offer(&mut self) {
        let offer = &mut self.files_offer;
        if matches!(offer.stage, Some(Stage::Ask | Stage::Waiting))
            && offer.checked.is_none_or(|t| t.elapsed() >= CHECK)
        {
            offer.checked = Some(Instant::now());
            if crate::android::file_access_allowed() {
                offer.stage = Some(Stage::Restart);
            }
        }
    }

    /// A folder button while the game folder is still in the app's private files, which no file
    /// manager opens: the offer again, turned down or not.
    pub(super) fn ask_files_offer(&mut self) {
        let _ = std::fs::remove_file(declined());
        let offer = &mut self.files_offer;
        offer.stage = Some(if crate::android::file_access_allowed() {
            Stage::Restart
        } else {
            Stage::Ask
        });
        offer.asked = true;
    }

    pub(super) fn files_offer_shown(&self) -> Option<Stage> {
        let offer = &self.files_offer;
        offer
            .stage
            .filter(|_| self.title.is_some() || offer.asked)
    }

    /// A card over the game, shown only after a folder action requested it.
    pub(super) fn draw_files_offer(&self, batch: &mut HudBatch) {
        let Some(stage) = self.files_offer_shown() else {
            return;
        };
        let [title, body, primary, other] = texts(stage);
        let mut ui = Ui::new(&self.gui.atlas, batch, (-1.0, -1.0));
        let (w, h) = (ui.w, ui.h);
        ui.fill(0.0, 0.0, w, h, color::with_alpha(color::bg(), 0.72));
        let card_w = (w - 48.0).min(470.0);
        let pad = 22.0;
        let mut lines = Vec::new();
        let mut line = String::new();
        for word in body.split(' ') {
            let next = if line.is_empty() {
                word.to_owned()
            } else {
                format!("{line} {word}")
            };
            if !line.is_empty() && ui.measure(Face::Regular, 14.0, &next) > card_w - 2.0 * pad {
                lines.push(std::mem::replace(&mut line, word.to_owned()));
            } else {
                line = next;
            }
        }
        lines.push(line);
        let button_h = 40.0;
        let card_h = pad + 26.0 + 12.0 + lines.len() as f32 * 21.0 + 22.0 + button_h + pad;
        let (x, y) = ((w - card_w) / 2.0, ((h - card_h) / 2.0).max(8.0));
        ui.rounded(x, y, card_w, card_h, 14.0, color::panel());
        ui.border(x, y, card_w, card_h, 14.0, color::border());
        ui.text(Face::Semibold, 18.0, x + pad, y + pad, color::text(), title);
        let mut ty = y + pad + 26.0 + 12.0;
        for line in &lines {
            ui.text(Face::Regular, 14.0, x + pad, ty, color::MUTED, line);
            ty += 21.0;
        }
        let by = y + card_h - pad - button_h;
        let bw = (card_w - 2.0 * pad - 12.0) / 2.0;
        let primary_rect = [x + card_w - pad - bw, by, bw, button_h];
        let other_rect = [x + pad, by, bw, button_h];
        for (rect, text, fill, ink) in [
            (primary_rect, primary, color::ACCENT, color::ON_ACCENT),
            (other_rect, other, color::raised(), color::text()),
        ] {
            ui.rounded(rect[0], rect[1], rect[2], rect[3], 10.0, fill);
            ui.text_centered(
                Face::Semibold,
                15.0,
                rect[0] + rect[2] / 2.0,
                rect[1] + (rect[3] - 15.0) / 2.0 - 2.0,
                ink,
                text,
            );
        }
        ui.finish();
        self.files_offer.buttons.set([primary_rect, other_rect]);
    }

    /// While the card shows it takes every touch; a lifted finger on a button acts.
    pub(super) fn files_offer_touch(&mut self, touch: &Touch) -> bool {
        let Some(stage) = self.files_offer_shown() else {
            return false;
        };
        if touch.phase != TouchPhase::Ended {
            return true;
        }
        let [w, h] = self.touch_size();
        let d = density(w as f32, h as f32);
        let p = [touch.location.x as f32 / d, touch.location.y as f32 / d];
        let inside = |r: [f32; 4]| {
            p[0] >= r[0] && p[0] <= r[0] + r[2] && p[1] >= r[1] && p[1] <= r[1] + r[3]
        };
        let [primary, other] = self.files_offer.buttons.get();
        let button = if inside(primary) {
            0
        } else if inside(other) {
            1
        } else {
            return true;
        };
        let offer = &mut self.files_offer;
        match (stage, button) {
            (Stage::Ask | Stage::Waiting, 0) => {
                crate::android::open_file_access_settings();
                offer.stage = Some(Stage::Waiting);
            }
            (Stage::Restart, 0) => crate::android::restart_app(),
            (stage, _) => {
                if stage != Stage::Restart {
                    let _ = std::fs::write(declined(), b"");
                }
                // Later: the next start moves the files anyway.
                offer.stage = None;
                offer.asked = false;
            }
        }
        true
    }
}
