#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::Value;

use super::*;

fn record(session: &str, home: &str, provider: &str) -> AgentRecord {
    AgentRecord {
        agent_id: format!("id-{session}"),
        session: session.to_string(),
        persona: session.to_uppercase(),
        backend: "codex".to_string(),
        codex_home: home.to_string(),
        codex_provider: provider.to_string(),
        ..AgentRecord::default()
    }
}

#[test]
fn bound_privacy_readers_are_the_owner_itself_its_binding_and_those_let_in() {
    let mut bound = record("ada", "/homes/ada", "theirs");
    let free = record("ben", "", "");
    let twin = record("cid", "/homes/ada", "theirs");
    let other_home = record("dot", "/homes/dot", "theirs");
    assert!(may_read(&Reader::Owner, &bound));
    assert!(may_read(&Reader::agent(&bound), &bound));
    assert!(may_read(&Reader::agent(&twin), &bound));
    assert!(!may_read(&Reader::agent(&free), &bound));
    assert!(!may_read(&Reader::agent(&other_home), &bound));
    assert!(!may_read(&Reader::Unknown, &bound));
    assert!(!may_read(&Reader::Elsewhere, &bound));
    // Every reader reads an agent that is not bound.
    assert!(may_read(&Reader::Unknown, &free));
    assert!(may_read(&Reader::agent(&bound), &free));
    bound.readers.push(free.agent_id.clone());
    assert!(may_read(&Reader::agent(&free), &bound));
}

#[test]
fn bound_privacy_applies_equally_to_bound_agy_acp_agents_and_separates_kinds() {
    let agy_record = |session: &str, home: &str, provider: &str| AgentRecord {
        agent_id: format!("id-{session}"),
        session: session.to_string(),
        persona: session.to_uppercase(),
        backend: clarp_backend::agy_acp::ID.to_string(),
        agy_home: home.to_string(),
        agy_provider: provider.to_string(),
        ..AgentRecord::default()
    };
    let mut bound_agy = agy_record("eva", "/profiles/eu", "vertex-eu");
    let twin_agy = agy_record("fay", "/profiles/eu", "vertex-eu");
    let other_agy = agy_record("gus", "/profiles/us", "vertex-us");
    let free_agy = agy_record("hal", "", "");
    let same_path_codex = record("cod", "/profiles/eu", "vertex-eu");

    assert!(bound_agy.bound());
    assert!(!bound_agy.speaks_to_cloud());
    assert!(may_read(&Reader::Owner, &bound_agy));
    assert!(may_read(&Reader::agent(&bound_agy), &bound_agy));
    assert!(may_read(&Reader::agent(&twin_agy), &bound_agy));
    assert!(!may_read(&Reader::agent(&other_agy), &bound_agy));
    assert!(!may_read(&Reader::agent(&free_agy), &bound_agy));
    assert!(!may_read(&Reader::agent(&same_path_codex), &bound_agy));
    assert!(!may_read(&Reader::Unknown, &bound_agy));
    assert!(!may_read(&Reader::Elsewhere, &bound_agy));

    assert!(read_with(&twin_agy, &bound_agy));
    assert!(!read_with(&other_agy, &bound_agy));
    assert!(!read_with(&same_path_codex, &bound_agy));

    bound_agy.readers.push(free_agy.agent_id.clone());
    assert!(may_read(&Reader::agent(&free_agy), &bound_agy));
}

/// A helper's words stand in its maker's line only where every reader of the maker reads
/// the helper too (issue 819).
#[test]
fn bound_privacy_a_helper_is_read_with_its_maker_only_where_its_makers_readers_read_it() {
    let free_maker = record("ben", "", "");
    let mut bound_maker = record("ada", "/homes/ada", "theirs");
    let free_helper = record("hal", "", "");
    let mut twin_helper = record("tia", "/homes/ada", "theirs");
    let own_helper = record("ola", "/homes/ola", "theirs");
    // A helper nobody is kept from reads with any maker.
    assert!(read_with(&free_helper, &free_maker));
    assert!(read_with(&free_helper, &bound_maker));
    // A bound helper of a maker that everyone reads, or one bound otherwise, does not.
    assert!(!read_with(&twin_helper, &free_maker));
    assert!(!read_with(&own_helper, &bound_maker));
    // Bound as its maker is: it does, until the maker lets in a reader it does not.
    assert!(read_with(&twin_helper, &bound_maker));
    bound_maker.readers.push(free_maker.agent_id.clone());
    assert!(!read_with(&twin_helper, &bound_maker));
    twin_helper.readers.push(free_maker.agent_id.clone());
    assert!(read_with(&twin_helper, &bound_maker));
    // The helper itself among its maker's readers is no reader it lacks.
    bound_maker.readers.push(twin_helper.agent_id.clone());
    assert!(read_with(&twin_helper, &bound_maker));
}

