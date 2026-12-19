//! Quick install: merge client setup into the client's own config files.
//!
//! Only the keys in a [`FileEdit`] change; everything else in the file is
//! kept. A file that does not parse is never overwritten. Before changing an
//! existing file, a timestamped copy is saved next to it.

use crate::client_setup::FileEdit;
use crate::config::write_private;
use anyhow::{Context, Result};
use chrono::Local;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub struct Installed {
    pub path: PathBuf,
    /// Copy of the previous file, when there was one and it changed.
    pub backup: Option<PathBuf>,
    pub changed: bool,
}

pub fn install(edit: &FileEdit, home: &Path) -> Result<Installed> {
    let path = home.join(edit.home_path);
    let existing = match fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };

    let before = edit
        .parse(existing.as_deref().unwrap_or_default())
        .with_context(|| {
            format!(
                "{} is not valid; fix it or move it away first",
                path.display()
            )
        })?;
    let mut after = before.clone();
    edit.apply(&mut after)?;
    if existing.is_some() && after == before {
        return Ok(Installed {
            path,
            backup: None,
            changed: false,
        });
    }

    let backup = match existing {
        Some(_) => {
            let backup = backup_path(&path);
            fs::copy(&path, &backup)
                .with_context(|| format!("could not back up {}", path.display()))?;
            Some(backup)
        }
        None => None,
    };

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{file_name}.freepi-tmp"));
    write_private(&tmp, edit.render(&after)?.as_bytes())?;
    fs::rename(&tmp, &path).with_context(|| format!("could not write {}", path.display()))?;

    Ok(Installed {
        path,
        backup,
        changed: true,
    })
}

fn backup_path(path: &Path) -> PathBuf {
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{file_name}.bak-{stamp}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_setup::FileFormat;
    use serde_json::{Value, json};

    fn yaml_edit() -> FileEdit {
        FileEdit {
            format: FileFormat::Yaml,
            home_path: ".omp/agent/models.yml",
            sets: vec![(
                crate::client_setup::key_path(["providers", "freepi"]),
                json!({ "api": "openai-completions" }),
            )],
        }
    }

    #[test]
    fn creates_a_missing_file() {
        let home = tempfile::tempdir().unwrap();
        let installed = install(&yaml_edit(), home.path()).unwrap();
        assert!(installed.changed);
        assert!(installed.backup.is_none());
        let text = fs::read_to_string(&installed.path).unwrap();
        let value: Value = yaml_serde::from_str(&text).unwrap();
        assert_eq!(value["providers"]["freepi"]["api"], "openai-completions");
    }

    #[test]
    fn merges_into_an_existing_file_and_backs_it_up() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".omp/agent/models.yml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "providers:\n   packet:\n      baseUrl: https://example.com/v1\n";
        fs::write(&path, original).unwrap();

        let installed = install(&yaml_edit(), home.path()).unwrap();
        assert!(installed.changed);
        let backup = installed.backup.unwrap();
        assert_eq!(fs::read_to_string(backup).unwrap(), original);
        let value: Value = yaml_serde::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            value["providers"]["packet"]["baseUrl"],
            "https://example.com/v1"
        );
        assert_eq!(value["providers"]["freepi"]["api"], "openai-completions");

        let again = install(&yaml_edit(), home.path()).unwrap();
        assert!(!again.changed);
        assert!(again.backup.is_none());
    }

    #[test]
    fn leaves_an_unparseable_file_alone() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".pi/agent/models.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ not json").unwrap();
        let edit = FileEdit {
            format: FileFormat::Json,
            home_path: ".pi/agent/models.json",
            sets: vec![(
                crate::client_setup::key_path(["providers", "freepi"]),
                json!({}),
            )],
        };
        assert!(install(&edit, home.path()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn keeps_json_key_order() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".pi/agent/settings.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"theme":"dark","defaultModel":"gpt","zeta":1}"#).unwrap();
        let edit = FileEdit {
            format: FileFormat::Json,
            home_path: ".pi/agent/settings.json",
            sets: vec![(
                crate::client_setup::key_path(["defaultModel"]),
                json!("particle"),
            )],
        };
        install(&edit, home.path()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let theme = text.find("theme").unwrap();
        let model = text.find("defaultModel").unwrap();
        let zeta = text.find("zeta").unwrap();
        assert!(theme < model && model < zeta);
        assert!(text.contains("\"particle\""));
    }
}
