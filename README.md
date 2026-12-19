# Freepi Router

Freepi Router is a small desktop app that turns your FreePi account into a local API.
It serves OpenAI- and Anthropic-compatible endpoints on `127.0.0.1`, so Claude Code, the
OpenAI and Anthropic SDKs, and most chat apps can use FreePi models.
FreePi is free because it shows ads; the app shows them in its window and refreshes them while you work.

The window is built with [GPUI](https://www.gpui.rs), Zed's UI framework.

> This is an independent project. It is not affiliated with FreePi or Zed.
> Using FreePi means accepting FreePi's terms and privacy policy.

## Run

You need Rust 1.89 or newer.

```sh
cargo run --release
```

On first start the app creates `~/.freepi-router/config.json` with a random local API key.
About a second later it loads the model catalog, your account and the first ad.

macOS is the tested platform. Windows and Linux builds should work but are untested.
On macOS the build compiles shaders at runtime, so you don't need the Metal toolchain.

## The window

The window is a wide, short panel. It has four tabs on the left and a sponsor column on the right that stays visible on every tab.

- **Home**: sign in, then pick **All accounts** or one account with the chips at the top. All accounts shows each account's credits and state with quick actions; one account shows its plan and credits and its own base URLs. The API key is shown once, at the bottom.
- **Clients**: ready-to-paste setup for Claude Code, Pi and Oh My Pi, for all accounts or for one account.
- **Settings**: local port, API key, accounts and ports, ad refresh, FreePi server, model catalog, config file.
- **Log**: what the app has been doing, newest first. Prompts are never logged.

The dot in the header is green when the router is listening, yellow while it starts, and red when it is offline.

## Sign in

On **Home**, read the consent text and click **Agree & sign in**.
The app opens `freepi.ai` in your browser (sign in with GitHub, Google, or email) and shows a confirmation code. Check that the page matches the code and click **Connect**.
If browser sign-in is unavailable, the app automatically falls back to a GitHub device code (or click **Use GitHub code**).
The sign-in token is saved in the config file, readable only by you.

If you have not signed in through the app, it also uses `FREEPI_TOKEN` or an existing
[FreePi CLI](https://freepi.ai) sign-in (`~/.free-pi/agent/credentials.json`). It reads those in place and never copies them.

**Sign out** revokes every FreePi session for your account, on all devices.
After you sign out, the app also stops using `FREEPI_TOKEN` and the CLI sign-in until you sign in again in the app.
It does not delete the CLI's credential file.

A sign-in is tied to the server that issued it. The app never sends a token to a different server.

## Connect a client

Copy the values from **Home**. With the default port:

| Client | Base URL |
|---|---|
| OpenAI-compatible | `http://127.0.0.1:8787/v1` |
| Anthropic-compatible | `http://127.0.0.1:8787` |

Use the local API key from the app as the client's API key, not your FreePi token.

### Clients tab

Pick a client, then the account (chips under the client tiles), then optionally its models (the model picker searches as you type, sorted unlimited, free, premium), then copy each step. Snippets contain your current port,
API key and model ids, and only configure the client; you start it yourself.

Models start on **Don't set**: nothing is written for a model until you pick one, so the client keeps its own choice.
A line under the chips says which providers or URL will be written. For Pi and Oh My Pi, **One provider per account**
(from two accounts) writes `freepi` (all accounts) plus one `freepi-<username>` provider per account.
Oh My Pi also has **More roles** (`slow`, `plan`, `task`, `commit`, `tiny`, `memory`, `advisor`, `vision`, `widget`),
each left alone unless set, and each can point at another role with `@default`, `@smol`, `@slow` or `@plan`.

| Client | What you copy | Where it goes |
|---|---|---|
| Claude Code | Shell exports, or the same values as JSON | Your shell, or the `env` block of `~/.claude/settings.json` |
| Pi | Provider with every catalog model, then the default model | `~/.pi/agent/models.json`, `~/.pi/agent/settings.json` |
| Oh My Pi | Provider with every catalog model, then model roles | `~/.omp/agent/models.yml`, `~/.omp/agent/config.yml` |

If a file already exists, merge the `freepi` entry into it rather than replacing it.

For **Pi** and **Oh My Pi**, **Quick install** writes both files for you. It changes only the
`freepi` provider and the model keys, keeps everything else, and saves a copy of each existing file
next to it first (`models.yml.bak-<date>-<time>`). A file it can't parse is left alone and reported.
Restart the client afterwards.
Copy the snippets again after you regenerate the API key.

**Claude Code** can get two models. The main model is the default and backs the `opus` and
`sonnet` aliases; the fast model backs `haiku` and background tasks. Left on **Don't set**, only the
base URL and token are written. With both models picked:

```sh
export ANTHROPIC_BASE_URL='http://127.0.0.1:8787'
export ANTHROPIC_AUTH_TOKEN='<local API key>'
export ANTHROPIC_MODEL='particle'
export ANTHROPIC_DEFAULT_OPUS_MODEL='particle'
export ANTHROPIC_DEFAULT_SONNET_MODEL='particle'
export ANTHROPIC_DEFAULT_HAIKU_MODEL='particle'
```

`ANTHROPIC_AUTH_TOKEN` is sent as a bearer token, so Claude Code doesn't ask you to approve an API key.
Model ids must be FreePi ids from **Settings → Models**, not Claude model names.

**Pi** and **Oh My Pi** use the OpenAI-compatible endpoint (`api: openai-completions`).
Oh My Pi refers to models as `freepi/<model id>`; its `smol` role gets the fast model.

**Codex** isn't supported yet. Current Codex releases only speak the OpenAI Responses API
(`/v1/responses`), which the router doesn't serve.

### OpenAI-compatible

```sh
export OPENAI_BASE_URL="http://127.0.0.1:8787/v1"
export OPENAI_API_KEY="<local API key>"

curl "$OPENAI_BASE_URL/chat/completions" \
  -H "Authorization: Bearer $OPENAI_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"particle","messages":[{"role":"user","content":"hello"}]}'
```

### Endpoints

| Method | Path | Notes |
|---|---|---|
| `POST` | `/v1/chat/completions` | OpenAI chat, streaming or JSON. Fields pass through unchanged. |
| `GET` | `/v1/models` | The FreePi model catalog. |
| `POST` | `/v1/messages` | Anthropic messages, streaming SSE or JSON. |
| `POST` | `/v1/messages/count_tokens` | Local estimate; does not call FreePi. |
| `GET` | `/health` | Liveness check. |

Both styles accept `Authorization: Bearer <key>`. The Anthropic endpoints also accept `x-api-key`.

The Anthropic endpoint converts to and from OpenAI chat: text, images, system prompts,
`tools`, `tool_choice`, tool results, `stop_sequences`, streaming (including `input_json_delta`) and usage.

If you regenerate the API key, clients still using the old key get `401` right away.

## Ads

FreePi requires ads for free use. The sponsor column on the right of the window is where they appear.

- Ads refresh every 10 minutes by default. Change the interval or turn auto-refresh off in **Settings → Ads**.
- Auto-refresh also handles FreePi's `403 ads_required`: the app loads an ad and retries the request.
  With auto-refresh off, those requests fail until you click **Refresh**.
- Ads refresh and count only while the window is visible. Hiding or covering it pauses them, so keep it in view while you use the router.
- A burst of `ads_required` responses within 10 seconds triggers one refresh, not one per request.
- "No sponsor right now" means FreePi has no ad to show. It is not a sign-in problem.
- Conversation text is never sent to the ad service. Ad and completion requests carry `x-ad-context: none`.
- Ad images are not drawn yet; the card shows the ad's text.

The router also retries FreePi's `409 concurrent_session` (after resetting the session),
`409 model_at_capacity`, and temporary `502`/`503` errors.

## Settings

Everything you normally change is in the app; you don't need to edit the config file.

- **Local port**: enter a port from 1024 to 65535 and click **Apply**. The router restarts.
- **API key**: **Regenerate** creates a new key.
- **FreePi server**: change it to use a mirror or test server. Models reload, and you may need to sign in again.

The config file is written atomically and is readable only by you on macOS and Linux.

```json
{
  "port": 8787,
  "api_key": "fr-...",
  "auto_ad": true,
  "ad_refresh_secs": 600,
  "base_url": "https://api.freepi.ai",
  "token": "",
  "signed_out": false
}
```

| Field | Meaning |
|---|---|
| `port` | Local router port. |
| `api_key` | Key clients use to reach the router. |
| `auto_ad` | Refresh ads on a timer and answer `403 ads_required` automatically. |
| `ad_refresh_secs` | Refresh interval. The app cycles through 1m, 5m, 10m, 30m and 1h. |
| `base_url` | FreePi server. |
| `token` | Token from signing in through the app. Empty means use `FREEPI_TOKEN` or the CLI sign-in. |
| `token_issuer` | Server that issued `token`. The token is not used with any other server. |
| `signed_out` | Set by **Sign out**. While `true`, `FREEPI_TOKEN` and the CLI sign-in are ignored. |
| `accounts` | Extra accounts: `id` (used in `/a/<id>`), `label`, `token`, `enabled`. |
| `listeners` | Extra ports: `port` and `account` (`null` = the pool, or an account id). |
| `auto_switch` | Retry on the next account after a failover status. On by default; adding an account turns it on. |
| `primary_enabled` | Whether the app/env/CLI sign-in takes part in the pool. |
| `preferred_account` | Account the pool tries first whenever it is not resting. `null` keeps the one that last worked. |
| `failover_statuses` | Upstream statuses that make the pool switch (default `401`, `429`). |
| `failover_cooldown_secs` | Rest after a 429 without `Retry-After` (default 60). |

Environment variables:

| Variable | Effect |
|---|---|
| `FREEPI_ROUTER_DIR` | Config folder (default `~/.freepi-router`). |
| `FREEPI_TOKEN` | FreePi token to use when the app has no sign-in of its own. |
| `FREEPI_CREDENTIALS` | Path to the FreePi CLI's `credentials.json`. |

## Multiple accounts and ports

Besides the primary sign-in, you can add extra FreePi accounts and extra local ports.
Add an account in **Settings → Accounts & ports**: **Sign in with FreePi** opens freepi.ai in your
browser (same code check as the main sign-in), or paste a token and click **Add**. The account is named after its
FreePi username; one that is already in the pool is skipped with a notice. Each account has a switch to turn it
off (it then takes no requests and shows no ad), and extra accounts can be removed.

**Home → All accounts** shows which account is **In use**, with **Use now** (switch to it until it fails) and
**Make primary** (always try it first when it is not resting) per account.

Extra ports are set in `config.json`. You can also edit `config.json` directly: the running app reloads
`accounts`, `listeners`, `auto_switch`, `primary_enabled`, `preferred_account` and the failover settings within a
couple of seconds, no restart needed.

```json
{
  "accounts": [
    { "id": "work", "label": "Work", "token": "<FreePi token>" },
    { "id": "spare", "label": "Spare", "token": "<FreePi token>", "enabled": true }
  ],
  "listeners": [
    { "port": 8788, "account": null },
    { "port": 8789, "account": "work" },
    { "port": 8790, "account": "primary" }
  ],
  "auto_switch": true,
  "primary_enabled": true,
  "preferred_account": null,
  "failover_statuses": [401, 429],
  "failover_cooldown_secs": 60
}
```

- **Accounts**: a token is the `token` from `~/.free-pi/agent/credentials.json` after signing in
  with the FreePi CLI as that account. `id` and `label` are optional. A token issued by another
  FreePi server than `base_url` is never used.
- **Pool (failover)**: the main `port` and any listener with `"account": null` share all
  accounts. The router keeps using the account that last worked. When FreePi answers a status in
  `failover_statuses` (default `401` and `429`), that account rests and the same request is
  retried on the next account, so the client normally never sees the error.
  A `429` rests for its `Retry-After` (or `failover_cooldown_secs`); a `401` rests for an hour.
  When every account is resting, the client gets a `429` with the wait time.
- **Auto switch** (Settings and Home → All accounts) turns the failover on or off. It is on by default and turns itself back on when you add an account. Off means a 429/401 goes straight to the client.
- **One bad request does not bench the pool:** an account only rests after a 429/401 when
  another account got the same request through, or when FreePi sent a `Retry-After`. If every
  account answers 429 without a `Retry-After` (a request FreePi refuses for its own reasons), they
  only rest for 5 seconds.
- **Both accounts failing:** if every account answers 429/401, the client gets one error: the
  429 if any account answered 429 (with its `Retry-After`), otherwise the 401. While all accounts
  rest, the router answers locally without calling FreePi: a 429 with the wait time, or a clear
  "sign in again" 401 when every account was rejected. A burst of parallel requests that hit the
  same limit puts that account to rest once.
- **Pinned ports and `/a/<id>` URLs**: ask for one account (`"primary"` is the app/env/CLI
  sign-in). That account is used first. With Auto switch on, the others are fallbacks when it
  answers 429/401; with Auto switch off it never switches. Several ports run at the same time, so
  different tools can use different accounts at once.
- Every account has its own FreePi session, turn id and ad token. The sponsor column on
  the right shows one card per account, and each account's impression is reported
  only for the ad on screen, so the window has to stay visible for it to count. Credit Guard and
  the account card still follow the primary sign-in only.
- The local API key is the same on every port.

### Two accounts side by side

To run two tools at the same time, each on its own account, point each at that account's URL
instead of the pool:

| Tool | Base URL |
|---|---|
| Account 1 (the app sign-in) | `http://127.0.0.1:8787/a/primary/v1` |
| Account 2 | `http://127.0.0.1:8787/a/<id>/v1` |

For Pi and Oh My Pi, pick **One provider per account** in **Clients**: it writes a `freepi-<username>` provider
for each account, so each tool or role can use its own.

- The main port (`freepi`) is the pool, not "account 1": it uses whichever account is in use, which can be account 2
  after a failover. Use `/a/primary` when you need account 1 specifically.
- FreePi gives each account one completion at a time, so two requests on one account can hit `409 concurrent_session`
  (the router resets the session and retries once). Separate accounts avoid that.
- With **Auto switch** on, an account that answers 429/401 hands its request to the other one, so both tools can end up on
  the same account for a while. Turn **Auto switch** off to keep each tool on its own account; the error then goes
  straight to the tool.

## Security

- The router listens on `127.0.0.1` only. There is no option to expose it to your network.
- Clients use the local API key. Your FreePi token never leaves the app.
- Each FreePi account has its own session for the whole run. Extra account tokens are stored in the config file (owner-only) and sent only to `base_url`.
- The app does not update itself, has no tray icon, and stops when you close the window.

## Limits

- No configurable model mapping. Credit Guard and the account card cover the primary sign-in only.
- Anthropic `thinking` blocks and server-side tools are dropped. Client-defined tools work.
- No OpenAI Responses API (`/v1/responses`), so no Codex. No Gemini or Ollama endpoints.
- In Anthropic streams, `message_start` reports an estimated input token count; the final
  `message_delta` carries real usage when FreePi returns it. A stream that ends early is reported as an SSE `error`.
- If FreePi changes its consent version or sign-in flow, `CONSENT_VERSION` in `src/config.rs` and the flow in `src/auth.rs` need updating.

## Development

GPUI has no true hot reload, so the dev loop rebuilds and restarts the app when you save a file:

```sh
cargo install cargo-watch   # once
cargo watch -x run          # debug build, incremental, restarts on every change
```
