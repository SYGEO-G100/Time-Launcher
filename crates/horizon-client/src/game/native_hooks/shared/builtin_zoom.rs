use super::Game;
use ::mod_api::Zoom;
use horizon_client::{
    lang,
    mod_list::{
        Installed, KeyConflictContext, KeyMapping, NativePage, NativeSetting, NativeSettingValue,
    },
};

const ID: &str = "zoom";
const DESCRIPTION: &str = "horizon.zoom.description";
const DEFAULT_FACTOR: f64 = 4.0;
const MIN_FACTOR: f64 = 2.0;
const MAX_FACTOR: f64 = 10.0;

fn factor(value: Option<&str>) -> f32 {
    value
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && (MIN_FACTOR..=MAX_FACTOR).contains(value))
        .unwrap_or(DEFAULT_FACTOR) as f32
}

fn toggle(value: Option<String>, default: bool) -> bool {
    match value.as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => default,
    }
}

pub(super) fn is_builtin(row: &Installed) -> bool {
    row.id == ID
        && row.native.as_ref().is_some_and(|page| {
            page.settings
                .iter()
                .any(|setting| setting.key == "factor" && setting.label == "horizon.zoom.factor")
        })
}

fn settings(game: &Game<'_>) -> Vec<NativeSetting> {
    let factor = f64::from(factor(game.setting(ID, "factor").as_deref()));
    let smooth = toggle(game.setting(ID, "smooth"), true);
    let turn_sensitivity = toggle(game.setting(ID, "turn_sensitivity"), true);
    vec![
        NativeSetting {
            key: "factor".into(),
            label: "horizon.zoom.factor".into(),
            tooltip: Some("horizon.zoom.factor.tooltip".into()),
            value: NativeSettingValue::Range {
                min: MIN_FACTOR,
                max: MAX_FACTOR,
                step: 1.0,
                value: factor,
            },
        },
        NativeSetting {
            key: "smooth".into(),
            label: "horizon.zoom.smooth".into(),
            tooltip: Some("horizon.zoom.smooth.tooltip".into()),
            value: NativeSettingValue::Toggle(smooth),
        },
        NativeSetting {
            key: "turn_sensitivity".into(),
            label: "horizon.zoom.turn_sensitivity".into(),
            tooltip: Some("horizon.zoom.turn_sensitivity.tooltip".into()),
            value: NativeSettingValue::Toggle(turn_sensitivity),
        },
    ]
}

pub(super) fn list(game: &mut Game<'_>) {
    let old_builtin = game.settings.mods.installed.iter().position(is_builtin);
    if let Some(index) = old_builtin {
        game.settings.mods.installed.remove(index);
    }
    if game.settings.mods.installed.iter().any(|row| row.id == ID) {
        return;
    }

    let settings = settings(game);
    game.settings.mods.installed.push(Installed {
        id: ID.into(),
        title: lang::get("horizon.zoom.title"),
        description: lang::get(DESCRIPTION),
        problem: None,
        dev: false,
        native: Some(NativePage {
            mappings: vec![KeyMapping {
                id: "zoom".into(),
                label: "horizon.zoom.key".into(),
                key: "key.keyboard.z".into(),
                modifiers: 0,
                context: KeyConflictContext::InGame,
                category: String::new(),
            }],
            settings,
        }),
    });
}

impl Game<'_> {
    pub(super) fn builtin_zoom_now(&self) -> Option<Zoom> {
        if !self.native_on(ID) {
            return None;
        }
        let binding = self
            .settings
            .mods
            .binding(ID, "zoom", ("key.keyboard.z", 0))
            .0;
        let key = horizon_client::keybinds::key_code(&binding)?;
        if !self.physical_keys.contains(&key) {
            return None;
        }
        let factor = factor(self.setting(ID, "factor").as_deref());
        let smooth = toggle(self.setting(ID, "smooth"), true);
        let turn_sensitivity = toggle(self.setting(ID, "turn_sensitivity"), true);
        Some(Zoom {
            factor,
            smooth,
            turn: if turn_sensitivity { 1.0 / factor } else { 1.0 },
        })
    }

    pub(super) fn builtin_zoom_settings_refresh(&mut self, i: usize) -> bool {
        let Some(row) = self.settings.mods.installed.get(i) else {
            return false;
        };
        if !is_builtin(row) {
            return false;
        }
        let refreshed = settings(self);
        if let Some(page) = self.settings.mods.installed[i].native.as_mut() {
            page.settings = refreshed;
        }
        true
    }

    pub(super) fn builtin_zoom_setting_event(&mut self, i: usize, j: usize) -> bool {
        let Some(row) = self.settings.mods.installed.get(i) else {
            return false;
        };
        if !is_builtin(row) {
            return false;
        }
        let Some(setting) = row.native.as_ref().and_then(|page| page.settings.get(j)) else {
            return false;
        };
        let value = match (&*setting.key, &setting.value) {
            ("factor", NativeSettingValue::Range { value, .. }) => {
                value.round().clamp(MIN_FACTOR, MAX_FACTOR).to_string()
            }
            ("smooth" | "turn_sensitivity", NativeSettingValue::Toggle(on)) => on.to_string(),
            _ => return false,
        };
        self.store_setting(ID, &setting.key, &value);
        self.builtin_zoom_settings_refresh(i);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_FACTOR, factor, toggle};

    #[test]
    fn zoom_settings_reject_invalid_values_and_keep_defaults() {
        assert_eq!(factor(None), DEFAULT_FACTOR as f32);
        assert_eq!(factor(Some("NaN")), DEFAULT_FACTOR as f32);
        assert_eq!(factor(Some("99")), DEFAULT_FACTOR as f32);
        assert_eq!(factor(Some("6")), 6.0);
        assert!(toggle(None, true));
        assert!(!toggle(Some("false".into()), true));
    }
}
