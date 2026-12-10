use super::*;

/// A page of a conversation as an app asks for it that opens a card's details itself
/// (`include_tool_details=0`): keep every failed card alongside the representative.
/// Tools keep their first header. Display cells fold only non-failed cards
/// (`conversation.py`, PR 691).
/// Page byte budget for `GET /log?...&budget=1` (feature `log_budget`, issue 881).
pub const LOG_PAGE_BUDGET_BYTES: usize = 256 * 1024;
/// Rows larger than this serialized byte size are returned as previews when `budget=1`.
pub const LOG_ROW_PREVIEW_THRESHOLD_BYTES: usize = 128 * 1024;
/// Large text fields inside a preview row are cut to this byte limit at a UTF-8 char boundary.
pub const LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES: usize = 16 * 1024;

fn cut_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Computes the exact compact JSON byte length of `value` with zero heap allocation.
pub(crate) fn serialized_json_len(value: &Value) -> usize {
    let mut counter = ByteCounter(0);
    if serde_json::to_writer(&mut counter, value).is_ok() {
        counter.0
    } else {
        0
    }
}

fn truncate_large_fields_in_object(obj: &mut Map<String, Value>, keys: &[&str], limit: usize) {
    for &key in keys {
        if let Some(Value::String(text)) = obj.get_mut(key)
            && text.len() > limit
        {
            let end = cut_utf8_bytes(text, limit).len();
            text.truncate(end);
        }
    }
}

/// Applies the `#881` byte budget to a `GET /log` response when `budget=1` is requested:
/// - Any row larger than 128 KiB is truncated to a preview (large text fields cut to 16 KiB at a
///   UTF-8 boundary) with `truncated: true` and `full_bytes: <original serialized byte size>`.
/// - On non-delta pages (`!is_delta`), keeps the newest rows that fit within 256 KiB (always at
///   least one row so paging moves), setting `has_more: true` when older rows are left out.
/// - On delta pages (`is_delta`), no row is ever left out; large rows still come as previews.
pub fn apply_log_budget(response: &mut Value, is_delta: bool) {
    let Some(rows) = response["turns"].as_array_mut() else {
        return;
    };
    let mut sizes = Vec::with_capacity(rows.len());
    for row in rows.iter_mut() {
        let full_bytes = serialized_json_len(row);
        if full_bytes > LOG_ROW_PREVIEW_THRESHOLD_BYTES {
            if let Some(obj) = row.as_object_mut() {
                truncate_large_fields_in_object(
                    obj,
                    &["text", "content", "output", "result", "thinking"],
                    LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES,
                );
                if let Some(Value::Array(tools)) = obj.get_mut("tools") {
                    for tool in tools.iter_mut() {
                        if let Some(tool_obj) = tool.as_object_mut() {
                            truncate_large_fields_in_object(
                                tool_obj,
                                &["output", "result", "input", "text", "content"],
                                LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES,
                            );
                        }
                    }
                }
                if let Some(Value::Array(cells)) = obj.get_mut("display_cells") {
                    for cell in cells.iter_mut() {
                        if let Some(cell_obj) = cell.as_object_mut() {
                            truncate_large_fields_in_object(
                                cell_obj,
                                &["text", "output", "content", "detail"],
                                LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES,
                            );
                        }
                    }
                }
                obj.insert("truncated".to_owned(), Value::Bool(true));
                obj.insert("full_bytes".to_owned(), json!(full_bytes));
            }
            let preview_bytes = serialized_json_len(row);
            sizes.push(if preview_bytes > 0 {
                preview_bytes
            } else {
                full_bytes
            });
        } else {
            sizes.push(full_bytes);
        }
    }
    if !is_delta && !rows.is_empty() {
        let mut used = 0usize;
        let mut keep = 0usize;
        for &row_bytes in sizes.iter().rev() {
            if keep == 0 || used.saturating_add(row_bytes) <= LOG_PAGE_BUDGET_BYTES {
                used = used.saturating_add(row_bytes);
                keep += 1;
            } else {
                break;
            }
        }
        if keep < rows.len() {
            let drop_count = rows.len() - keep;
            rows.drain(0..drop_count);
            response["has_more"] = Value::Bool(true);
        }
    }
}

