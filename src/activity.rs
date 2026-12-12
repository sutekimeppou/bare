use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tree_sitter::{Node, Parser};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Read(u64),
    Edit(u64),
    #[serde(alias = "list")]
    Search,
    GitInspect,
    Git,
    Commit,
    Push,
    #[serde(alias = "check", alias = "test", alias = "build")]
    Shell,
}

#[derive(Deserialize)]
struct ShellCall(PathBuf, String, i32, Vec<(Vec<String>, i32)>);

#[derive(Deserialize)]
struct Events(Vec<(String, PathBuf)>, Vec<ShellCall>);

pub fn collect(dir: &Path, session: &Path) -> Vec<Action> {
    let path = dir.join("activity");
    let mut actions = Vec::new();
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 1024 * 1024)
    {
        return actions;
    }
    let Ok(data) = fs::read(path) else {
        return actions;
    };
    let Ok(Events(files, commands)) = serde_json::from_slice(&data) else {
        return actions;
    };
    let session = session
        .canonicalize()
        .unwrap_or_else(|_| session.to_owned());
    for (operation, path) in files {
        let action = match operation.as_str() {
            "read" => Action::Read,
            "write" => Action::Edit,
            _ => continue,
        };
        file(&path, &session, action, &mut actions);
    }
    if commands.is_empty() {
        return actions;
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .unwrap();
    let mut inferred = Vec::new();
    for ShellCall(cwd, source, status, git) in commands {
        shell(&mut parser, (cwd, source, status), &session, &mut inferred);
        // A trailing command can mask an earlier failure. Prefer Git's own
        // exit codes for this invocation, keeping any non-Git activity.
        if !git.is_empty() {
            inferred.retain(|action| {
                !matches!(
                    action,
                    Action::Git | Action::GitInspect | Action::Commit | Action::Push
                )
            });
            for (args, code) in git {
                let args: Vec<_> = args.iter().map(String::as_str).collect();
                if let Some(action) = git_action(&args, Some(code)) {
                    inferred.push(action);
                }
            }
        }
        actions.append(&mut inferred);
    }
    actions
}

// Canonical paths deduplicate aliases (including ..) without persisting filenames.
fn file(path: &Path, session: &Path, action: fn(u64) -> Action, actions: &mut Vec<Action>) {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    if !path.starts_with(session) {
        let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
        actions.push(action(u64::from_le_bytes(digest[..8].try_into().unwrap())));
    }
}

fn shell(
    parser: &mut Parser,
    call: (PathBuf, String, i32),
    session: &Path,
    actions: &mut Vec<Action>,
) {
    let (cwd, source, status) = call;
    let source = source.as_str();
    let Some(tree) = parser
        .parse(source, None)
        .filter(|t| !t.root_node().has_error())
    else {
        actions.push(Action::Shell);
        return;
    };
    let root = tree.root_node();
    let mut pending: Vec<_> = root
        .named_children(&mut root.walk())
        .filter(|n| n.kind() != "comment")
        .map(|n| (n, None))
        .collect();
    if let Some(last) = pending.last_mut() {
        last.1 = Some(status);
    }
    pending.reverse();
    let mut unknown = pending.is_empty();
    let mut errexit = false;
    while let Some((node, exit)) = pending.pop() {
        // A background job returns success before the command finishes.
        let background = node.next_sibling().is_some_and(|n| n.kind() == "&");
        let exit = exit.filter(|_| !background);
        let node = unwrap_stderr(node, source);
        let text = &source[node.byte_range()];
        if text == "set -e" && status == 0 && !background {
            errexit = true;
            continue;
        }
        if matches!(
            text.split_whitespace().next(),
            Some("exit" | "exec" | "cd" | "set")
        ) {
            unknown = true;
            break;
        }
        // Only a successful list proves both sides ran. Even set -e allows a
        // failed left-hand side of && to skip its right-hand side and continue.
        if node.kind() == "list"
            && exit == Some(0)
            && node.child(1).is_some_and(|n| n.kind() == "&&")
        {
            let start = pending.len();
            pending.extend(
                node.named_children(&mut node.walk())
                    .filter(|n| n.kind() != "comment")
                    .map(|n| (n, exit)),
            );
            pending[start..].reverse();
            continue;
        }
        if node.kind() == "list"
            && let Some(action) = git_list(node, source)
        {
            actions.push(action);
            continue;
        }
        let mut primary = node;
        if node.kind() == "pipeline" {
            let mut cursor = node.walk();
            let mut stages = node.named_children(&mut cursor);
            if let Some(first) = stages.next() {
                primary = unwrap_stderr(first, source);
            }
            unknown |= !stages.all(|stage| is_filter(unwrap_stderr(stage, source), source));
        }
        // Only standalone foreground commands inherit proof from set -e.
        let exit = if primary != node || background {
            None
        } else if errexit && node.kind() == "command" {
            Some(0)
        } else {
            exit
        };
        unknown |= !command(primary, source, &cwd, exit, session, actions);
    }
    if unknown {
        actions.push(Action::Shell);
    }
}

