//! Icons compiled into the binary and served to GPUI's `svg()` element.

use gpui::{AssetSource, SharedString};
use std::borrow::Cow;

macro_rules! icons {
    ($($name:literal),* $(,)?) => {
        &[$((concat!("icons/", $name, ".svg"), include_bytes!(concat!("../assets/icons/", $name, ".svg")))),*]
    };
}

const ICONS: &[(&str, &[u8])] = icons![
    "check",
    "chevron-down",
    "chevron-right",
    "claude",
    "copy",
    "download",
    "external-link",
    "file-text",
    "house",
    "omp",
    "pause",
    "pi",
    "play",
    "plug",
    "refresh",
    "search",
    "server",
    "settings",
    "shield",
    "terminal",
];

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(ICONS
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(ICONS
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| SharedString::from(*name))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_loads() {
        for (name, _) in ICONS {
            assert!(Assets.load(name).unwrap().is_some(), "{name}");
        }
        assert!(Assets.load("icons/missing.svg").unwrap().is_none());
    }
}
