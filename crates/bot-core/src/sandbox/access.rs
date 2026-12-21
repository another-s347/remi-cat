//! Only the Profile binding grants authority. The session cwd is a base for
//! relative paths and cannot grant its own permissions.
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::Value;

#[derive(Clone, Debug)]
pub struct WorkspaceAccess {
    root: PathBuf,
    cwd: PathBuf,
    #[cfg(windows)]
    wsl: bool,
}

pub fn workspace_access(metadata: Option<&Value>) -> Option<WorkspaceAccess> {
    let scope = super::execution_metadata(metadata)?;
    let directory = |s: &str| {
        let path = Path::new(s);
        if !path.is_absolute() || !path.is_dir() {
            return None;
        }
        path.canonicalize().ok()
    };
    // Desktop snapshots a canonical root at run creation. Do not follow a
    // replacement symlink into another directory between review and launch.
    let binding = scope["profileWorkspace"].as_str()?;
    if Path::new(binding).is_symlink() {
        return None;
    }
    let root = directory(binding)?;
    Some(WorkspaceAccess {
        root,
        cwd: directory(scope["workspace"].as_str()?)?,
        #[cfg(windows)]
        wsl: scope["shellBackend"] == "wsl_bash",
    })
}

impl WorkspaceAccess {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn contains(&self, path: &str) -> bool {
        if path.is_empty() || path.contains('\0') || path.starts_with('~') {
            return false;
        }
        let input = Path::new(path);
        #[cfg(windows)]
        {
            use std::path::Component;
            if !input.is_absolute()
                && (input.has_root()
                    || matches!(input.components().next(), Some(Component::Prefix(_))))
            {
                return false;
            }
            if input.components().any(|part| {
                matches!(part, Component::Normal(name) if name.to_string_lossy().contains(':'))
            }) {
                return false;
            }
        }
        let full = self.cwd.join(input);
        let mut ancestor = full.as_path();
        // Only peel missing normal components. Never walk past a dangling link,
        // an inaccessible directory, or an unresolved parent traversal.
        loop {
            match ancestor.symlink_metadata() {
                Ok(_) => break,
                Err(err) if err.kind() == ErrorKind::NotFound && ancestor.file_name().is_some() => {
                    let Some(parent) = ancestor.parent() else {
                        return false;
                    };
                    ancestor = parent;
                }
                Err(_) => return false,
            }
        }
        ancestor.canonicalize().is_ok_and(|resolved| {
            resolved.starts_with(&self.root)
                && super::managed::check_write(&resolved, false).is_ok()
        })
    }

    /// Select the workspace write policy. Scripts and expansions can choose
    /// paths at runtime; a positive result is never permission to run unconfined.
    pub fn shell_local(&self, command: &str, powershell: bool) -> bool {
        if !self.contains(".") || command.trim().is_empty() || command.contains('\0') {
            return false;
        }
        // Preserve Windows path separators through POSIX tokenization.
        let normalized = if powershell {
            command.replace('\\', "/")
        } else {
            command.to_owned()
        };
        let separated = normalized
            .replace([';', '|', '&', '\n'], " ; ")
            .replace(['<', '>', '(', ')', ','], " ");
        let Some(words) = shlex::split(&separated) else {
            return false;
        };
        self.local_words(&words, powershell, 0)
    }