fn unwrap_stderr<'a>(node: Node<'a>, source: &str) -> Node<'a> {
    if node.kind() == "redirected_statement" {
        let mut cursor = node.walk();
        let mut redirects = node.children_by_field_name("redirect", &mut cursor);
        let allowed = ["2>&1", "2>/dev/null", "2> /dev/null"];
        if redirects.all(|n| allowed.contains(&&source[n.byte_range()])) {
            return node.child_by_field_name("body").unwrap_or(node);
        }
    }
    node
}

fn literal(n: Node) -> bool {
    match n.kind() {
        "word" | "number" | "raw_string" | "string_content" => true,
        "command_name" | "string" | "concatenation" => n.named_children(&mut n.walk()).all(literal),
        _ => false,
    }
}

fn words(node: Node, source: &str) -> Option<Vec<String>> {
    if node.kind() != "command" || !node.named_children(&mut node.walk()).all(literal) {
        return None;
    }
    shlex::split(&source[node.byte_range()])
}

fn ranges(script: &str) -> bool {
    script.split(';').all(|part| {
        part.trim()
            .strip_suffix('p')
            .is_some_and(|s| s.split(',').all(|n| n == "$" || n.parse::<usize>().is_ok()))
    })
}

fn head_args<'a>(args: &'a [&str]) -> &'a [&'a str] {
    let number = |n: &str| n.trim_start_matches(['-', '+']).parse::<usize>().is_ok();
    match args {
        ["-n" | "-c", n, files @ ..] if number(n) => files,
        [n, files @ ..]
            if n.starts_with(['-', '+']) && number(n.trim_start_matches(['-', 'n', 'c'])) =>
        {
            files
        }
        _ => args,
    }
}

fn is_filter(node: Node, source: &str) -> bool {
    let Some(words) = words(node, source) else {
        return false;
    };
    let args: Vec<_> = words.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["head" | "tail", rest @ ..] => head_args(rest).is_empty(),
        ["sed", "-n", script] => ranges(script),
        ["rg" | "grep" | "cut" | "uniq" | "wc" | "tr", ..] => true,
        ["sort", rest @ ..] => !rest
            .iter()
            .any(|s| s.starts_with("-o") || s.starts_with("--output")),
        _ => false,
    }
}

// With a masked or failed chain only the first command is certain to have
// run. Count it once, and suppress the chain only if every step is inspection.
fn git_list(node: Node, source: &str) -> Option<Action> {
    let mut pending = vec![node];
    let mut action = Action::GitInspect;
    while let Some(node) = pending.pop() {
        let node = unwrap_stderr(node, source);
        if node.kind() == "list" {
            pending.extend(
                node.named_children(&mut node.walk())
                    .filter(|n| n.kind() != "comment"),
            );
            continue;
        }
        let words = words(node, source)?;
        let args: Vec<_> = words.iter().map(String::as_str).collect();
        let ["git", rest @ ..] = args.as_slice() else {
            return None;
        };
        if !matches!(git_action(rest, None)?, Action::GitInspect) {
            action = Action::Git;
        }
    }
    Some(action)
}

