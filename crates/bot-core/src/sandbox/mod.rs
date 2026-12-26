use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use remi_agentloop::prelude::CancellationToken;
use tokio::process::Command;
use tokio::sync::Mutex;

mod access;
mod launch;
mod session;
pub use session::{ShellSession, HostShellPermit};
pub use access::{workspace_access, WorkspaceAccess};
pub use launch::{set_shell_launcher, shell_grant, shell_write_dirs, ShellLaunch};
pub(crate) use launch::{bind_reviewed, for_shell};
mod bash;
pub mod managed;
mod path;
#[cfg(feature = "experimental-pty")]
mod pty;
use bash::{
    run_command_with_timeout, run_named_bash, shell_command_args, shell_startup_script, user_shell,
    BashSession, BashTaskRegistry,
};
use path::{
    absolute_existing_dir, current_host_user_spec, resolve_local_existing_path, resolve_local_path,
    resolve_workspace_existing_path, resolve_workspace_writable_dir_path,
    resolve_workspace_writable_file_path,
};
#[cfg(feature = "experimental-pty")]
pub use pty::PtyProcess as SandboxPtyProcess;

pub type SandboxFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

const BASH_TASK_RETAIN: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxBashStatus {
    Completed,
    Running,
    Cancelled,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxBashOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub status: SandboxBashStatus,
    pub pid: Option<String>,
    pub os_pid: Option<u32>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxConfig {
    Disabled { host_dir: PathBuf },
    NoSandbox { host_dir: PathBuf },
    Docker(DockerSandboxConfig),
}

impl SandboxConfig {
    pub fn from_env(data_dir: PathBuf, bash_mode: crate::tools::BashMode) -> Self {
        let kind = std::env::var("REMI_SANDBOX_KIND")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase());
        let host_dir = std::env::var("REMI_SANDBOX_HOST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| data_dir.clone());
        match kind.as_deref() {
            Some("docker") => Self::Docker(DockerSandboxConfig::from_env(host_dir)),
            Some("no_sandbox") | Some("no-sandbox") | Some("local") => Self::NoSandbox { host_dir },
            Some("disabled") => Self::Disabled { host_dir },
            _ => match bash_mode {
                crate::tools::BashMode::Local => Self::NoSandbox { host_dir },
                crate::tools::BashMode::Docker => Self::Disabled { host_dir },
            },
        }
    }

    pub fn bash_enabled(&self) -> bool {
        !matches!(self, Self::Disabled { .. })
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Disabled { .. } => "disabled",
            Self::NoSandbox { .. } => "no_sandbox",
            Self::Docker(_) => "docker",
        }
    }

    pub fn host_dir(&self) -> &Path {
        match self {
            Self::Disabled { host_dir } | Self::NoSandbox { host_dir } => host_dir,
            Self::Docker(config) => &config.host_dir,
        }
    }

    pub fn with_host_dir(mut self, host_dir: PathBuf) -> Self {
        match &mut self {
            Self::Disabled { host_dir: current } | Self::NoSandbox { host_dir: current } => {
                *current = host_dir;
            }
            Self::Docker(config) => config.host_dir = host_dir,
        }
        self
    }

    pub fn workspace_root_label(&self) -> String {
        match self {
            Self::Disabled { host_dir } | Self::NoSandbox { host_dir } => {
                host_dir.display().to_string()
            }
            Self::Docker(config) => config.container_dir.clone(),
        }
    }

    pub fn build(&self) -> Result<std::sync::Arc<dyn Sandbox>> {
        match self {
            Self::Disabled { host_dir } | Self::NoSandbox { host_dir } => {
                Ok(std::sync::Arc::new(NoSandbox::new(host_dir.clone())))
            }
            Self::Docker(config) => Ok(std::sync::Arc::new(DockerSandbox::new(config.clone()))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerSandboxConfig {
    pub host_dir: PathBuf,
    pub container_dir: String,
    pub image: String,
    pub container_name: String,
    pub user: Option<String>,
}

impl DockerSandboxConfig {
    pub fn from_env(host_dir: PathBuf) -> Self {
        Self {
            host_dir,
            container_dir: std::env::var("REMI_SANDBOX_CONTAINER_DIR")
                .unwrap_or_else(|_| "/workspace".to_string()),
            image: std::env::var("REMI_SANDBOX_IMAGE")
                .unwrap_or_else(|_| "mcr.microsoft.com/devcontainers/base:bookworm".to_string()),
            container_name: std::env::var("REMI_SANDBOX_CONTAINER_NAME")
                .unwrap_or_else(|_| "remi-cat-sandbox".to_string()),
            user: std::env::var("REMI_SANDBOX_USER")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .or_else(current_host_user_spec),
        }
    }
}

pub trait Sandbox: Send + Sync {
    fn kind(&self) -> &'static str;
    fn for_workspace(&self, _root: &Path, _grant: Option<PathBuf>, _write_dirs: Vec<PathBuf>) -> Option<Arc<dyn Sandbox>> { None }
    fn workspace_root_label(&self) -> String;
    /// Resolve an existing inspection target without creating the workspace.
    /// Unsupported environments never fall back to the local filesystem.
    fn inspection_path<'a>(&'a self, _path: &'a str, _script: bool) -> SandboxFuture<'a, PathBuf> {
        Box::pin(async { anyhow::bail!("inspection unavailable") })
    }
    fn read<'a>(&'a self, path: &'a str) -> SandboxFuture<'a, Vec<u8>>;
    fn metadata<'a>(&'a self, path: &'a str) -> SandboxFuture<'a, SandboxMetadata>;
    fn write<'a>(&'a self, path: &'a str, content: &'a [u8]) -> SandboxFuture<'a, ()>;
    /// Create a new patch destination without overwriting an existing file.
    /// A move must authorize both paths before removing the original.
    fn create_patched_file<'a>(
        &'a self,
        path: &'a str,
        content: &'a [u8],
        move_from: Option<&'a str>,
    ) -> SandboxFuture<'a, ()> {
        Box::pin(async move {
            if move_from.is_some() {
                anyhow::bail!("this sandbox does not support moving files");
            }
            self.write(path, content).await
        })
    }
    fn replace<'a>(
        &'a self,
        path: &'a str,
        old: &'a str,
        new: &'a str,
    ) -> SandboxFuture<'a, ReplaceResult>;
    fn mkdir<'a>(&'a self, path: &'a str, recursive: bool) -> SandboxFuture<'a, ()>;
    fn remove<'a>(&'a self, path: &'a str, recursive: bool) -> SandboxFuture<'a, ()>;
    fn list<'a>(&'a self, path: &'a str) -> SandboxFuture<'a, Vec<String>>;
    fn bash<'a>(
        &'a self,
        command: &'a str,
        named: Option<&'a str>,
        timeout_ms: u64,
        cancel: Option<CancellationToken>,
    ) -> SandboxFuture<'a, SandboxBashOutput>;
    fn bash_poll<'a>(&'a self, pid: &'a str) -> SandboxFuture<'a, SandboxBashOutput>;
    fn bash_cancel<'a>(&'a self, pid: &'a str) -> SandboxFuture<'a, SandboxBashOutput>;
    #[cfg(feature = "experimental-pty")]
    fn bash_pty<'a>(
        &'a self,
        command: &'a str,
        rows: u16,
        cols: u16,
        cancel: CancellationToken,
    ) -> SandboxFuture<'a, SandboxPtyProcess>;
}

