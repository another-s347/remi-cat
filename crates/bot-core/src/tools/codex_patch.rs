//! Parse Codex patches into sandbox file operations.
//! Context anchors and EOF markers are matched against the original file.
use super::{ParsedPatchOp, PatchHunk};
use anyhow::{bail, ensure, Result};

const BEGIN: &str = "*** Begin Patch";
const END: &str = "*** End Patch";
const EOF: &str = "*** End of File";
const MOVE: &str = "*** Move to: ";

pub(super) fn recognizes(text: &str) -> bool {
    text.trim_start().lines().next() == Some(BEGIN)
}

fn path(raw: &str) -> Result<String> {
    let path = raw.trim();
    ensure!(
        !path.is_empty() && !path.contains('\0'),
        "invalid patch path"
    );
    // Unlike diff headers, a/ and b/ are literal directories here.
    Ok(path.to_owned())
}

pub(super) fn parse(text: &str) -> Result<Vec<ParsedPatchOp>> {
    let lines: Vec<_> = text.trim().lines().collect();
    ensure!(lines.last() == Some(&END), "missing {END}");
    let mut i = 1;
    let mut ops = Vec::new();
    while i < lines.len() - 1 {
        let header = lines[i];
        i += 1;
        let op = if let Some(file) = header.strip_prefix("*** Add File: ") {
            let mut content = String::new();
            while let Some(line) = lines[i].strip_prefix('+') {
                content.push_str(line);
                content.push('\n');
                i += 1;
            }
            ParsedPatchOp::Add {
                path: path(file)?,
                content,
            }
        } else if let Some(file) = header.strip_prefix("*** Delete File: ") {
            ParsedPatchOp::Delete { path: path(file)? }
        } else if let Some(file) = header.strip_prefix("*** Update File: ") {
            let path = path(file)?;
            let move_to = lines[i].strip_prefix(MOVE).map(self::path).transpose()?;
            i += usize::from(move_to.is_some());
            let mut hunks = Vec::new();
            while !lines[i].starts_with("*** ") {
                let mut anchors = Vec::new();
                let start = i;
                while lines[i] == "@@" || lines[i].starts_with("@@ ") {
                    if let Some(anchor) = lines[i].strip_prefix("@@ ") {
                        anchors.push(anchor.to_owned());
                    }
                    i += 1;
                }
                ensure!(
                    i > start || hunks.is_empty(),
                    "expected @@ at line {}",
                    i + 1
                );
                let mut old = String::new();
                let mut new = String::new();
                let mut changed = false;
                while !lines[i].starts_with("*** ") && !lines[i].starts_with("@@") {
                    let line = lines[i];
                    match line.as_bytes().first() {
                        Some(b'+') => {
                            new.push_str(&line[1..]);
                            new.push('\n');
                            changed = true;
                        }
                        Some(b'-') => {
                            old.push_str(&line[1..]);
                            old.push('\n');
                            changed = true;
                        }
                        Some(b' ') | None => {
                            let context = line.strip_prefix(' ').unwrap_or("");
                            for side in [&mut old, &mut new] {
                                side.push_str(context);
                                side.push('\n');
                            }
                        }
                        _ => bail!(
                            "invalid hunk line {} in {path}: expected space, + or -",
                            i + 1
                        ),
                    }
                    i += 1;
                }
                ensure!(changed, "empty change at line {} in {path}", start + 1);
                let at_eof = lines[i] == EOF;
                hunks.push(PatchHunk {
                    old,
                    new,
                    at_eof,
                    anchors,
                });
                if at_eof {
                    i += 1;
                    break;
                }
            }
            ensure!(
                move_to.is_some() || !hunks.is_empty(),
                "no changes for {path}"
            );
            ParsedPatchOp::Update {
                path,
                hunks,
                move_to,
            }
        } else {
            bail!("expected Add, Update or Delete File at patch line {i}");
        };
        ops.push(op);
    }
    ensure!(!ops.is_empty(), "patch contains no file changes");
    Ok(ops)
}

// Require a unique whole-line match, including overlapping candidates. Never
// re-match lines inserted by an earlier hunk in the same patch.
fn locate(lines: &[&str], target: &[&str], start: usize, eof: bool, path: &str) -> Result<usize> {
    if target.is_empty() {
        return Ok(lines.len());
    }
    for exact in [true, false] {
        let mut matches =
            lines[start..]
                .windows(target.len())
                .enumerate()
                .filter(|(offset, window)| {
                    (!eof || start + offset + target.len() == lines.len())
                        && window.iter().zip(target).all(|(line, expected)| {
                            if exact {
                                line == expected
                            } else {
                                line.trim_end() == expected.trim_end()
                            }
                        })
                });
        if let Some((offset, _)) = matches.next() {
            ensure!(
                matches.next().is_none(),
                "ambiguous hunk in {path}; add more context or an @@ anchor"
            );
            return Ok(start + offset);
        }
    }
    bail!("patch context did not match {path}; re-read the file and retry")
}