fn git_action(mut args: &[&str], exit: Option<i32>) -> Option<Action> {
    while let ["-C" | "-c", _, tail @ ..] | ["--no-pager", tail @ ..] = args {
        args = tail;
    }
    let [sub, rest @ ..] = args else { return None };
    if *sub == "help" || sub.starts_with('-') {
        return None;
    }
    Some(match *sub {
        "status" | "diff" | "log" | "show" | "blame" | "rev-parse" | "ls-files" => {
            Action::GitInspect
        }
        "remote" if matches!(rest, [] | ["-v" | "--verbose"] | ["show" | "get-url", ..]) => {
            Action::GitInspect
        }
        "commit" | "push" if exit == Some(0) => {
            // Commit's status formats imply --dry-run. Its -n means --no-verify.
            let preview = rest.iter().take_while(|&&arg| arg != "--").any(|arg| {
                if arg.starts_with("--") {
                    let flag = arg.split('=').next().unwrap_or_default();
                    flag == "--help"
                        || "--dry-run".starts_with(flag)
                        || (*sub == "commit"
                            && ["--short", "--porcelain", "--long", "--null"]
                                .iter()
                                .any(|option| option.starts_with(flag)))
                } else {
                    arg.starts_with('-') && arg.contains(if *sub == "push" { 'n' } else { 'z' })
                }
            });
            if preview {
                Action::Git
            } else if *sub == "commit" {
                Action::Commit
            } else {
                Action::Push
            }
        }
        _ => Action::Git,
    })
}

fn command(
    node: Node,
    source: &str,
    cwd: &Path,
    exit: Option<i32>,
    session: &Path,
    actions: &mut Vec<Action>,
) -> bool {
    let Some(words) = words(node, source) else {
        return false;
    };
    let args: Vec<_> = words.iter().map(String::as_str).collect();
    const FIND_WRITES: &[&str] = &[
        "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprintf", "-fprint0", "-fls",
    ];
    let informational = ["--help", "--version", "-V", "--type-list"];
    let options = args.split(|a| *a == "--").next().unwrap_or_default();
    let status = exit.unwrap_or(0);
    let action = match args.as_slice() {
        _ if options.iter().any(|arg| informational.contains(arg)) => return false,
        ["rg" | "git", "-h", ..] => return false,
        ["rg" | "grep", rest @ ..] if !rest.is_empty() && matches!(status, 0 | 1) => Action::Search,
        ["git", rest @ ..] => match git_action(rest, exit) {
            Some(action) => action,
            None => return false,
        },
        _ if status != 0 => return false,
        ["ls" | "tree", ..] => Action::Search,
        ["find", rest @ ..] if !rest.iter().any(|s| FIND_WRITES.contains(s)) => Action::Search,
        _ => {
            let files = match args.as_slice() {
                ["nl", "-ba", files @ ..] | ["cat" | "nl", files @ ..] => files,
                ["head" | "tail", rest @ ..] => head_args(rest),
                ["sed", "-n", script, files @ ..] if ranges(script) => files,
                _ => return false,
            };
            let separated = files.strip_prefix(&["--"]);
            let files = separated.unwrap_or(files);
            let mut complete = !files.is_empty();
            for &name in files {
                let path = match name
                    .strip_prefix("~/")
                    .and_then(|s| std::env::home_dir().map(|h| h.join(s)))
                {
                    Some(path) => path,
                    None => cwd.join(name),
                };
                let option = separated.is_none() && name.starts_with('-');
                if option || name == "-" || name.contains(['*', '?', '[', '{']) || !path.is_file() {
                    complete = false;
                } else {
                    file(&path, session, Action::Read, actions);
                }
            }
            return complete;
        }
    };
    actions.push(action);
    true
}
