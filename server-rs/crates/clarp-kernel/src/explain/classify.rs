use serde_json::Value;

use crate::{python, tools};

use super::*;

/// A shell command, told as one of the kinds there are templates for, or not.
pub fn classify_shell(command: &str, key: &str) -> Value {
    let malformed = || abstain("malformed", "unknown", "shell", &[]);
    let compound = || abstain("compound", "compound", "shell", &[]);
    let Some(mut command) = strip_wrapper(command) else {
        return malformed();
    };
    if command.contains("<<") || command.contains('#') {
        let Some(lifted) = lift_heredocs(&command) else {
            return compound();
        };
        if lifted
            .bodies
            .iter()
            .any(|(body, quoted)| expanding(body, *quoted))
        {
            return compound();
        }
        if !lifted.bodies.is_empty() {
            return classify_heredoc(&lifted.text);
        }
        command = lifted.text;
    }
    let mut parts = match segments(&command) {
        Err(()) => return malformed(),
        Ok(None) => return compound(),
        Ok(Some(parts)) => parts,
    };
    let mut cwd = String::new();
    if parts.len() >= 2 && parts[0].1 == "&&" {
        let Some(first) = tools::shell_split(&parts[0].0) else {
            return malformed();
        };
        if first.len() == 2 && first[0] == "cd" {
            cwd.clone_from(&first[1]);
            parts.remove(0);
        }
    }
    // A `| head -n N` or `| tail -N` at the end only shortens what is shown.
    if parts.len() == 2 && parts[0].1 == "|" && SHORTENED.is_match(&parts[1].0) {
        parts.truncate(1);
    }
    if parts.len() != 1 || parts[0].0.is_empty() {
        return compound();
    }
    let Some(words) = tools::shell_split(&parts[0].0) else {
        return malformed();
    };
    // Assignments and wrappers only change how the command runs. `sudo` stays: it says
    // with whose rights.
    let words = &words[peel(&words, false)..];
    if words.is_empty() {
        return malformed();
    }
    classify_words(words, &cwd, key)
}