#[test]
fn bound_privacy_only_the_owner_changes_a_bound_agents_binding() {
    let bound = record("ada", "/homes/ada", "theirs");
    let free = record("ben", "", "");
    let twin = record("cid", "/homes/ada", "theirs");
    let unbound = Binding {
        codex_home: String::new(),
        codex_provider: String::new(),
        agy_home: String::new(),
        agy_provider: String::new(),
        cloud_speech: None,
    };
    let speaking = Binding {
        cloud_speech: Some(true),
        ..binding_of(&bound)
    };
    for to in [&unbound, &speaking] {
        assert!(!must_ask(&Reader::Owner, &bound, to));
        // Not even an agent bound as it is, nor one that cannot say whose turn it is.
        for reader in [Reader::agent(&free), Reader::agent(&twin), Reader::Unknown] {
            assert!(must_ask(&reader, &bound, to), "{reader:?}");
        }
    }
    // The binding as it is, asked again, and an agent that is not bound, ask nobody.
    assert!(!must_ask(
        &Reader::agent(&free),
        &bound,
        &binding_of(&bound)
    ));
    assert!(!must_ask(&Reader::agent(&free), &free, &speaking));
}

#[test]
fn bound_privacy_blanks_a_withheld_agents_objects_and_keeps_its_name_and_state() {
    let bound = record("ada", "/homes/ada", "theirs");
    let free = record("ben", "", "");
    let withheld = withheld_among([&bound, &free], &Reader::agent(&free)).unwrap();
    let mut answer = json!({"agents": [
        {"session": "ada", "agent_id": "id-ada", "name": "ADA", "state": "working",
         "busy": true, "last_message": "the customer's figures",
         "status_text": "Reading the ledger", "updated_at": 5,
         "live_activity": {"headline": "Running tests", "kind": "tool"},
         "tags": ["secret"]},
        {"session": "ben", "agent_id": "id-ben", "last_message": "hello"}
    ]});
    assert!(withheld.walk(&mut answer));
    let ada = &answer["agents"][0];
    assert_eq!(ada["session"], "ada");
    assert_eq!(ada["name"], "ADA");
    assert_eq!(ada["state"], "working");
    assert_eq!(ada["busy"], true);
    assert_eq!(ada["updated_at"], 5);
    assert_eq!(ada["last_message"], "");
    assert_eq!(ada["status_text"], "");
    assert_eq!(ada["live_activity"]["headline"], "");
    assert_eq!(ada["live_activity"]["kind"], "tool");
    assert_eq!(ada["tags"], json!([]));
    assert_eq!(ada["words_withheld"], true);
    assert_eq!(answer["agents"][1]["last_message"], "hello");
    assert!(answer["agents"][1].get("words_withheld").is_none());
    // A reader that may read everything has nothing withheld.
    assert!(withheld_among([&bound, &free], &Reader::agent(&bound)).is_none());
}

#[test]
fn bound_privacy_blanks_a_withheld_agents_events_in_a_stream() {
    let bound = record("ada", "/homes/ada", "theirs");
    let withheld = withheld_among([&bound], &Reader::Unknown).unwrap();
    let frame =
        b"id: 4\ndata: {\"type\":\"log-row\",\"session\":\"ada\",\"text\":\"secret\"}\n\n";
    let out = String::from_utf8(withheld.frame(frame)).unwrap();
    assert!(out.starts_with("id: 4\ndata: "), "{out}");
    assert!(!out.contains("secret"), "{out}");
    assert!(out.ends_with("\n\n"), "{out}");
    let other = b"data: {\"type\":\"log-row\",\"session\":\"ben\",\"text\":\"fine\"}\n\n";
    assert_eq!(withheld.frame(other), other.to_vec());
}

