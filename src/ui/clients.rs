//! Clients tab: pick a coding agent and its models, then copy its setup or
//! let the app write the config files (quick install).

use super::*;
use crate::client_install;
use crate::client_setup::{self, Client, SetupInput, Snippet, SnippetKind};
use crate::config;
use gpui::{Anchor, Focusable, KeyDownEvent, MouseButton, anchored, deferred};
use std::path::Path;

/// Longest snippet preview; Copy always copies the whole text.
const PREVIEW_LINES: usize = 14;
const SNIPPET_COPY_IDS: [&str; 3] = ["copy-snippet-0", "copy-snippet-1", "copy-snippet-2"];
const POPOVER_WIDTH: f32 = 300.;
/// Roles an Oh My Pi role can point at with `@<role>`.
const ROLE_ALIASES: [&str; 4] = ["default", "smol", "slow", "plan"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModelSlot {
    Main,
    Fast,
    /// An extra Oh My Pi role such as `plan` or `commit`.
    Role(&'static str),
}

pub(super) struct ClientsState {
    client: Client,
    main_model: Option<String>,
    fast_model: Option<String>,
    /// Extra Oh My Pi roles with a chosen model; roles not listed stay untouched.
    roles: std::collections::HashMap<&'static str, String>,
    picker: Option<ModelSlot>,
    /// Outcome of the last quick install, one line per file.
    install: Option<(Client, Vec<Result<String, String>>)>,
}

impl Default for ClientsState {
    fn default() -> Self {
        Self {
            client: Client::ClaudeCode,
            // Empty means "Don't set": the client keeps its own models until
            // one is picked.
            main_model: Some(String::new()),
            fast_model: Some(String::new()),
            roles: std::collections::HashMap::new(),
            picker: None,
            install: None,
        }
    }
}

fn client_icon(client: Client) -> (&'static str, u32) {
    match client {
        Client::ClaudeCode => ("claude", C_CLAUDE),
        Client::Pi => ("pi", C_TEXT),
        Client::OhMyPi => ("omp", C_TEXT),
    }
}

fn client_id(client: Client) -> &'static str {
    match client {
        Client::ClaudeCode => "client-claude-code",
        Client::Pi => "client-pi",
        Client::OhMyPi => "client-oh-my-pi",
    }
}

fn slot_copy(client: Client, slot: ModelSlot) -> (&'static str, &'static str) {
    match (client, slot) {
        (Client::ClaudeCode, ModelSlot::Main) => {
            ("Main model", "Default, plus the opus and sonnet aliases.")
        }
        (Client::ClaudeCode, ModelSlot::Fast) => {
            ("Fast model", "The haiku alias and background tasks.")
        }
        (Client::Pi, _) => ("Default model", "Used for new sessions."),
        (Client::OhMyPi, ModelSlot::Main) => ("Default model", "The default role."),
        (Client::OhMyPi, ModelSlot::Fast) => ("Smol model", "The smol role for quick tasks."),
        (_, ModelSlot::Role(_)) => ("Role", ""),
    }
}

fn client_note(client: Client) -> &'static str {
    match client {
        Client::ClaudeCode => {
            "Uses ANTHROPIC_AUTH_TOKEN, so Claude Code won't ask to approve an API key. Model ids must be FreePi ids, not Claude names."
        }
        Client::Pi => "Pi talks to the OpenAI-compatible endpoint. Every catalog model is listed.",
        Client::OhMyPi => {
            "Oh My Pi talks to the OpenAI-compatible endpoint. Model roles use freepi/<model id>."
        }
    }
}

/// `~/...` form of a path under the home folder.
fn display_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

fn describe_install(installed: &client_install::Installed, home: &Path) -> String {
    let path = display_path(&installed.path, home);
    match (&installed.backup, installed.changed) {
        (_, false) => format!("{path} is already up to date"),
        (Some(backup), true) => {
            let name = backup
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!("Updated {path} (backup: {name})")
        }
        (None, true) => format!("Created {path}"),
    }
}

