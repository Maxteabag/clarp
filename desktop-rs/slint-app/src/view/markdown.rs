use slint::{ModelRc, SharedString, VecModel};

use crate::{MessageBlock, TableRow};

/// True when `markdown` already contains link syntax (Markdown `[text](url)`
/// or angle-bracket autolinks `<https://...>`, `<http://...>`, `<mailto:...>`).
fn has_markdown_link(markdown: &str) -> bool {
    markdown.contains("](")
        || markdown.contains("<https://")
        || markdown.contains("<http://")
        || markdown.contains("<mailto:")
}

/// Escapes angle brackets that Slint's strict Markdown parser rejects as
/// unsupported HTML tags (like `<agent>`, `<id>`, `<N>`), while preserving
/// autolinks (`<https://...>`, `<http://...>`, `<mailto:...>`) and Slint's
/// supported inline tags (`<u>`, `</u>`, `<span ...>`, `</span>`).
fn escape_unsupported_angle_tags(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len() + 8);
    let bytes = markdown.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &markdown[i..];
            let keep = rest.starts_with("<https://")
                || rest.starts_with("<http://")
                || rest.starts_with("<mailto:")
                || rest.starts_with("<u>")
                || rest.starts_with("</u>")
                || rest.starts_with("<span ")
                || rest.starts_with("<span>")
                || rest.starts_with("</span>");
            if !keep && let Some(close) = rest[1..].find('>') {
                let inner = &rest[1..1 + close];
                let looks_like_tag = !inner.is_empty()
                    && !inner.contains('\n')
                    && inner.as_bytes().first().is_some_and(|b| b.is_ascii_alphabetic() || *b == b'/' || *b == b'!');
                if looks_like_tag {
                    out.push_str("\\<");
                    out.push_str(inner);
                    out.push_str("\\>");
                    i += close + 2;
                    continue;
                }
            }
        }
        let ch = markdown[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Inline Markdown as Slint styled text, together with whether the block has
/// no clickable links or active search highlights and can render directly as
/// a selectable read-only TextInput. Runs `linkify` / `literal_with_links` at
/// most once per block.
pub(super) fn styled_and_plain(markdown: &str, literal: bool) -> (slint::StyledText, bool) {
    let plain_fallback = || slint::StyledText::from_plain_text(markdown);
    let parse = |m: &str| slint::StyledText::from_markdown(m).ok().map(|s| highlighted(m, &s).unwrap_or(s));
    let marking = HIGHLIGHT.with(|h| h.borrow().is_some());
    if literal {
        if marking {
            let m = clarp_engine::blocks::literal_markdown(markdown);
            return (parse(&m).unwrap_or_else(plain_fallback), false);
        }
        return match clarp_engine::blocks::literal_with_links(markdown) {
            Some(m) => (parse(&m).unwrap_or_else(plain_fallback), false),
            None => (plain_fallback(), true),
        };
    }
    let linked = clarp_engine::blocks::linkify(markdown);
    let has_links = linked != markdown || has_markdown_link(markdown);
    let plain = !marking && !has_links;
    let parsed = parse(&linked)
        .or_else(|| {
            let sanitized = escape_unsupported_angle_tags(&linked);
            (sanitized != linked).then(|| parse(&sanitized)).flatten()
        })
        .or_else(|| parse(markdown))
        .or_else(|| clarp_engine::blocks::literal_with_links(markdown).and_then(|m| parse(&m)))
        .unwrap_or_else(plain_fallback);
    (parsed, plain)
}

/// Inline Markdown as Slint styled text; plain text if Slint cannot parse it.
/// Bare web addresses are links, in literal text too (the user's own
/// words), so a click or a link hint opens them.
pub(crate) fn styled(markdown: &str, literal: bool) -> slint::StyledText {
    styled_and_plain(markdown, literal).0
}

/// The words the find bar marks in the rows being built, and the inline
/// HTML that marks them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Highlight {
    pub terms: Vec<String>,
    pub open: String,
    pub close: String,
}

thread_local! {
    static HIGHLIGHT: std::cell::RefCell<Option<Highlight>> = const { std::cell::RefCell::new(None) };
}

/// Builds with `highlight`'s words marked in the text `styled` makes.
pub(crate) fn with_highlight<R>(highlight: Option<&Highlight>, build: impl FnOnce() -> R) -> R {
    let before = HIGHLIGHT.with(|h| std::mem::replace(&mut *h.borrow_mut(), highlight.cloned()));
    let built = build();
    HIGHLIGHT.with(|h| *h.borrow_mut() = before);
    built
}