#[test]
fn bound_privacy_blanks_a_withheld_agents_chat_preview_as_its_row() {
    // A chat's preview on the event stream (feature `events_chat_previews`) names its
    // agent as its row does: a reader who may not read it gets its ids, numbers and state,
    // and no words.
    let bound = record("ada", "/homes/ada", "theirs");
    let withheld = withheld_among([&bound], &Reader::Unknown).unwrap();
    let preview = |session: &str| {
        let event = json!({
            "type": "agent-roster", "kind": "preview", "agent_id": format!("id-{session}"),
            "session": session,
            "fields": {
                "conversation_id": "c1", "head_revision": 7, "last_message_id": "m7",
                "last_message": "secret", "busy": true, "latest_state": "tool",
                "last_message_preview": {"kind": "file", "name": "secret.pdf", "own": false},
                "latest_state_ts": 5, "status_text": "Reading secret.md",
                "last_activity": 5,
            },
        });
        format!("data: {event}\n\n")
    };
    let out = String::from_utf8(withheld.frame(preview("ada").as_bytes())).unwrap();
    assert!(out.starts_with("data: ") && !out.contains("id: "), "{out}");
    let event: Value =
        serde_json::from_str(out.strip_prefix("data: ").unwrap().trim_end()).unwrap();
    assert!(!out.contains("secret"), "{out}");
    assert_eq!(event["kind"], "preview");
    assert_eq!(event["words_withheld"], true);
    let fields = &event["fields"];
    assert_eq!(fields["last_message"], "");
    assert_eq!(fields["last_message_preview"], Value::Null);
    assert_eq!(fields["status_text"], "");
    assert_eq!(
        (&fields["conversation_id"], &fields["last_message_id"]),
        (&json!("c1"), &json!("m7"))
    );
    assert_eq!(fields["head_revision"], 7);
    assert_eq!(fields["busy"], true);
    assert_eq!(fields["latest_state"], "tool");
    assert_eq!(fields["latest_state_ts"], 5);
    // A readable agent's preview goes as it is.
    let open = preview("ben");
    assert_eq!(withheld.frame(open.as_bytes()), open.as_bytes().to_vec());
}

#[test]
fn bound_privacy_leaves_out_the_rows_a_withheld_agents_event_carries() {
    let bound = record("ada", "/homes/ada", "theirs");
    let withheld = withheld_among([&bound], &Reader::Unknown).unwrap();
    let frame = concat!(
        "id: 9\ndata: {\"type\":\"transcript-updated\",\"session\":\"ada\",",
        "\"head_revision\":12,\"rows_from\":10,\"rows_latest\":12,",
        "\"rows_coordination\":{\"visibility\":\"hide\"},\"hidden_after\":{\"count\":2},",
        "\"rows\":[{\"id\":\"r1\",\"role\":\"assistant\",\"revision\":11,",
        "\"timestamp\":\"2026-11-26T05:00:00Z\",\"trace_id\":\"t1\",\"text\":\"secret\"}]}\n\n"
    );
    let out = String::from_utf8(withheld.frame(frame.as_bytes())).unwrap();
    let data = out.strip_prefix("id: 9\ndata: ").unwrap().trim_end();
    let event: Value = serde_json::from_str(data).unwrap();
    assert!(
        ["rows", "rows_latest", "rows_coordination", "hidden_after"]
            .iter()
            .all(|field| event.get(field).is_none()),
        "{event}"
    );
    assert_eq!(
        event["rows_from"], 10,
        "where the rows begin stays: the client reads /log"
    );
    assert_eq!(event["head_revision"], 12);
    assert_eq!(event["words_withheld"], true);
    // A mobile page is an object under the same protected field. The
    // transcript, its location and the list preview must disappear together.
    let page = concat!(
        "id: 10\ndata: {\"type\":\"transcript-updated\",\"session\":\"ada\",",
        "\"rows_from\":10,\"rows\":{\"turns\":[{\"text\":\"secret\"}],",
        "\"last_message\":\"secret\",\"cwd\":\"secret\",\"latest_revision\":12}}\n\n"
    );
    let filtered = String::from_utf8(withheld.frame(page.as_bytes())).unwrap();
    assert!(!filtered.contains("secret"));
    assert!(!filtered.contains("\"rows\":"));
    assert!(filtered.contains("\"rows_from\":10"));
    // A readable agent's rows go as they are.
    let open = frame.replace("\"ada\"", "\"ben\"");
    assert_eq!(withheld.frame(open.as_bytes()), open.as_bytes().to_vec());
}

