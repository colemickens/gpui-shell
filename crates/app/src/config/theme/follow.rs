//! Which palette the shell wears: the one in `theme.toml`, or, once
//! `[theme]` in `config.toml` names a default, one per light/dark mode that
//! follows the desktop's preference.
//!
//! A theme picked in the launcher overrides the default of the mode it was
//! picked in and is saved to `state.toml`. Everything in `theme.toml` but the
//! palette - font, sizes, colour overrides - applies in both modes.

use futures_signals::signal::SignalExt;
use futures_util::StreamExt;
use gpui::{App, AppContext, Global, SharedString, Task};
use serde::{Deserialize, Serialize};
use services::{ColorScheme, LocalSlot};
use ui::{Appearance, Base16Palette, Theme};

use super::persistence::save_theme;
use crate::config::{ConfigSignals, State};
use crate::launcher::modules::theme::find_schemes;
use crate::state::AppState;

/// `[theme]`: what to wear in each mode, by scheme name or by the path of a
/// base16 YAML file. Empty means unset; with neither set the shell does not
/// follow the mode at all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub default_dark: String,
    pub default_light: String,
}

impl ThemeConfig {
    fn follows(&self) -> bool {
        self.default_for(Appearance::Dark).is_some()
            || self.default_for(Appearance::Light).is_some()
    }

    fn default_for(&self, mode: Appearance) -> Option<&str> {
        let wanted = match mode {
            Appearance::Dark => &self.default_dark,
            Appearance::Light => &self.default_light,
        };
        Some(wanted.trim()).filter(|wanted| !wanted.is_empty())
    }
}

/// A named palette.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scheme {
    pub name: String,
    pub base16: Base16Palette,
}

/// One scheme per mode, where there is one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModeSchemes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dark: Option<Scheme>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light: Option<Scheme>,
}

impl ModeSchemes {
    pub fn get(&self, mode: Appearance) -> Option<&Scheme> {
        match mode {
            Appearance::Dark => self.dark.as_ref(),
            Appearance::Light => self.light.as_ref(),
        }
    }

    pub fn set(&mut self, mode: Appearance, scheme: Option<Scheme>) {
        match mode {
            Appearance::Dark => self.dark = scheme,
            Appearance::Light => self.light = scheme,
        }
    }
}

struct ThemeFollower {
    /// `theme.toml` as last read or saved.
    file: Theme,
    config: ThemeConfig,
    mode: Appearance,
    /// The schemes `config` names, as far as they were found.
    defaults: ModeSchemes,
    /// Set while following.
    watch_mode: Option<Task<()>>,
    load: Option<Task<()>>,
}

impl Global for ThemeFollower {}

/// Install what `theme.toml` holds, at startup or after an edit.
pub(in crate::config) fn set_file_theme(file: Theme, cx: &mut App) {
    if cx.has_global::<ThemeFollower>() {
        cx.global_mut::<ThemeFollower>().file = file;
        return refresh(cx);
    }
    cx.set_global(ThemeFollower {
        file: file.clone(),
        config: ThemeConfig::default(),
        mode: Appearance::Dark,
        defaults: ModeSchemes::default(),
        watch_mode: None,
        load: None,
    });
    Theme::set(file, cx);
}

/// Start honouring `[theme]`. Needs the services; call it before any window
/// opens, so the first frame already wears the right theme.
pub fn init(cx: &mut App) {
    let signal = ConfigSignals::global(cx).theme.signal_cloned();
    let config = ConfigSignals::global(cx).theme.get_cloned();
    if config.follows() {
        let found = find_defaults(&config);
        set_config(config, cx);
        set_defaults(found, cx);
    }
    cx.spawn(async move |cx| {
        let mut configs = signal.to_stream();
        while let Some(config) = configs.next().await {
            cx.update(|cx| {
                if cx.global::<ThemeFollower>().config != config {
                    set_config(config, cx);
                    reload_defaults(cx);
                }
            });
        }
    })
    .detach();
}

