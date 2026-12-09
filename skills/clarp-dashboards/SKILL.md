---
name: clarp-dashboards
description: Create, update, list, or delete custom user dashboards served by the Clarp Host — either dynamic native SwiftUI JSON specs or custom interactive HTML/CSS/JS pages with optional live shell data generators and Host/agent action hooks. Use whenever the user asks to build, change, refresh, wire live data into, or remove a custom dashboard on their phone.
---

# Clarp Custom Dashboards

> **Availability:** These endpoints are available when `GET /server-info`'s `modules` lists `dashboards`.

Build and maintain custom dashboards that render directly in the **Dashboards** tab of the Clarp iOS app, served live by the Clarp Host from `<data_dir>/dashboards/` (no Host restart needed).

Dashboards support two render modes:

1. **Dynamic Native SwiftUI (`kind: "native"`)**: Declarative JSON spec rendered with native Clarp iOS cards, KPI tiles, progress bars, bar charts, status pills, lists, tables, and action buttons. Best for fast, clean, native-feeling status boards, focus panels, and operational overviews.
2. **Custom HTML / CSS / JS (`kind: "html"`)**: Full interactive web view (`WKWebView`) with a live JavaScript bridge (`window.clarpDashboard`) to run Host actions, trigger haptics, refresh data, message agents, or open agent chats. Best for custom visualizations, SVG/Canvas charts, calculators, timelines, and bespoke layouts.

Both modes can be **static** or **live-generated** on every open/refresh via a Host shell `command`, and both can trigger server-side scripts via `action_command`.

---

## Storage, IDs, and Discovery

