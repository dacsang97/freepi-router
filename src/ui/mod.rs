//! GPUI desktop window.
//!
//! One small window with four tabs (Home, Clients, Settings, Log) and a sponsor
//! card pinned to the bottom. Layout follows a settings-panel idiom: dim section
//! headings over rounded cards of rows, one control per row.

use crate::{
    auth::{TokenSource, safe_browser_url},
    backend::{
        AccountAd, AccountInfo, Backend, Command, LogEntry, LogLevel, LoginMethod, LoginState,
        ModelInfo, ServerStatus, Snapshot, format_interval,
    },
    client_setup::Target,
    config,
    pool::AccountHealth,
    text_input::TextInput,
};
use chrono::Local;
use gpui::prelude::*;
use gpui::{
    ClipboardItem, Context, Div, ElementId, Entity, FontWeight, IntoElement, ObjectFit,
    ParentElement, Render, Rgba, SharedString, Stateful, StyledImage, Subscription, Svg, Task,
    Window, div, img, px, rgb, svg,
};
use std::{sync::Arc, time::Duration};

mod clients;

// ---------------------------------------------------------------------------
// Theme (Atom One Dark family)
// ---------------------------------------------------------------------------

const C_CANVAS: u32 = 0x1B1F24;
const C_CARD: u32 = 0x21252B;
const C_CONTROL: u32 = 0x2C313A;
const C_CONTROL_HOVER: u32 = 0x353B45;
const C_BORDER: u32 = 0x2F343D;
const C_BORDER_SUBTLE: u32 = 0x282C33;
const C_TEXT: u32 = 0xD7DAE0;
const C_MUTED: u32 = 0xA0A7B4;
const C_DIM: u32 = 0x8A919E;
const C_ACCENT: u32 = 0x61AFEF;
const C_ACCENT_HOVER: u32 = 0x7DBDF2;
const C_ON_ACCENT: u32 = 0x10151A;
const C_GREEN: u32 = 0x98C379;
const C_WARN: u32 = 0xE5C07B;
const C_DANGER: u32 = 0xE06C75;
const C_DANGER_FILL: u32 = 0x4A2328;
const C_SWITCH_OFF: u32 = 0x4B515C;
/// Claude's brand orange, used only on its mark.
const C_CLAUDE: u32 = 0xD97757;

const MONO_FONT: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else if cfg!(target_os = "windows") {
    "Consolas"
} else {
    "monospace"
};

const CONSENT_TEXT: &str = "Freepi is free. In exchange, we show you ads and may train on your data.\n\
If you want to use Freepi, you accept that. If you don't, don't use it.\n\
You must be at least 13 in the US, 16 in the EEA/UK, or 18 elsewhere.";

fn color(value: u32) -> Rgba {
    rgb(value)
}

/// What the Home and Clients tabs are showing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AccountView {
    /// Every account behind the main port, with failover.
    Pool,
    /// One account, reached through its own `/a/<id>` URL.
    Account(String),
    /// Clients tab only: the pool plus one provider per account.
    Separate,
}

fn chip(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    tone: u32,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(26.))
        .px(px(10.))
        .rounded(px(13.))
        .border_1()
        .cursor_pointer()
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .when(active, |this| {
            this.bg(color(C_CONTROL))
                .border_color(color(C_ACCENT))
                .text_color(color(C_TEXT))
        })
        .when(!active, |this| {
            this.bg(color(C_CARD))
                .border_color(color(C_BORDER_SUBTLE))
                .text_color(color(tone))
                .hover(|style| style.bg(color(C_CONTROL)))
        })
        .child(label.into())
}

/// Plan and credit rows of one account.
fn account_info_rows(account: &AccountInfo, source_label: &str) -> Vec<Div> {
    let mut rows = Vec::new();
    let tier = if account.guest {
        "Guest".to_string()
    } else if account.tier.is_empty() {
        "FreePi".to_string()
    } else {
        capitalize(&account.tier)
    };
    let allowance = match (account.remaining_credits, account.allowance_credits) {
        (Some(left), Some(total)) => format!("{left} of {total} credits left today"),
        (Some(left), None) => format!("{left} credits left today"),
        (None, _) if account.cap_usd > 0.0 => {
            format!("of {} today", money(account.cap_usd))
        }
        (None, _) => "Daily free allowance".to_string(),
    };
    rows.push(
        row(
            handle_text(account),
            Some(format!("{tier} · {}", source_label)),
        )
        .when(account.guest, |this| {
            this.child(pill("Guest trial", C_WARN))
        }),
    );
    rows.push(
        row(
            format!("{} free left", money(account.remaining_usd)),
            Some(allowance),
        )
        .child(
            div()
                .flex_none()
                .text_size(px(11.5))
                .text_color(color(C_MUTED))
                .child(format!("{} credits", money(account.credit_usd))),
        ),
    );
    if let Some(text) = &account.notice {
        rows.push(notice(text.clone(), C_WARN));
    }
    rows
}

fn hex_color(raw: &str) -> Option<Rgba> {
    let raw = raw.trim().trim_start_matches('#');
    if raw.len() != 6 {
        return None;
    }
    u32::from_str_radix(raw, 16).ok().map(rgb)
}

// ---------------------------------------------------------------------------
// Building blocks
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum ButtonKind {
    Primary,
    Secondary,
    Danger,
}

/// A Lucide or brand icon from `assets/icons`, tinted with `tone`.
fn icon(name: &str, size: f32, tone: u32) -> Svg {
    svg()
        .path(SharedString::from(format!("icons/{name}.svg")))
        .flex_none()
        .size(px(size))
        .text_color(color(tone))
}

fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
) -> Stateful<Div> {
    button_with_icon(id, None, label, kind)
}

