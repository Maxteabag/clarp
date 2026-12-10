use super::*;

mod fast_path_tests {
    use super::*;
use super::entries::refusal_from_lines;

    #[test]
    fn refusal_from_lines_matches_refusal_on_joined_output() {
        let cases: &[&[&str]] = &[
            &[],
            &["ok", "done"],
            &["  ", "<tool_use_error>Denied by policy</tool_use_error>"],
            &["  <tool_use_error>Line one", "line two</tool_use_error>  "],
            &["prefix <tool_use_error>not leading</tool_use_error>"],
        ];
        for lines in cases {
            assert_eq!(refusal_from_lines(lines), refusal(&lines.join("\n")), "lines={lines:?}");
        }
    }
}
