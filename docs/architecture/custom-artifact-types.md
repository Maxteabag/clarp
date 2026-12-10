# Custom User-Defined Artifact Types (`ArtifactTypeSpec`)

**Status:** Implemented (`feat/custom-artifact-types`)  
**Scope:** `server-rs/crates/clarp-artifacts/src/custom_types/`, `server-rs/crates/clarp-host/src/library/{type_store,type_routes,type_tests}.rs`  
**Related:** [`host-modularization.md`](host-modularization.md), [`pod-feature-contract.md`](pod-feature-contract.md)

---

## 1. Purpose

Custom User-Defined Artifact Types bring the same declarative, drop-in extensibility that Clarp Dashboards provide for panels to the Artifacts library. Users and agents define a typed schema, card/detail layouts, and collection views once as an `ArtifactTypeSpec` JSON document, and the Host validates specifications, validates instance payloads, persists definitions, and automatically projects native quick-create forms for iOS, Android, and Desktop clients.

---

## 2. Layering & Ownership

```mermaid
flowchart TD
    subgraph Domain["clarp-artifacts::custom_types (Zero Host / Axum / Tokio)"]
        schema["schema.rs: ArtifactTypeSpec, ArtifactFieldDef, ArtifactFieldKind, ArtifactBlockSpec, CollectionViewSpec"]
        validate["validate.rs: validate_type_spec, extract_template_tokens, slug & limit guards"]
        payload["payload.rs: validate_instance_payload, strict ISO-8601 & typed value validators"]
        form["form_projection.rs: project_create_form"]
        templates["templates.rs: invoice, pr_review, workout_log, incident_postmortem"]
    end

    subgraph Host["clarp-host::library"]
        routes["type_routes.rs: ArtifactTypesPort + /artifact-types HTTP router"]
        store["type_store.rs: atomic <data_dir>/artifact-types/<type_id>.json persistence"]
        tests["type_tests.rs: zero-disk tower::ServiceExt::oneshot contract tests"]
    end

    routes --> schema
    routes --> validate
    routes --> form
    routes --> templates
    routes --> store
    tests --> routes
```

- **`clarp-artifacts`** remains a pure Layer 3 domain crate depending only on `serde` and `serde_json`.
- **`clarp-host::library`** wires `/artifact-types` and `/artifact-types/{type_id}` into `library::routes()` behind the narrow SOLID trait `ArtifactTypesPort`, running disk I/O inside `tokio::task::spawn_blocking` so blocking work never touches async worker threads.

---

## 3. Declarative Schema (`ArtifactTypeSpec`)

An `ArtifactTypeSpec` declares:

| Field | Role | Constraints |
|---|---|---|
| `type_id` | Stable lowercase slug | `2..=64` chars (`[a-z][a-z0-9_-]*`, no trailing separator), cannot collide with `RESERVED_BUILTIN_TYPE_IDS` |
| `name` | Human-readable display title | `1..=80` non-blank characters |
| `description` | Optional summary | `<= 500` characters |
| `icon` | Client icon identifier | `1..=64` safe ASCII identifier chars (`a-zA-Z0-9._-`) |
| `accent_token` | Semantic theme palette token | `1..=32` lowercase token chars (canonical tokens in `ACCENT_TOKENS`) |
| `version` | Monotonic schema version | `>= 1` |
| `fields` | Ordered `Vec<ArtifactFieldDef>` | `1..=64` unique snake_case field keys |
| `card_layout` | Compact card `Vec<ArtifactBlockSpec>` | `1..=48` total blocks, section nesting depth `<= 3` |
| `detail_layout` | Full detail `Vec<ArtifactBlockSpec>` | `0..=48` total blocks, section nesting depth `<= 3` |
| `collection_views` | `Vec<CollectionViewSpec>` | `<= 12` unique `view_id` slugs (`Table`, `Board`, `Grid`, `Timeline`) |

### Supported `ArtifactFieldKind` Variants (13)

