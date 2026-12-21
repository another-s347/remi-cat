//! Hosts register their own storage. No policy is imposed on standalone CLI users.
use anyhow::{ensure, Result};
use std::{
    path::{Path, PathBuf},
    sync::RwLock,
};

static ROOTS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());
const MESSAGE: &str =
    "Desktop 的安装目录和数据目录禁止直接写入。修改已安装的 App 请在源码工作区申请 apps_dev_key，开发验证后通过发布流程更新。";

pub fn protect_storage(directory: &Path) -> Result<()> {
    let root = directory.canonicalize()?;
    let mut entries = ROOTS.write().unwrap_or_else(|e| e.into_inner());
    if !entries.contains(&root) {
        entries.push(root);
    }
    Ok(())
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DirectoryRules {
    pub deny_read: Vec<PathBuf>,
    pub deny_write: Vec<PathBuf>,
}

static RULES: RwLock<DirectoryRules> = RwLock::new(DirectoryRules {
    deny_read: Vec::new(),
    deny_write: Vec::new(),
});

pub fn set_directory_rules(rules: DirectoryRules) {
    *RULES.write().unwrap_or_else(|e| e.into_inner()) = rules;
}

// Take a single snapshot for the entire child policy.
pub fn directory_policy() -> DirectoryRules {
    let mut policy = RULES.read().unwrap_or_else(|e| e.into_inner()).clone();
    for root in ROOTS.read().unwrap_or_else(|e| e.into_inner()).iter() {
        if !policy.deny_write.contains(root) {
            policy.deny_write.push(root.clone());
        }
    }
    policy
}

pub fn check_read(path: &Path) -> Result<()> {
    let rules = RULES.read().unwrap_or_else(|e| e.into_inner());
    check_access(path, false, &rules.deny_read, "全局目录设置禁止读取此路径")
}

pub fn check_write(path: &Path, recursive: bool) -> Result<()> {
    let rules = RULES.read().unwrap_or_else(|e| e.into_inner());
    check_access(
        path,
        recursive,
        &rules.deny_write,
        "全局目录设置禁止写入此路径",
    )?;
    let roots = ROOTS.read().unwrap_or_else(|e| e.into_inner());
    check_access(path, recursive, &roots, MESSAGE)
}

fn check_access(path: &Path, recursive: bool, entries: &[PathBuf], message: &str) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    // Resolve symlinked parents for files which do not exist yet.
    let mut ancestor = path;
    while !ancestor.try_exists()? {
        // A missing component followed by ".." can change where create_dir_all
        // ends up after it creates that component.
        ensure!(
            ancestor.file_name().is_some(),
            "Cannot resolve write target"
        );
        ensure!(
            !ancestor.is_symlink(),
            "Cannot write through a dangling symlink"
        );
        let Some(parent) = ancestor.parent() else {
            return Ok(());
        };
        ancestor = parent;
    }
    let resolved = ancestor.canonicalize()?;
    for root in entries.iter() {
        ensure!(
            !resolved.starts_with(root) && !(recursive && root.starts_with(&resolved)),
            "{message}"
        );
    }
    Ok(())
}