async fn create_patch_destination(
    dest: &Path,
    content: &[u8],
    source: Option<&Path>,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    if let Some(source) = source {
        let meta = tokio::fs::symlink_metadata(source).await?;
        anyhow::ensure!(meta.is_file(), "can only move a regular file");
        managed::check_read(source)?;
        managed::check_write(source, false)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            options.mode(meta.permissions().mode() & 0o777);
        }
    }
    managed::check_file_write(dest)?;
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = options.open(dest).await?;
    let written = async {
        file.write_all(content).await?;
        file.flush().await
    }
    .await;
    drop(file);
    if let Err(err) = written {
        let _ = tokio::fs::remove_file(dest).await;
        return Err(err.into());
    }
    if let Some(source) = source {
        tokio::fs::remove_file(source)
            .await
            .context("destination created but could not remove source")?;
    }
    Ok(())
}

pub(crate) fn execution_metadata(metadata: Option<&serde_json::Value>) -> Option<&serde_json::Value> {
    metadata?.get("host_context")?.get("desktopExecution")
}

pub(crate) fn for_execution(
    default: &Arc<dyn Sandbox>,
    metadata: Option<&serde_json::Value>,
) -> Arc<dyn Sandbox> {
    execution_metadata(metadata)
        .and_then(|scope| scope["workspace"].as_str())
        .map(Path::new)
        .and_then(|root| {
            let grant = workspace_access(metadata).map(|scope| scope.root().to_owned());
            default.for_workspace(root, grant, Vec::new())
        })
        .unwrap_or_else(|| Arc::clone(default))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxMetadata {
    pub len: u64,
    pub is_dir: bool,
    pub modified_ms: Option<u64>,
}

fn sandbox_metadata_from_std(metadata: std::fs::Metadata) -> SandboxMetadata {
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64);
    SandboxMetadata {
        len: metadata.len(),
        is_dir: metadata.is_dir(),
        modified_ms,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceResult {
    Replaced,
    NotFound,
    MultipleMatches(usize),
}

#[derive(Debug, Clone)]
pub struct NoSandbox {
    host_permit: Option<HostShellPermit>,
    grant: Option<PathBuf>,
    write_dirs: Vec<PathBuf>,
    root: PathBuf,
    workspaces: Arc<std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<NoSandbox>>>>,
    sessions: Arc<Mutex<std::collections::HashMap<String, Arc<Mutex<BashSession>>>>>,
    tasks: BashTaskRegistry,
}

impl NoSandbox {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            host_permit: None,
            grant: None,
            write_dirs: Vec::new(),
            workspaces: Default::default(),
            sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
            tasks: BashTaskRegistry::new(),
        }
    }

    fn local_workspace(&self, root: &Path) -> Self {
        if self.root == root { return self.clone(); }
        let mut workspaces = self.workspaces.lock().unwrap();
        workspaces.entry(root.to_path_buf())
            .or_insert_with(|| Arc::new(NoSandbox::new(root.to_path_buf())))
            .as_ref().clone()
    }

    fn check_source(&self, path: &Path) -> Result<()> {
        if let Some(root) = &self.grant {
            if path.ancestors().find_map(|p| p.canonicalize().ok()).is_some_and(|p| p.starts_with(root)) {
                return Ok(());
            }
        }
        managed::check_external_source(path, &self.root)
    }

    async fn bash_once(
        &self,
        command: &str,
        timeout_ms: u64,
        cancel: Option<CancellationToken>,
    ) -> Result<SandboxBashOutput> {
        tokio::fs::create_dir_all(&self.root)
            .await
            .context("creating sandbox root")?;
        let shell = user_shell();
        let plan = launch::plan(self.host_permit.as_ref(), &self.root, self.grant.as_deref(), &self.write_dirs, command, &shell, shell_command_args(&shell, command))?;
        let mut cmd = Command::new(plan.executable);
        cmd.args(plan.args);
        cmd.current_dir(&self.root);
        run_command_with_timeout(cmd, timeout_ms, None, self.tasks.clone(), cancel).await
    }

    async fn bash_named(
        &self,
        named: &str,
        command: &str,
        timeout_ms: u64,
        cancel: Option<CancellationToken>,
    ) -> Result<SandboxBashOutput> {
        tokio::fs::create_dir_all(&self.root)
            .await
            .context("creating sandbox root")?;
        let shell = user_shell();
        let args = bash::shell_session_args(&shell).into_iter().map(str::to_owned).collect();
        let plan = launch::plan(self.host_permit.as_ref(), &self.root, self.grant.as_deref(), &self.write_dirs, command, &shell, args)?;
        // Never reuse an existing named process under a different policy.
        let key = bash::session_key(named, &plan)?;
        run_named_bash(
            &self.sessions,
            self.tasks.clone(),
            &key,
            || BashSession::start_local(&self.root, &shell, plan),
            command,
            timeout_ms,
            cancel,
        )
        .await
    }
}

