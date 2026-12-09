use super::pdf::{TempDirGuard, decode_pdf_pngs, natural_page_number, render_pdf_pages};
use super::zoom::{ZOOM_MAX, ZOOM_MIN};
use super::*;
use serde_json::json;

#[test]
fn detects_pdf_and_image_file_artifacts() {
    let pdf_mime = json!({"type": "file", "mime_type": "application/pdf", "file_name": "brief"});
    let pdf_ext = json!({"type": "file", "file_name": "Report.PDF", "url": "/media/1"});
    let csv = json!({"type": "file", "mime_type": "text/csv", "file_name": "data.csv"});
    let html = json!({"type": "html_form", "title": "form.pdf"});
    let png = json!({"type": "file", "mime_type": "image/png", "file_name": "shot.png"});
    let svg = json!({"type": "file", "mime_type": "image/svg+xml", "file_name": "diagram.svg"});

    assert!(is_pdf_artifact(&pdf_mime));
    assert!(is_pdf_artifact(&pdf_ext));
    assert!(!is_pdf_artifact(&csv));
    assert!(!is_pdf_artifact(&html));
    assert!(is_image_file_artifact(&png));
    assert!(!is_image_file_artifact(&svg));
    assert!(!is_image_file_artifact(&pdf_mime));
    assert_eq!(kind_badge(&pdf_mime), "PDF");
    assert_eq!(kind_badge(&png), "IMAGE");
}

#[test]
fn panel_routing_keeps_every_artifact_inline_without_external_spawn() {
    let pdf = json!({"type": "file", "mime_type": "application/pdf", "file_name": "brief.pdf", "url": "/media/p"});
    let img = json!({"type": "file", "mime_type": "image/jpeg", "file_name": "photo.jpg", "url": "/media/i"});
    let html = json!({"type": "html_form", "read_only": true, "content": "<html><body>Hi</body></html>"});
    let doc = json!({"type": "document", "content": "# Hello"});
    let bin = json!({"type": "file", "mime_type": "application/zip", "file_name": "bundle.zip"});

    assert_eq!(panel_route_for_artifact(&pdf, false), PanelRoute::Pdf);
    assert_eq!(panel_route_for_artifact(&img, false), PanelRoute::ImageFile);
    assert_eq!(panel_route_for_artifact(&html, false), PanelRoute::Report);
    assert_eq!(panel_route_for_artifact(&doc, false), PanelRoute::Report);
    assert_eq!(panel_route_for_artifact(&bin, false), PanelRoute::Summary);
}

#[test]
fn natural_page_numbers_sort_numerically() {
    let mut paths = vec![
        PathBuf::from("/tmp/page-10.png"),
        PathBuf::from("/tmp/page-2.png"),
        PathBuf::from("/tmp/page-1.png"),
        PathBuf::from("/tmp/page-11.png"),
    ];
    paths.sort_by_key(|p| natural_page_number(p));
    let names: Vec<&str> = paths.iter().map(|p| p.file_name().unwrap().to_str().unwrap()).collect();
    assert_eq!(names, vec!["page-1.png", "page-2.png", "page-10.png", "page-11.png"]);
}

#[test]
fn invalid_pdf_bytes_return_clean_inline_error() {
    let err = render_pdf_pages(b"not a pdf", None).err().expect("invalid bytes should fail cleanly");
    assert!(err.contains("not a valid PDF"), "unexpected error: {err}");
}

#[test]
fn list_fingerprint_detects_session_selection_and_artifact_changes() {
    let a1 = json!({"artifact_id": "a1", "type": "report", "title": "Plan", "updated_at": "2026-12-04T01:00:00Z"});
    let a2 = json!({"artifact_id": "a1", "type": "report", "title": "Plan", "updated_at": "2026-12-04T01:05:00Z"});
    let fp_same1 = list_fingerprint("s1", "a1", std::slice::from_ref(&a1));
    let fp_same2 = list_fingerprint("s1", "a1", std::slice::from_ref(&a1));
    assert_eq!(fp_same1, fp_same2);
    assert_ne!(fp_same1, list_fingerprint("s2", "a1", std::slice::from_ref(&a1)));
    assert_ne!(fp_same1, list_fingerprint("s1", "", std::slice::from_ref(&a1)));
    assert_ne!(fp_same1, list_fingerprint("s1", "a1", std::slice::from_ref(&a2)));
}

