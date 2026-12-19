use std::fs;
use std::path::{Path, PathBuf};

use crate::chat::Action;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct ShellCall(PathBuf, String, i32);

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
    for ShellCall(cwd, source, status) in commands {
        // Operators need not be surrounded by spaces in shell input.
        let tokens = source
            .replace("&&", " && ")
            .replace(';', " ; ")
            .replace('|', " | ");
        let Some(words) = shlex::split(&tokens) else {
            actions.push(Action::Shell);
            continue;
        };
        for pipeline in words.split(|w| matches!(w.as_str(), "&&" | ";")) {
            for (stage, part) in pipeline.split(|w| w == "|").enumerate() {
                let Some((cmd, args)) = part.split_first() else {
                    continue;
                };
                let action = match cmd.as_str() {
                    "rg" | "grep" | "find" | "ls" => Action::Search,
                    "cat" | "head" | "tail" | "nl" | "sed" => {
                        let mut found = false;
                        for arg in args {
                            let path = cwd.join(crate::expand_home(arg));
                            if !arg.starts_with('-') && path.is_file() {
                                file(&path, &session, Action::Read, &mut actions);
                                found = true;
                            }
                        }
                        if stage > 0 || found || args.is_empty() {
                            continue;
                        }
                        Action::Shell
                    }
                    "git" => git(args, status),
                    _ => Action::Shell,
                };
                actions.push(action);
            }
        }
    }
    actions
}

fn git(mut args: &[String], status: i32) -> Action {
    while let Some((flag, rest)) = args.split_first() {
        args = match flag.as_str() {
            "--no-pager" => rest,
            "-C" | "-c" if !rest.is_empty() => &rest[1..],
            _ => break,
        };
    }
    match args.first().map(String::as_str) {
        Some(
            "status" | "diff" | "log" | "show" | "ls-files" | "blame" | "rev-parse" | "grep"
            | "shortlog" | "describe",
        ) => Action::GitInspect,
        Some("remote")
            if args
                .get(1)
                .is_none_or(|s| matches!(s.as_str(), "-v" | "--verbose" | "show" | "get-url")) =>
        {
            Action::GitInspect
        }
        Some("commit" | "push") if args.iter().any(|arg| arg == "--dry-run" || arg == "--help") => {
            Action::Shell
        }
        Some("commit") if status == 0 => Action::Commit,
        Some("push") if status == 0 && !args.iter().any(|arg| arg == "-n") => Action::Push,
        _ => Action::Shell,
    }
}

// Canonical paths deduplicate aliases (including ..) without persisting filenames.
fn file(path: &Path, session: &Path, action: fn(u64) -> Action, actions: &mut Vec<Action>) {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    if !path.starts_with(session) {
        let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
        actions.push(action(u64::from_le_bytes(
            digest[..8].try_into().expect("SHA-256 is 32 bytes"),
        )));
    }
}