impl Sandbox for NoSandbox {
    fn kind(&self) -> &'static str {
        "no_sandbox"
    }

    fn for_workspace(&self, root: &Path, grant: Option<PathBuf>, write_dirs: Vec<PathBuf>) -> Option<Arc<dyn Sandbox>> {
        let mut scoped = self.local_workspace(root);
        scoped.grant = grant;
        scoped.write_dirs = write_dirs;
        Some(Arc::new(scoped))
    }

    fn workspace_root_label(&self) -> String {
        self.root.display().to_string()
    }

    fn inspection_path<'a>(&'a self, path: &'a str, script: bool) -> SandboxFuture<'a, PathBuf> {
        Box::pin(async move {
            let full = self.root.join(path);
            let resolved = tokio::fs::canonicalize(&full).await?;
            managed::check_read(&resolved)?;
            if !script && !resolved.starts_with(tokio::fs::canonicalize(&self.root).await?) {
                anyhow::bail!("outside workspace");
            }
            if script && tokio::fs::symlink_metadata(full).await?.is_symlink() {
                anyhow::bail!("script is a symlink");
            }
            Ok(resolved)
        })
    }

    fn read<'a>(&'a self, path: &'a str) -> SandboxFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let full = resolve_local_existing_path(&self.root, path).await?;
            managed::check_read(&full)?;
            tokio::fs::read(full).await.context("reading local file")
        })
    }

    fn metadata<'a>(&'a self, path: &'a str) -> SandboxFuture<'a, SandboxMetadata> {
        Box::pin(async move {
            let full = resolve_local_existing_path(&self.root, path).await?;
            managed::check_read(&full)?;
            let metadata = tokio::fs::metadata(full)
                .await
                .context("reading local file metadata")?;
            Ok(sandbox_metadata_from_std(metadata))
        })
    }

    fn write<'a>(&'a self, path: &'a str, content: &'a [u8]) -> SandboxFuture<'a, ()> {
        Box::pin(async move {
            let full = resolve_local_path(&self.root, path).await?;
            self.check_source(&full)?;
            managed::check_file_write(&full)?;
            tokio::fs::write(full, content)
                .await
                .context("writing local file")
        })
    }

    fn create_patched_file<'a>(
        &'a self, path: &'a str, content: &'a [u8], move_from: Option<&'a str>,
    ) -> SandboxFuture<'a, ()> {
        Box::pin(async move {
            let source = if let Some(from) = move_from {
                let full = resolve_local_path(&self.root, from).await?;
                self.check_source(&full)?;
                Some(full)
            } else {
                None
            };
            let dest = resolve_local_path(&self.root, path).await?;
            self.check_source(&dest)?;
            create_patch_destination(&dest, content, source.as_deref()).await
        })
    }

    fn replace<'a>(
        &'a self,
        path: &'a str,
        old: &'a str,
        new: &'a str,
    ) -> SandboxFuture<'a, ReplaceResult> {
        Box::pin(async move {
            let full = resolve_local_existing_path(&self.root, path).await?;
            self.check_source(&full)?;
            managed::check_file_write(&full)?;
            managed::check_read(&full)?;
            let content = tokio::fs::read_to_string(&full)
                .await
                .context("reading local file")?;
            let count = content.matches(old).count();
            if count == 0 {
                return Ok(ReplaceResult::NotFound);
            }
            if count > 1 {
                return Ok(ReplaceResult::MultipleMatches(count));
            }
            let replaced = content.replacen(old, new, 1);
            tokio::fs::write(full, replaced.as_bytes())
                .await
                .context("writing local file")?;
            Ok(ReplaceResult::Replaced)
        })
    }

    fn mkdir<'a>(&'a self, path: &'a str, recursive: bool) -> SandboxFuture<'a, ()> {
        Box::pin(async move {
            let full = resolve_local_path(&self.root, path).await?;
            self.check_source(&full)?;
            managed::check_write(&full, false)?;
            if recursive {
                tokio::fs::create_dir_all(full).await
            } else {
                tokio::fs::create_dir(full).await
            }
            .context("creating local directory")
        })
    }

    fn remove<'a>(&'a self, path: &'a str, recursive: bool) -> SandboxFuture<'a, ()> {
        Box::pin(async move {
            let full = resolve_local_existing_path(&self.root, path).await?;
            self.check_source(&full)?;
            managed::check_write(&full, recursive)?;
            if recursive {
                tokio::fs::remove_dir_all(full).await
            } else if tokio::fs::metadata(&full)
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                tokio::fs::remove_dir(full).await
            } else {
                tokio::fs::remove_file(full).await
            }
            .context("removing local path")
        })
    }

    fn list<'a>(&'a self, path: &'a str) -> SandboxFuture<'a, Vec<String>> {
        Box::pin(async move {
            let full = resolve_local_existing_path(&self.root, path).await?;
            managed::check_read(&full)?;
            let mut rd = tokio::fs::read_dir(full)
                .await
                .context("listing local directory")?;
            let mut entries = Vec::new();
            while let Some(entry) = rd.next_entry().await.context("reading sandbox directory")? {
                if managed::check_read(&entry.path()).is_err() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let suffix = if entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                    "/"
                } else {
                    ""
                };
                entries.push(format!("{name}{suffix}"));
            }
            entries.sort();
            Ok(entries)
        })
    }

    fn bash<'a>(
        &'a self,
        command: &'a str,
        named: Option<&'a str>,
        timeout_ms: u64,
        cancel: Option<CancellationToken>,
    ) -> SandboxFuture<'a, SandboxBashOutput> {
        Box::pin(async move {
            match named.map(str::trim).filter(|value| !value.is_empty()) {
                Some(named) => self.bash_named(named, command, timeout_ms, cancel).await,
                None => self.bash_once(command, timeout_ms, cancel).await,
            }
        })
    }

    fn bash_poll<'a>(&'a self, pid: &'a str) -> SandboxFuture<'a, SandboxBashOutput> {
        Box::pin(async move { Ok(self.tasks.poll(pid).await) })
    }

    fn bash_cancel<'a>(&'a self, pid: &'a str) -> SandboxFuture<'a, SandboxBashOutput> {
        Box::pin(async move { Ok(self.tasks.cancel(pid).await) })
    }

    #[cfg(feature = "experimental-pty")]
    fn bash_pty<'a>(
        &'a self,
        command: &'a str,
        rows: u16,
        cols: u16,
        cancel: CancellationToken,
    ) -> SandboxFuture<'a, SandboxPtyProcess> {
        Box::pin(async move {
            tokio::fs::create_dir_all(&self.root)
                .await
                .context("creating sandbox root")?;
            let shell = user_shell();
            let plan = launch::plan(self.host_permit.as_ref(), &self.root, self.grant.as_deref(), &self.write_dirs, command, &shell, shell_command_args(&shell, command))?;
            #[cfg(windows)]
            {
                let mut cmd = std::process::Command::new(&plan.executable);
                cmd.args(plan.args);
                cmd.current_dir(&self.root);
                cmd.env("TERM", "xterm-256color");
                cmd.env("LINES", rows.to_string());
                cmd.env("COLUMNS", cols.to_string());
                return pty::spawn_piped(cmd, cancel);
            }
            #[cfg(not(windows))]
            let mut cmd = portable_pty::CommandBuilder::new(&plan.executable);
            #[cfg(not(windows))]
            cmd.args(plan.args);
            #[cfg(not(windows))]
            cmd.cwd(&self.root);
            #[cfg(not(windows))]
            cmd.env("TERM", "xterm-256color");
            #[cfg(not(windows))]
            pty::spawn(cmd, rows, cols, cancel)
        })
    }
}

