//! Ready-to-paste setup for coding agents that talk to the local router.
//!
//! Each client gets the snippets it actually reads: shell exports, a JSON or
//! YAML config file, or both. Snippets never include the client's own CLI
//! command; they only configure it. Config files are described as a list of
//! key edits ([`FileEdit`]) so the same data renders the snippet and merges
//! into an existing file on quick install.

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

/// Provider id used inside client configs (`freepi/<model>` in Oh My Pi).
pub const PROVIDER_ID: &str = "freepi";
const PROVIDER_NAME: &str = "Freepi Router";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Client {
    ClaudeCode,
    Pi,
    OhMyPi,
}

impl Client {
    pub const ALL: [Client; 3] = [Client::ClaudeCode, Client::Pi, Client::OhMyPi];

    pub fn label(self) -> &'static str {
        match self {
            Client::ClaudeCode => "Claude Code",
            Client::Pi => "Pi",
            Client::OhMyPi => "Oh My Pi",
        }
    }

    /// Whether the client has a separate model for light background work.
    pub fn has_fast_model(self) -> bool {
        matches!(self, Client::ClaudeCode | Client::OhMyPi)
    }

    /// Whether the app may write this client's config files itself.
    pub fn quick_install(self) -> bool {
        matches!(self, Client::Pi | Client::OhMyPi)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileFormat {
    Json,
    Yaml,
}

/// Values to set in a config file, each at a key path from the root mapping.
#[derive(Clone, Debug)]
pub struct FileEdit {
    pub format: FileFormat,
    /// Path relative to the home directory.
    pub home_path: &'static str,
    pub sets: Vec<(Vec<&'static str>, Value)>,
}

impl FileEdit {
    /// Set every value, creating intermediate mappings. Other keys stay as they are.
    pub fn apply(&self, document: &mut Value) -> Result<()> {
        for (path, value) in &self.sets {
            let mut node = &mut *document;
            for (depth, key) in path.iter().enumerate() {
                let Value::Object(map) = node else {
                    bail!(
                        "`{}` in {} is not a mapping",
                        path[..depth].join("."),
                        self.home_path
                    );
                };
                if depth + 1 == path.len() {
                    map.insert((*key).to_string(), value.clone());
                    break;
                }
                node = map
                    .entry((*key).to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if node.is_null() {
                    *node = Value::Object(Map::new());
                }
            }
        }
        Ok(())
    }

    pub fn render(&self, document: &Value) -> Result<String> {
        Ok(match self.format {
            FileFormat::Json => serde_json::to_string_pretty(document)? + "\n",
            FileFormat::Yaml => yaml_serde::to_string(document)?,
        })
    }

    pub fn parse(&self, text: &str) -> Result<Value> {
        if text.trim().is_empty() {
            return Ok(Value::Object(Map::new()));
        }
        Ok(match self.format {
            FileFormat::Json => serde_json::from_str(text)?,
            FileFormat::Yaml => yaml_serde::from_str(text)?,
        })
    }

    /// The edits alone, as they would look in a new file.
    fn snippet(&self) -> String {
        let mut document = Value::Object(Map::new());
        let rendered = self
            .apply(&mut document)
            .and_then(|()| self.render(&document));
        rendered.unwrap_or_default().trim_end().to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnippetKind {
    Shell,
    File,
}

#[derive(Clone, Debug)]
pub struct Snippet {
    pub kind: SnippetKind,
    pub title: &'static str,
    /// Where it goes: a file path for configs, a hint for shell exports.
    pub target: String,
    pub about: &'static str,
    pub body: String,
    pub edit: Option<FileEdit>,
}

impl Snippet {
    fn shell(title: &'static str, target: &str, about: &'static str, body: String) -> Self {
        Self {
            kind: SnippetKind::Shell,
            title,
            target: target.to_string(),
            about,
            body,
            edit: None,
        }
    }

    fn file(title: &'static str, about: &'static str, edit: FileEdit) -> Self {
        Self {
            kind: SnippetKind::File,
            title,
            target: format!("~/{}", edit.home_path),
            about,
            body: edit.snippet(),
            edit: Some(edit),
        }
    }
}

/// Values every snippet is built from.
pub struct SetupInput<'a> {
    pub port: u16,
    pub api_key: &'a str,
    pub main_model: &'a str,
    pub fast_model: &'a str,
    /// (id, display name) of every model the client should list.
    pub models: &'a [(String, String)],
}

impl SetupInput<'_> {
    fn root_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn openai_url(&self) -> String {
        format!("{}/v1", self.root_url())
    }

    fn model_list(&self) -> Value {
        Value::Array(
            self.models
                .iter()
                .map(|(id, name)| {
                    json!({
                        "id": id,
                        "name": name,
                        "input": ["text"],
                    })
                })
                .collect(),
        )
    }
}

pub fn snippets(client: Client, input: &SetupInput) -> Vec<Snippet> {
    match client {
        Client::ClaudeCode => claude_code(input),
        Client::Pi => pi(input),
        Client::OhMyPi => oh_my_pi(input),
    }
}

/// Claude Code reads the same variables from the shell or from the `env`
/// block of its settings file. `ANTHROPIC_AUTH_TOKEN` is sent as a bearer
/// token, so Claude Code does not ask to approve a custom API key.
fn claude_code_env(input: &SetupInput) -> Vec<(&'static str, String)> {
    vec![
        ("ANTHROPIC_BASE_URL", input.root_url()),
        ("ANTHROPIC_AUTH_TOKEN", input.api_key.to_string()),
        ("ANTHROPIC_MODEL", input.main_model.to_string()),
        ("ANTHROPIC_DEFAULT_OPUS_MODEL", input.main_model.to_string()),
        (
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            input.main_model.to_string(),
        ),
        (
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            input.fast_model.to_string(),
        ),
    ]
}

fn claude_code(input: &SetupInput) -> Vec<Snippet> {
    let env = claude_code_env(input);
    let shell = env
        .iter()
        .map(|(name, value)| format!("export {name}={}", shell_quote(value)))
        .collect::<Vec<_>>()
        .join("\n");
    let settings = FileEdit {
        format: FileFormat::Json,
        home_path: ".claude/settings.json",
        sets: env
            .into_iter()
            .map(|(name, value)| (vec!["env", name], Value::String(value)))
            .collect(),
    };
    vec![
        Snippet::shell(
            "Shell",
            "~/.zshrc or the current terminal",
            "Set these before starting Claude Code.",
            shell,
        ),
        Snippet::file(
            "Or settings file",
            "Merge into the env block to apply to every session.",
            settings,
        ),
    ]
}

fn pi(input: &SetupInput) -> Vec<Snippet> {
    let provider = json!({
        "name": PROVIDER_NAME,
        "baseUrl": input.openai_url(),
        "api": "openai-completions",
        "apiKey": input.api_key,
        "compat": { "supportsDeveloperRole": false },
        "models": input.model_list(),
    });
    vec![
        Snippet::file(
            "Provider",
            "If the file exists, add the freepi entry under providers.",
            FileEdit {
                format: FileFormat::Json,
                home_path: ".pi/agent/models.json",
                sets: vec![(vec!["providers", PROVIDER_ID], provider)],
            },
        ),
        Snippet::file(
            "Default model",
            "Merge these keys, or pick the model with /model and Ctrl+S.",
            FileEdit {
                format: FileFormat::Json,
                home_path: ".pi/agent/settings.json",
                sets: vec![
                    (vec!["defaultProvider"], json!(PROVIDER_ID)),
                    (vec!["defaultModel"], json!(input.main_model)),
                ],
            },
        ),
    ]
}

fn oh_my_pi(input: &SetupInput) -> Vec<Snippet> {
    let provider = json!({
        "baseUrl": input.openai_url(),
        "apiKey": input.api_key,
        "api": "openai-completions",
        "authHeader": true,
        "compat": { "supportsDeveloperRole": false },
        "models": input.model_list(),
    });
    vec![
        Snippet::file(
            "Provider",
            "If the file exists, add the freepi entry under providers.",
            FileEdit {
                format: FileFormat::Yaml,
                home_path: ".omp/agent/models.yml",
                sets: vec![(vec!["providers", PROVIDER_ID], provider)],
            },
        ),
        Snippet::file(
            "Model roles",
            "Merge into modelRoles. smol handles quick background tasks.",
            FileEdit {
                format: FileFormat::Yaml,
                home_path: ".omp/agent/config.yml",
                sets: vec![
                    (
                        vec!["modelRoles", "default"],
                        json!(format!("{PROVIDER_ID}/{}", input.main_model)),
                    ),
                    (
                        vec!["modelRoles", "smol"],
                        json!(format!("{PROVIDER_ID}/{}", input.fast_model)),
                    ),
                ],
            },
        ),
    ]
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(models: &[(String, String)]) -> SetupInput<'_> {
        SetupInput {
            port: 8787,
            api_key: "fr-key",
            main_model: "particle",
            fast_model: "spark",
            models,
        }
    }

    fn models() -> Vec<(String, String)> {
        vec![
            ("particle".to_string(), "Particle".to_string()),
            ("q\"x".to_string(), "✨ Qwen: \"4\"".to_string()),
        ]
    }

    #[test]
    fn claude_code_shell_and_settings_match() {
        let models = models();
        let snippets = snippets(Client::ClaudeCode, &input(&models));
        let shell = &snippets[0].body;
        assert!(shell.contains("export ANTHROPIC_BASE_URL='http://127.0.0.1:8787'"));
        assert!(shell.contains("export ANTHROPIC_AUTH_TOKEN='fr-key'"));
        assert!(shell.contains("export ANTHROPIC_DEFAULT_HAIKU_MODEL='spark'"));
        assert!(!shell.lines().any(|line| line.trim() == "claude"));

        let settings: Value = serde_json::from_str(&snippets[1].body).unwrap();
        assert_eq!(settings["env"]["ANTHROPIC_MODEL"], "particle");
        assert_eq!(
            settings["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"],
            "particle"
        );
    }

    #[test]
    fn pi_files_are_valid_json() {
        let models = models();
        let snippets = snippets(Client::Pi, &input(&models));
        let provider: Value = serde_json::from_str(&snippets[0].body).unwrap();
        let freepi = &provider["providers"]["freepi"];
        assert_eq!(freepi["baseUrl"], "http://127.0.0.1:8787/v1");
        assert_eq!(freepi["api"], "openai-completions");
        assert_eq!(freepi["models"][1]["id"], "q\"x");
        assert_eq!(freepi["models"][1]["input"], json!(["text"]));
        let settings: Value = serde_json::from_str(&snippets[1].body).unwrap();
        assert_eq!(settings["defaultProvider"], "freepi");
        assert_eq!(settings["defaultModel"], "particle");
    }

    #[test]
    fn oh_my_pi_yaml_round_trips() {
        let models = models();
        let snippets = snippets(Client::OhMyPi, &input(&models));
        let provider: Value = yaml_serde::from_str(&snippets[0].body).unwrap();
        let freepi = &provider["providers"]["freepi"];
        assert_eq!(freepi["baseUrl"], "http://127.0.0.1:8787/v1");
        assert_eq!(freepi["authHeader"], true);
        assert_eq!(freepi["compat"]["supportsDeveloperRole"], false);
        assert_eq!(freepi["models"][1]["name"], "✨ Qwen: \"4\"");
        assert_eq!(freepi["models"][1]["input"], json!(["text"]));
        let roles: Value = yaml_serde::from_str(&snippets[1].body).unwrap();
        assert_eq!(roles["modelRoles"]["smol"], "freepi/spark");
    }

    #[test]
    fn apply_keeps_other_keys_and_replaces_ours() {
        let edit = FileEdit {
            format: FileFormat::Json,
            home_path: "x.json",
            sets: vec![(vec!["providers", "freepi"], json!({ "a": 1 }))],
        };
        let mut document = json!({
            "theme": "dark",
            "providers": { "other": { "b": 2 }, "freepi": { "old": true } }
        });
        edit.apply(&mut document).unwrap();
        assert_eq!(document["theme"], "dark");
        assert_eq!(document["providers"]["other"]["b"], 2);
        assert_eq!(document["providers"]["freepi"], json!({ "a": 1 }));
    }

    #[test]
    fn apply_refuses_to_overwrite_a_non_mapping() {
        let edit = FileEdit {
            format: FileFormat::Yaml,
            home_path: "x.yml",
            sets: vec![(vec!["modelRoles", "default"], json!("freepi/x"))],
        };
        let mut document = json!({ "modelRoles": ["not", "a", "map"] });
        assert!(edit.apply(&mut document).is_err());
    }

    #[test]
    fn shell_values_survive_single_quotes() {
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }
}