// Only inspect hard links on actual write operations. Workspace browsing
// and approval path checks should not scan installed packages.
pub(super) fn check_file_write(path: &Path) -> Result<()> {
    check_write(path, false)?;
    #[cfg(unix)]
    if path.is_file() {
        use std::os::unix::fs::MetadataExt;
        let metadata = path.metadata()?;
        if metadata.nlink() > 1 {
            let entries = directory_policy().deny_write;
            // An existing hard link may name installed data without a lexical
            // relationship to the protected directory.
            for root in entries.iter().filter(|p| p.is_dir()) {
                let mut dirs = vec![root.clone()];
                while let Some(dir) = dirs.pop() {
                    for item in std::fs::read_dir(dir)? {
                        let item = item?;
                        let kind = item.file_type()?;
                        if kind.is_dir() {
                            dirs.push(item.path());
                        } else if kind.is_file() {
                            let other = item.metadata()?;
                            ensure!(
                                other.dev() != metadata.dev() || other.ino() != metadata.ino(),
                                MESSAGE
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

// A sibling repository may contain the sources of an installed App. Shell
// and filesystem access to it must not be a fallback for opening a document.
pub(super) fn check_external_source(path: &Path, cwd: &Path) -> Result<()> {
    if ROOTS.read().unwrap_or_else(|e| e.into_inner()).is_empty() {
        return Ok(());
    }
    let Some(existing) = path.ancestors().find_map(|p| p.canonicalize().ok()) else {
        return Ok(());
    };
    if cwd
        .canonicalize()
        .is_ok_and(|root| existing.starts_with(root))
    {
        return Ok(());
    }
    for dir in existing.ancestors() {
        let manifest = dir.join("manifest.json");
        if !manifest
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 1024 * 1024)
        {
            continue;
        }
        if let Some(value) = std::fs::read(manifest)
            .ok()
            .and_then(|s| serde_json::from_slice::<serde_json::Value>(&s).ok())
        {
            ensure!(!(value["appId"].is_string() && value["runtime"]["abi"]=="remi-js/1"),
                "目标是其他工作区的 Remi App 源码。打开文档请用 apps_open。开发或修复请在对应工作区申请 apps_dev_key。");
        }
    }
    Ok(())
}

fn host_path(text: &str) -> PathBuf {
    #[cfg(windows)]
    if let Some((drive, path)) = text.strip_prefix("/mnt/").and_then(|s| s.split_once('/')) {
        if drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() {
            return PathBuf::from(format!("{drive}:/{path}"));
        }
    }
    PathBuf::from(text)
}

// An accidental-use guard for direct commands, not a sandbox for arbitrary scripts.
pub fn check_shell(command: &str, cwd: &Path) -> Result<()> {
    if crate::approval::is_readonly_shell_command(command) {
        return Ok(());
    }
    check_write(cwd, false)?;
    let workspace = host_path(&cwd.to_string_lossy());
    for word in command.split(|c: char| c.is_whitespace() || "'\"()=,;<>".contains(c)) {
        if word.starts_with('/') || word.starts_with("../") || word.as_bytes().get(1) == Some(&b':')
        {
            check_external_source(&workspace.join(host_path(word)), &workspace)?;
        }
    }
    let entries = ROOTS.read().unwrap_or_else(|e| e.into_inner());
    if entries.is_empty() {
        return Ok(());
    }
    let command = command.to_ascii_lowercase().replace('\\', "/");
    for root in entries.iter() {
        let normalized = root
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        let path = normalized.trim_start_matches("//?/");
        ensure!(!command.contains(path), MESSAGE);
        if let Some((_, suffix)) = path.split_once(":/") {
            ensure!(!command.contains(&format!("/{suffix}")), MESSAGE);
        }
        if let Some((_, name)) = path.rsplit_once('/') {
            ensure!(
                !command.contains(&format!(".remi-cat/{name}"))
                    && !command.contains(&format!("{name}/packages/")),
                MESSAGE
            );
        }
    }
    Ok(())
}

#[test]
fn managed_files_are_not_project_sources() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("portable-apps");
    std::fs::create_dir(&root)?;
    protect_storage(&root)?;
    assert!(check_write(&root.join("new"), false).is_err());
    assert!(check_write(dir.path(), true).is_err());
    assert!(check_write(&dir.path().join("missing/../portable-apps/new"), false).is_err());
    #[cfg(unix)]
    {
        std::fs::write(root.join("state.db"), "original")?;
        let link = dir.path().join("hard-link");
        std::fs::hard_link(root.join("state.db"), &link)?;
        assert!(check_file_write(&link).is_err());
    }
    assert!(check_shell("echo test > ~/.remi-cat/portable-apps/state.db", dir.path()).is_err());
    assert!(check_shell(
        r"Set-Content C:\Users\user\.remi-cat\PORTABLE-APPS\packages\foo",
        dir.path()
    )
    .is_err());
    check_shell(
        "grep -c feature ~/.remi-cat/portable-apps/packages/app/code.js",
        dir.path(),
    )?;
    let repo = dir.path().join("sibling");
    let cwd = dir.path().join("project");
    std::fs::create_dir(&repo)?;
    std::fs::create_dir(&cwd)?;
    std::fs::write(
        repo.join("manifest.json"),
        r#"{"appId":"id","runtime":{"abi":"remi-js/1"}}"#,
    )?;
    check_shell("cat ../sibling/manifest.json", &cwd)?;
    assert!(check_shell(r#"python3 -c "open('../sibling/data.js','w')""#, &cwd).is_err());
    assert!(check_external_source(&repo.join("data.js"), &cwd).is_err());
    check_external_source(&repo.join("data.js"), &repo)?;
    check_write(&dir.path().join("project/manifest.json"), false)?;
    check_shell("node --check project/logic/main.js", dir.path())?;
    #[cfg(unix)]
    {
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias)?;
        assert!(check_write(&alias.join("new"), false).is_err());
    }
    Ok(())
}