fn button_with_icon(
    id: impl Into<ElementId>,
    icon_name: Option<&str>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
) -> Stateful<Div> {
    let (background, hover, foreground) = match kind {
        ButtonKind::Primary => (C_ACCENT, C_ACCENT_HOVER, C_ON_ACCENT),
        ButtonKind::Secondary => (C_CONTROL, C_CONTROL_HOVER, C_TEXT),
        ButtonKind::Danger => (C_CONTROL, C_DANGER_FILL, C_DANGER),
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(px(5.))
        .h(px(26.))
        .px(px(10.))
        .rounded(px(6.))
        .bg(color(background))
        .text_color(color(foreground))
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(move |style| style.bg(color(hover)))
        .when_some(icon_name, |this, name| {
            this.child(icon(name, 13., foreground))
        })
        .child(label.into())
}

fn icon_button(id: &'static str, icon_name: &str, kind: ButtonKind) -> Stateful<Div> {
    let (background, hover, foreground) = match kind {
        ButtonKind::Primary => (C_ACCENT, C_ACCENT_HOVER, C_ON_ACCENT),
        ButtonKind::Secondary => (C_CONTROL, C_CONTROL_HOVER, C_TEXT),
        ButtonKind::Danger => (C_CONTROL, C_DANGER_FILL, C_DANGER),
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(22.))
        .rounded(px(5.))
        .bg(color(background))
        .cursor_pointer()
        .hover(move |style| style.bg(color(hover)))
        .child(icon(icon_name, 12., foreground))
}

fn switch(id: impl Into<ElementId>, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .w(px(30.))
        .h(px(18.))
        .p(px(2.))
        .rounded_full()
        .cursor_pointer()
        .bg(color(if on { C_ACCENT } else { C_SWITCH_OFF }))
        .when(on, |this| this.justify_end())
        .child(div().size(px(14.)).rounded_full().bg(color(C_TEXT)))
}

fn pill(label: impl Into<SharedString>, tone: u32) -> Div {
    div()
        .flex_none()
        .px(px(6.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(color(tone).opacity(0.12))
        .text_size(px(10.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color(tone))
        .child(label.into())
}

fn heading(title: &str, hint: Option<String>) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .px(px(2.))
        .pb(px(6.))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color(C_DIM))
                .child(title.to_string()),
        )
        .when_some(hint, |this, hint| {
            this.child(
                div()
                    .text_size(px(11.5))
                    .text_color(color(C_DIM))
                    .child(hint),
            )
        })
}

fn caption(text: impl Into<SharedString>) -> Div {
    div()
        .px(px(2.))
        .pt(px(8.))
        .text_size(px(11.5))
        .line_height(px(16.))
        .text_color(color(C_MUTED))
        .child(text.into())
}

fn notice(text: impl Into<SharedString>, tone: u32) -> Div {
    div()
        .px(px(12.))
        .py(px(8.))
        .text_size(px(12.))
        .line_height(px(17.))
        .text_color(color(tone))
        .child(text.into())
}

/// Rounded card whose rows are separated by hairlines.
fn card(rows: Vec<Div>) -> Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(8.))
        .border_1()
        .border_color(color(C_BORDER_SUBTLE))
        .bg(color(C_CARD))
        .children(rows.into_iter().enumerate().map(|(index, row)| {
            if index == 0 {
                row
            } else {
                row.border_t_1().border_color(color(C_BORDER_SUBTLE))
            }
        }))
}

fn group(title: &str, hint: Option<String>, rows: Vec<Div>) -> Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .child(heading(title, hint))
        .child(card(rows))
}

/// A row: title and optional description on the left; append controls with `.child`.
fn row(title: impl Into<SharedString>, about: Option<String>) -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .w_full()
        .min_h(px(40.))
        .px(px(12.))
        .py(px(8.))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(color(C_TEXT))
                        .truncate()
                        .child(title.into()),
                )
                .when_some(about, |this, about| {
                    this.child(
                        div()
                            .text_size(px(11.5))
                            .line_height(px(16.))
                            .text_color(color(C_MUTED))
                            .child(about),
                    )
                }),
        )
}

/// A row whose description is a monospace value (URL, key, path).
fn value_row(title: &str, value: &str) -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .w_full()
        .min_h(px(40.))
        .px(px(12.))
        .py(px(8.))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(color(C_TEXT))
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .text_color(color(C_MUTED))
                        .truncate()
                        .child(value.to_string()),
                ),
        )
}

fn log_level_color(level: LogLevel) -> u32 {
    match level {
        LogLevel::Info => C_ACCENT,
        LogLevel::Ad => C_GREEN,
        LogLevel::Warn => C_WARN,
        LogLevel::Error => C_DANGER,
    }
}

fn log_row(entry: &LogEntry) -> Div {
    div()
        .flex()
        .items_start()
        .gap_2()
        .px(px(12.))
        .py(px(6.))
        .child(
            div()
                .flex_none()
                .w(px(62.))
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .text_color(color(C_DIM))
                .child(entry.time.clone()),
        )
        .child(
            div()
                .flex_none()
                .w(px(40.))
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color(log_level_color(entry.level)))
                .child(entry.level.label()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(12.))
                .line_height(px(16.))
                .text_color(color(C_TEXT))
                .child(entry.message.clone()),
        )
}

/// Short access label and its tone, as shown next to a model.
fn model_access(model: &ModelInfo) -> (&'static str, u32) {
    if model.unavailable {
        ("Unavailable", C_DANGER)
    } else {
        match model.access.as_deref() {
            Some("free_unlimited") => ("Unlimited", C_GREEN),
            Some("free") => ("Free (daily)", C_ACCENT),
            Some("premium_only") => ("Premium", C_WARN),
            _ if model.free || model.tier.as_deref() == Some("regular") => {
                ("Free (daily)", C_ACCENT)
            }
            _ if model.tier.as_deref() == Some("premium") => ("Premium", C_WARN),
            _ => ("Available", C_ACCENT),
        }
    }
}

fn model_row(model: &ModelInfo) -> Div {
    let (label, tone) = model_access(model);
    value_row(&model.name, &model.id).child(pill(label, tone))
}