#[test]
fn bound_privacy_messages_and_team_updates_of_a_bound_agent_carry_no_words() {
    let bound = record("ada", "/homes/ada", "theirs");
    let twin = record("cid", "/homes/ada", "theirs");
    let free = record("ben", "", "");
    let said = withheld_message(&bound, &free).unwrap();
    assert!(said.starts_with("ADA sent you a message."), "{said}");
    assert!(withheld_message(&bound, &twin).is_none());
    assert!(withheld_message(&free, &bound).is_none());
    assert!(withheld_update(&bound, &free).is_some());
    assert!(withheld_update(&bound, &twin).is_none());
}

fn is_test_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || attr.path().is_ident("cfg")
                && attr
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|arg| arg == "test")
    })
}

fn is_read_handler(expr: &syn::Expr) -> bool {
    struct ReadHandler(bool);
    impl<'ast> syn::visit::Visit<'ast> for ReadHandler {
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(path) = call.func.as_ref()
                && path
                    .path
                    .segments
                    .last()
                    .is_some_and(|seg| seg.ident == "get" || seg.ident == "any")
            {
                self.0 = true;
            }
            syn::visit::visit_expr_call(self, call);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "get" || call.method == "any" {
                self.0 = true;
            }
            syn::visit::visit_expr_method_call(self, call);
        }
    }
    let mut found = ReadHandler(false);
    syn::visit::visit_expr(&mut found, expr);
    found.0
}

struct DeclaredReads {
    file: String,
    loop_paths: Vec<(String, Vec<String>)>,
    found: Vec<(String, String)>,
}