- `text` — UTF-8 string (`<= 4,096` chars; non-blank when `required`)
- `markdown` — Rich markdown string (`<= 65,536` chars; non-blank when `required`)
- `number` — Finite safe JSON number (`|n| <= 2^53 - 1`), optional inclusive `min`/`max`
- `currency` — Finite number or `{ "amount": number, "currency": "ISO-4217" }`, optional `min`/`max` and `currency_code`
- `date` — Strict ISO-8601 calendar date (`YYYY-MM-DD`, including leap-year validation)
- `date_time` — Strict ISO-8601 timestamp with timezone (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|[+-]HH:MM)`)
- `enum { options }` — Non-empty unique trimmed option list (`1..=64` options)
- `tags` — Array of up to `32` unique trimmed non-empty strings (`<= 48` chars each)
- `boolean` — Strict JSON boolean
- `url` — `http://` or `https://` URL (`<= 2,048` chars, no whitespace or control characters)
- `file_ref` — Safe asset ID / relative path (no `..` traversal) or `{ "asset_id", "file_name"?, "mime_type"? }`
- `checklist` — Array of up to `100` `{ "id"?, "label", "checked": bool }` items
- `relation { target_type }` — Safe non-empty target artifact ID referencing a valid `target_type` slug

### Declarative Layout Blocks (`ArtifactBlockSpec`) & `{{field}}` Binding

Supported blocks: `header`, `metric_row`, `badge_list`, `key_value_list`, `markdown_body`, `checklist`, `link_button`, `template_text`, `divider`, and `section`.

`validate_type_spec` parses every `{{field}}` placeholder in templates (`extract_template_tokens`) and verifies:
1. Balanced syntax (no unclosed `{{`, stray `}}`, nested braces, or empty tokens).
2. Every interpolated token resolves to a declared field key in `spec.fields`.
3. Every direct field binding matches block semantics (e.g., `checklist` blocks bind only to `Checklist` fields; `link_button` binds only to `Url`, `FileRef`, or `Relation`; `markdown_body` binds only to `Markdown` or `Text`).
4. Collection views enforce view-specific requirements (`Table` requires `>= 1` column; `Board` requires `group_by` pointing to an `Enum` or `Boolean` field; `Timeline` requires `date_field` pointing to a `Date` or `DateTime` field).

---

## 4. Automatic Quick-Create Form Projection

`project_create_form(&ArtifactTypeSpec) -> serde_json::Value` deterministically projects any custom type into a native create/edit sheet descriptor:
- Emits `schema_version`, `type_id`, `type_version`, `title` (`"New <Name>"`), `submit_label` (`"Create <Name>"`), `icon`, and `accent_token`.
- Maps every `ArtifactFieldKind` to a canonical client widget (`text_input`, `markdown_editor`, `number_input`, `currency_input`, `date_picker`, `datetime_picker`, `select`, `tag_input`, `toggle`, `url_input`, `file_picker`, `checklist_editor`, `relation_picker`) along with `constraints` (`options`, `min`, `max`, `currency_code`, `target_type`).
- Splits fields into `primary` (required) and `optional` sections and collects `initial_values` from field defaults.

---

## 5. Built-In Starter Templates

Four starter templates ship in `clarp_artifacts::custom_types::templates`:
- `invoice` — vendor billing tracker (`Table`, `Board`, `Timeline`)
- `pr_review` — pull request engineering review with checklist & incident relation (`Table`, `Board`, `Grid`)
- `workout_log` — training session log (`Table`, `Timeline`, `Grid`)
- `incident_postmortem` — operational incident review with severity, timeline, and remediation checklist (`Table`, `Board`, `Timeline`)

---

## 6. Host HTTP Contract & Persistence

Storage lives at `<data_dir>/artifact-types/<type_id>.json` using atomic temp-file write + rename (`type_store.rs`), mirroring the drop-in persistence model of custom dashboards.

| Method & Path | Behavior | Status Codes |
|---|---|---|
| `GET /artifact-types` | Lists all persisted custom types (with `create_form`) plus discoverable `starter_templates` | `200 OK` |
| `POST /artifact-types` | Enforces `128 KiB` size cap, validates JSON & `validate_type_spec`, upserts atomically, returns spec + `create_form` | `201 Created` (new), `200 OK` (update), `400 Bad Request` (structured `violations`), `413 Payload Too Large` |
| `GET /artifact-types/{type_id}` | Validates slug and fetches one persisted custom type + `create_form` | `200 OK`, `400 Bad Request`, `404 Not Found` |
| `DELETE /artifact-types/{type_id}` | Validates slug and deletes one persisted custom type | `200 OK` (`{ "ok": true, "type_id": ... }`), `400 Bad Request`, `404 Not Found` |