fn set_config(config: ThemeConfig, cx: &mut App) {
    let follows = config.follows();
    cx.global_mut::<ThemeFollower>().config = config;
    if !follows {
        cx.global_mut::<ThemeFollower>().watch_mode = None;
    } else if cx.global::<ThemeFollower>().watch_mode.is_none() {
        let service = AppState::color_scheme(cx).clone();
        cx.global_mut::<ThemeFollower>().mode = mode_for(service.get());
        let task = cx.spawn(async move |cx| {
            let mut schemes = service.subscribe().to_stream();
            while let Some(scheme) = schemes.next().await {
                cx.update(|cx| {
                    let mode = mode_for(scheme);
                    if cx.global::<ThemeFollower>().mode != mode {
                        cx.global_mut::<ThemeFollower>().mode = mode;
                        refresh(cx);
                    }
                });
            }
        });
        cx.global_mut::<ThemeFollower>().watch_mode = Some(task);
    }
}

/// With no preference set the shell stays dark, as it is out of the box.
fn mode_for(scheme: ColorScheme) -> Appearance {
    match scheme {
        ColorScheme::Light => Appearance::Light,
        ColorScheme::Dark | ColorScheme::NoPreference => Appearance::Dark,
    }
}

/// Look the configured defaults up again: they changed, or more schemes were
/// downloaded.
pub fn reload_defaults(cx: &mut App) {
    let config = cx.global::<ThemeFollower>().config.clone();
    let load = cx.spawn(async move |cx| {
        let found = cx
            .background_spawn(async move { find_defaults(&config) })
            .await;
        cx.update(|cx| set_defaults(found, cx));
    });
    // Replaces, and so cancels, a lookup for an older config.
    cx.global_mut::<ThemeFollower>().load = Some(load);
}

/// The schemes that were found, and why the others were not.
fn find_defaults(config: &ThemeConfig) -> (ModeSchemes, Vec<String>) {
    let modes: Vec<(Appearance, &str)> = [Appearance::Dark, Appearance::Light]
        .into_iter()
        .filter_map(|mode| Some((mode, config.default_for(mode)?)))
        .collect();
    let names: Vec<&str> = modes.iter().map(|(_, name)| *name).collect();

    let mut found = ModeSchemes::default();
    let mut errors = Vec::new();
    for ((mode, _), result) in modes.iter().zip(find_schemes(&names)) {
        match result {
            Ok(scheme) => found.set(*mode, Some(scheme)),
            Err(err) => errors.push(format!("{err:#}")),
        }
    }
    (found, errors)
}

fn set_defaults((defaults, errors): (ModeSchemes, Vec<String>), cx: &mut App) {
    cx.global_mut::<ThemeFollower>().defaults = defaults;
    let notifications = AppState::notification(cx);
    if errors.is_empty() {
        notifications.clear_local(LocalSlot::ThemeDefault);
    } else {
        let body = errors.join("\n");
        tracing::warn!("Default theme not found: {body}");
        notifications.post_local(
            LocalSlot::ThemeDefault,
            "Default theme not found".into(),
            body,
        );
    }
    refresh(cx);
}

/// What to wear in `mode`: the pick, else the default. A mode with neither
/// wears the other mode's; `None` when the configured default is missing.
fn resolve<'a>(
    picks: &'a ModeSchemes,
    config: &ThemeConfig,
    defaults: &'a ModeSchemes,
    mode: Appearance,
) -> Option<&'a Scheme> {
    let own = |mode| picks.get(mode).or_else(|| defaults.get(mode));
    let other = match mode {
        Appearance::Dark => Appearance::Light,
        Appearance::Light => Appearance::Dark,
    };
    own(mode).or_else(|| match config.default_for(mode) {
        Some(_) => None,
        None => own(other),
    })
}

/// Install the theme for the current mode, if it is not on already.
fn refresh(cx: &mut App) {
    let this = cx.global::<ThemeFollower>();
    let mut theme = this.file.clone();
    if this.config.follows() {
        // A missing default changes nothing: keep the palette that is on.
        let (name, palette) =
            match resolve(State::themes(cx), &this.config, &this.defaults, this.mode) {
                Some(scheme) => (scheme.name.clone().into(), scheme.base16),
                None => (Theme::global(cx).name.clone(), Theme::global(cx).palette),
            };
        theme.set_palette(name, palette);
    }
    Theme::set(theme, cx);
}