fn relative_time(value: Option<chrono::DateTime<Local>>) -> String {
    let Some(value) = value else {
        return "never".to_string();
    };
    let seconds = Local::now().signed_duration_since(value).num_seconds();
    if seconds <= 4 {
        "just now".to_string()
    } else if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

fn handle_text(account: &AccountInfo) -> String {
    if account.handle.starts_with('@') {
        account.handle.clone()
    } else {
        format!("@{}", account.handle)
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn money(value: f64) -> String {
    format!("${value:.2}")
}

fn open_url(cx: &mut Context<RouterView>, url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        cx.open_url(url);
    }
}

/// Default model id for the setup snippets: first free model, else first available.
fn suggested_model(snap: &Snapshot) -> String {
    snap.models
        .iter()
        .find(|model| {
            !model.unavailable && matches!(model.access.as_deref(), Some("free" | "free_unlimited"))
        })
        .or_else(|| snap.models.iter().find(|model| !model.unavailable))
        .or_else(|| snap.models.first())
        .map(|model| model.id.clone())
        .unwrap_or_else(|| "particle".to_string())
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Home,
    Clients,
    Settings,
    Log,
}

pub struct RouterView {
    backend: Arc<Backend>,
    snapshot: Snapshot,
    tab: Tab,
    toast: Option<String>,
    /// Id of the copy button that last copied, shown as "Copied" briefly.
    copied: Option<&'static str>,
    clients: clients::ClientsState,
    port_input: Entity<TextInput>,
    base_url_input: Entity<TextInput>,
    webhook_input: Entity<TextInput>,
    model_search: Entity<TextInput>,
    account_token_input: Entity<TextInput>,
    view: AccountView,
    _events: Task<()>,
    _clock: Task<()>,
    _visibility: Option<Subscription>,
}

impl RouterView {
    pub fn new(cx: &mut Context<Self>, backend: Arc<Backend>) -> Self {
        let receiver = backend.subscribe();
        let snapshot = backend.snapshot();
        let events_backend = backend.clone();
        let events = cx.spawn(async move |this, cx| {
            let Some(receiver) = receiver else {
                return;
            };
            while receiver.recv().await.is_ok() {
                let snapshot = events_backend.snapshot();
                if this
                    .update(cx, |this, cx| {
                        this.snapshot = snapshot;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        // Relative "N ago" labels depend on wall time; repaint even when the backend is quiet.
        let clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(20))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        let port_input = cx.new(|cx| TextInput::new(cx, snapshot.port.to_string(), "8787"));
        let base_url_input =
            cx.new(|cx| TextInput::new(cx, snapshot.base_url.clone(), "https://api.freepi.ai"));
        let webhook_input = cx.new(|cx| {
            TextInput::new(
                cx,
                snapshot.discord_webhook_url.clone(),
                "https://discord.com/api/webhooks/...",
            )
        });
        let model_search = cx.new(|cx| TextInput::new(cx, "", "Search models"));
        let account_token_input = cx.new(|cx| TextInput::new(cx, "", "Paste FreePi token"));
        // The model picker filters as you type, so repaint on every edit.
        cx.observe(&model_search, |_, _, cx| cx.notify()).detach();
        Self {
            backend,
            snapshot,
            tab: Tab::Home,
            toast: None,
            copied: None,
            clients: clients::ClientsState::default(),
            port_input,
            base_url_input,
            webhook_input,
            model_search,
            account_token_input,
            view: AccountView::Pool,
            _events: events,
            _clock: clock,
            _visibility: None,
        }
    }

    pub fn set_visibility_subscription(&mut self, subscription: Subscription) {
        self._visibility = Some(subscription);
    }

    fn select_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.notify();
    }

    fn send(&mut self, command: Command, note: Option<&str>, cx: &mut Context<Self>) {
        self.backend.send(command);
        if let Some(note) = note {
            self.toast(note, cx);
        }
    }

    fn toast(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.toast = Some(message.clone());
        cx.notify();
        let timer = cx.background_executor().timer(Duration::from_secs(3));
        cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                if this.toast.as_deref() == Some(message.as_str()) {
                    this.toast = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn copy_value(&mut self, id: &'static str, value: &str, label: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(value.to_string()));
        self.copied = Some(id);
        self.toast(format!("{label} copied"), cx);
        let timer = cx.background_executor().timer(Duration::from_millis(1500));
        cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                if this.copied == Some(id) {
                    this.copied = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn copy_button(
        &self,
        id: &'static str,
        value: String,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let copied = self.copied == Some(id);
        button_with_icon(
            id,
            Some(if copied { "check" } else { "copy" }),
            if copied { "Copied" } else { "Copy" },
            ButtonKind::Secondary,
        )
        .aria_label(format!("Copy {label}"))
        .on_click(cx.listener(move |this, _, _, cx| this.copy_value(id, &value, label, cx)))
    }

    fn refresh_ad_button(
        &self,
        id: &'static str,
        snap: &Snapshot,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        button_with_icon(
            id,
            Some("refresh"),
            if snap.ad.refreshing {
                "Refreshing…"
            } else {
                "Refresh"
            },
            ButtonKind::Secondary,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.send(Command::RefreshAd, Some("Refreshing ad…"), cx);
        }))
    }

    // -----------------------------------------------------------------------
    // Chrome
    // -----------------------------------------------------------------------

    fn tab_button(&self, tab: Tab, cx: &mut Context<Self>) -> Stateful<Div> {
        let active = self.tab == tab;
        let (id, label, icon_name) = match tab {
            Tab::Home => ("tab-home", "Home", "house"),
            Tab::Clients => ("tab-clients", "Clients", "plug"),
            Tab::Settings => ("tab-settings", "Settings", "settings"),
            Tab::Log => ("tab-log", "Log", "file-text"),
        };
        let tone = if active { C_TEXT } else { C_MUTED };
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(5.))
            .h(px(26.))
            .px(px(8.))
            .rounded(px(6.))
            .cursor_pointer()
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color(tone))
            .when(active, |this| this.bg(color(C_CONTROL)))
            .when(!active, |this| this.hover(|style| style.bg(color(C_CARD))))
            .child(icon(icon_name, 13., tone))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| this.select_tab(tab, cx)))
    }

    fn render_header(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        let (dot, status) = match &snap.server {
            ServerStatus::Running(port) => (C_GREEN, format!("127.0.0.1:{port}")),
            ServerStatus::Starting => (C_WARN, "starting…".to_string()),
            ServerStatus::Error(_) => (C_DANGER, "offline".to_string()),
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap_2()
            .h(px(44.))
            .px(px(10.))
            .border_b_1()
            .border_color(color(C_BORDER))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(2.))
                    .child(self.tab_button(Tab::Home, cx))
                    .child(self.tab_button(Tab::Clients, cx))
                    .child(self.tab_button(Tab::Settings, cx))
                    .child(self.tab_button(Tab::Log, cx)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .min_w(px(0.))
                    .child(div().flex_none().size(px(7.)).rounded_full().bg(color(dot)))
                    .child(
                        div()
                            .font_family(MONO_FONT)
                            .text_size(px(11.))
                            .text_color(color(C_DIM))
                            .truncate()
                            .child(status),
                    ),
            )
    }

    /// Single-line sponsor ticker pinned under every tab. This is the ad impression surface.
    fn sponsor_text(entry: &AccountAd, signed_in: bool) -> String {
        match entry.ad.current.as_ref() {
            Some(ad) => {
                let brand = ad
                    .creative
                    .brand_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|brand| !brand.is_empty())
                    .unwrap_or_else(|| ad.source_label());
                let headline = collapse_whitespace(ad.headline());
                let body = collapse_whitespace(&ad.creative.body);
                let mut parts = vec![format!("{brand} · {headline}")];
                if !body.is_empty() {
                    parts.push(body);
                }
                if ad.click_url().is_some() {
                    let cta = ad.creative.cta.trim();
                    let cta = if cta.is_empty() { "Open" } else { cta };
                    parts.push(format!("▸ {cta}"));
                }
                parts.join("  —  ")
            }
            None if !signed_in => {
                "Sign in to show FreePi ads  ·  Ads keep the router free.".to_string()
            }
            None if entry.ad.refreshing => "Fetching a sponsor…".to_string(),
            None => format!(
                "No sponsor right now  ·  {}",
                entry
                    .ad
                    .last_error
                    .as_deref()
                    .map(collapse_whitespace)
                    .unwrap_or_else(|| "Keep this window visible so impressions count.".to_string())
            ),
        }
    }

    /// One account's sponsor: label row on top, scrolling text below.
    fn sponsor_card(
        &self,
        entry: &AccountAd,
        multi: bool,
        signed_in: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let ad = entry.ad.current.as_ref();
        let accent = ad
            .and_then(|ad| hex_color(&ad.creative.accent))
            .unwrap_or_else(|| color(C_ACCENT));
        let text = Self::sponsor_text(entry, signed_in);

        let ticker = div()
            .w_full()
            .min_w(px(0.))
            .text_size(px(12.))
            .line_height(px(16.))
            .text_color(color(if ad.is_some() { C_TEXT } else { C_MUTED }))
            .line_clamp(5)
            .child(text);

        let mut card = div()
            .id(SharedString::from(format!("sponsor-{}", entry.id)))
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .gap(px(4.))
            .px(px(8.))
            .py(px(6.))
            .rounded(px(7.))
            .bg(color(C_CARD))
            .border_1()
            .border_color(color(C_BORDER_SUBTLE))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_none()
                            .w(px(3.))
                            .h(px(12.))
                            .rounded_full()
                            .bg(accent),
                    )
                    .when_some(entry.ad.icon.clone(), |this, icon| {
                        this.child(
                            img(icon)
                                .flex_none()
                                .size(px(14.))
                                .rounded(px(3.))
                                .object_fit(ObjectFit::Cover)
                                .with_fallback(|| div().into_any_element()),
                        )
                    })
                    .child(pill("Sponsored", C_ACCENT))
                    .when(multi, |this| {
                        this.child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(11.5))
                                .text_color(color(C_MUTED))
                                .child(entry.label.clone()),
                        )
                    }),
            )
            .child(ticker);
        if let Some(url) = ad.and_then(|ad| ad.click_url()).map(str::to_string) {
            card = card
                .cursor_pointer()
                .on_click(cx.listener(move |_this, _, _, cx| open_url(cx, &url)));
        } else if !signed_in {
            card = card
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.select_tab(Tab::Home, cx)));
        }
        card
    }

    /// Sponsor panel on the right: one card per account, stacked.
    fn render_sponsor(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        let signed_in = snap.token_source.is_signed_in() || !snap.accounts.is_empty();
        let mut entries = snap.ads.clone();
        if entries.is_empty() && !snap.accounts.is_empty() {
            // Every account is switched off: nothing to sponsor.
        } else if entries.is_empty() {
            entries.push(AccountAd {
                id: "none".into(),
                label: String::new(),
                ad: snap.ad.clone(),
            });
        }
        let multi = entries.len() > 1;

        let refresh_button = icon_button("sponsor-refresh", "refresh", ButtonKind::Secondary)
            .aria_label("Refresh ads")
            .on_click(cx.listener(|this, _, _, cx| {
                this.send(Command::RefreshAd, Some("Refreshing ads…"), cx);
            }));

        let mut cards = div()
            .id("sponsor-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .gap(px(8.))
            .overflow_y_scroll();
        if entries.is_empty() {
            cards = cards.child(caption(
                "Every account is switched off, so no sponsors are shown.",
            ));
        }
        for entry in &entries {
            cards = cards.child(
                div()
                    .flex()
                    .flex_none()
                    .child(self.sponsor_card(entry, multi, signed_in, cx)),
            );
        }

        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(250.))
            .h_full()
            .gap(px(8.))
            .px(px(10.))
            .py(px(10.))
            .border_l_1()
            .border_color(color(C_BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(color(C_DIM))
                            .child("Sponsors"),
                    )
                    .child(refresh_button),
            )
            .child(cards)
    }

    // -----------------------------------------------------------------------
    // Home: account + connect
    // -----------------------------------------------------------------------

    fn consent_rows(&self, button_label: &'static str, cx: &mut Context<Self>) -> Vec<Div> {
        vec![
            div()
                .flex()
                .flex_col()
                .gap_1()
                .px(px(12.))
                .py(px(10.))
                .text_size(px(12.))
                .line_height(px(17.))
                .text_color(color(C_MUTED))
                .children(
                    CONSENT_TEXT
                        .lines()
                        .map(|line| div().child(line.to_string())),
                ),
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .px(px(12.))
                .py(px(8.))
                .child(
                    button("account-signin", button_label, ButtonKind::Primary).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.send(Command::BeginLogin, Some("Opening FreePi sign-in…"), cx);
                        }),
                    ),
                )
                .child(
                    button("account-terms", "Terms", ButtonKind::Secondary).on_click(
                        cx.listener(|_this, _, _, cx| open_url(cx, "https://freepi.ai/terms")),
                    ),
                )
                .child(
                    button("account-privacy", "Privacy", ButtonKind::Secondary).on_click(
                        cx.listener(|_this, _, _, cx| open_url(cx, "https://freepi.ai/privacy")),
                    ),
                ),
        ]
    }

    fn login_group(&self, login: &LoginState, cx: &mut Context<Self>) -> Div {
        let is_web = login.method == LoginMethod::WebConnect;
        let has_code = !login.user_code.trim().is_empty();
        let waiting = login.waiting;
        let mut rows = Vec::new();

        if has_code {
            let code = login.user_code.clone();
            let status = if waiting && is_web {
                "Check that freepi.ai shows this code, then click Connect. Waiting for approval…"
            } else if waiting {
                "Enter this code on GitHub. Waiting for approval…"
            } else {
                "This code is no longer being polled."
            };
            let copy_label = if is_web {
                "Confirmation code"
            } else {
                "Sign-in code"
            };
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px(px(12.))
                    .py(px(10.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_1()
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_size(px(22.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(color(C_ACCENT))
                                    .child(code.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(color(C_MUTED))
                                    .child(status),
                            ),
                    )
                    .child(self.copy_button("login-copy-code", code, copy_label, cx)),
            );
        } else if waiting {
            let (title, subtitle) = if is_web {
                (
                    "Starting FreePi sign-in…",
                    "Opening freepi.ai in your browser (GitHub, Google, or email).",
                )
            } else {
                (
                    "Requesting a sign-in code…",
                    "Opening GitHub in your browser.",
                )
            };
            rows.push(row(title, Some(subtitle.to_string())));
        }

        if let Some(error) = &login.error {
            rows.push(notice(error.clone(), C_DANGER));
        }

        let browser_ok = safe_browser_url(&login.browser_url).is_some();
        let mut actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px(px(12.))
            .py(px(8.));
        if waiting {
            if browser_ok {
                let url = login.browser_url.clone();
                let open_label = if is_web { "Open FreePi" } else { "Open GitHub" };
                actions = actions.child(
                    button("login-open-browser", open_label, ButtonKind::Primary)
                        .on_click(cx.listener(move |_this, _, _, cx| open_url(cx, &url))),
                );
            }
            if is_web {
                actions = actions.child(
                    button("login-use-device", "Use GitHub code", ButtonKind::Secondary).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.send(
                                Command::BeginDeviceLogin,
                                Some("Switching to GitHub device sign-in…"),
                                cx,
                            );
                        }),
                    ),
                );
            }
            actions = actions.child(
                button("login-cancel", "Cancel", ButtonKind::Secondary).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.send(Command::CancelLogin, Some("Sign-in cancelled"), cx);
                    },
                )),
            );
        } else {
            let retry_cmd = if is_web {
                Command::BeginLogin
            } else {
                Command::BeginDeviceLogin
            };
            let retry_status = if is_web {
                "Opening FreePi sign-in…"
            } else {
                "Opening GitHub sign-in…"
            };
            actions = actions.child(
                button("login-retry", "Try again", ButtonKind::Primary).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.send(retry_cmd.clone(), Some(retry_status), cx);
                    },
                )),
            );
            if is_web {
                actions = actions.child(
                    button("login-use-device", "Use GitHub code", ButtonKind::Secondary).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.send(
                                Command::BeginDeviceLogin,
                                Some("Opening GitHub sign-in…"),
                                cx,
                            );
                        }),
                    ),
                );
            }
            actions = actions.child(
                button("login-dismiss", "Dismiss", ButtonKind::Secondary).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.send(Command::CancelLogin, Some("Sign-in dismissed"), cx);
                    },
                )),
            );
        }
        rows.push(actions);

        let hint = login
            .expires_in
            .filter(|_| waiting)
            .map(|secs| format!("valid ~{} min", secs.div_ceil(60)));
        let title = if is_web {
            "Sign in to FreePi"
        } else {
            "Sign in with GitHub"
        };
        group(title, hint, rows)
    }

    fn account_actions(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px(px(12.))
            .py(px(8.))
            .child(
                button("account-refresh", "Refresh", ButtonKind::Secondary).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.send(Command::RefreshAccount, Some("Refreshing account…"), cx);
                    },
                )),
            )
            .child(
                button("account-signout", "Sign out", ButtonKind::Danger).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.send(Command::SignOut, Some("Signing out of FreePi…"), cx);
                    },
                )),
            )
    }

    /// The selected view, falling back to the pool when its account is gone.
    pub(crate) fn current_view(&self, snap: &Snapshot, allow_separate: bool) -> AccountView {
        match &self.view {
            AccountView::Account(id) if snap.accounts.iter().any(|a| &a.id == id) => {
                self.view.clone()
            }
            AccountView::Separate if allow_separate && snap.accounts.len() > 1 => {
                AccountView::Separate
            }
            _ => AccountView::Pool,
        }
    }

    /// Endpoints the selected view stands for.
    pub(crate) fn targets(&self, snap: &Snapshot, allow_separate: bool) -> Vec<Target> {
        let account = |id: &str| {
            snap.accounts
                .iter()
                .find(|a| a.id == id)
                .map(|a| Target::account(&a.id, &a.label))
        };
        match self.current_view(snap, allow_separate) {
            AccountView::Pool => vec![Target::pool()],
            AccountView::Account(id) => account(&id).into_iter().collect(),
            AccountView::Separate => std::iter::once(Target::pool())
                .chain(snap.accounts.iter().filter_map(|a| account(&a.id)))
                .collect(),
        }
    }

    pub(crate) fn render_view_picker(
        &self,
        snap: &Snapshot,
        allow_separate: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let current = self.current_view(snap, allow_separate);
        let mut chips = div().flex().flex_wrap().items_center().gap(px(6.));
        chips = chips.child(
            chip(
                "view-pool",
                format!("All accounts · {}", snap.accounts.len().max(1)),
                current == AccountView::Pool,
                C_MUTED,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.view = AccountView::Pool;
                cx.notify();
            })),
        );
        for account in &snap.accounts {
            let id = account.id.clone();
            let tone = match account.health {
                AccountHealth::Cooling(_) => C_WARN,
                AccountHealth::Rejected(_) => C_DANGER,
                _ => C_MUTED,
            };
            chips = chips.child(
                chip(
                    SharedString::from(format!("view-{}", account.id)),
                    account.label.clone(),
                    current == AccountView::Account(account.id.clone()),
                    tone,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.view = AccountView::Account(id.clone());
                    cx.notify();
                })),
            );
        }
        if allow_separate && snap.accounts.len() > 1 {
            chips = chips.child(
                chip(
                    "view-separate",
                    "One provider per account",
                    current == AccountView::Separate,
                    C_MUTED,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.view = AccountView::Separate;
                    cx.notify();
                })),
            );
        }
        chips
    }

    fn render_account(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        if let Some(login) = &snap.login {
            return self.login_group(login, cx);
        }

        let source = snap.token_source;
        if !source.is_signed_in() {
            let note = if snap.signed_out {
                "Signed out. FREEPI_TOKEN and the FreePi CLI sign-in stay paused until you sign in here."
            } else {
                "Also picks up FREEPI_TOKEN or an existing FreePi CLI sign-in."
            };
            let mut rows = Vec::new();
            if let Some(error) = &snap.account_error {
                rows.push(notice(error.clone(), C_DANGER));
            }
            rows.extend(self.consent_rows("Agree & sign in", cx));
            return group("Account", None, rows).child(caption(note));
        }

        let mut rows = Vec::new();
        if let Some(account) = &snap.account {
            rows.extend(account_info_rows(account, source.label()));
        } else if snap.account_error.is_none() {
            rows.push(row("Loading account…", Some(source.label().to_string())));
        }
        if let Some(error) = &snap.account_error {
            rows.push(notice(error.clone(), C_DANGER));
        }
        rows.push(self.account_actions(cx));

        let mut section = group("Account", None, rows);
        if snap.account_error.is_some() {
            let label = if source == TokenSource::App {
                "Agree & sign in again"
            } else {
                "Agree & sign in"
            };
            section = section.child(div().h(px(12.))).child(group(
                "Sign in again",
                None,
                self.consent_rows(label, cx),
            ));
        } else if source != TokenSource::App {
            section = section.child(caption(format!(
                "Using {}. Read in place, never copied into the app config.",
                source.label()
            )));
        }
        section.child(caption(
            "Sign out revokes every FreePi session for this account, on all devices.",
        ))
    }

    fn render_connect(
        &self,
        snap: &Snapshot,
        path: &str,
        title: &str,
        show_key: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let base = format!("http://127.0.0.1:{}{path}", snap.port);
        let openai_base = format!("{base}/v1");
        let key = snap.api_key.clone();

        let mut rows = Vec::new();
        if let ServerStatus::Error(error) = &snap.server {
            rows.push(notice(format!("Router is offline: {error}"), C_DANGER));
        }
        rows.push(
            value_row("OpenAI base URL", &openai_base).child(self.copy_button(
                "copy-openai-base",
                openai_base.clone(),
                "OpenAI base URL",
                cx,
            )),
        );
        rows.push(
            value_row("Anthropic base URL", &base).child(self.copy_button(
                "copy-anthropic-base",
                base.clone(),
                "Anthropic base URL",
                cx,
            )),
        );
        if show_key {
            rows.push(value_row("API key", &key).child(self.copy_button(
                "copy-api-key",
                key.clone(),
                "API key",
                cx,
            )));
        }
        rows.push(
            row(
                "Client setup",
                Some("Config for Claude Code, Pi and Oh My Pi.".to_string()),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .child(icon("claude", 14., C_CLAUDE))
                    .child(icon("pi", 14., C_MUTED))
                    .child(icon("omp", 14., C_MUTED)),
            )
            .child(
                button_with_icon(
                    "home-open-clients",
                    Some("plug"),
                    "Set up",
                    ButtonKind::Secondary,
                )
                .on_click(cx.listener(|this, _, _, cx| this.select_tab(Tab::Clients, cx))),
            ),
        );

        let stats = &snap.stats;
        group(
            title,
            Some(format!(
                "{} requests · {} errors",
                stats.total, stats.errors
            )),
            rows,
        )
        .child(caption(
            "Clients use this local key; your FreePi sign-in never leaves the app.",
        ))
    }

    fn render_home_body(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        // Nobody signed in yet, or a sign-in is running: the sign-in flow.
        if snap.accounts.is_empty() || snap.login.is_some() && snap.accounts.len() < 2 {
            return div()
                .flex()
                .flex_col()
                .gap_5()
                .child(self.render_account(snap, cx))
                .child(self.render_connect(snap, "", "Connect", true, cx));
        }
        let view = self.current_view(snap, false);
        let mut page = div()
            .flex()
            .flex_col()
            .gap_5()
            .child(self.render_view_picker(snap, false, cx));
        if let Some(login) = &snap.login {
            page = page.child(self.login_group(login, cx));
        }
        match view {
            AccountView::Account(id) => {
                let label = snap
                    .accounts
                    .iter()
                    .find(|a| a.id == id)
                    .map(|a| a.label.clone())
                    .unwrap_or_default();
                page =
                    page.child(self.render_one_account(snap, &id, cx))
                        .child(self.render_connect(
                            snap,
                            &format!("/a/{id}"),
                            &format!("Connect · {label}"),
                            false,
                            cx,
                        ));
            }
            _ => {
                page = page
                    .child(self.render_all_accounts(snap, cx))
                    .child(self.render_connect(snap, "", "Connect · all accounts", false, cx))
                    .child(caption(
                        "This URL uses every account: it keeps the one that last worked and moves to the next on 429 or 401. Pick an account above for a URL that only ever uses that account.",
                    ));
            }
        }
        let key = snap.api_key.clone();
        page.child(
            group(
                "API key",
                Some("same for every account".to_string()),
                vec![value_row("Local API key", &key).child(self.copy_button(
                    "copy-api-key",
                    key.clone(),
                    "API key",
                    cx,
                ))],
            )
            .child(caption(
                "One key for the whole router. The URL decides which account is used.",
            )),
        )
    }

    fn health_pill(health: &AccountHealth) -> Div {
        match health {
            AccountHealth::Disabled => pill("Disabled", C_DIM),
            AccountHealth::Active => pill("In use", C_GREEN),
            AccountHealth::Ready => pill("Ready", C_MUTED),
            AccountHealth::Cooling(left) => pill(
                format!("Resting {}", format_interval(left.as_secs().max(1))),
                C_WARN,
            ),
            AccountHealth::Rejected(left) if left.is_zero() => pill("Unusable", C_DANGER),
            AccountHealth::Rejected(left) => pill(
                format!("Rejected {}", format_interval(left.as_secs().max(1))),
                C_DANGER,
            ),
        }
    }

    fn info_for<'a>(snap: &'a Snapshot, id: &str) -> Option<&'a AccountInfo> {
        snap.infos
            .iter()
            .find(|(known, _)| known == id)
            .map(|(_, info)| info)
    }

    fn auto_switch_row(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        row(
            "Auto switch",
            Some("On a 429 or 401, retry the request on the next account.".to_string()),
        )
        .child(
            switch("auto-switch", snap.auto_switch).on_click(cx.listener(|this, _, _, cx| {
                this.send(Command::ToggleAutoSwitch, None, cx);
            })),
        )
    }

    /// Overview of the whole pool: one row per account, click to open it.
    fn render_all_accounts(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        let mut rows: Vec<Div> = Vec::new();
        for account in &snap.accounts {
            let credits = match Self::info_for(snap, &account.id) {
                Some(info) => format!("{} free left", money(info.remaining_usd)),
                None => "Loading…".to_string(),
            };
            let open_id = account.id.clone();
            let toggle_id = account.id.clone();
            let primary_id = account.id.clone();
            let use_id = account.id.clone();
            let is_primary = snap.preferred_account.as_deref() == Some(account.id.as_str());
            let info = row(
                account.label.clone(),
                Some(format!(
                    "{credits} · {} request(s) · {} switch(es) away",
                    account.requests, account.failovers
                )),
            );
            let open = div()
                .id(SharedString::from(format!("open-{}", account.id)))
                .flex_1()
                .min_w(px(0.))
                .cursor_pointer()
                .hover(|style| style.bg(color(C_CONTROL)))
                .child(info)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.view = AccountView::Account(open_id.clone());
                    cx.notify();
                }));
            let mut actions = div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .pr(px(10.))
                .child(Self::health_pill(&account.health));
            if account.health == AccountHealth::Ready {
                actions = actions.child(
                    button(
                        SharedString::from(format!("use-now-{}", account.id)),
                        "Use now",
                        ButtonKind::Secondary,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send(
                            Command::UseAccount(use_id.clone()),
                            Some("Switched account"),
                            cx,
                        );
                    })),
                );
            }
            if is_primary {
                actions = actions.child(pill("Primary", C_ACCENT));
            } else if account.enabled {
                actions = actions.child(
                    button(
                        SharedString::from(format!("make-primary-{}", account.id)),
                        "Make primary",
                        ButtonKind::Secondary,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send(
                            Command::MakePrimary(primary_id.clone()),
                            Some("Primary account changed"),
                            cx,
                        );
                    })),
                );
            }
            actions = actions.child(
                switch(
                    SharedString::from(format!("quick-toggle-{}", account.id)),
                    account.enabled,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.send(Command::ToggleAccount(toggle_id.clone()), None, cx);
                })),
            );
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .w_full()
                    .child(open)
                    .child(actions),
            );
        }
        rows.push(self.auto_switch_row(snap, cx));
        group(
            "Accounts",
            Some(format!("{} in the pool", snap.accounts.len())),
            rows,
        )
    }

    /// One account: plan, credits, state and the actions that apply to it.
    fn render_one_account(&self, snap: &Snapshot, id: &str, cx: &mut Context<Self>) -> Div {
        if id == config::PRIMARY_ACCOUNT_ID {
            return self.render_account(snap, cx);
        }
        let Some(status) = snap.accounts.iter().find(|a| a.id == id) else {
            return div();
        };
        let mut rows: Vec<Div> = Vec::new();
        match Self::info_for(snap, id) {
            Some(info) => rows.extend(account_info_rows(info, "Extra account")),
            None => rows.push(row("Loading account…", Some(status.detail.clone()))),
        }
        let mut about = format!(
            "{} request(s) · {} switch(es) away",
            status.requests, status.failovers
        );
        if let Some(error) = &status.last_error {
            about.push_str(&format!(" · last: {error}"));
        }
        rows.push(row("Status", Some(about)).child(Self::health_pill(&status.health)));
        let toggle_id = id.to_string();
        let remove_id = id.to_string();
        rows.push(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px(px(12.))
                .py(px(8.))
                .child(
                    switch("one-account-toggle", status.enabled).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.send(Command::ToggleAccount(toggle_id.clone()), None, cx);
                        },
                    )),
                )
                .child(
                    button("one-account-remove", "Remove", ButtonKind::Danger).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.view = AccountView::Pool;
                            this.send(
                                Command::RemoveAccount(remove_id.clone()),
                                Some("Account removed"),
                                cx,
                            );
                        }),
                    ),
                ),
        );
        group(&status.label, None, rows)
    }

    fn render_home(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_5()
            .when_some(snap.credit_pause.clone(), |this, pause| {
                this.child(group(
                    "Credit guard paused",
                    None,
                    vec![
                        notice(pause.reason, C_WARN),
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px(px(12.))
                            .py(px(8.))
                            .child(
                                button(
                                    "home-resume-credit-guard",
                                    "Resume router",
                                    ButtonKind::Primary,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.send(
                                            Command::ResumeCreditGuard,
                                            Some("Router resumed"),
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ],
                ))
            })
            .child(self.render_home_body(snap, cx))
    }

    // -----------------------------------------------------------------------
    // Settings
    // -----------------------------------------------------------------------

    fn apply_port(&mut self, cx: &mut Context<Self>) {
        let raw = self.port_input.read(cx).value();
        match raw.trim().parse::<u16>() {
            Ok(port) if (1024..=65535).contains(&port) => {
                self.send(Command::SetPort(port), Some("Restarting the router…"), cx);
            }
            _ => self.toast("Enter a port between 1024 and 65535", cx),
        }
    }

    fn apply_base_url(&mut self, cx: &mut Context<Self>) {
        let raw = self.base_url_input.read(cx).value();
        let trimmed = raw.trim().trim_end_matches('/');
        let valid = reqwest::Url::parse(trimmed).ok().is_some_and(|parsed| {
            matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
        });
        if valid {
            self.send(
                Command::SetBaseUrl(trimmed.to_string()),
                Some("Switching the FreePi server…"),
                cx,
            );
        } else {
            self.toast("Enter a valid http(s) server URL", cx);
        }
    }

    fn apply_add_account(&mut self, cx: &mut Context<Self>) {
        let token = self.account_token_input.read(cx).value();
        if token.trim().is_empty() {
            self.toast("Paste a FreePi token first", cx);
            return;
        }
        self.account_token_input
            .update(cx, |input, cx| input.set_value("", cx));
        self.send(
            Command::AddAccount {
                label: String::new(),
                token,
            },
            Some("Adding account…"),
            cx,
        );
    }

    fn apply_webhook(&mut self, cx: &mut Context<Self>) {
        let raw = self.webhook_input.read(cx).value();
        match config::validate_discord_webhook(&raw) {
            Ok(url) => {
                let msg = if url.is_empty() {
                    "Discord webhook cleared"
                } else {
                    "Discord webhook saved"
                };
                self.send(Command::SetDiscordWebhook(url), Some(msg), cx);
            }
            Err(error) => self.toast(error, cx),
        }
    }

    /// Accounts in the failover pool and the extra ports. Read-only: both lists
    /// are edited in the config file and picked up while the app runs.
    fn render_pool(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        let mut rows: Vec<Div> = Vec::new();
        if let Some(login) = &snap.login {
            rows.push(self.login_group(login, cx));
        }
        if let Some(message) = &snap.pool_notice {
            rows.push(notice(message.clone(), C_WARN));
        }
        for account in &snap.accounts {
            let (label, tone) = match &account.health {
                AccountHealth::Disabled => ("Disabled".to_string(), C_DIM),
                AccountHealth::Active => ("In use".to_string(), C_GREEN),
                AccountHealth::Ready => ("Ready".to_string(), C_MUTED),
                AccountHealth::Cooling(left) => (
                    format!("Resting {}", format_interval(left.as_secs().max(1))),
                    C_WARN,
                ),
                AccountHealth::Rejected(left) if left.is_zero() => {
                    ("Unusable".to_string(), C_DANGER)
                }
                AccountHealth::Rejected(left) => (
                    format!("Rejected {}", format_interval(left.as_secs().max(1))),
                    C_DANGER,
                ),
            };
            let mut about = format!(
                "{} · id {} · {} request(s) · {} switch(es) away",
                account.detail, account.id, account.requests, account.failovers
            );
            if let Some(error) = &account.last_error {
                about.push_str(&format!(" · last: {error}"));
            }
            let mut line = row(account.label.clone(), Some(about)).child(pill(label, tone));
            {
                let toggle_id = account.id.clone();
                let remove_id = account.id.clone();
                line = line
                    .child(
                        switch(
                            SharedString::from(format!("account-toggle-{}", account.id)),
                            account.enabled,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.send(Command::ToggleAccount(toggle_id.clone()), None, cx);
                        })),
                    )
                    .when(account.removable, |this| {
                        this.child(
                            button(
                                SharedString::from(format!("account-remove-{}", account.id)),
                                "Remove",
                                ButtonKind::Danger,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.send(
                                        Command::RemoveAccount(remove_id.clone()),
                                        Some("Account removed"),
                                        cx,
                                    );
                                },
                            )),
                        )
                    });
            }
            rows.push(line);
        }
        if rows.is_empty() {
            rows.push(notice("No account is signed in yet.", C_MUTED));
        }
        for listener in &snap.listeners {
            let target = match &listener.account {
                Some(id) => format!("Pinned to {id}, never switches"),
                None => "Account pool with failover".to_string(),
            };
            let (label, tone) = match &listener.error {
                Some(_) => ("Offline", C_DANGER),
                None => ("Listening", C_GREEN),
            };
            rows.push(
                row(
                    format!("Port {}", listener.port),
                    Some(listener.error.clone().unwrap_or(target)),
                )
                .child(pill(label, tone)),
            );
        }
        rows.push(self.auto_switch_row(snap, cx));
        rows.push(row(
            "Add account",
            Some(
                "Sign in with the browser or paste a token. Named after its FreePi username."
                    .to_string(),
            ),
        ));
        rows.push(
            div()
                .flex()
                .items_center()
                .gap_2()
                .w_full()
                .px(px(12.))
                .py(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .child(self.account_token_input.clone()),
                )
                .child(
                    button("account-add", "Add", ButtonKind::Primary)
                        .on_click(cx.listener(|this, _, _, cx| this.apply_add_account(cx))),
                ),
        );
        rows.push(
            div()
                .flex()
                .items_center()
                .gap_3()
                .w_full()
                .px(px(12.))
                .py(px(10.))
                .child(
                    button_with_icon(
                        "account-add-browser",
                        Some("external-link"),
                        "Sign in with FreePi",
                        ButtonKind::Secondary,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.send(
                            Command::BeginAddAccountLogin,
                            Some("Opening FreePi sign-in…"),
                            cx,
                        );
                    })),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(color(C_MUTED))
                        .child("Opens freepi.ai in your browser."),
                ),
        );
        group(
            "Accounts & ports",
            Some(format!("{} account(s)", snap.accounts.len())),
            rows,
        )
        .child(caption(
            "The main port uses the whole pool: it keeps the account that last worked and moves to the next one when FreePi answers 429 or 401. Extra ports (\"listeners\") are set in the config file and apply within seconds.",
        ))
    }

    fn render_settings(&self, snap: &Snapshot, cx: &mut Context<Self>) -> Div {
        let signed_in = snap.token_source.is_signed_in();

        let router = group(
            "Router",
            None,
            vec![
                row(
                    "Local port",
                    Some("Saves and restarts the router.".to_string()),
                )
                .child(div().w(px(76.)).flex_none().child(self.port_input.clone()))
                .child(
                    button("settings-apply-port", "Apply", ButtonKind::Secondary)
                        .on_click(cx.listener(|this, _, _, cx| this.apply_port(cx))),
                ),
                row(
                    "API key",
                    Some("Regenerating disconnects clients using the old key.".to_string()),
                )
                .child(
                    button("settings-regenerate-key", "Regenerate", ButtonKind::Danger).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.send(
                                Command::RegenerateApiKey,
                                Some("New API key — update your clients"),
                                cx,
                            );
                        }),
                    ),
                ),
            ],
        );

        let accounts = self.render_pool(snap, cx);

        let mut ad_rows = vec![
            row(
                "Auto-refresh",
                Some(
                    "Only while this window is visible. Also answers 403 ads_required.".to_string(),
                ),
            )
            .child(
                switch("settings-auto-ad", snap.auto_ad).on_click(
                    cx.listener(|this, _, _, cx| this.send(Command::ToggleAutoAd, None, cx)),
                ),
            ),
            row("Interval", None).child(
                button(
                    "settings-interval",
                    format_interval(snap.ad_refresh_secs),
                    ButtonKind::Secondary,
                )
                .aria_label("Change ad refresh interval")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.send(Command::CycleAdRefresh, None, cx);
                })),
            ),
        ];
        let stats_line = format!(
            "Last {} · {} impressions",
            relative_time(snap.ad.last_updated),
            snap.ad.impression_count
        );
        ad_rows.push(if signed_in {
            row("Refresh now", Some(stats_line)).child(self.refresh_ad_button(
                "settings-refresh-ad",
                snap,
                cx,
            ))
        } else {
            row("Refresh now", Some("Sign in on Home first.".to_string()))
        });
        if let Some(error) = &snap.ad.last_error {
            ad_rows.push(notice(error.clone(), C_DANGER));
        }
        if let Some(error) = &snap.ad.last_impression_error {
            ad_rows.push(notice(format!("Impression not recorded: {error}"), C_WARN));
        }
        let ads = group("Ads", None, ad_rows);

        let has_webhook = !snap.discord_webhook_url.trim().is_empty();
        let mut guard_rows = vec![
            row(
                "Pause on credit drop",
                Some(
                    "Checks /me after completions and stops forwarding if credits drop."
                        .to_string(),
                ),
            )
            .child(
                switch("settings-credit-guard", snap.pause_on_credit_drop).on_click(cx.listener(
                    |this, _, _, cx| this.send(Command::TogglePauseOnCreditDrop, None, cx),
                )),
            ),
            div()
                .flex()
                .items_center()
                .gap_2()
                .px(px(12.))
                .py(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .child(self.webhook_input.clone()),
                )
                .child(
                    button("settings-apply-webhook", "Save", ButtonKind::Secondary)
                        .on_click(cx.listener(|this, _, _, cx| this.apply_webhook(cx))),
                )
                .when(has_webhook, |this| {
                    this.child(
                        button("settings-test-webhook", "Test", ButtonKind::Secondary).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.send(
                                    Command::TestDiscordWebhook,
                                    Some("Sending Discord test…"),
                                    cx,
                                );
                            }),
                        ),
                    )
                }),
        ];
        if let Some(pause) = &snap.credit_pause {
            guard_rows.push(notice(pause.reason.clone(), C_WARN));
            guard_rows.push(
                div().flex().items_center().px(px(12.)).py(px(8.)).child(
                    button(
                        "settings-resume-credit-guard",
                        "Resume router",
                        ButtonKind::Primary,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.send(Command::ResumeCreditGuard, Some("Router resumed"), cx);
                    })),
                ),
            );
        }
        let credit_guard = group("Credit guard", None, guard_rows).child(caption(
            "Discord webhook URL is stored locally (0600) and never logged. Clear and Save to remove.",
        ));

        let server = group(
            "FreePi server",
            None,
            vec![
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px(px(12.))
                    .py(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(self.base_url_input.clone()),
                    )
                    .child(
                        button("settings-apply-server", "Apply", ButtonKind::Secondary)
                            .on_click(cx.listener(|this, _, _, cx| this.apply_base_url(cx))),
                    ),
            ],
        )
        .child(caption(
            "Switching servers reloads models and may require signing in again.",
        ));

        let mut model_rows = vec![
            row(
                "Catalog",
                Some(
                    snap.models_error
                        .clone()
                        .unwrap_or_else(|| "Use any id as the model name.".to_string()),
                ),
            )
            .child(
                button("settings-refresh-models", "Refresh", ButtonKind::Secondary).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.send(Command::RefreshModels, Some("Refreshing models…"), cx);
                    }),
                ),
            ),
        ];
        model_rows.extend(snap.models.iter().map(model_row));
        let models = group("Models", Some(snap.models.len().to_string()), model_rows).child(caption(
            "Unlimited: uses daily credits, then keeps working on spare capacity · Free (daily): stops when daily credits run out · Premium: bought credits.",
        ));

        let config_path = snap.config_path.clone();
        let about = group(
            "About",
            None,
            vec![
                row(
                    format!("Freepi Router {}", snap.version),
                    Some(format!("Sign-in: {}", snap.token_source.label())),
                ),
                value_row("Config file", &config_path).child(self.copy_button(
                    "copy-config-path",
                    config_path.clone(),
                    "Config path",
                    cx,
                )),
            ],
        )
        .child(caption(
            "Real prompts are never logged or shared; chat forwards x-ad-context: none and ad fetches use generic rotating developer topics.",
        ));

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(router)
            .child(accounts)
            .child(ads)
            .child(credit_guard)
            .child(server)
            .child(models)
            .child(about)
    }

    // -----------------------------------------------------------------------
    // Log
    // -----------------------------------------------------------------------

    fn render_log(&self, snap: &Snapshot) -> Div {
        let rows: Vec<Div> = if snap.logs.is_empty() {
            vec![row("No activity yet", None)]
        } else {
            snap.logs.iter().rev().map(log_row).collect()
        };
        group(
            "Activity",
            Some(format!("{} entries", snap.logs.len())),
            rows,
        )
    }
}