pub fn without_tool_details(response: &mut Value) {
    const TOOL_KEYS: [&str; 5] = ["id", "name", "summary", "action", "status"];
    const CELL_KEYS: [&str; 6] = ["id", "kind", "title", "summary", "status", "ephemeral"];
    let Some(rows) = response["turns"].as_array_mut() else {
        return;
    };
    for row in rows {
        let tools = row
            .get_mut("tools")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        let cells = row
            .get_mut("display_cells")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        let has_details = !tools.is_empty() || !cells.is_empty();
        let count = activity_count(&tools, &cells);
        let is_failed =
            |map: &Map<String, Value>| map.get("status").and_then(Value::as_str) == Some("error");
        let headers: Vec<Value> = tools
            .into_iter()
            .filter_map(|tool| match tool {
                Value::Object(map) => Some(map),
                _ => None,
            })
            .enumerate()
            .filter(|(index, map)| *index == 0 || is_failed(map))
            .map(|(_, mut map)| Value::Object(take_kept(&mut map, &TOOL_KEYS)))
            .collect();
        let mut behind: u64 = 0;
        let mut first_ok: Option<usize> = None;
        let mut cell_headers: Vec<Value> = Vec::new();
        for cell in cells {
            let Value::Object(mut map) = cell else {
                continue;
            };
            let detail_count = map
                .get("lines")
                .and_then(Value::as_array)
                .map_or(0, Vec::len) as u64;
            if is_failed(&map) {
                let mut header = take_kept(&mut map, &CELL_KEYS);
                header.insert("detail_count".to_string(), json!(detail_count));
                cell_headers.push(Value::Object(header));
            } else {
                behind += detail_count.max(1);
                if first_ok.is_none() {
                    let mut header = take_kept(&mut map, &CELL_KEYS);
                    header.insert("detail_count".to_string(), json!(0));
                    first_ok = Some(cell_headers.len());
                    cell_headers.push(Value::Object(header));
                }
            }
        }
        if let Some(index) = first_ok
            && let Some(Value::Object(header)) = cell_headers.get_mut(index)
        {
            header.insert("detail_count".to_string(), json!(behind));
        }
        row["tool_details_available"] = json!(has_details);
        row["activity_count"] = json!(count);
        row["tools"] = Value::Array(headers);
        row["display_cells"] = Value::Array(cell_headers);
    }
}

/// Fills in the other agents the rows on a page name: who wrote a user's row and whom an
/// answer is to, by the name and the session the roster has for that agent's id when the page
/// is read (`shown_as`), as the Python Host reads them (`provenance_fields`, with its roster
/// joined in). An agent that was removed is named as it was last. An id the roster never had
/// is an agent of another Host, which the Python Host does not take as a sender at all: its
/// row keeps the name it gave when its message was taken. These change without the row's
/// revision moving: whoever follows a conversation learns of a rename or a removal from the
/// roster's events, not from the row.
pub fn roster_names(response: &mut Value, shown_as: &dyn Fn(&str) -> Option<(String, String)>) {
    let Some(rows) = response["turns"].as_array_mut() else {
        return;
    };
    for row in rows {
        for (id, name, session) in [
            ("sender_agent_id", "sender_name", "sender_session"),
            ("reply_to_agent_id", "reply_to_name", "reply_to_session"),
        ] {
            let Some(agent_id) = row[id].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            if let Some((named, at)) = shown_as(agent_id) {
                row[name] = json!(named);
                row[session] = json!(at);
            }
        }
    }
}

/// The answer to `GET /log` for a name the Host has no agent under.
pub fn no_conversation(cwd: &str) -> Value {
    json!({
        "conversation_id": "",
        "turns": [],
        "latest_revision": 0,
        "has_more": false,
        "missing": true,
        "latest_ts": "",
        "cwd": cwd,
        "includes_automated": true,
        // The chat list's line of a chat that has said nothing (feature `chat_preview_parts`).
        "last_message": "",
        "last_message_preview": null,
    })
}

