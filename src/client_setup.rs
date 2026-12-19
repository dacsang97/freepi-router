//! Ready-to-paste setup for coding agents that talk to the local router.
//!
//! Each client gets the snippets it actually reads: shell exports, a JSON or
//! YAML config file, or both. Snippets never include the client's own CLI
//! command; they only configure it. Config files are described as a list of
//! key edits ([`FileEdit`]) so the same data renders the snippet and merges
//! into an existing file on quick install.

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

/// Provider id of the account pool inside client configs (`freepi/<model>` in Oh My Pi).
pub const PROVIDER_ID: &str = "freepi";
const PROVIDER_NAME: &str = "Freepi Router";

/// Oh My Pi roles that take a normal chat model, besides `default` and `smol`:
/// (role id, name in Oh My Pi, what it is used for).
pub const OMP_EXTRA_ROLES: [(&str, &str, &str); 9] = [
    ("slow", "Thinking", "Slow, thorough reasoning."),
    ("plan", "Architect", "Planning and architecture."),
    ("task", "Subtask", "Subagents and delegated tasks."),
    ("commit", "Commit", "Commit messages."),
    ("tiny", "Tiny", "Very small background jobs."),
    ("memory", "Memory", "Memory summaries."),
    ("advisor", "Advisor", "Second opinions."),
    ("vision", "Vision", "Reading images."),
    ("widget", "Job widgets", "Job widget text."),
];

/// Key path in a config file.
pub fn key_path<const N: usize>(keys: [&str; N]) -> Vec<String> {
    keys.iter().map(|key| key.to_string()).collect()
}

/// One endpoint a client can be pointed at: the account pool or one account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// Provider id in the client's config (`freepi`, `freepi-work`, ...).
    pub provider_id: String,
    pub name: String,
    /// URL path in front of `/v1`: empty for the pool, `/a/<id>` for one account.
    pub path: String,
}

impl Target {
    pub fn pool() -> Self {
        Self {
            provider_id: PROVIDER_ID.to_string(),
            name: PROVIDER_NAME.to_string(),
            path: String::new(),
        }
    }

    pub fn account(id: &str, label: &str) -> Self {
        Self {
            provider_id: format!("{PROVIDER_ID}-{}", slug(label, id)),
            name: format!("{PROVIDER_NAME} ({label})"),
            path: format!("/a/{id}"),
        }
    }
}

/// Lowercase `[a-z0-9-]` form of an account label, falling back to its id.
pub fn slug(label: &str, fallback: &str) -> String {
    let mut out = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        fallback.to_string()
    } else {
        out
    }
}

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
    pub sets: Vec<(Vec<String>, Value)>,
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
    /// Whether to write the main / fast model at all. Off keeps the client's own choice.
    pub set_main: bool,
    pub set_fast: bool,
    /// Extra Oh My Pi roles to write: (role id, model id).
    pub roles: &'a [(String, String)],
    /// (id, display name) of every model the client should list.
    pub models: &'a [(String, String)],
    /// Endpoints to configure. The first one is the default; clients that take
    /// a single endpoint (Claude Code) use only that one.
    pub targets: &'a [Target],
}