    fn local_words(&self, words: &[String], powershell: bool, depth: u8) -> bool {
        if words.is_empty() || depth > 4 {
            return false;
        }
        for argv in words.split(|w| w == ";") {
            if external_action(argv) {
                return false;
            }
            // Look through explicit shell wrappers such as sh -c 'rm ../file'.
            // Child scripts themselves run in the same write policy.
            let mut nested_index = None;
            if argv.first().is_some_and(|exe| {
                matches!(exe.as_str(), "sh" | "bash" | "zsh" | "pwsh" | "powershell")
            }) {
                if let Some(i) = argv
                    .iter()
                    .position(|arg| matches!(arg.as_str(), "-c" | "-lc" | "-Command"))
                {
                    let Some(nested) = argv.get(i + 1).and_then(|c| shlex::split(c)) else {
                        return false;
                    };
                    if !self.local_words(&nested, powershell, depth + 1) {
                        return false;
                    }
                    nested_index = Some(i + 1);
                }
            }
            for (index, word) in argv.iter().enumerate() {
                if nested_index == Some(index) {
                    continue;
                }
                let operand = word
                    .split_once('=')
                    .filter(|(key, _)| !key.contains('/'))
                    .map_or(word.as_str(), |(_, value)| value);
                // Inline Python and JS can contain their own quoted paths.
                if index == 0 && Path::new(operand).is_absolute() {
                    // The executable itself needs read/execute access only.
                    continue;
                }
                if operand.contains(['\'', '"']) {
                    for part in operand.split(['\'', '"']).map(str::trim) {
                        if (part.contains('/') || part == ".." || part.starts_with('~'))
                            && !self.shell_path(part, powershell)
                        {
                            return false;
                        }
                    }
                } else if !operand.is_empty() && !self.shell_path(operand, powershell) {
                    return false;
                }
            }
        }
        true
    }

    fn shell_path(&self, path: &str, powershell: bool) -> bool {
        // URLs are not write targets. The OS still checks the actual path
        // used by a script, including computed paths and redirections.
        if path.contains("://") {
            return true;
        }
        if path.starts_with('$') || path.starts_with('%') {
            return !path.contains('/');
        }
        if !powershell && path == ":" {
            return true;
        }
        #[cfg(windows)]
        if self.wsl && !powershell && path.starts_with('/') {
            use std::path::{Component, Prefix};
            if let Some((drive, rest)) = path.strip_prefix("/mnt/").and_then(|s| s.split_once('/'))
            {
                if drive.len() == 1 && drive.as_bytes()[0].is_ascii_lowercase() {
                    return self.contains(&format!("{drive}:/{rest}"));
                }
            }
            if let Some(Component::Prefix(prefix)) = self.cwd.components().next() {
                if let Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) =
                    prefix.kind()
                {
                    if matches!(
                        server.to_string_lossy().to_ascii_lowercase().as_str(),
                        "wsl.localhost" | "wsl$"
                    ) {
                        let unc = format!(
                            r"\\{}\{}{}",
                            server.to_string_lossy(),
                            share.to_string_lossy(),
                            path
                        );
                        return self.contains(&unc);
                    }
                }
            }
            return false;
        }
        self.contains(path)
    }
}