impl<'ast> syn::visit::Visit<'ast> for DeclaredReads {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs = match item {
            syn::Item::Const(i) => i.attrs.as_slice(),
            syn::Item::Enum(i) => i.attrs.as_slice(),
            syn::Item::ExternCrate(i) => i.attrs.as_slice(),
            syn::Item::Fn(i) => i.attrs.as_slice(),
            syn::Item::ForeignMod(i) => i.attrs.as_slice(),
            syn::Item::Impl(i) => i.attrs.as_slice(),
            syn::Item::Macro(i) => i.attrs.as_slice(),
            syn::Item::Mod(i) => i.attrs.as_slice(),
            syn::Item::Static(i) => i.attrs.as_slice(),
            syn::Item::Struct(i) => i.attrs.as_slice(),
            syn::Item::Trait(i) => i.attrs.as_slice(),
            syn::Item::TraitAlias(i) => i.attrs.as_slice(),
            syn::Item::Type(i) => i.attrs.as_slice(),
            syn::Item::Union(i) => i.attrs.as_slice(),
            syn::Item::Use(i) => i.attrs.as_slice(),
            _ => &[],
        };
        if is_test_attr(attrs) {
            return;
        }
        syn::visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs = match item {
            syn::ImplItem::Const(i) => i.attrs.as_slice(),
            syn::ImplItem::Fn(i) => i.attrs.as_slice(),
            syn::ImplItem::Type(i) => i.attrs.as_slice(),
            syn::ImplItem::Macro(i) => i.attrs.as_slice(),
            _ => &[],
        };
        if is_test_attr(attrs) {
            return;
        }
        syn::visit::visit_impl_item(self, item);
    }

    fn visit_expr_for_loop(&mut self, loop_expr: &'ast syn::ExprForLoop) {
        let pushed = if let syn::Pat::Ident(ident) = loop_expr.pat.as_ref()
            && let syn::Expr::Array(array) = loop_expr.expr.as_ref()
        {
            let paths: Vec<String> = array
                .elems
                .iter()
                .filter_map(|elem| {
                    if let syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(text),
                        ..
                    }) = elem
                    {
                        Some(text.value())
                    } else {
                        None
                    }
                })
                .collect();
            if paths.is_empty() {
                false
            } else {
                self.loop_paths.push((ident.ident.to_string(), paths));
                true
            }
        } else {
            false
        };
        syn::visit::visit_expr_for_loop(self, loop_expr);
        if pushed {
            self.loop_paths.pop();
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        syn::visit::visit_expr_method_call(self, call);
        if call.method != "route" || call.args.len() != 2 {
            return;
        }
        let mut args = call.args.iter();
        let (Some(mut named), Some(handler)) = (args.next(), args.next()) else {
            return;
        };
        if !is_read_handler(handler) {
            return;
        }
        while let syn::Expr::Reference(reference) = named {
            named = reference.expr.as_ref();
        }
        if let syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(route),
            ..
        }) = named
        {
            let value = route.value();
            if value.starts_with('/') {
                self.found.push((value, self.file.clone()));
            }
            return;
        }
        // A path in a variable: the paths of the loop that gives it, else the
        // variable itself, which no class names, so the test says where it is.
        if let syn::Expr::Path(path) = named
            && let Some(ident) = path.path.get_ident()
        {
            let name = ident.to_string();
            if let Some((_, paths)) = self
                .loop_paths
                .iter()
                .rev()
                .find(|(bound, _)| *bound == name)
            {
                for route in paths {
                    self.found.push((route.clone(), self.file.clone()));
                }
            } else {
                self.found
                    .push((format!("<the path in {name}>"), self.file.clone()));
            }
        } else {
            self.found
                .push(("<dynamic route path>".to_string(), self.file.clone()));
        }
    }
}