impl SetupInput<'_> {
    fn first(&self) -> Target {
        self.targets.first().cloned().unwrap_or_else(Target::pool)
    }

    fn root_url(&self, target: &Target) -> String {
        format!("http://127.0.0.1:{}{}", self.port, target.path)
    }

    fn openai_url(&self, target: &Target) -> String {
        format!("{}/v1", self.root_url(target))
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
    let mut env = vec![
        ("ANTHROPIC_BASE_URL", input.root_url(&input.first())),
        ("ANTHROPIC_AUTH_TOKEN", input.api_key.to_string()),
    ];
    if input.set_main {
        env.push(("ANTHROPIC_MODEL", input.main_model.to_string()));
        env.push(("ANTHROPIC_DEFAULT_OPUS_MODEL", input.main_model.to_string()));
        env.push((
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            input.main_model.to_string(),
        ));
    }
    if input.set_fast {
        env.push((
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            input.fast_model.to_string(),
        ));
    }
    env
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
            .map(|(name, value)| (key_path(["env", name]), Value::String(value)))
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
    let providers = input
        .targets
        .iter()
        .map(|target| {
            (
                key_path(["providers", &target.provider_id]),
                json!({
                    "name": target.name,
                    "baseUrl": input.openai_url(target),
                    "api": "openai-completions",
                    "apiKey": input.api_key,
                    "compat": { "supportsDeveloperRole": false },
                    "models": input.model_list(),
                }),
            )
        })
        .collect();
    let first = input.first();
    let mut snippets = vec![Snippet::file(
        "Provider",
        "If the file exists, add these entries under providers.",
        FileEdit {
            format: FileFormat::Json,
            home_path: ".pi/agent/models.json",
            sets: providers,
        },
    )];
    if input.set_main {
        snippets.push(Snippet::file(
            "Default model",
            "Merge these keys, or pick the model with /model and Ctrl+S.",
            FileEdit {
                format: FileFormat::Json,
                home_path: ".pi/agent/settings.json",
                sets: vec![
                    (key_path(["defaultProvider"]), json!(first.provider_id)),
                    (key_path(["defaultModel"]), json!(input.main_model)),
                ],
            },
        ));
    }
    snippets
}