pub(super) fn apply(path: &str, content: &str, hunks: &[PatchHunk]) -> Result<String> {
    let lines: Vec<_> = content.lines().collect();
    let mut offsets: Vec<_> = std::iter::once(0)
        .chain(content.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    if !content.ends_with('\n') && !content.is_empty() {
        offsets.push(content.len());
    }
    let newline = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut cursor = 0;
    let mut out = String::with_capacity(content.len());
    for hunk in hunks {
        let mut start = cursor;
        for anchor in &hunk.anchors {
            start = locate(&lines, &[anchor], start, false, path)? + 1;
        }
        let old: Vec<_> = hunk.old.lines().collect();
        let index = locate(&lines, &old, start, hunk.at_eof, path)?;
        out.push_str(&content[offsets[cursor]..offsets[index]]);
        cursor = index + old.len();
        if old.is_empty() && !out.is_empty() && !out.ends_with('\n') {
            out.push_str(newline);
        }
        let replacement =
            if cursor == lines.len() && !content.is_empty() && !content.ends_with('\n') {
                hunk.new.strip_suffix('\n').unwrap_or(&hunk.new)
            } else {
                &hunk.new
            };
        out.push_str(&replacement.replace('\n', newline));
    }
    out.push_str(&content[offsets[cursor]..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::sandbox::NoSandbox;
    use crate::tools::{apply_patch_to_sandbox, patch_review_summary};
    use serde_json::json;
    use std::fs;

    #[tokio::test]
    async fn multi_file_edit_moves_only_after_matching_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = NoSandbox::new(dir.path().into());
        fs::write(dir.path().join("source"), "a\r\nx\r\nb\r\nx").unwrap();
        fs::write(dir.path().join("obsolete"), "old").unwrap();
        let patch = "*** Begin Patch\n*** Add File: a/has spaces\n+ok\n*** Update File: source\n*** Move to: b/result\n@@ b\n-x\n+y\n*** End of File\n*** Delete File: obsolete\n*** End Patch";
        apply_patch_to_sandbox(&sandbox, patch, None).await.unwrap();
        assert_eq!(fs::read(dir.path().join("a/has spaces")).unwrap(), b"ok\n");
        assert_eq!(
            fs::read(dir.path().join("b/result")).unwrap(),
            b"a\r\nx\r\nb\r\ny"
        );
        assert!(!dir.path().join("source").exists());
        assert!(!dir.path().join("obsolete").exists());
    }

    #[tokio::test]
    async fn invalid_edits_leave_existing_files_and_destinations_alone() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = NoSandbox::new(dir.path().into());
        fs::write(dir.path().join("source"), "x\nx\n").unwrap();
        fs::write(dir.path().join("taken"), "existing").unwrap();
        for edit in [
            "@@\n-x\n+y\n*** End Patch",
            "@@\n-x\n+y",
            "*** Move to: taken\n*** End Patch",
            "*** Move to: new\n*** End Patch",
        ] {
            let patch = format!(
                "*** Begin Patch\n*** Add File: new\n+content\n*** Update File: source\n{edit}"
            );
            assert!(apply_patch_to_sandbox(&sandbox, &patch, None)
                .await
                .is_err());
            assert!(!dir.path().join("new").exists());
            assert_eq!(fs::read(dir.path().join("source")).unwrap(), b"x\nx\n");
            assert_eq!(fs::read(dir.path().join("taken")).unwrap(), b"existing");
        }
    }

    #[test]
    fn move_review_checks_both_paths_in_the_effective_directory() {
        let dir = tempfile::tempdir().unwrap();
        let meta = json!({"host_context":{"desktopExecution":{
            "workspace": dir.path(), "profileWorkspace": dir.path()
        }}});
        let args = json!({"workdir":"src", "patch":"*** Begin Patch\n*** Update File: old\n*** Move to: new\n*** End Patch"});
        let summary = patch_review_summary(&args).unwrap();
        assert_eq!(summary["files"][0]["path"], "src/old");
        assert_eq!(summary["files"][1]["path"], "src/new");
        for (from, to) in [("old", "../outside"), ("../outside", "new")] {
            let args = json!({"patch":format!("*** Begin Patch\n*** Update File: {from}\n*** Move to: {to}\n*** End Patch")});
            assert!(!crate::approval::workspace_local(
                "apply_patch",
                &args,
                Some(&meta)
            ));
        }
    }
}