/// `markdown` (parsed as `parsed`) with the find bar's words marked; None
/// when none are, or when marking would change what the text says.
fn highlighted(markdown: &str, parsed: &slint::StyledText) -> Option<slint::StyledText> {
    let highlight = HIGHLIGHT.with(|h| h.borrow().clone())?;
    let marked = clarp_core::chat_find::highlight_markdown(markdown, &highlight.terms, &highlight.open, &highlight.close);
    if marked == markdown {
        return None;
    }
    let styled = slint::StyledText::from_markdown(&marked).ok()?;
    use i_slint_core::styled_text::get_raw_text;
    (get_raw_text(&styled) == get_raw_text(parsed)).then_some(styled)
}

/// Positions in the original monospace lines, measured in the same font by Slint.
fn code_marks(text: &str) -> ModelRc<crate::CodeMark> {
    HIGHLIGHT.with_borrow(|highlight| {
        let Some(mark) = highlight else { return ModelRc::default() };
        let mut marks = Vec::new();
        for (line_index, line) in text.split('\n').enumerate() {
            for range in clarp_core::chat_find::ranges(line, &mark.terms) {
                marks.push(crate::CodeMark {
                    line_index: line_index as i32,
                    prefix: line[..range.start].into(),
                    matched: line[range].into(),
                });
            }
        }
        ModelRc::new(VecModel::from(marks))
    })
}

/// True when a prose, heading, or quote block has no clickable links or active
/// search highlights and can render directly as a selectable read-only TextInput.
fn is_plain_block(markdown: &str, literal: bool) -> bool {
    if HIGHLIGHT.with(|h| h.borrow().is_some()) {
        return false;
    }
    if literal {
        return clarp_engine::blocks::literal_with_links(markdown).is_none();
    }
    !has_markdown_link(markdown) && clarp_engine::blocks::linkify(markdown) == markdown
}