fn classify_words(words: &[String], cwd: &str, key: &str) -> Value {
    let base = last_part(&words[0]);
    let said = signature(words);
    let said = said.as_str();
    let (flags, args) = flags_and_args(&words[1..], &VALUE_FLAGS);
    if PRIVILEGED.contains(&base) {
        return abstain("privileged", "privileged", said, &[]);
    }
    if ["ls", "tree", "dir"].contains(&base) {
        if args.len() > 1 {
            return abstain("multiple_targets", "list", said, &[]);
        }
        let directory = args.first().copied().unwrap_or(cwd);
        return matched("list_directory", &[("directory", directory)], said);
    }
    if base == "pwd" {
        return matched("show_current_directory", &[], said);
    }
    if READ.contains(&base) {
        let files: Vec<&str> = args
            .iter()
            .copied()
            .filter(|arg| !python::isdigit(arg))
            .collect();
        return match files[..] {
            [file] => matched("read_file", &[("file", file)], said),
            _ => abstain("multiple_targets", "read", said, &[]),
        };
    }
    if base == "sed" {
        if flags
            .iter()
            .any(|flag| flag.starts_with("-i") || *flag == "--in-place")
        {
            return match args[..] {
                [_, file] => matched("edit_file", &[("file", file)], said),
                _ => abstain("uncertain", "edit", said, &[]),
            };
        }
        if flags.contains(&"-n") && args.len() == 2 && LINES_OF.is_match(args[0]) {
            return matched("read_file", &[("file", args[1])], said);
        }
        return abstain("uncertain", "unknown", said, &[]);
    }
    if SEARCH.contains(&base) {
        if flags.contains(&"-f") || flags.contains(&"--file") {
            return abstain("uncertain", "search", said, &[]);
        }
        if flags.contains(&"--files") {
            return match args[..] {
                [] => matched("find_files", &[("directory", cwd)], said),
                [directory] => matched("find_files", &[("directory", directory)], said),
                _ => abstain("multiple_targets", "list", said, &[]),
            };
        }
        let named = after(words, &["-e", "--regexp"]).unwrap_or_default();
        let (pattern, paths) = if !named.is_empty() {
            // Named by a flag: every other word that is no flag is where to search.
            let others = words[1..].iter().filter(|word| *word != named);
            (named, flags_and_args(others, &VALUE_FLAGS).1)
        } else if let Some((pattern, paths)) = args.split_first() {
            (*pattern, paths.to_vec())
        } else {
            return abstain("malformed", "search", said, &[]);
        };
        let directory = match paths[..] {
            [] => cwd,
            [directory] => directory,
            _ => "",
        };
        let named = [("pattern", pattern), ("directory", directory)];
        return matched("search_text", &named, said);
    }
    if base == "find" {
        let acts = [
            "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprintf", "-fls",
        ];
        if words.iter().any(|word| acts.contains(&word.as_str())) {
            return abstain("find_action", "compound", said, &[]);
        }
        let directory = match words.get(1) {
            Some(first) if !first.starts_with('-') => first.as_str(),
            _ => cwd,
        };
        let pattern = after(words, &["-name", "-iname", "-path", "-ipath"]).unwrap_or_default();
        let named = [("pattern", pattern), ("directory", directory)];
        return matched("find_files", &named, said);
    }
    if base == "fd" || base == "fdfind" {
        let acts = ["-x", "--exec", "-X", "--exec-batch"];
        if flags.iter().any(|flag| acts.contains(flag)) {
            return abstain("find_action", "compound", said, &[]);
        }
        if args.len() > 2 {
            return abstain("multiple_targets", "list", said, &[]);
        }
        let pattern = args.first().copied().unwrap_or_default();
        let directory = args.get(1).copied().unwrap_or(cwd);
        let named = [("pattern", pattern), ("directory", directory)];
        return matched("find_files", &named, said);
    }
    if ["rm", "rmdir", "unlink"].contains(&base) {
        if args.is_empty() {
            return abstain("malformed", "delete", said, &[]);
        }
        let recursive = base == "rm"
            && flags.iter().any(|flag| {
                *flag == "--recursive"
                    || (!flag.starts_with("--") && flag[1..].contains(['r', 'R']))
            });
        let id = if recursive {
            "delete_recursive"
        } else {
            "delete_path"
        };
        let path = if args.len() == 1 { args[0] } else { "" };
        return matched(id, &[("path", path)], said);
    }
    if base == "mkdir" {
        return match args[..] {
            [directory] => matched("create_directory", &[("directory", directory)], said),
            _ => abstain("multiple_targets", "write", said, &[]),
        };
    }
    if base == "curl" || base == "wget" {
        let uploads = [
            "-d",
            "--data",
            "--data-raw",
            "--data-binary",
            "--data-urlencode",
            "-F",
            "--form",
            "-T",
            "--upload-file",
            "--json",
            "--post-data",
            "--post-file",
            "--body-data",
            "--body-file",
        ];
        let method = after(words, &["-X", "--request", "--method"]).unwrap_or("GET");
        let asks = ["GET", "HEAD"].contains(&method.to_uppercase().as_str());
        if flags.iter().any(|flag| uploads.contains(flag)) || !asks {
            return abstain("network_upload", "network", said, &[]);
        }
        let urls: Vec<&String> = words[1..]
            .iter()
            .filter(|word| WEB.is_match(word))
            .collect();
        let [url] = urls[..] else {
            return abstain("uncertain", "network", said, &[]);
        };
        let host = host_of(url);
        return matched("fetch_url", &[("host", host.as_str())], said);
    }
    if base == "git" {
        return classify_git(words);
    }
    let tests = base == "pytest" || base == "py.test";
    let through_python = words.len() >= 3
        && (words[0] == "python" || words[0] == "python3")
        && words[1] == "-m"
        && words[2] == "pytest";
    if tests || through_python {
        let valued = ["-k", "-m", "-n", "-p", "-c", "--rootdir", "--maxfail", "-o"];
        let from = if tests { 1 } else { 3 };
        let (_, targets) = flags_and_args(&words[from..], &valued);
        let target = if targets.len() == 1 { targets[0] } else { "" };
        return matched("run_tests", &[("target", target)], said);
    }
    if SCRIPT.contains(&base) || SCRIPT_FILE.is_match(base) {
        return abstain("script_run", "execute", said, &[]);
    }
    if MUTATING.contains(&base) {
        return abstain("mutating_program", "execute", said, &[]);
    }
    if BUILTINS.contains(&base) {
        return abstain("shell_builtin", "unknown", said, &[]);
    }
    let candidates: Vec<String> = args
        .iter()
        .filter(|arg| (1..=240).contains(&arg.chars().count()))
        .map(|arg| (*arg).to_string())
        .collect();
    // Only one thing a program is given may differ between two uses that count as the
    // same: everything else, the values of its options too, is part of what it is asked.
    let lone = match &candidates[..] {
        [lone] => Some(lone.as_str()),
        _ => None,
    };
    let mut shape = vec![text(&words[0])];
    shape.extend(words[1..].iter().map(|word| match lone {
        Some(lone) if lone == word => text("{arg}"),
        _ => text(word),
    }));
    let display = if NAME.is_match(base) { base } else { "?" };
    let signed = format!(
        "{display} #{}",
        identity(key, "shell", &Value::Array(shape))
    );
    abstain("unknown_program", "unknown", &signed, &candidates)
}

fn classify_git(words: &[String]) -> Value {
    let mut rest = &words[1..];
    while let Some(first) = rest.first() {
        match first.as_str() {
            "--no-pager" => rest = &rest[1..],
            "-C" | "-c" => rest = rest.get(2..).unwrap_or_default(),
            _ => break,
        }
    }
    let Some((command, more)) = rest.split_first() else {
        return abstain("malformed", "unknown", &signature(words), &[]);
    };
    let (flags, args) = flags_and_args(more, &VALUE_FLAGS);
    let said = format!("git {command}");
    let simple = match command.as_str() {
        "status" => Some("git_status"),
        "diff" => Some("git_diff"),
        "log" => Some("git_log"),
        "pull" if args.is_empty() => Some("git_pull"),
        "commit" => Some("git_commit"),
        _ => None,
    };
    if let Some(id) = simple {
        return matched(id, &[], &said);
    }
    if command == "push" {
        let forced = [
            "-f",
            "--force",
            "--force-with-lease",
            "--delete",
            "-d",
            "--mirror",
            "--prune",
        ];
        if flags.iter().any(|flag| forced.contains(flag))
            || args.len() > 2
            || args
                .iter()
                .any(|arg| arg.contains(':') || arg.starts_with('+'))
        {
            return abstain("unmapped_git", "network", &said, &[]);
        }
        let remote = args.first().copied().unwrap_or_default();
        let branch = args.get(1).copied().unwrap_or_default();
        return matched("git_push", &[("remote", remote), ("branch", branch)], &said);
    }
    if command == "grep" && !args.is_empty() {
        let directory = if args.len() == 2 { args[1] } else { "" };
        let named = [("pattern", args[0]), ("directory", directory)];
        return matched("search_text", &named, &said);
    }
    if command == "ls-files" {
        let directory = if args.len() == 1 { args[0] } else { "" };
        return matched("find_files", &[("directory", directory)], &said);
    }
    abstain("unmapped_git", "unknown", &said, &[])
}