impl Render for RouterView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.snapshot.clone();
        let page = match self.tab {
            Tab::Home => self.render_home(&snapshot, cx),
            Tab::Clients => self.render_clients(&snapshot, cx),
            Tab::Settings => self.render_settings(&snapshot, cx),
            Tab::Log => self.render_log(&snapshot),
        };
        let scroll_id = SharedString::from(format!("scroll-{:?}", self.tab));
        // Clicking anywhere outside the open model picker closes it.
        let backdrop = (self.tab == Tab::Clients)
            .then(|| self.picker_backdrop(cx))
            .flatten();
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(color(C_CANVAS))
            .text_color(color(C_TEXT))
            .child(self.render_header(&snapshot, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(px(0.))
                    .child(
                        div()
                            .id(scroll_id)
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .overflow_y_scroll()
                            .px(px(14.))
                            .py(px(14.))
                            .child(page),
                    )
                    .child(self.render_sponsor(&snapshot, cx)),
            )
            .children(backdrop)
            .when_some(self.toast.clone(), |this, message| {
                this.child(
                    div()
                        .absolute()
                        .top(px(52.))
                        .right(px(14.))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(color(C_CONTROL))
                        .border_1()
                        .border_color(color(C_BORDER))
                        .text_size(px(12.5))
                        .text_color(color(C_TEXT))
                        .child(message),
                )
            })
    }
}