#[test]
fn decode_pdf_pngs_parallel_preserves_page_order_and_numbers() {
    let dir = std::env::temp_dir().join(format!("clarp-pdf-decode-test-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = TempDirGuard(dir.clone());
    let mut paths = Vec::new();
    for idx in 0u32..5 {
        let img = image::RgbaImage::from_pixel(4 + idx, 6, image::Rgba([idx as u8 * 40, 100, 180, 255]));
        let png = clarp_core::media::png(&img).expect("encode test png");
        let path = dir.join(format!("page-{}.png", idx + 2));
        std::fs::write(&path, png).unwrap();
        paths.push(path);
    }
    let decoded = decode_pdf_pngs(&paths, 2).expect("parallel decode succeeds");
    let numbers: Vec<i32> = decoded.iter().map(|p| p.number).collect();
    let widths: Vec<f32> = decoded.iter().map(|p| p.width).collect();
    assert_eq!(numbers, vec![2, 3, 4, 5, 6]);
    assert_eq!(widths, vec![4.0, 5.0, 6.0, 7.0, 8.0]);
}

#[test]
fn artifact_zoom_normalization_and_labels() {
    assert_eq!(normalize_zoom(1.0), 1.0);
    assert_eq!(normalize_zoom(0.1), ZOOM_MIN);
    assert_eq!(normalize_zoom(9.0), ZOOM_MAX);
    assert_eq!(normalize_zoom(f32::NAN), 1.0);
    assert_eq!(normalize_zoom(1.1000001), 1.1);
    assert_eq!(zoom_label(1.0), "100%");
    assert_eq!(zoom_label(1.2), "120%");
    assert_eq!(zoom_label(0.7), "70%");
}

#[test]
fn extracts_web_and_file_line_range_citations_skipping_code_fences() {
    let md = "\
See [Slint Docs](https://docs.rs/slint/latest/slint/) and bare https://www.example.org/guide.
Also inspect [panes.rs](file:///var/tmp/repo/src/panes.rs#L120-L145) and file:///var/tmp/repo/README.md#L10.
Duplicate link: https://docs.rs/slint/latest/slint/

```rust
// Ignored inside fenced code block: https://ignored.example.com/foo
```
";
    let cits = extract_citations(md);
    assert_eq!(cits.len(), 4, "expected 4 unique citations: {cits:?}");
    assert_eq!(cits[0].kind, "web");
    assert_eq!(cits[0].label, "docs.rs");
    assert_eq!(cits[0].title, "Slint Docs");
    assert_eq!(cits[1].kind, "web");
    assert_eq!(cits[1].label, "example.org");
    assert_eq!(cits[1].target, "https://www.example.org/guide");
    assert_eq!(cits[2].kind, "file");
    assert_eq!(cits[2].label, "panes.rs:L120-L145");
    assert_eq!(cits[3].kind, "file");
    assert_eq!(cits[3].label, "README.md:L10");

    let parsed = parse_file_url("file:///var/tmp/my%20dir/panes.rs#L120-L145").expect("valid file url");
    assert_eq!(parsed.0, PathBuf::from("/var/tmp/my dir/panes.rs"));
    assert_eq!(parsed.1, Some((120, 145)));
}

#[test]
fn computes_unified_diff_between_canvas_revisions() {
    let (same, add0, del0) = compute_unified_diff("a\nb\n", "a\nb\n");
    assert!(same.is_empty());
    assert_eq!((add0, del0), (0, 0));

    let old = "line 1\nline 2\nline 3\nline 4\n";
    let new = "line 1\nline 2 edited\nline 3\nline 4\nline 5\n";
    let (lines, adds, dels) = compute_unified_diff(old, new);
    assert_eq!(adds, 2);
    assert_eq!(dels, 1);
    assert!(lines.iter().any(|l| l.kind == "hunk"));
    assert!(lines.iter().any(|l| l.kind == "del" && l.text.contains("line 2")));
    assert!(lines.iter().any(|l| l.kind == "add" && l.text.contains("line 2 edited")));
    assert!(lines.iter().any(|l| l.kind == "add" && l.text.contains("line 5")));
}

#[test]
fn formats_highlight_to_steer_prompt_and_extracts_excerpt() {
    let doc = "First intro paragraph.\n\nSecond paragraph with café details\nspanning two lines.\n\nThird paragraph.";
    let offset = doc.find("café").unwrap() + 2; // inside multi-byte UTF-8 char
    let excerpt = excerpt_around_offset(doc, offset);
    assert_eq!(excerpt, "Second paragraph with café details\nspanning two lines.");

    let prompt = format_steer_prompt("Design Brief", &excerpt, "Tighten this section.");
    assert!(prompt.contains("Regarding \"Design Brief\":"));
    assert!(prompt.contains("> Second paragraph with café details\n> spanning two lines."));
    assert!(prompt.ends_with("Tighten this section."));

    let empty_instr = format_steer_prompt("Brief", "Key line", "");
    assert!(empty_instr.contains("> Key line"));
    assert!(empty_instr.contains("Please revise this section in place:"));
}