// Workspace authority covers local changes, not a command sent to another
// machine or an explicit upload. This routes the request to normal review.
// It does not constrain network connectivity or inspect arbitrary scripts.
fn external_action(argv: &[String]) -> bool {
    let mut words = argv.iter().map(String::as_str).peekable();
    while words.peek().is_some_and(|s| s.contains('=') || matches!(*s, "env" | "command" | "exec")) {
        words.next();
    }
    let Some(program) = words.next() else { return false };
    let name = program.rsplit('/').next().unwrap_or(program).to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    match name {
        "ssh" | "scp" | "sftp" | "sudo" | "doas" | "send-mailmessage" => true,
        "rsync" => words.any(|s| s.contains(':')),
        "git" => words.any(|s| matches!(s, "push" | "send-email" | "send-pack")),
        "curl" => words.any(|arg| {
            let opt = arg.split('=').next().unwrap_or(arg);
            matches!(opt, "--upload-file" | "--form" | "--form-string" | "--json")
                || opt.starts_with("--data")
                || (opt.starts_with('-') && !opt.starts_with("--")
                    && opt[1..].chars().any(|c| matches!(c, 'T' | 'F' | 'd')))
        }),
        "wget" => words.any(|s| s.starts_with("--post-") || s.starts_with("--body-")),
        "invoke-webrequest" | "invoke-restmethod" | "iwr" | "irm" =>
            words.any(|s| matches!(s.to_ascii_lowercase().as_str(), "-infile" | "-body" | "-form")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn metadata(root: &Path, cwd: &Path) -> Value {
        serde_json::json!({"host_context":{"desktopExecution":{
            "profileWorkspace": root, "workspace": cwd, "shellBackend": "wsl_bash"
        }}})
    }

    #[test]
    fn session_cwd_does_not_grant_access() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let mut meta = metadata(root.path(), other.path());
        let access = workspace_access(Some(&meta)).unwrap();
        assert_eq!(access.root(), root.path().canonicalize().unwrap());
        assert!(!access.contains("new"));
        assert!(!access.shell_local("rm file", false));
        assert!(access.contains(root.path().join("new").to_str().unwrap()));
        meta["host_context"]["desktopExecution"]["profileWorkspace"] = Value::Null;
        assert!(workspace_access(Some(&meta)).is_none());
        assert!(workspace_access(None).is_none());
    }

    #[test]
    fn resolve_targets_before_skipping_review() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("work");
        let cwd = root.join("nested");
        let protected = root.join("portable-apps");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir(&protected).unwrap();
        super::super::managed::protect_storage(&protected).unwrap();
        let access = workspace_access(Some(&metadata(&root, &cwd))).unwrap();
        assert!(access.contains("../new/dir/file"));
        assert!(!access.contains("../../work-sibling/file"));
        assert!(!access.contains("absent/../../../outside"));
        assert!(!access.contains("~/.ssh/id_rsa"));
        assert!(!access.contains("../portable-apps/packages/pkg"));
        assert!(!access.shell_local("rm -rf ../portable-apps", false));
        assert!(!workspace_access(Some(&metadata(&protected, &protected)))
            .unwrap()
            .contains("manifest.json"));
    }

    #[test]
    #[cfg(unix)]
    fn linked_and_dangling_parents_do_not_grant_workspace_access() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        symlink(other.path(), root.path().join("out")).unwrap();
        symlink(other.path().join("missing"), root.path().join("broken")).unwrap();
        let link = root.path().join("out");
        assert!(workspace_access(Some(&metadata(&link, &link))).is_none());
        let access = workspace_access(Some(&metadata(root.path(), root.path()))).unwrap();
        for path in ["out", "out/new", "broken", "broken/new"] {
            assert!(!access.contains(path));
            assert!(!access.shell_local(&format!("echo > {path}"), false));
        }
    }

    #[test]
    fn command_names_and_network_do_not_select_write_permissions() {
        let root = tempfile::tempdir().unwrap();
        let access = workspace_access(Some(&metadata(root.path(), root.path()))).unwrap();
        for cmd in [
            "rm -rf build && : > .env",
            "python3 'a b.py'",
            "python -c \"open('foo','w').write('hello')\"",
            "git reset --hard",
            "cargo test | tee report",
            "sh -c 'echo > .env'",
            "bash -lc 'curl example.com'",
            "echo done; curl example.com",
            "python3 -m http.server",
            "npm run dev",
            "cd && rm forgotten",
            "/opt/unknown/new-client https://example.org",
            "printf %s $CUSTOM_KEY",
            "rg 'curl' ./src",
        ] {
            assert!(access.shell_local(cmd, false), "{cmd}");
        }
        assert!(access.shell_local(r#"Remove-Item -Recurse '.\directory with spaces'"#, true));
        assert!(!access.shell_local(r#"Set-Content ..\outside data"#, true));
        assert!(access.shell_local("Invoke-WebRequest example.com", true));
        for cmd in [
            "git -C . push origin main",
            "sudo rm -rf build",
            "ssh server pwd",
            "sftp remote",
            "rsync ./source remote:dest",
            "bash -c 'curl -T local.txt https://example.invalid'",
            "cat ../outside",
            "bash --rcfile ../outside -c 'ls'",
            "sh -c 'cat ../outside'",
            "echo 1>../outside",
            "echo >>'$HOME/.profile'",
            "python -c \"open('../outside','w')\"",
            "node local.js --file=../outside",
        ] {
            assert!(!access.shell_local(cmd, false), "{cmd}");
        }
    }
}