/// Every `GET` route the Host declares, by the path it is declared with: parsed from the
/// production AST of every source file (skipping `#[cfg(test)]` items even when a file places
/// test helpers ahead of its `routes()`), so a route added anywhere is seen.
fn declared_reads() -> Vec<(String, String)> {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![src];
    let mut found = Vec::new();
    while let Some(path) = files.pop() {
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("tests") {
                continue;
            }
            for entry in std::fs::read_dir(&path).unwrap() {
                files.push(entry.unwrap().path());
            }
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name == "tests.rs" || file_name.ends_with("_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let ast = syn::parse_file(&text).unwrap();
        let mut visitor = DeclaredReads {
            file: path.display().to_string(),
            loop_paths: Vec::new(),
            found: Vec::new(),
        };
        syn::visit::visit_file(&mut visitor, &ast);
        found.extend(visitor.found);
    }
    found
}

#[test]
fn bound_privacy_every_read_route_has_a_class() {
    let declared = declared_reads();
    assert!(declared.len() > 100, "found {} routes", declared.len());
    assert!(
        declared.iter().any(|(route, _)| route == "/intentions")
            && declared
                .iter()
                .any(|(route, _)| route == "/intentions/{id}"),
        "production /intentions routes must remain visible past #[cfg(test)] helpers"
    );
    let unclassed: Vec<String> = declared
        .iter()
        .filter(|(route, _)| class_of(route).is_none())
        .map(|(route, file)| format!("{route} ({file})"))
        .collect();
    assert!(
        unclassed.is_empty(),
        "GET routes without a class in bound_privacy::CLASSES (say whether they answer \
         an agent's words): {unclassed:?}"
    );
    let stale: Vec<&str> = CLASSES
        .iter()
        .map(|(route, _)| *route)
        .filter(|route| !declared.iter().any(|(declared, _)| declared == route))
        .collect();
    assert!(
        stale.is_empty(),
        "classes of routes that are gone: {stale:?}"
    );
}

#[test]
fn bound_privacy_wildcard_and_double_slash_routes_never_bypass_via_query_params() {
    use clarp_privacy::routes::{About, Names, evaluate_named};

    let bound = record("ada", "/homes/ada", "theirs");
    let free = record("ben", "", "");
    let withheld = withheld_among([&bound, &free], &Reader::agent(&free)).unwrap();
    let resolve_persona = |agent: &str| match agent {
        "ada" | "id-ada" => Some("ADA".to_string()),
        "ben" | "id-ben" => Some("BEN".to_string()),
        _ => None,
    };

    // P1-1: `/terminal//ada?session=ben` must ignore `?session=ben` and fail closed.
    let uri: axum::http::Uri = "/terminal//ada?session=ben".parse().unwrap();
    let asked = guard::collect_asked(&uri, Names::Segment(1), |_| None, |_| None, |_| None);
    assert_eq!(
        evaluate_named(&asked, &withheld, resolve_persona),
        About::Nobody
    );

    // `/terminal/ada?session=ben` must evaluate `ada`, not `?session=ben`.
    let uri: axum::http::Uri = "/terminal/ada?session=ben".parse().unwrap();
    let asked = guard::collect_asked(&uri, Names::Segment(1), |_| None, |_| None, |_| None);
    assert_eq!(
        evaluate_named(&asked, &withheld, resolve_persona),
        About::Withheld("ADA".to_string())
    );

    // `/terminal/ben` resolves to readable agent `ben`.
    let uri: axum::http::Uri = "/terminal/ben".parse().unwrap();
    let asked = guard::collect_asked(&uri, Names::Segment(1), |_| None, |_| None, |_| None);
    assert_eq!(
        evaluate_named(&asked, &withheld, resolve_persona),
        About::Readable
    );

    // P1-1: `/artifacts//art-secret/html?session=ben` must fail closed (`About::Nobody`),
    // never trusting `?session=ben`.
    let resolve_artifact = |id: &str| match id {
        "art-secret" => Some("ada".to_string()),
        "art-public" => Some("ben".to_string()),
        _ => None,
    };
    let uri: axum::http::Uri = "/artifacts//art-secret/html?session=ben".parse().unwrap();
    let asked = guard::collect_asked(
        &uri,
        Names::Artifact(1),
        |_| None,
        |_| None,
        resolve_artifact,
    );
    assert_eq!(
        evaluate_named(&asked, &withheld, resolve_persona),
        About::Nobody
    );

    // `/artifacts/art-secret/html?session=ben` must be refused as withheld.
    let uri: axum::http::Uri = "/artifacts/art-secret/html?session=ben".parse().unwrap();
    let asked = guard::collect_asked(
        &uri,
        Names::Artifact(1),
        |_| None,
        |_| None,
        resolve_artifact,
    );
    assert_eq!(
        evaluate_named(&asked, &withheld, resolve_persona),
        About::Withheld("ADA".to_string())
    );

    // `/artifacts/art-public/html` is readable.
    let uri: axum::http::Uri = "/artifacts/art-public/html".parse().unwrap();
    let asked = guard::collect_asked(
        &uri,
        Names::Artifact(1),
        |_| None,
        |_| None,
        resolve_artifact,
    );
    assert_eq!(
        evaluate_named(&asked, &withheld, resolve_persona),
        About::Readable
    );

    // Query-addressed routes still honor `?session=...`.
    let uri: axum::http::Uri = "/log?session=ada".parse().unwrap();
    let asked = guard::collect_asked(&uri, Names::Query, |_| None, |_| None, |_| None);
    assert_eq!(
        evaluate_named(&asked, &withheld, resolve_persona),
        About::Withheld("ADA".to_string())
    );

    // Route-level wildcard slash guards reject leading/duplicate slashes.
    assert_eq!(crate::terminal::terminal_session_param("/ada"), None);
    assert_eq!(
        crate::terminal::terminal_session_param("ada//extra"),
        None
    );
    assert_eq!(
        crate::terminal::terminal_session_param("ada"),
        Some("ada")
    );
    assert_eq!(
        crate::library::artifact_rest_param("/art-secret/html"),
        None
    );
    assert_eq!(
        crate::library::artifact_rest_param("art-secret//html"),
        None
    );
    assert_eq!(
        crate::library::artifact_rest_param("art-secret/html"),
        Some("art-secret/html")
    );
}