/// Snippet body trimmed to a preview, with a note on how much was cut.
fn preview(body: &str) -> (String, Option<String>) {
    let lines: Vec<&str> = body.lines().collect();
    if lines.len() <= PREVIEW_LINES {
        return (body.to_string(), None);
    }
    let hidden = lines.len() - PREVIEW_LINES;
    (
        lines[..PREVIEW_LINES].join("\n"),
        Some(format!("… {hidden} more lines, included when you copy")),
    )
}

fn code_block(body: &str) -> Div {
    let (shown, more) = preview(body);
    div()
        .flex()
        .flex_col()
        .mx(px(12.))
        .mb(px(10.))
        .px(px(10.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(color(C_CANVAS))
        .font_family(MONO_FONT)
        .text_size(px(11.5))
        .line_height(px(17.))
        .text_color(color(C_MUTED))
        .children(
            shown
                .lines()
                .map(|line| div().truncate().child(line.to_string())),
        )
        .when_some(more, |this, more| {
            this.child(div().pt(px(4.)).text_color(color(C_DIM)).child(more))
        })
}

impl RouterView {
    fn select_client(&mut self, client: Client, cx: &mut Context<Self>) {
        self.clients.client = client;
        self.clients.picker = None;
        cx.notify();
    }

    fn toggle_picker(&mut self, slot: ModelSlot, window: &mut Window, cx: &mut Context<Self>) {
        if self.clients.picker == Some(slot) {
            self.close_picker(cx);
            return;
        }
        self.clients.picker = Some(slot);
        self.model_search
            .update(cx, |input, cx| input.set_value("", cx));
        self.model_search
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }

    fn close_picker(&mut self, cx: &mut Context<Self>) {
        if self.clients.picker.take().is_some() {
            cx.notify();
        }
    }

    fn pick_model(&mut self, slot: ModelSlot, id: String, cx: &mut Context<Self>) {
        match slot {
            ModelSlot::Main => self.clients.main_model = Some(id),
            ModelSlot::Fast => self.clients.fast_model = Some(id),
            ModelSlot::Role(role) => {
                if id.is_empty() {
                    self.clients.roles.remove(role);
                } else {
                    self.clients.roles.insert(role, id);
                }
            }
        }
        self.clients.picker = None;
        cx.notify();
    }

    /// The chosen model if the catalog still offers it, else a sensible default.
    fn resolved_model(&self, snap: &Snapshot, slot: ModelSlot) -> String {
        let chosen = match slot {
            ModelSlot::Main => self.clients.main_model.as_ref(),
            ModelSlot::Fast => self.clients.fast_model.as_ref(),
            ModelSlot::Role(role) => self.clients.roles.get(role),
        };
        let offered = |id: &String| snap.models.iter().any(|model| &model.id == id);
        match chosen {
            Some(id) if !id.is_empty() && (snap.models.is_empty() || offered(id)) => id.clone(),
            _ if slot == ModelSlot::Fast => self.resolved_model(snap, ModelSlot::Main),
            _ => suggested_model(snap),
        }
    }

    /// The slot was set to "Don't set": the client keeps its own model.
    fn model_skipped(&self, slot: ModelSlot) -> bool {
        match slot {
            ModelSlot::Main => self
                .clients
                .main_model
                .as_ref()
                .is_some_and(String::is_empty),
            ModelSlot::Fast => self
                .clients
                .fast_model
                .as_ref()
                .is_some_and(String::is_empty),
            ModelSlot::Role(role) => !self.clients.roles.contains_key(role),
        }
    }

    /// Models the picker offers, filtered by the search text.
    fn picker_models<'a>(&self, snap: &'a Snapshot, cx: &Context<Self>) -> Vec<&'a ModelInfo> {
        let query = self.model_search.read(cx).value().trim().to_lowercase();
        snap.models
            .iter()
            .filter(|model| !model.unavailable)
            .filter(|model| {
                query.is_empty()
                    || model.id.to_lowercase().contains(&query)
                    || model.name.to_lowercase().contains(&query)
            })
            .collect()
    }

    fn setup_snippets(&self, snap: &Snapshot) -> Vec<Snippet> {
        let main_model = self.resolved_model(snap, ModelSlot::Main);
        let fast_model = self.resolved_model(snap, ModelSlot::Fast);
        let mut models: Vec<(String, String)> = snap
            .models
            .iter()
            .filter(|model| !model.unavailable)
            .map(|model| (model.id.clone(), model.name.clone()))
            .collect();
        if models.is_empty() {
            models.push((main_model.clone(), main_model.clone()));
        }
        let roles: Vec<(String, String)> = if self.clients.client == Client::OhMyPi {
            client_setup::OMP_EXTRA_ROLES
                .iter()
                .filter_map(|(role, _, _)| {
                    self.clients
                        .roles
                        .get(role)
                        .map(|model| (role.to_string(), model.clone()))
                })
                .collect()
        } else {
            Vec::new()
        };
        client_setup::snippets(
            self.clients.client,
            &SetupInput {
                port: snap.port,
                api_key: &snap.api_key,
                main_model: &main_model,
                fast_model: &fast_model,
                set_main: !self.model_skipped(ModelSlot::Main),
                set_fast: !self.model_skipped(ModelSlot::Fast),
                roles: &roles,
                models: &models,
                targets: &self.targets(snap, self.clients.client != Client::ClaudeCode),
            },
        )
    }

    fn quick_install(&mut self, cx: &mut Context<Self>) {
        let client = self.clients.client;
        let results: Vec<Result<String, String>> = match config::home_dir() {
            None => vec![Err("Could not find your home folder.".to_string())],
            Some(home) => self
                .setup_snippets(&self.snapshot)
                .into_iter()
                .filter_map(|snippet| snippet.edit)
                .map(|edit| {
                    client_install::install(&edit, &home)
                        .map(|installed| describe_install(&installed, &home))
                        .map_err(|error| format!("{error:#}"))
                })
                .collect(),
        };
        let failed = results.iter().any(Result::is_err);
        self.toast(
            if failed {
                format!("{} setup needs attention", client.label())
            } else {
                format!("{} is set up", client.label())
            },
            cx,
        );
        self.clients.install = Some((client, results));
        cx.notify();
    }

    /// Transparent layer under the open picker; a click on it closes the picker.
    pub(super) fn picker_backdrop(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        self.clients.picker?;
        Some(
            div()
                .id("model-picker-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_picker(cx)),
                ),
        )
    }

    fn client_tile(&self, client: Client, cx: &mut Context<Self>) -> Stateful<Div> {
        let active = self.clients.client == client;
        let (icon_name, tone) = client_icon(client);
        div()
            .id(client_id(client))
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .items_center()
            .justify_center()
            .gap(px(6.))
            .h(px(62.))
            .rounded(px(8.))
            .border_1()
            .cursor_pointer()
            .when(active, |this| {
                this.bg(color(C_CONTROL)).border_color(color(C_ACCENT))
            })
            .when(!active, |this| {
                this.bg(color(C_CARD))
                    .border_color(color(C_BORDER_SUBTLE))
                    .hover(|style| style.bg(color(C_CONTROL)))
            })
            .child(icon(icon_name, 20., tone))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color(if active { C_TEXT } else { C_MUTED }))
                    .child(client.label()),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.select_client(client, cx)))
    }

    fn model_trigger(
        &self,
        slot: ModelSlot,
        current: &str,
        snap: &Snapshot,
        cx: &mut Context<Self>,
    ) -> Div {
        let open = self.clients.picker == Some(slot);
        let id = SharedString::from(match slot {
            ModelSlot::Main => "pick-main-model".to_string(),
            ModelSlot::Fast => "pick-fast-model".to_string(),
            ModelSlot::Role(role) => format!("pick-role-{role}"),
        });
        let name = if current.is_empty() {
            "Don't set".to_string()
        } else {
            snap.models
                .iter()
                .find(|model| model.id == current)
                .map_or_else(|| current.to_string(), |model| model.name.clone())
        };
        let trigger = div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(6.))
            .max_w(px(200.))
            .h(px(28.))
            .pl(px(10.))
            .pr(px(8.))
            .rounded(px(6.))
            .border_1()
            .cursor_pointer()
            .bg(color(C_CONTROL))
            .border_color(color(if open { C_ACCENT } else { C_CONTROL }))
            .hover(|style| style.bg(color(C_CONTROL_HOVER)))
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(color(C_TEXT))
                    .child(name),
            )
            .child(icon("chevron-down", 12., C_MUTED))
            .on_click(cx.listener(move |this, _, window, cx| this.toggle_picker(slot, window, cx)));

        div()
            .relative()
            .flex_none()
            .child(trigger)
            .when(open, |this| {
                this.child(
                    div().absolute().top(px(32.)).right_0().child(
                        deferred(
                            anchored()
                                .anchor(Anchor::TopRight)
                                .snap_to_window_with_margin(px(8.))
                                .child(self.model_popover(slot, current, snap, cx)),
                        )
                        .with_priority(1),
                    ),
                )
            })
    }

    /// A fixed entry at the top of the model popover.
    #[allow(clippy::too_many_arguments)]
    fn plain_option(
        &self,
        id: SharedString,
        title: String,
        about: String,
        selected: bool,
        slot: ModelSlot,
        value: String,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap_2()
            .px(px(8.))
            .py(px(6.))
            .rounded(px(6.))
            .cursor_pointer()
            .when(selected, |this| this.bg(color(C_ACCENT).opacity(0.12)))
            .hover(|style| style.bg(color(C_CONTROL)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(color(if selected { C_ACCENT } else { C_TEXT }))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(color(C_DIM))
                            .child(about),
                    ),
            )
            .child(
                div()
                    .w(px(14.))
                    .flex_none()
                    .when(selected, |this| this.child(icon("check", 14., C_ACCENT))),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.pick_model(slot, value.clone(), cx);
            }))
    }

    fn model_popover(
        &self,
        slot: ModelSlot,
        current: &str,
        snap: &Snapshot,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let models = self.picker_models(snap, cx);
        let first = models.first().map(|model| model.id.clone());
        // Oh My Pi can point a role at another role (`@smol`).
        let aliases: Vec<Stateful<Div>> = match slot {
            ModelSlot::Role(role) => ROLE_ALIASES
                .iter()
                .filter(|alias| **alias != role)
                .map(|alias| {
                    let value = format!("@{alias}");
                    self.plain_option(
                        SharedString::from(format!("model-option-alias-{alias}")),
                        value.clone(),
                        format!("Use whatever the {alias} role uses"),
                        current == value,
                        slot,
                        value,
                        cx,
                    )
                })
                .collect(),
            _ => Vec::new(),
        };
        let items: Vec<Stateful<Div>> = models
            .iter()
            .enumerate()
            .map(|(index, model)| {
                let selected = model.id == current;
                let id = model.id.clone();
                let (access, tone) = model_access(model);
                div()
                    .id(("model-option", index))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(selected, |this| this.bg(color(C_ACCENT).opacity(0.12)))
                    .hover(|style| style.bg(color(C_CONTROL)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(color(if selected { C_ACCENT } else { C_TEXT }))
                                    .child(model.name.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.))
                                    .text_color(color(C_DIM))
                                    .child(model.id.clone()),
                            ),
                    )
                    .child(pill(access, tone))
                    .child(
                        div()
                            .w(px(14.))
                            .flex_none()
                            .when(selected, |this| this.child(icon("check", 14., C_ACCENT))),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick_model(slot, id.clone(), cx);
                    }))
            })
            .collect();

        div()
            .id("model-popover")
            .flex()
            .flex_col()
            .w(px(POPOVER_WIDTH))
            .rounded(px(8.))
            .border_1()
            .border_color(color(C_BORDER))
            .bg(color(C_CARD))
            .shadow_lg()
            .occlude()
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                match event.keystroke.key.as_str() {
                    "escape" => this.close_picker(cx),
                    "enter" => {
                        if let Some(id) = first.clone() {
                            this.pick_model(slot, id, cx);
                        }
                    }
                    _ => {}
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .p(px(8.))
                    .border_b_1()
                    .border_color(color(C_BORDER_SUBTLE))
                    .child(icon("search", 13., C_DIM))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(self.model_search.clone()),
                    ),
            )
            .child(
                div()
                    .id("model-popover-list")
                    .flex()
                    .flex_col()
                    .max_h(px(280.))
                    .overflow_y_scroll()
                    .p(px(4.))
                    .child(self.plain_option(
                        "model-option-none".into(),
                        "Don't set".to_string(),
                        "Keep the client's own model".to_string(),
                        current.is_empty(),
                        slot,
                        String::new(),
                        cx,
                    ))
                    .children(aliases)
                    .when(items.is_empty(), |this| {
                        this.child(
                            div()
                                .px(px(8.))
                                .py(px(10.))
                                .text_size(px(12.))
                                .text_color(color(C_MUTED))
                                .child(if snap.models.is_empty() {
                                    "No model catalog yet."
                                } else {
                                    "No models match."
                                }),
                        )
                    })
                    .children(items),
            )
            .child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .border_t_1()
                    .border_color(color(C_BORDER_SUBTLE))
                    .text_size(px(11.))
                    .text_color(color(C_DIM))
                    .child(format!(
                        "{} models · Enter picks the first · Esc closes",
                        models.len()
                    )),
            )
    }

    fn model_rows(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Vec<Div> {
        let client = self.clients.client;
        let mut slots = vec![ModelSlot::Main];
        if client.has_fast_model() {
            slots.push(ModelSlot::Fast);
        }
        let mut rows = Vec::new();
        if snap.models.is_empty() {
            rows.push(notice(
                "No model catalog yet. Refresh it in Settings → Models.",
                C_WARN,
            ));
        }
        for slot in slots {
            let (title, about) = slot_copy(client, slot);
            let current = if self.model_skipped(slot) {
                String::new()
            } else {
                self.resolved_model(snap, slot)
            };
            rows.push(
                row(title, Some(about.to_string()))
                    .child(self.model_trigger(slot, &current, snap, cx)),
            );
        }
        rows
    }

    /// What the chips above decide, spelled out: the providers that will be
    /// written and the URL each one points at.
    fn targets_summary(&self, snap: &Snapshot, client: Client) -> Div {
        let targets = self.targets(snap, client != Client::ClaudeCode);
        let lines: Vec<Div> = targets
            .iter()
            .map(|target| {
                let url = format!("http://127.0.0.1:{}{}", snap.port, target.path);
                let what = if target.path.is_empty() {
                    "all accounts, switches automatically"
                } else {
                    "this account first, others as fallback"
                };
                let name = if client == Client::ClaudeCode {
                    "Base URL".to_string()
                } else {
                    format!("Provider {}", target.provider_id)
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(color(C_TEXT))
                            .child(name),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .font_family(MONO_FONT)
                            .text_size(px(11.5))
                            .text_color(color(C_MUTED))
                            .child(url),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(color(C_DIM))
                            .child(format!("· {what}")),
                    )
            })
            .collect();
        let heading = if targets.len() > 1 {
            format!("Writes {} providers", targets.len())
        } else if client == Client::ClaudeCode {
            "Points Claude Code at".to_string()
        } else {
            "Writes 1 provider".to_string()
        };
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(2.))
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(color(C_DIM))
                    .child(heading),
            )
            .children(lines)
    }

    /// One picker per extra Oh My Pi role. They all start on "Don't set".
    fn role_rows(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Vec<Div> {
        client_setup::OMP_EXTRA_ROLES
            .iter()
            .map(|(role, name, about)| {
                let slot = ModelSlot::Role(role);
                let current = self.clients.roles.get(role).cloned().unwrap_or_default();
                row(format!("{name} · {role}"), Some(about.to_string()))
                    .child(self.model_trigger(slot, &current, snap, cx))
            })
            .collect()
    }

    fn quick_install_group(&self, snippets: &[Snippet], cx: &mut Context<Self>) -> Div {
        let client = self.clients.client;
        let files = snippets
            .iter()
            .filter(|snippet| snippet.edit.is_some())
            .map(|snippet| snippet.target.as_str())
            .collect::<Vec<_>>()
            .join(" and ");
        let mut rows = vec![
            row(
                "Write the config for me",
                Some(format!(
                    "Updates {files}. Other settings are kept, and each file is backed up first."
                )),
            )
            .child(
                button_with_icon(
                    "quick-install",
                    Some("download"),
                    "Install",
                    ButtonKind::Primary,
                )
                .on_click(cx.listener(|this, _, _, cx| this.quick_install(cx))),
            ),
        ];
        if let Some((installed_for, results)) = &self.clients.install
            && *installed_for == client
        {
            for result in results {
                rows.push(match result {
                    Ok(message) => div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px(px(12.))
                        .py(px(8.))
                        .child(icon("check", 13., C_GREEN))
                        .child(
                            div()
                                .min_w(px(0.))
                                .text_size(px(12.))
                                .line_height(px(17.))
                                .text_color(color(C_TEXT))
                                .child(message.clone()),
                        ),
                    Err(error) => notice(error.clone(), C_DANGER),
                });
            }
        }
        group("Quick install", None, rows).child(caption(format!(
            "Restart {} afterwards. Or copy the steps below by hand.",
            client.label()
        )))
    }

    pub(super) fn render_clients(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        let client = self.clients.client;
        let snippets = self.setup_snippets(snap);

        let picker = div()
            .flex()
            .gap_2()
            .children(Client::ALL.map(|client| self.client_tile(client, cx)));

        let mut page = div()
            .flex()
            .flex_col()
            .gap_5()
            .child(picker)
            .child(self.render_view_picker(snap, client != Client::ClaudeCode, cx))
            .child(self.targets_summary(snap, client))
            .child(group("Models", None, self.model_rows(snap, cx)));
        if client == Client::OhMyPi {
            page = page.child(
                group(
                    "More roles",
                    Some("optional".to_string()),
                    self.role_rows(snap, cx),
                )
                .child(caption(
                    "Pick a model, or an @role to reuse another role's model. Roles left on \"Don't set\" keep what Oh My Pi already has.",
                )),
            );
        }
        if client.quick_install() {
            page = page.child(self.quick_install_group(&snippets, cx));
        }

        for (index, snippet) in snippets.into_iter().enumerate() {
            let icon_name = match snippet.kind {
                SnippetKind::Shell => "terminal",
                SnippetKind::File => "file-text",
            };
            let copy_id = SNIPPET_COPY_IDS[index.min(SNIPPET_COPY_IDS.len() - 1)];
            let header = value_row(snippet.title, &snippet.target).child(self.copy_button(
                copy_id,
                snippet.body.clone(),
                snippet.title,
                cx,
            ));
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(2.))
                            .pb(px(6.))
                            .child(icon(icon_name, 13., C_DIM))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(color(C_DIM))
                                    .child(format!("Step {}", index + 1)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(color(C_DIM))
                                    .child(snippet.about),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(color(C_BORDER_SUBTLE))
                            .bg(color(C_CARD))
                            .child(header)
                            .child(code_block(&snippet.body)),
                    ),
            );
        }

        page.child(
            div()
                .flex()
                .flex_col()
                .child(caption(client_note(client)))
                .child(caption(
                    "Snippets contain your local API key. Copy them again after regenerating it.",
                )),
        )
    }
}