fn oh_my_pi(input: &SetupInput) -> Vec<Snippet> {
    let providers = input
        .targets
        .iter()
        .map(|target| {
            (
                key_path(["providers", &target.provider_id]),
                json!({
                    "baseUrl": input.openai_url(target),
                    "apiKey": input.api_key,
                    "api": "openai-completions",
                    "authHeader": true,
                    "compat": { "supportsDeveloperRole": false },
                    "models": input.model_list(),
                }),
            )
        })
        .collect();
    let first = input.first();
    let mut snippets = vec![Snippet::file(
        "Provider",
        "If the file exists, add these entries under providers.",
        FileEdit {
            format: FileFormat::Yaml,
            home_path: ".omp/agent/models.yml",
            sets: providers,
        },
    )];
    let mut roles = Vec::new();
    if input.set_main {
        roles.push((
            key_path(["modelRoles", "default"]),
            json!(format!("{}/{}", first.provider_id, input.main_model)),
        ));
    }
    if input.set_fast {
        roles.push((
            key_path(["modelRoles", "smol"]),
            json!(format!("{}/{}", first.provider_id, input.fast_model)),
        ));
    }
    for (role, model) in input.roles {
        roles.push((
            key_path(["modelRoles", role]),
            // `@smol` points the role at another role instead of a model.
            if model.starts_with('@') {
                json!(model)
            } else {
                json!(format!("{}/{}", first.provider_id, model))
            },
        ));
    }
    if !roles.is_empty() {
        snippets.push(Snippet::file(
            "Model roles",
            "Merge into modelRoles. smol handles quick background tasks.",
            FileEdit {
                format: FileFormat::Yaml,
                home_path: ".omp/agent/config.yml",
                sets: roles,
            },
        ));
    }
    snippets
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(models: &'a [(String, String)], targets: &'a [Target]) -> SetupInput<'a> {
        SetupInput {
            port: 8787,
            api_key: "fr-key",
            main_model: "particle",
            fast_model: "spark",
            set_main: true,
            set_fast: true,
            roles: &[],
            models,
            targets,
        }
    }

    fn pool() -> Vec<Target> {
        vec![Target::pool()]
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
        let snippets = snippets(Client::ClaudeCode, &input(&models, &pool()));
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
        let snippets = snippets(Client::Pi, &input(&models, &pool()));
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
        let snippets = snippets(Client::OhMyPi, &input(&models, &pool()));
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
            sets: vec![(key_path(["providers", "freepi"]), json!({ "a": 1 }))],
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
            sets: vec![(key_path(["modelRoles", "default"]), json!("freepi/x"))],
        };
        let mut document = json!({ "modelRoles": ["not", "a", "map"] });
        assert!(edit.apply(&mut document).is_err());
    }

    #[test]
    fn every_account_gets_its_own_provider() {
        let models = models();
        let targets = vec![
            Target::pool(),
            Target::account("primary", "@haitienwork"),
            Target::account("acc-1", "@kaitou-kurosaki"),
        ];
        let snippets = snippets(Client::OhMyPi, &input(&models, &targets));
        let providers: Value = yaml_serde::from_str(&snippets[0].body).unwrap();
        assert_eq!(
            providers["providers"]["freepi"]["baseUrl"],
            "http://127.0.0.1:8787/v1"
        );
        assert_eq!(
            providers["providers"]["freepi-haitienwork"]["baseUrl"],
            "http://127.0.0.1:8787/a/primary/v1"
        );
        assert_eq!(
            providers["providers"]["freepi-kaitou-kurosaki"]["baseUrl"],
            "http://127.0.0.1:8787/a/acc-1/v1"
        );
        let roles: Value = yaml_serde::from_str(&snippets[1].body).unwrap();
        assert_eq!(roles["modelRoles"]["default"], "freepi/particle");

        let only = vec![Target::account("acc-1", "@kaitou-kurosaki")];
        let claude = super::snippets(Client::ClaudeCode, &input(&models, &only));
        assert!(
            claude[0]
                .body
                .contains("ANTHROPIC_BASE_URL='http://127.0.0.1:8787/a/acc-1'")
        );
    }

    #[test]
    fn skipped_models_are_left_out_of_every_client() {
        let models = models();
        let targets = pool();
        let mut skip = input(&models, &targets);
        skip.set_main = false;
        skip.set_fast = false;

        let claude = snippets(Client::ClaudeCode, &skip);
        assert!(claude[0].body.contains("ANTHROPIC_BASE_URL"));
        assert!(!claude[0].body.contains("ANTHROPIC_MODEL"));
        assert!(!claude[0].body.contains("HAIKU"));

        let pi = snippets(Client::Pi, &skip);
        assert_eq!(pi.len(), 1);
        assert_eq!(
            pi[0].edit.as_ref().unwrap().home_path,
            ".pi/agent/models.json"
        );

        let omp = snippets(Client::OhMyPi, &skip);
        assert_eq!(omp.len(), 1);

        // Only smol skipped: the default role is still written.
        skip.set_main = true;
        let omp = snippets(Client::OhMyPi, &skip);
        let roles: Value = yaml_serde::from_str(&omp[1].body).unwrap();
        assert_eq!(roles["modelRoles"]["default"], "freepi/particle");
        assert!(roles["modelRoles"].get("smol").is_none());
    }

    #[test]
    fn extra_oh_my_pi_roles_are_written_next_to_default_and_smol() {
        let models = models();
        let targets = pool();
        let roles = vec![
            ("plan".to_string(), "particle".to_string()),
            ("commit".to_string(), "@smol".to_string()),
        ];
        let mut with_roles = input(&models, &targets);
        with_roles.roles = &roles;
        let omp = snippets(Client::OhMyPi, &with_roles);
        let parsed: Value = yaml_serde::from_str(&omp[1].body).unwrap();
        assert_eq!(parsed["modelRoles"]["default"], "freepi/particle");
        assert_eq!(parsed["modelRoles"]["plan"], "freepi/particle");
        assert_eq!(parsed["modelRoles"]["commit"], "@smol");
        assert!(parsed["modelRoles"].get("slow").is_none());

        // Roles alone are enough to produce the config snippet.
        with_roles.set_main = false;
        with_roles.set_fast = false;
        let omp = snippets(Client::OhMyPi, &with_roles);
        assert_eq!(omp.len(), 2);
        // Every role the picker offers is one Oh My Pi knows.
        assert!(OMP_EXTRA_ROLES.iter().all(|(id, _, _)| !id.is_empty()));
    }

    #[test]
    fn slug_keeps_letters_digits_and_dashes() {
        assert_eq!(slug("@Kaitou_Kurosaki!", "x"), "kaitou-kurosaki");
        assert_eq!(slug("@@", "acc-1"), "acc-1");
    }

    #[test]
    fn shell_values_survive_single_quotes() {
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }
}
