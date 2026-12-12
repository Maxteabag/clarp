//! Machine-readable proof measurements for the offline visual report.
use beauty_compiler::{color, readability};
use clarp_core::reading_theme::{grammar, themes};
use serde_json::json;

fn main() {
    let mut reports = vec![];
    for spec in themes() {
        let id = spec["id"].as_str().unwrap();
        let verified = beauty_compiler::validate(spec.clone()).expect("compiled theme still valid");
        assert_eq!(grammar(id), verified.grammar, "generated grammar for {id}");
        assert_eq!(
            clarp_core::reading_theme::paint(id),
            verified.paint,
            "generated palette for {id}"
        );
        let rgb = |key: &str| color::parse_rgb(spec[key].as_str().unwrap()).unwrap();
        let pairs: Vec<_> = color::pair_rules()
            .map(|(fg, bg, ratio, lc)| {
                let signed = color::apca(rgb(fg), rgb(bg));
                let contrast = color::contrast(rgb(fg), rgb(bg));
                assert!(signed.abs() >= lc && contrast >= ratio);
                json!([fg, bg, contrast, signed, ratio, lc])
            })
            .collect();
        let levels =
            ["sunken", "window", "raised", "control"].map(|role| color::oklch(rgb(role)).0);
        let elevation = levels
            .windows(2)
            .map(|s| (s[1] - s[0]).abs())
            .fold(f64::INFINITY, f64::min);
        let (vision, (first, second), delta) = readability::signal_separation(spec)
            .into_iter()
            .min_by(|a, b| a.2.total_cmp(&b.2))
            .unwrap();
        reports.push(json!({
            "id": id, "levels": levels, "minimumStep": elevation,
            "signal": [vision.name(), first, second, delta],
            "pairs": pairs, "readingChecks": readability::measure(spec).len(),
            "reduced": verified.grammar.duration_ms(true),
        }));
    }
    println!("{}", json!(reports));
}