#[derive(Clone)]
pub struct DockerSandbox {
    config: DockerSandboxConfig,
    sessions: Arc<Mutex<std::collections::HashMap<String, Arc<Mutex<BashSession>>>>>,
    tasks: BashTaskRegistry,
}

impl DockerSandbox {
    pub fn new(config: DockerSandboxConfig) -> Self {
        Self {
            config,
            sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
            tasks: BashTaskRegistry::new(),
        }
    }

    async fn ensure_running(&self) -> Result<()> {
        let host_dir = absolute_existing_dir(&self.config.host_dir).await?;
        let status = crate::background_process::tokio_command("docker")
            .args([
                "inspect",
                "-f",
                "{{.State.Running}}",
                &self.config.container_name,
            ])
            .output()
            .await;
        match status {
            Ok(output) if output.status.success() => {
                if String::from_utf8_lossy(&output.stdout).trim() == "true" {
                    return Ok(());
                }
                let start = crate::background_process::tokio_command("docker")
                    .args(["start", &self.config.container_name])
                    .output()
                    .await
                    .context("starting docker sandbox container")?;
                if start.status.success() {
                    return Ok(());
                }
                return Err(anyhow!(
                    "docker start failed: {}",
                    String::from_utf8_lossy(&start.stderr).trim()
                ));
            }
            _ => {}
        }

        let mount = format!("{}:{}", host_dir.display(), self.config.container_dir);
        let mut run_cmd = crate::background_process::tokio_command("docker");
        run_cmd.args(["run", "-d", "--name", &self.config.container_name]);
        if let Some(user) = self.config.user.as_deref() {
            run_cmd.args(["-u", user]);
        }
        let run = run_cmd
            .args([
                "-v",
                &mount,
                "-w",
                &self.config.container_dir,
                &self.config.image,
                "sleep",
                "infinity",
            ])
            .output()
            .await
            .context("creating docker sandbox container")?;
        if run.status.success() {
            return Ok(());
        }
        Err(anyhow!(
            "docker run failed: {}",
            String::from_utf8_lossy(&run.stderr).trim()
        ))
    }