/// True when `line` starts with a bullet or numbered list marker.
fn is_list_item_text(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("• ")
        || trimmed.starts_with("◦ ")
        || trimmed.starts_with("▪ ")
        || trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
    {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && trimmed[digits..].starts_with(". ")
}

/// Merges consecutive plain selectable prose blocks into a single multi-line
/// `MessageBlock` so mouse drag-selection flows smoothly across paragraphs and
/// list items instead of stopping at each block boundary.
pub(crate) fn coalesce_plain_prose(blocks: Vec<MessageBlock>) -> Vec<MessageBlock> {
    let mut out: Vec<MessageBlock> = Vec::with_capacity(blocks.len());
    for block in blocks {
        if block.kind == "prose" && block.plain {
            if let Some(prev) = out.last_mut() {
                if prev.kind == "prose" && prev.plain {
                    let prev_last = prev
                        .text
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("");
                    let sep = if is_list_item_text(prev_last) && is_list_item_text(block.text.as_str()) {
                        "\n"
                    } else {
                        "\n\n"
                    };
                    let mut combined = String::with_capacity(prev.text.len() + sep.len() + block.text.len());
                    combined.push_str(prev.text.as_str());
                    combined.push_str(sep);
                    combined.push_str(block.text.as_str());
                    prev.text = combined.into();
                    continue;
                }
            }
        }
        out.push(block);
    }
    out
}

pub(crate) fn message_block(block: &clarp_engine::blocks::Block, literal: bool) -> MessageBlock {
    use clarp_engine::blocks::Block;
    use i_slint_core::styled_text::get_raw_text;
    let empty = || ModelRc::<TableRow>::default();
    match block {
        Block::Prose(markdown) => {
            let (parsed, plain) = styled_and_plain(markdown, literal);
            let raw = get_raw_text(&parsed).into_owned();
            MessageBlock {
                kind: "prose".into(),
                styled: parsed,
                text: raw.into(),
                plain,
                level: 0,
                rows: empty(),
                ..MessageBlock::default()
            }
        }
        Block::Heading { level, markdown } => {
            let parsed = styled(&format!("**{markdown}**"), false);
            let plain = is_plain_block(markdown, false);
            let raw = get_raw_text(&parsed).into_owned();
            MessageBlock {
                kind: "heading".into(),
                styled: parsed,
                text: raw.into(),
                plain,
                level: i32::from(*level),
                rows: empty(),
                ..MessageBlock::default()
            }
        }
        Block::Code { language, text } => MessageBlock {
            kind: "code".into(),
            code_marks: code_marks(text),
            styled: slint::StyledText::default(),
            text: text.clone().into(),
            plain: true,
            language: language_name(language).into(),
            level: 0,
            rows: empty(),
            ..MessageBlock::default()
        },
        Block::Quote(markdown) => {
            let (parsed, plain) = styled_and_plain(markdown, false);
            let raw = get_raw_text(&parsed).into_owned();
            MessageBlock {
                kind: "quote".into(),
                styled: parsed,
                text: raw.into(),
                plain,
                level: 0,
                rows: empty(),
                ..MessageBlock::default()
            }
        }
        Block::Table { rows, source } => {
            let columns = table_columns(rows);
            MessageBlock {
                kind: "table".into(),
                table_chars: columns.iter().sum(),
                columns: ModelRc::new(VecModel::from(columns)),
                source: source.as_str().into(),
                styled: slint::StyledText::default(),
                text: SharedString::new(),
                level: 0,
                rows: ModelRc::new(VecModel::from(
                    rows.iter()
                        .enumerate()
                        .map(|(index, cells)| TableRow {
                            cells: ModelRc::new(VecModel::from(cells.iter().map(|c| styled(c, false)).collect::<Vec<_>>())),
                            header: index == 0,
                        })
                        .collect::<Vec<_>>(),
                )),
                ..MessageBlock::default()
            }
        }
        Block::Rule => MessageBlock { kind: "rule".into(), styled: slint::StyledText::default(), text: SharedString::new(), level: 0, rows: empty(), ..MessageBlock::default() },
    }
}

/// A code fence's tag as its header names it: "python" is Python, "sh"
/// Shell, an unknown tag gets a capital letter; "" for none (the header
/// then says Code).
pub(crate) fn language_name(tag: &str) -> String {
    let tag = tag.split(|c: char| c.is_whitespace() || c == ',' || c == '{').next().unwrap_or_default().trim();
    let known = match tag.to_ascii_lowercase().as_str() {
        "py" | "python" | "python3" => "Python",
        "swift" => "Swift",
        "sh" | "shell" | "console" | "shellsession" => "Shell",
        "bash" => "Bash",
        "zsh" => "Zsh",
        "fish" => "Fish",
        "ps" | "ps1" | "powershell" | "pwsh" => "PowerShell",
        "js" | "javascript" | "mjs" | "cjs" => "JavaScript",
        "jsx" => "JSX",
        "ts" | "typescript" => "TypeScript",
        "tsx" => "TSX",
        "rs" | "rust" => "Rust",
        "go" | "golang" => "Go",
        "kt" | "kotlin" | "kts" => "Kotlin",
        "java" => "Java",
        "c" | "h" => "C",
        "cpp" | "c++" | "cc" | "cxx" | "hpp" => "C++",
        "cs" | "csharp" | "c#" => "C#",
        "fs" | "fsharp" | "f#" => "F#",
        "objc" | "objective-c" => "Objective-C",
        "rb" | "ruby" => "Ruby",
        "php" => "PHP",
        "json" | "jsonc" | "json5" => "JSON",
        "jsonl" | "ndjson" => "JSON Lines",
        "yaml" | "yml" => "YAML",
        "toml" => "TOML",
        "xml" => "XML",
        "html" | "htm" => "HTML",
        "css" => "CSS",
        "scss" => "SCSS",
        "sql" => "SQL",
        "md" | "markdown" => "Markdown",
        "diff" | "patch" => "Diff",
        "dockerfile" | "docker" => "Dockerfile",
        "makefile" | "make" => "Makefile",
        "graphql" | "gql" => "GraphQL",
        "lua" => "Lua",
        "r" => "R",
        "dart" => "Dart",
        "scala" => "Scala",
        "svelte" => "Svelte",
        "vue" => "Vue",
        "slint" => "Slint",
        "nix" => "Nix",
        "ini" => "INI",
        "csv" => "CSV",
        "text" | "txt" | "plaintext" | "plain" => "Text",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_owned();
    }
    let mut chars = tag.chars();
    chars.next().map_or(String::new(), |first| first.to_uppercase().chain(chars).collect())
}

/// The characters each column of a table needs: its widest cell's longest
/// word, or the cell's whole text up to `ROOM` (a longer cell wraps), and
/// at most `CAP` (a longer word breaks). At least 3.
pub(crate) fn table_columns(rows: &[Vec<String>]) -> Vec<i32> {
    const ROOM: usize = 24;
    const CAP: usize = 32;
    let count = rows.iter().map(Vec::len).max().unwrap_or(0);
    (0..count)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .map(|cell| {
                    let word = cell.split_whitespace().map(|w| w.chars().count()).max().unwrap_or(0);
                    word.max(cell.chars().count().min(ROOM)).clamp(3, CAP)
                })
                .max()
                .unwrap_or(3) as i32
        })
        .collect()
}
