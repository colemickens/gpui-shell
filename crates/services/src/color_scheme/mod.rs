//! The desktop's light/dark preference.
//!
//! It lives in dconf at `/org/gnome/desktop/interface/color-scheme`. The GTK
//! and GNOME portal backends publish that key to applications as
//! `org.freedesktop.appearance color-scheme`, which the portal only lets
//! clients read. Reads and writes go through the `dconf` tool; the dconf
//! service's own D-Bus signal reports changes made elsewhere.

use anyhow::{Context, ensure};
use futures_util::StreamExt;
use tokio::process::Command;
use zbus::{MatchRule, MessageStream, message::Type};

use crate::bus;
use crate::jobs::JobQueue;
use crate::lifecycle::{Lifecycle, ManagedService, RunToken};

const KEY: &str = "/org/gnome/desktop/interface/color-scheme";

/// What applications are asked to look like.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ColorScheme {
    /// Unset: each application picks, which is light for most.
    #[default]
    NoPreference,
    Dark,
    Light,
}

impl ColorScheme {
    pub fn is_dark(self) -> bool {
        self == Self::Dark
    }

    /// What a light/dark switch moves to.
    fn toggled(self) -> Self {
        if self.is_dark() {
            Self::Light
        } else {
            Self::Dark
        }
    }

    /// From `dconf read`, which prints nothing for an unset key.
    fn parse(printed: &str) -> Self {
        match printed.trim() {
            "'prefer-dark'" => Self::Dark,
            "'prefer-light'" => Self::Light,
            _ => Self::NoPreference,
        }
    }

    /// The GVariant text `dconf write` takes.
    fn as_variant(self) -> &'static str {
        match self {
            Self::NoPreference => "'default'",
            Self::Dark => "'prefer-dark'",
            Self::Light => "'prefer-light'",
        }
    }
}

#[derive(Debug, Clone)]
pub enum ColorSchemeCommand {
    Toggle,
}

/// Reactive light/dark preference.
#[derive(Debug, Clone)]
pub struct ColorSchemeSubscriber {
    core: crate::ServiceCore<ColorScheme, ColorSchemeCommand>,
}

impl std::ops::Deref for ColorSchemeSubscriber {
    type Target = crate::ServiceCore<ColorScheme, ColorSchemeCommand>;

    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl Default for ColorSchemeSubscriber {
    fn default() -> Self {
        Self {
            core: crate::ServiceCore::with_jobs(JobQueue::new("Color scheme")),
        }
    }
}

impl ColorSchemeSubscriber {
    pub fn new() -> Self {
        Self::default()
    }

    async fn listen(&self, token: RunToken) -> anyhow::Result<()> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface("ca.desrt.dconf.Writer")?
            .member("Notify")?
            .build();
        // Subscribed before the first read, so no change falls in between.
        let mut changes = MessageStream::for_match_rule(rule, &bus::session().await?, None).await?;
        self.data.set_neq(read().await?);
        token.active();

        while let Some(message) = changes.next().await {
            let message = message?;
            let (prefix, paths, _tag): (String, Vec<String>, String) =
                message.body().deserialize()?;
            if touches_key(&prefix, &paths) {
                self.data.set_neq(read().await?);
            }
        }
        anyhow::bail!("session bus connection closed")
    }
}

impl ManagedService for ColorSchemeSubscriber {
    fn name(&self) -> &'static str {
        "ColorScheme"
    }

    fn lifecycle(&self) -> &Lifecycle {
        &self.lifecycle
    }

    fn memory_bytes(&self) -> usize {
        size_of::<ColorScheme>()
    }

    fn start(&self) {
        let token = self.lifecycle.begin();

        self.jobs.run(token.clone(), |command| async move {
            match command {
                ColorSchemeCommand::Toggle => write(read().await?.toggled()).await,
            }
        });

        let subscriber = self.clone();
        token.supervise("Color scheme", move |token| {
            let subscriber = subscriber.clone();
            async move { subscriber.listen(token).await }
        });
    }
}

/// Whether a `Notify` covers our key. Changed paths are relative to `prefix`;
/// one ending in `/` is a whole directory, reset.
fn touches_key(prefix: &str, paths: &[String]) -> bool {
    paths.iter().any(|path| {
        let changed = format!("{prefix}{path}");
        changed == KEY || (changed.ends_with('/') && KEY.starts_with(&changed))
    })
}

async fn read() -> anyhow::Result<ColorScheme> {
    Ok(ColorScheme::parse(&dconf(&["read", KEY]).await?))
}

async fn write(scheme: ColorScheme) -> anyhow::Result<()> {
    dconf(&["write", KEY, scheme.as_variant()]).await?;
    Ok(())
}

async fn dconf(args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("dconf")
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .context("running dconf (is it installed?)")?;
    ensure!(
        output.status.success(),
        "dconf {} failed: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dconf_output_parses() {
        assert_eq!(ColorScheme::parse("'prefer-dark'\n"), ColorScheme::Dark);
        assert_eq!(ColorScheme::parse("'prefer-light'\n"), ColorScheme::Light);
        assert_eq!(ColorScheme::parse("'default'\n"), ColorScheme::NoPreference);
        assert_eq!(ColorScheme::parse(""), ColorScheme::NoPreference);
    }

    #[test]
    fn an_unset_preference_toggles_to_dark() {
        assert_eq!(ColorScheme::NoPreference.toggled(), ColorScheme::Dark);
        assert_eq!(ColorScheme::Dark.toggled(), ColorScheme::Light);
        assert_eq!(ColorScheme::Light.toggled(), ColorScheme::Dark);
    }

    #[test]
    fn a_notify_matches_the_key_its_batch_or_a_reset_above_it() {
        let paths = |paths: &[&str]| paths.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let interface = "/org/gnome/desktop/interface/";
        assert!(touches_key(KEY, &paths(&[""])));
        assert!(touches_key(
            interface,
            &paths(&["gtk-theme", "color-scheme"])
        ));
        assert!(touches_key(interface, &paths(&[""])));
        assert!(!touches_key(interface, &paths(&["gtk-theme"])));
        assert!(!touches_key("/org/gnome/shell/", &paths(&[""])));
    }
}
