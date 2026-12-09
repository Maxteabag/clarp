use super::*;

#[test]
fn a_suggestion_is_labelled_by_its_last_folder() {
    assert_eq!(path_label("/home/fake/src/"), "src");
    assert_eq!(path_label("/home/fake/notes"), "notes");
    assert_eq!(path_label("~"), "~");
}

#[test]
fn catalog_choices_leave_out_the_default_row() {
    let values = vec![serde_json::json!({"id": "", "label": "Harness default"}), serde_json::json!({"id": "opus", "label": ""})];
    assert_eq!(choices(&values), vec![("opus".to_owned(), "opus".to_owned())]);
}