/// Wear `palette`: in this mode only while following, else always.
pub fn apply_palette(name: SharedString, palette: Base16Palette, cx: &mut App) {
    let this = cx.global::<ThemeFollower>();
    if this.config.follows() {
        let scheme = Scheme {
            name: name.to_string(),
            base16: palette,
        };
        State::set_theme(this.mode, Some(scheme), cx);
        refresh(cx);
    } else {
        let mut theme = this.file.clone();
        theme.set_palette(name, palette);
        save_file(theme, cx);
    }
}

/// Install and save `theme`'s font, sizes and other non-palette settings.
pub fn apply_theme(mut theme: Theme, cx: &mut App) {
    let this = cx.global::<ThemeFollower>();
    // `theme` was made from the live one, whose palette is not the file's.
    if this.config.follows() {
        theme.set_palette(this.file.name.clone(), this.file.palette);
    }
    save_file(theme, cx);
}

fn save_file(theme: Theme, cx: &mut App) {
    cx.global_mut::<ThemeFollower>().file = theme.clone();
    refresh(cx);
    cx.background_spawn(async move {
        if let Err(err) = save_theme(&theme) {
            tracing::warn!("Failed to persist theme: {err}");
        }
    })
    .detach();
}

/// The current mode, if a launcher pick overrides its default.
pub fn overridden_mode(cx: &App) -> Option<Appearance> {
    let this = cx.global::<ThemeFollower>();
    (this.config.follows() && State::themes(cx).get(this.mode).is_some()).then_some(this.mode)
}

/// Drop the current mode's pick, back to what `config.toml` says.
pub fn reset_to_default(cx: &mut App) {
    let mode = cx.global::<ThemeFollower>().mode;
    State::set_theme(mode, None, cx);
    refresh(cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scheme(name: &str) -> Option<Scheme> {
        Some(Scheme {
            name: name.into(),
            base16: Base16Palette::default(),
        })
    }

    fn config(dark: &str, light: &str) -> ThemeConfig {
        ThemeConfig {
            default_dark: dark.into(),
            default_light: light.into(),
        }
    }

    fn worn(
        picks: &ModeSchemes,
        config: &ThemeConfig,
        defaults: &ModeSchemes,
        mode: Appearance,
    ) -> Option<String> {
        resolve(picks, config, defaults, mode).map(|scheme| scheme.name.clone())
    }

    #[test]
    fn only_a_named_default_turns_following_on() {
        assert!(!ThemeConfig::default().follows());
        assert!(!config(" ", "").follows());
        assert!(config("Nord", "").follows());
        assert!(config("", "Nord Light").follows());
    }

    #[test]
    fn a_pick_overrides_the_default_of_its_own_mode_only() {
        let config = config("D", "L");
        let defaults = ModeSchemes {
            dark: scheme("D"),
            light: scheme("L"),
        };
        let picks = ModeSchemes {
            dark: scheme("picked"),
            light: None,
        };
        let worn = |mode| worn(&picks, &config, &defaults, mode);
        assert_eq!(worn(Appearance::Dark).as_deref(), Some("picked"));
        assert_eq!(worn(Appearance::Light).as_deref(), Some("L"));
    }

    #[test]
    fn a_mode_without_a_default_wears_the_other_ones() {
        let defaults = ModeSchemes {
            dark: scheme("D"),
            light: None,
        };
        let picks = ModeSchemes::default();
        let light = |config| worn(&picks, &config, &defaults, Appearance::Light);
        assert_eq!(light(config("D", "")).as_deref(), Some("D"));
        // Named but not found is not the same as not named.
        assert_eq!(light(config("D", "missing")), None);
    }

    #[test]
    fn an_unset_preference_is_dark() {
        assert_eq!(mode_for(ColorScheme::NoPreference), Appearance::Dark);
        assert_eq!(mode_for(ColorScheme::Light), Appearance::Light);
    }

    #[test]
    fn picks_round_trip_through_toml() {
        let mut picks = ModeSchemes::default();
        picks.set(Appearance::Light, scheme("L"));
        let encoded = toml::to_string_pretty(&picks).unwrap();
        assert!(!encoded.contains("dark"), "{encoded}");
        assert_eq!(toml::from_str::<ModeSchemes>(&encoded).unwrap(), picks);
    }
}