    async fn bash_once(
        &self,
        command: &str,
        timeout_ms: u64,
        cancel: Option<CancellationToken>,
    ) -> Result<SandboxBashOutput> {
        self.ensure_running().await?;
        let mut cmd = Command::new("docker");
        cmd.args(["exec", "-w", &self.config.container_dir]);
        if let Some(user) = self.config.user.as_deref() {
            cmd.args(["-u", user]);
        }
        let command = format!("{}\n{command}", shell_startup_script("bash"));
        cmd.args([&self.config.container_name, "bash", "-l", "-c", &command]);
        run_command_with_timeout(cmd, timeout_ms, None, self.tasks.clone(), cancel).await
    }

    async fn bash_session(
        &self,
        named: &str,
        command: &str,
        timeout_ms: u64,
        cancel: Option<CancellationToken>,
    ) -> Result<SandboxBashOutput> {
        self.ensure_running().await?;
        let container_name = self.config.container_name.clone();
        let container_dir = self.config.container_dir.clone();
        let user = self.config.user.clone();
        run_named_bash(
            &self.sessions,
            self.tasks.clone(),
            named,
            || BashSession::start_docker(&container_name, &container_dir, user.as_deref()),
            command,
            timeout_ms,
            cancel,
        )
        .await
    }
}