- **Directory on the Host**: `${CLARP_SHARE_DIR:-$HOME/.local/share/clarp-host}/data/dashboards/` (the Host's `--data` directory + `/dashboards`).
- **Valid dashboard ID**: 1–64 characters, starts with `[a-z0-9]`, contains only lowercase `[a-z0-9_-]` (e.g. `fleet-health`, `daily_focus`, `release-board`). Uppercase characters in routes/filenames are lowercased; invalid IDs return HTTP 400.
- **Dynamic discovery**: Every `GET /dashboards` and `GET /dashboards/{id}` reads disk directly. Changes appear immediately on the phone on next refresh.
- **Supported on-disk layouts**:
  1. `<id>/` directory (**recommended**, and what `PUT /dashboards/{id}` creates): contains `dashboard.json` and/or `index.html`, plus any helper scripts or static assets.
  2. `<id>.json`: single-file manifest or shorthand native SwiftUI spec (if `header`, `sections`, or `blocks` sit at top level, the Host treats it as `kind: "native"`).
  3. `<id>.html`: single-file HTML dashboard (title inferred from `<title>...</title>` or prettified ID).

---

## REST API & Authentication

Clarp injects `CLARP_SERVER_URL` (e.g. `http://127.0.0.1:7690`), `CLARP_HOST_ADDR`, and `CLARP_AUTH_TOKEN` into agent turns:

```bash
CLARP_URL="${CLARP_SERVER_URL:-http://${CLARP_HOST_ADDR:-127.0.0.1:7690}}"
```

### Endpoints

| Method & Path | Purpose |
|---|---|
| `GET /dashboards` | List all dashboards (`{"dashboards": [...], "dir": "..."}`) |
| `GET /dashboards/{id}` | Fetch one dashboard's live payload (runs `command` if configured) |
| `PUT /dashboards/{id}` | Create or replace `<data_dir>/dashboards/<id>/dashboard.json` (and `index.html` if `html` is set); returns the full `GET /dashboards/{id}` payload |
| `DELETE /dashboards/{id}` | Remove `<id>/`, `<id>.html`, and `<id>.json`; returns `{"ok": true, "id": "..."}` |
| `POST /dashboards/{id}/action` | Invoke `action_command` with JSON body `{"action": "<name>", "payload": {...}}` |
| `GET /dashboards/{id}/assets/{*path}` | Serve static files inside `<data_dir>/dashboards/<id>/` (max 10 MB; `.html`, `.css`, `.js`, `.mjs`, `.json`, `.svg`, `.png`, `.jpg`, `.jpeg`, `.webp`, `.gif`, `.woff2`) |

### Bound-privacy note for `GET` reads

- `PUT /dashboards/{id}`, `DELETE /dashboards/{id}`, and `POST /dashboards/{id}/action` work directly with `Authorization: Bearer $CLARP_AUTH_TOKEN`.
- `GET /dashboards`, `GET /dashboards/{id}`, and `GET /dashboards/{id}/assets/*` are owner-only reads when the Host has any agent bound to a separate provider whose words are withheld from your turn, returning HTTP `403` (`bound_conversation`).
- If `GET` returns `403` (or when inspecting/adding local helper scripts on the same Host), read existing dashboards straight from `${CLARP_SHARE_DIR:-$HOME/.local/share/clarp-host}/data/dashboards/` (`dashboard.json`, `index.html`, `<id>.json`, `<id>.html`), and still publish updates via `PUT /dashboards/{id}` (which returns the rendered dashboard JSON in its response body).

### Manifest Fields (`PUT /dashboards/{id}` & `dashboard.json`)

| Field | Type | Notes |
|---|---|---|
| `title` | string | Display title in the dashboard switcher (defaults to HTML `<title>` or prettified ID) |
| `subtitle` | string | Optional short description |
| `icon` | string | SF Symbol name (default `"rectangle.3.group.fill"` for `native`, `"globe"` for `html`) |
| `kind` | `"native"` \| `"html"` | Always send `"native"` or `"html"` in `PUT` (defaults to `"html"` if `html` is set, else `"native"`) |
| `order` | integer | Sort order in the switcher (default `1000`, lower appears first, ties broken by `id`) |
| `refresh_interval_sec` | integer | iOS auto-refresh interval in seconds (`0` = manual refresh only; iOS auto-refreshes when `>= 5`) |
| `spec` | object | Declarative SwiftUI spec (used when `kind == "native"`) |
| `html` | string | HTML source (written by `PUT` to `<id>/index.html` with `html_file: "index.html"`) |
| `command` | string | Optional shell command run via `sh -lc` in `<id>/` on every `GET /dashboards/{id}` (15s timeout, 2 MB stdout cap) |
| `action_command` | string | Optional shell command run via `sh -lc` in `<id>/` on `POST /dashboards/{id}/action` (15s timeout) |

> **Important:** `PUT /dashboards/{id}` replaces the full manifest (`dashboard.json`). Always read the existing dashboard first when editing so you preserve fields you did not intend to change (such as `order`, `icon`, `refresh_interval_sec`, `command`, or `action_command`).

---

## Live Commands & Action Hooks

### Live data generator (`command`)

- Runs on every open, pull-to-refresh, Refresh button tap, or auto-refresh tick.
- Working directory: `<data_dir>/dashboards/<id>/` (or parent directory for single-file dashboards).
- Environment variables injected by Host:
  - `CLARP_DASHBOARD_ID` — dashboard slug
  - `CLARP_DATA_DIR` — Host data directory path
- Output contract:
  - For `kind: "native"`: print a valid `NativeDashboardSpec` JSON object to stdout.
  - For `kind: "html"`: print the complete HTML document to stdout.
- Keep generator commands fast (well under the 15s timeout; ideally < 1s). Place non-trivial scripts in `<data_dir>/dashboards/<id>/generate.py` (or `.sh`) and set `"command": "python3 ./generate.py"`.

### Interactive action hook (`action_command`)

- Invoked by native `actions`/`list` buttons or HTML `window.clarpDashboard.action(actionId, payload)`.
- Environment variables injected by Host:
  - `CLARP_DASHBOARD_ID` — dashboard slug
  - `CLARP_ACTION` — action name string
  - `CLARP_PAYLOAD` — JSON-encoded payload string
  - `CLARP_DATA_DIR` — Host data directory path
- Stdout on exit 0 becomes the confirmation toast (`message`) shown in the app (stderr on non-zero exit). The Host responds with `{"ok": true|false, "action": "...", "stdout": "...", "stderr": "...", "message": "...", "refresh": true}`, which automatically refreshes the dashboard in the iOS app.

---

## Mode 1: Dynamic Native SwiftUI (`kind: "native"`)

### Top-Level `spec` Structure

```json
{
  "header": {
    "title": "Optional override title",
    "subtitle": "Optional subtitle",
    "badge": "Live",
    "badge_tone": "good"
  },
  "blocks": [ /* optional untitled top-level blocks */ ],
  "sections": [
    {
      "title": "Section heading (uppercased)",
      "subtitle": "Optional section subtitle",
      "blocks": [ /* block objects */ ]
    }
  ]
}
```

### Supported Block Types

| `type` (and aliases) | Fields | Item Schema |
|---|---|---|
| `metrics` (`kpi`, `stats`) | `columns` (`1`–`3`, default `3` if 3 items else `2`), `items` | `{ "label", "value", "delta?", "tone?", "icon?" }` |
| `progress` (`gauges`) | `items` | `{ "label", "value": number, "max?": number (default 100), "detail?", "tone?" }` |
| `chart` (`bars`, `sparkline`) | `title?`, `style?`, `items` | `{ "label", "value": number, "tone?" }` (rendered as vertical bar chart) |
| `list` (`rows`) | `items` | `{ "title", "subtitle?", "value?", "badge?", "tone?", "icon?", "action?" }` |
| `pills` (`tags`, `status`) | `items` | `{ "label", "icon?", "tone?" }` (horizontal scrollable capsule strip) |
| `actions` (`buttons`) | `items` | `{ "label", "icon?", "style?": "primary"\|"secondary"\|"destructive", "action": {...} }` |
| `table` | `headers`: `[string]`, `rows`: `[[string]]` | Horizontally scrollable native table card |
| `card` (default fallback) | `title?`, `body?` (or `text?`), `icon?`, `tone?` | Informational card |
| `divider` | _(none)_ | Horizontal rule |

### Tone Values

- Green: `"good"`, `"success"`, `"ok"`, `"green"`
- Amber: `"warn"`, `"warning"`, `"caution"`, `"amber"`
- Red: `"bad"`, `"error"`, `"danger"`, `"red"`
- Accent: `"accent"`, `"info"`, `"blue"`
- Muted default: omit `tone`

### Native `action` Objects (on `actions` and `list` items)

- Refresh dashboard: `{"type": "refresh"}`
- Open an agent chat: `{"type": "open_chat", "session": "<agent-session>"}`
- Send a prompt to an agent: `{"type": "send_agent", "session": "<agent-session>", "text": "..."}`
- Open external web URL (`http`/`https`): `{"type": "open_url", "url": "https://..."}`
- Run Host `action_command`: `{"type": "action", "id": "<action-name>", "payload": {"key": "string-value"}}`
  - Note: in native SwiftUI specs, `payload` is a flat `[String: String]` dictionary. If `id` is omitted, `type` is sent as the action name.

### Minimal Working Native Example

```bash
CLARP_URL="${CLARP_SERVER_URL:-http://${CLARP_HOST_ADDR:-127.0.0.1:7690}}"

curl -fsS -X PUT \
  -H "Authorization: Bearer $CLARP_AUTH_TOKEN" \
  -H "Content-Type: application/json" \
  "$CLARP_URL/dashboards/fleet-health" \
  -d '{
    "title": "Fleet Health",
    "subtitle": "Host vitals and quick actions",
    "icon": "server.rack",
    "kind": "native",
    "order": 10,
    "refresh_interval_sec": 30,
    "spec": {
      "header": {
        "title": "Fleet Health",
        "subtitle": "Live readings from this Host",
        "badge": "Healthy",
        "badge_tone": "good"
      },
      "sections": [
        {
          "title": "Vitals",
          "blocks": [
            {
              "type": "metrics",
              "columns": 2,
              "items": [
                { "label": "Load (1m)", "value": "0.42", "delta": "Normal", "tone": "good", "icon": "cpu" },
                { "label": "Memory", "value": "54%", "delta": "17.3 / 32 GB", "tone": "accent", "icon": "memorychip" }
              ]
            },
            {
              "type": "progress",
              "items": [
                { "label": "Root Disk", "value": 61, "max": 100, "detail": "61% used", "tone": "good" }
              ]
            },
            {
              "type": "actions",
              "items": [
                { "label": "Refresh", "icon": "arrow.clockwise", "style": "primary", "action": { "type": "refresh" } }
              ]
            }
          ]
        }
      ]
    }
  }'
```

For real live numbers, put a small generator script in `<data_dir>/dashboards/fleet-health/generate.py` that reads actual system/API state and prints the `spec` JSON, and pass `"command": "python3 ./generate.py"` in the `PUT` body.

---

## Mode 2: Custom HTML / CSS / JS (`kind: "html"`)

HTML dashboards run inside a transparent iOS `WKWebView` over Clarp's theme background.

### JavaScript Bridge (`window.clarpDashboard`)

Injected automatically at document start:

- `window.clarpDashboard.refresh()` — reloads the dashboard from the Host (re-running `command` if set).
- `window.clarpDashboard.haptic(style)` — triggers iOS haptic feedback: `'light'`, `'medium'`, or `'success'`.
- `window.clarpDashboard.sendToAgent(session, text)` — sends a message straight to a Clarp agent by session slug.
- `window.clarpDashboard.openChat(session)` — navigates to that agent's conversation in Clarp.
- `await window.clarpDashboard.action(actionId, payload)` — calls `POST /dashboards/{id}/action` with `{ action: actionId, payload: payload || {} }` (any JSON object) and resolves to `{ ok, action, message, stdout, refresh }` (rejects with `Error` on transport failure).

External `<a href="https://...">` links open in Safari automatically.

### Mobile, Theme & Asset Best Practices

- **Self-contained HTML preferred**: Inline CSS, JS, SVG, and small data URIs into `index.html` (or your `command` HTML output). Static files placed in `<data_dir>/dashboards/<id>/` are exposed at `GET /dashboards/{id}/assets/{*path}`, which sits behind Host Bearer auth; inline assets guarantee zero broken loads across LAN, Tailscale, and relay connections.
- **Support both dark and light mode**: Declare `:root { color-scheme: light dark; }` and define CSS variables for both `@media (prefers-color-scheme: dark)` and `@media (prefers-color-scheme: light)`.
- **Mobile-first viewport**: Include `<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />`, avoid horizontal overflow, keep text >= 12px, and make buttons at least 44px tall.

### Minimal Working HTML Example

```bash
CLARP_URL="${CLARP_SERVER_URL:-http://${CLARP_HOST_ADDR:-127.0.0.1:7690}}"

python3 - <<'PY' | curl -fsS -X PUT \
  -H "Authorization: Bearer $CLARP_AUTH_TOKEN" \
  -H "Content-Type: application/json" \
  "$CLARP_URL/dashboards/focus-timer" \
  --data-binary @-
import json

html = """<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />
  <title>Focus Timer</title>
  <style>
    :root {
      color-scheme: light dark;
      --bg: transparent;
      --card: rgba(0, 0, 0, 0.05);
      --edge: rgba(0, 0, 0, 0.12);
      --fg: #111318;
      --muted: #5a6170;
      --accent: #0f766e;
    }
    @media (prefers-color-scheme: dark) {
      :root {
        --card: rgba(255, 255, 255, 0.06);
        --edge: rgba(255, 255, 255, 0.12);
        --fg: #f3f4f6;
        --muted: #9ca3af;
        --accent: #34d399;
      }
    }
    * { box-sizing: border-box; }
    body { margin: 0; padding: 16px; font-family: -apple-system, BlinkMacSystemFont, sans-serif; background: var(--bg); color: var(--fg); }
    .card { padding: 18px; border-radius: 16px; background: var(--card); border: 1px solid var(--edge); }
    .timer { font-size: 44px; font-weight: 700; font-variant-numeric: tabular-nums; margin: 12px 0; }
    .row { display: flex; gap: 10px; }
    button { flex: 1; min-height: 44px; border-radius: 12px; border: 1px solid var(--edge); background: var(--accent); color: #fff; font-size: 15px; font-weight: 600; }
    button.ghost { background: transparent; color: var(--fg); }
    .note { margin-top: 10px; font-size: 13px; color: var(--muted); }
  </style>
</head>
<body>
  <div class="card">
    <div style="font-size:13px;color:var(--muted);font-weight:600;text-transform:uppercase">Deep Work</div>
    <div class="timer" id="t">25:00</div>
    <div class="row">
      <button onclick="toggle()" id="btn">Start</button>
      <button class="ghost" onclick="reset()">Reset</button>
    </div>
    <div class="note" id="status">Tap Start to begin a 25-minute block.</div>
  </div>
  <script>
    let left = 25 * 60, timer = null;
    const fmt = s => `${String(Math.floor(s/60)).padStart(2,'0')}:${String(s%60).padStart(2,'0')}`;
    const draw = () => { document.getElementById('t').textContent = fmt(left); };
    function toggle() {
      window.clarpDashboard?.haptic('light');
      if (timer) { clearInterval(timer); timer = null; document.getElementById('btn').textContent = 'Resume'; return; }
      document.getElementById('btn').textContent = 'Pause';
      timer = setInterval(() => {
        if (left > 0) { left--; draw(); }
        else { clearInterval(timer); timer = null; window.clarpDashboard?.haptic('success'); document.getElementById('status').textContent = 'Block complete.'; }
      }, 1000);
    }
    function reset() {
      clearInterval(timer); timer = null; left = 25 * 60; draw();
      document.getElementById('btn').textContent = 'Start';
      window.clarpDashboard?.haptic('light');
    }
  </script>
</body>
</html>"""

print(json.dumps({
    "title": "Focus Timer",
    "subtitle": "25-minute deep work timer",
    "icon": "timer",
    "kind": "html",
    "order": 20,
    "html": html,
}))
PY
```

---

## Editing, Testing, and Deleting Dashboards

1. **Inspect before editing**:
   - Try `GET /dashboards/{id}` with `$CLARP_AUTH_TOKEN`, or read `${CLARP_SHARE_DIR:-$HOME/.local/share/clarp-host}/data/dashboards/<id>/dashboard.json` (and `index.html` if HTML) when `GET` returns `403 bound_conversation`.
   - Preserve the dashboard's `id` and any fields the user did not ask to change (`order`, `icon`, `command`, `action_command`, `refresh_interval_sec`).
2. **Test live commands before publishing**:
   - Run your generator script directly (e.g. `python3 ./generate.py | jq .`) to verify exit code 0, valid JSON/HTML, fast runtime, and real data.
   - Test action hooks with `POST /dashboards/{id}/action`:
     ```bash
     curl -fsS -X POST \
       -H "Authorization: Bearer $CLARP_AUTH_TOKEN" \
       -H "Content-Type: application/json" \
       "$CLARP_URL/dashboards/fleet-health/action" \
       -d '{"action":"check","payload":{}}'
     ```
3. **Delete an unused dashboard**:
   ```bash
   curl -fsS -X DELETE \
     -H "Authorization: Bearer $CLARP_AUTH_TOKEN" \
     "$CLARP_URL/dashboards/old-board"
   ```

---

## Design Principles

- **Mobile-first & scannable**: Design for iPhone portrait width. Lead with the 2–4 most important numbers or controls, group detail into concise sections, and avoid cluttered walls of text.
- **Real live data only**: Wire a real `command` or real data source whenever the user asks for live metrics, server health, goals, weather, CI, or trackers. Never fabricate fake numbers or leave placeholder metrics pretending to be live — if a source is unavailable, show an honest empty or unavailable state.
- **Adaptive light & dark styling**: Native SwiftUI blocks automatically follow Clarp's dynamic `Kuro` palette; HTML dashboards must support both `prefers-color-scheme: dark` and `prefers-color-scheme: light`.
- **Clear, self-describing code**: Describe what the dashboard does directly without naming other products or projects.