impl Sandbox for DockerSandbox {
    fn kind(&self) -> &'static str {
        "docker"
    }

    fn workspace_root_label(&self) -> String {
        self.config.container_dir.clone()
    }

    fn inspection_path<'a>(&'a self, path: &'a str, script: bool) -> SandboxFuture<'a, PathBuf> {
        Box::pin(async move {
            let relative = path::clean_workspace_path(path, &self.config.container_dir)?;
            let root = tokio::fs::canonicalize(&self.config.host_dir).await?;
            let full = root.join(relative);
            let resolved = tokio::fs::canonicalize(&full).await?;
            if !resolved.starts_with(&root) || (script && tokio::fs::symlink_metadata(full).await?.is_symlink()) {
                anyhow::bail!("unverifiable sandbox path");
            }
            Ok(resolved)
        })
    }

    fn read<'a>(&'a self, path: &'a str) -> SandboxFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let full = resolve_workspace_existing_path(
                &self.config.host_dir,
                &self.config.container_dir,
                path,
            )
            .await?;
            tokio::fs::read(full).await.context("reading sandbox file")
        })
    }

    fn metadata<'a>(&'a self, path: &'a str) -> SandboxFuture<'a, SandboxMetadata> {
        Box::pin(async move {
            let full = resolve_workspace_existing_path(
                &self.config.host_dir,
                &self.config.container_dir,
                path,
            )
            .await?;
            let metadata = tokio::fs::metadata(full)
                .await
                .context("reading sandbox file metadata")?;
            Ok(sandbox_metadata_from_std(metadata))
        })
    }

    fn write<'a>(&'a self, path: &'a str, content: &'a [u8]) -> SandboxFuture<'a, ()> {
        Box::pin(async move {
            let full = resolve_workspace_writable_file_path(
                &self.config.host_dir,
                &self.config.container_dir,
                path,
            )
            .await?;
            managed::check_file_write(&full)?;
            tokio::fs::write(full, content)
                .await
                .context("writing sandbox file")
        })
    }

    fn create_patched_file<'a>(
        &'a self, path: &'a str, content: &'a [u8], move_from: Option<&'a str>,
    ) -> SandboxFuture<'a, ()> {
        Box::pin(async move {
            let root = &self.config.host_dir;
            let label = &self.config.container_dir;
            let source = if let Some(from) = move_from {
                resolve_workspace_existing_path(root, label, from).await?;
                Some(root.join(path::clean_workspace_path(from, label)?))
            } else {
                None
            };
            let relative = path::clean_workspace_path(path, label)?;
            if let Some(parent) = relative.parent().filter(|p| !p.as_os_str().is_empty()) {
                self.mkdir(&parent.to_string_lossy(), true).await?;
            }
            let dest = resolve_workspace_writable_file_path(root, label, path).await?;
            create_patch_destination(&dest, content, source.as_deref()).await
        })
    }

    fn replace<'a>(
        &'a self,
        path: &'a str,
        old: &'a str,
        new: &'a str,
    ) -> SandboxFuture<'a, ReplaceResult> {
        Box::pin(async move {
            let full = resolve_workspace_existing_path(
                &self.config.host_dir,
                &self.config.container_dir,
                path,
            )
            .await?;
            managed::check_file_write(&full)?;
            let content = tokio::fs::read_to_string(&full)
                .await
                .context("reading sandbox file")?;
            let count = content.matches(old).count();
            if count == 0 {
                return Ok(ReplaceResult::NotFound);
            }
            if count > 1 {
                return Ok(ReplaceResult::MultipleMatches(count));
            }
            let replaced = content.replacen(old, new, 1);
            tokio::fs::write(full, replaced.as_bytes())
                .await
                .context("writing sandbox file")?;
            Ok(ReplaceResult::Replaced)
        })
    }

    fn mkdir<'a>(&'a self, path: &'a str, recursive: bool) -> SandboxFuture<'a, ()> {
        Box::pin(async move {
            let full = resolve_workspace_writable_dir_path(
                &self.config.host_dir,
                &self.config.container_dir,
                path,
                recursive,
            )
            .await?;
            managed::check_write(&full, false)?;
            if recursive {
                tokio::fs::create_dir_all(full).await
            } else {
                tokio::fs::create_dir(full).await
            }
            .context("creating sandbox directory")
        })
    }

    fn remove<'a>(&'a self, path: &'a str, recursive: bool) -> SandboxFuture<'a, ()> {
        Box::pin(async move {
            let full = resolve_workspace_existing_path(
                &self.config.host_dir,
                &self.config.container_dir,
                path,
            )
            .await?;
            managed::check_write(&full, recursive)?;
            if recursive {
                tokio::fs::remove_dir_all(full).await
            } else if tokio::fs::metadata(&full)
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                tokio::fs::remove_dir(full).await
            } else {
                tokio::fs::remove_file(full).await
            }
            .context("removing sandbox path")
        })
    }

    fn list<'a>(&'a self, path: &'a str) -> SandboxFuture<'a, Vec<String>> {
        Box::pin(async move {
            let full = resolve_workspace_existing_path(
                &self.config.host_dir,
                &self.config.container_dir,
                path,
            )
            .await?;
            let mut rd = tokio::fs::read_dir(full)
                .await
                .context("listing sandbox directory")?;
            let mut entries = Vec::new();
            while let Some(entry) = rd.next_entry().await.context("reading sandbox directory")? {
                let name = entry.file_name().to_string_lossy().into_owned();
                let suffix = if entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                    "/"
                } else {
                    ""
                };
                entries.push(format!("{name}{suffix}"));
            }
            entries.sort();
            Ok(entries)
        })
    }

    fn bash<'a>(
        &'a self,
        command: &'a str,
        named: Option<&'a str>,
        timeout_ms: u64,
        cancel: Option<CancellationToken>,
    ) -> SandboxFuture<'a, SandboxBashOutput> {
        Box::pin(async move {
            match named.map(str::trim).filter(|value| !value.is_empty()) {
                Some(named) => self.bash_session(named, command, timeout_ms, cancel).await,
                None => self.bash_once(command, timeout_ms, cancel).await,
            }
        })
    }

    fn bash_poll<'a>(&'a self, pid: &'a str) -> SandboxFuture<'a, SandboxBashOutput> {
        Box::pin(async move { Ok(self.tasks.poll(pid).await) })
    }

    fn bash_cancel<'a>(&'a self, pid: &'a str) -> SandboxFuture<'a, SandboxBashOutput> {
        Box::pin(async move { Ok(self.tasks.cancel(pid).await) })
    }

    #[cfg(feature = "experimental-pty")]
    fn bash_pty<'a>(
        &'a self,
        command: &'a str,
        rows: u16,
        cols: u16,
        cancel: CancellationToken,
    ) -> SandboxFuture<'a, SandboxPtyProcess> {
        Box::pin(async move {
            self.ensure_running().await?;
            let mut cmd = portable_pty::CommandBuilder::new("docker");
            cmd.args(["exec", "-it", "-w", &self.config.container_dir]);
            if let Some(user) = self.config.user.as_deref() {
                cmd.args(["-u", user]);
            }
            let command = format!("{}\n{command}", shell_startup_script("bash"));
            cmd.args([&self.config.container_name, "bash", "-l", "-c", &command]);
            cmd.env("TERM", "xterm-256color");
            pty::spawn(cmd, rows, cols, cancel)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        current_host_user_spec, DockerSandbox, DockerSandboxConfig, NoSandbox, ReplaceResult,
        Sandbox, SandboxBashStatus, SandboxConfig,
    };
    use remi_agentloop::prelude::CancellationToken;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::Duration;

    fn test_root() -> PathBuf {
        std::env::temp_dir().join(format!("remi-sandbox-test-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn explicit_workspace_replaces_environment_derived_host_dir() {
        let config = SandboxConfig::NoSandbox {
            host_dir: PathBuf::from("old"),
        }
        .with_host_dir(PathBuf::from("workspace"));
        assert_eq!(config.host_dir(), std::path::Path::new("workspace"));
    }

    #[tokio::test]
    async fn no_sandbox_fs_and_bash_share_paths() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        sandbox.write("a.txt", b"hello").await.unwrap();
        let out = sandbox.bash("cat a.txt", None, 10_000, None).await.unwrap();
        assert_eq!(out.stdout, "hello");
        let out = sandbox
            .bash("printf world > b.txt", None, 10_000, None)
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(sandbox.read("b.txt").await.unwrap(), b"world");
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn no_sandbox_accepts_local_absolute_paths() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        let file = root.join("absolute.txt");

        sandbox
            .write(file.to_str().unwrap(), b"absolute")
            .await
            .unwrap();

        assert_eq!(
            sandbox.read(file.to_str().unwrap()).await.unwrap(),
            b"absolute"
        );
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn no_sandbox_unnamed_bash_is_stateless() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        let out = sandbox
            .bash("cd /tmp && export REMI_LOCAL_MARK=lost", None, 10_000, None)
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        let out = sandbox
            .bash("printf \"$PWD:${REMI_LOCAL_MARK:-}\"", None, 10_000, None)
            .await
            .unwrap();
        assert_eq!(out.stdout, format!("{}:", root.display()));
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn unnamed_bash_completes_when_background_descendant_keeps_pipe_open() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        let started = std::time::Instant::now();
        let out = sandbox
            .bash("setsid -f sleep 2 & echo launched", None, 3_000, None)
            .await
            .unwrap();

        assert_eq!(out.status, SandboxBashStatus::Completed);
        assert_eq!(out.exit_code, 0);
        assert!(out.stdout.contains("launched"));
        // Process reaping on WSL and heavily loaded CI hosts can add several
        // hundred milliseconds even though the detached descendant no longer
        // holds the command open. Keep the assertion below the 3s command
        // timeout while allowing that scheduler variance.
        assert!(started.elapsed() < Duration::from_millis(2_800));
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn no_sandbox_named_bash_preserves_and_isolates_state() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        let out = sandbox
            .bash(
                "cd /tmp && export REMI_LOCAL_MARK=kept",
                Some("alpha"),
                10_000,
                None,
            )
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        let out = sandbox
            .bash(
                "printf \"$PWD:$REMI_LOCAL_MARK\"",
                Some("alpha"),
                10_000,
                None,
            )
            .await
            .unwrap();
        assert_eq!(out.stdout, "/tmp:kept");
        let out = sandbox
            .bash(
                "printf \"${REMI_LOCAL_MARK:-missing}\"",
                Some("beta"),
                10_000,
                None,
            )
            .await
            .unwrap();
        assert_eq!(out.stdout, "missing");
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn timed_out_unnamed_bash_returns_pid_and_poll_completes() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        let out = sandbox
            .bash("echo start; sleep 0.2; echo done", None, 10, None)
            .await
            .unwrap();
        assert_eq!(out.status, SandboxBashStatus::Running);
        assert!(out.timed_out);
        let pid = out.pid.clone().expect("timed out bash should return pid");
        let mut combined_stdout = out.stdout;
        let mut completed = None;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let poll = sandbox.bash_poll(&pid).await.unwrap();
            combined_stdout.push_str(&poll.stdout);
            if poll.status == SandboxBashStatus::Completed {
                completed = Some(poll);
                break;
            }
        }
        let completed = completed.expect("bash task should complete");
        assert_eq!(completed.exit_code, 0);
        assert!(combined_stdout.contains("start"));
        assert!(combined_stdout.contains("done"));

        let repeated = sandbox.bash_poll(&pid).await.unwrap();
        assert_eq!(repeated.status, SandboxBashStatus::Completed);
        assert!(repeated.stdout.is_empty());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn timed_out_unnamed_bash_can_be_cancelled() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        let out = sandbox.bash("sleep 5", None, 10, None).await.unwrap();
        let pid = out.pid.clone().expect("timed out bash should return pid");

        let cancelled = sandbox.bash_cancel(&pid).await.unwrap();
        assert_eq!(cancelled.status, SandboxBashStatus::Cancelled);
        assert_eq!(cancelled.exit_code, -1);

        let polled = sandbox.bash_poll(&pid).await.unwrap();
        assert_eq!(polled.status, SandboxBashStatus::Cancelled);
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn cancel_signal_cancels_running_unnamed_bash() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        let cancel = CancellationToken::new();
        let cancel_for_task = cancel.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_for_task.cancel();
        });

        let started = std::time::Instant::now();
        let out = sandbox
            .bash("sleep 5", None, 30_000, Some(cancel))
            .await
            .unwrap();

        assert_eq!(out.status, SandboxBashStatus::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(2));
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn timed_out_named_bash_blocks_same_name_until_complete() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        let out = sandbox
            .bash(
                "export REMI_LOCAL_MARK=kept; sleep 0.2; printf \"$REMI_LOCAL_MARK\"",
                Some("alpha"),
                10,
                None,
            )
            .await
            .unwrap();
        let pid = out
            .pid
            .clone()
            .expect("timed out named bash should return pid");

        let err = sandbox
            .bash("printf should-not-run", Some("alpha"), 10_000, None)
            .await
            .unwrap_err();
        let err = err.to_string();
        assert!(err.contains("still running task"));
        assert!(err.contains(&pid));

        let beta = sandbox
            .bash("printf beta", Some("beta"), 10_000, None)
            .await
            .unwrap();
        assert_eq!(beta.stdout, "beta");

        let mut completed = None;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let poll = sandbox.bash_poll(&pid).await.unwrap();
            if poll.status == SandboxBashStatus::Completed {
                completed = Some(poll);
                break;
            }
        }
        let completed = completed.expect("named task should complete");
        assert_eq!(completed.exit_code, 0);

        let after = sandbox
            .bash("printf \"$REMI_LOCAL_MARK\"", Some("alpha"), 10_000, None)
            .await
            .unwrap();
        assert_eq!(after.stdout, "kept");
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn invalid_named_bash_names_are_rejected() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        let err = sandbox
            .bash("true", Some("bad/name"), 10_000, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("named bash session"));
        let too_long = "a".repeat(65);
        let err = sandbox
            .bash("true", Some(&too_long), 10_000, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("at most 64"));
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn no_sandbox_parent_dir_paths_follow_local_shell_semantics() {
        let parent = test_root();
        let root = parent.join("workspace");
        let sandbox = NoSandbox::new(root.clone());

        sandbox.write("../sibling.txt", b"ok").await.unwrap();

        assert_eq!(
            tokio::fs::read(parent.join("sibling.txt")).await.unwrap(),
            b"ok"
        );
        let _ = tokio::fs::remove_dir_all(parent).await;
    }

    #[tokio::test]
    async fn replace_reports_match_counts() {
        let root = test_root();
        let sandbox = NoSandbox::new(root.clone());
        sandbox.write("note.txt", b"one two one").await.unwrap();
        assert_eq!(
            sandbox.replace("note.txt", "missing", "x").await.unwrap(),
            ReplaceResult::NotFound
        );
        assert_eq!(
            sandbox.replace("note.txt", "one", "x").await.unwrap(),
            ReplaceResult::MultipleMatches(2)
        );
        assert_eq!(
            sandbox.replace("note.txt", "two", "2").await.unwrap(),
            ReplaceResult::Replaced
        );
        assert_eq!(sandbox.read("note.txt").await.unwrap(), b"one 2 one");
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn docker_sandbox_accepts_workspace_absolute_paths_for_fs_tools() {
        let root = test_root();
        let sandbox = DockerSandbox::new(DockerSandboxConfig {
            host_dir: root.clone(),
            container_dir: "/workspace".to_string(),
            image: "unused".to_string(),
            container_name: "unused".to_string(),
            user: None,
        });

        sandbox
            .mkdir("/workspace/dir", true)
            .await
            .expect("workspace absolute mkdir should succeed");
        sandbox
            .write("/workspace/dir/note.txt", b"hello")
            .await
            .expect("workspace absolute write should succeed");
        assert_eq!(
            sandbox.read("/workspace/dir/note.txt").await.unwrap(),
            b"hello"
        );
        assert_eq!(
            sandbox
                .replace("/workspace/dir/note.txt", "hello", "world")
                .await
                .unwrap(),
            ReplaceResult::Replaced
        );
        assert_eq!(
            sandbox.list("/workspace/dir").await.unwrap(),
            vec!["note.txt".to_string()]
        );
        sandbox
            .remove("/workspace/dir/note.txt", false)
            .await
            .unwrap();
        assert!(!root.join("dir/note.txt").exists());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn docker_sandbox_rejects_host_absolute_paths() {
        let root = test_root();
        let sandbox = DockerSandbox::new(DockerSandboxConfig {
            host_dir: root.clone(),
            container_dir: "/workspace".to_string(),
            image: "unused".to_string(),
            container_name: "unused".to_string(),
            user: None,
        });
        let host_path = root.join("note.txt");

        let err = sandbox.write(host_path.to_str().unwrap(), b"nope").await;
        assert!(err
            .unwrap_err()
            .to_string()
            .contains("absolute sandbox path must start with /workspace"));
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    #[ignore = "requires Docker and a local bash-capable image"]
    async fn docker_sandbox_fs_and_bash_share_paths() {
        let root = test_root();
        let container_name = format!("remi-sandbox-test-{}", uuid::Uuid::new_v4());
        let image = std::env::var("REMI_DOCKER_TEST_IMAGE")
            .unwrap_or_else(|_| "mcr.microsoft.com/devcontainers/base:bookworm".to_string());
        let sandbox = DockerSandbox::new(DockerSandboxConfig {
            host_dir: root.clone(),
            container_dir: "/workspace".to_string(),
            image,
            container_name: container_name.clone(),
            user: current_host_user_spec(),
        });

        sandbox.write("from_fs.txt", b"from-fs").await.unwrap();
        let out = sandbox
            .bash("cat from_fs.txt", None, 30_000, None)
            .await
            .unwrap();
        assert_eq!(out.stdout, "from-fs");
        let out = sandbox
            .bash("printf from-bash > from_bash.txt", None, 30_000, None)
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(sandbox.read("from_bash.txt").await.unwrap(), b"from-bash");

        let out = sandbox
            .bash(
                "cd /tmp && export REMI_SESSION_MARK=kept",
                Some("named"),
                30_000,
                None,
            )
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        let out = sandbox
            .bash(
                "printf \"$PWD:$REMI_SESSION_MARK\"",
                Some("named"),
                30_000,
                None,
            )
            .await
            .unwrap();
        assert_eq!(out.stdout.trim(), "/tmp:kept");

        let _ = Command::new("docker")
            .args(["rm", "-f", &container_name])
            .output();
        let _ = tokio::fs::remove_dir_all(root).await;
    }
}
