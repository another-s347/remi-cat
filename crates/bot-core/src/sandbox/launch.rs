//! The host owns process containment. Keep the standalone CLI independent of
//! Desktop, and never turn an unreviewed call into a wider grant at execution.
use super::{execution_metadata, workspace_access, Sandbox};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

pub struct ShellLaunch {
    pub executable: PathBuf,
    pub args: Vec<String>,
}

type Launcher = fn(&Path, Option<&Path>, &[PathBuf], &str, Vec<String>) -> Result<ShellLaunch>;
static LAUNCHER: OnceLock<Launcher> = OnceLock::new();

pub fn set_shell_launcher(launcher: Launcher) {
    LAUNCHER.get_or_init(|| launcher);
}

const REVIEWED: &str = "__reviewed_desktop_commands";

pub(crate) fn bind_reviewed(ctx: &bot_runtime_core::ToolContext, tool: &str, args: &Value) {
    if !matches!(tool, "bash" | "workspace_bash" | "powershell") {
        return;
    }
    ctx.update(|state| {
        if let Some(meta) = state
            .metadata
            .as_mut()
            .filter(|v| execution_metadata(Some(v)).is_some())
        {
            meta[REVIEWED][crate::approval::command_key(tool, args)] = true.into();
        }
    });
}

// The approval decision is attached to this tool batch and these exact
// arguments. Rechecking a symlink after a concurrent rename must never expand
// a workspace-only capability into the ordinary reviewed policy.
pub fn shell_grant(metadata: Option<&Value>, tool: &str, args: &Value) -> Result<Option<PathBuf>> {
    let Some(scope) = execution_metadata(metadata) else {
        return Ok(None);
    };
    if scope["profileWorkspace"].is_null() {
        return Ok(None);
    }
    let access = workspace_access(metadata).context("Profile 绑定目录失效，请重新选择工作区")?;
    let reviewed =
        metadata.is_some_and(|m| m[REVIEWED][crate::approval::command_key(tool, args)] == true);
    if reviewed || (tool == "rg" && !crate::approval::workspace_local(tool, args, metadata)) {
        return Ok(None);
    }
    ensure!(
        crate::approval::workspace_local(tool, args, metadata),
        "命令范围已改变，请重新提交审查"
    );
    Ok(Some(access.root().to_owned()))
}

/// Extra writes belong to one approved invocation. They cannot grant a
/// workspace, disable the sandbox, or override the host's protected paths.
pub fn shell_write_dirs(
    metadata: Option<&Value>,
    tool: &str,
    args: &Value,
) -> Result<Vec<PathBuf>> {
    let Some(dirs) = args.get("write_dirs") else {
        return Ok(Vec::new());
    };
    let dirs = dirs
        .as_array()
        .context("write_dirs must be an array of absolute directories")?;
    if dirs.is_empty() || crate::approval::workspace_local(tool, args, metadata) {
        return Ok(Vec::new());
    }
    ensure!(
        execution_metadata(metadata).is_some()
            && metadata
                .is_some_and(|m| m[REVIEWED][crate::approval::command_key(tool, args)] == true),
        "额外写入目录尚未审批，请重新提交命令及 write_dirs"
    );
    dirs.iter()
        .map(|value| {
            let path = PathBuf::from(value.as_str().context("invalid write_dirs entry")?);
            let absolute =
                path.is_absolute() || (cfg!(windows) && tool == "bash" && path.starts_with("/"));
            ensure!(
                absolute && path.parent().is_some(),
                "write_dirs 需要现有目录的绝对路径，不能授权根目录"
            );
            Ok(path)
        })
        .collect()
}

pub(crate) fn for_shell(
    default: &Arc<dyn Sandbox>,
    metadata: Option<&Value>,
    tool: &str,
    args: &Value,
) -> Result<Arc<dyn Sandbox>> {
    let Some(scope) = execution_metadata(metadata) else {
        return Ok(Arc::clone(default));
    };
    let cwd = Path::new(
        scope["workspace"]
            .as_str()
            .context("missing execution workspace")?,
    );
    let grant = shell_grant(metadata, tool, args)?;
    // Keep command review and the actual shell environment independent.
    if let Some(permit) = metadata
        .and_then(super::ShellSession::from_metadata)
        .and_then(|id| id.permit())
    {
        return Ok(permit.shell(cwd)?);
    }
    let dirs = shell_write_dirs(metadata, tool, args)?;
    default
        .for_workspace(cwd, grant, dirs)
        .context("host does not provide a protected shell")
}

pub(super) fn plan(
    permit: Option<&super::HostShellPermit>,
    cwd: &Path,
    grant: Option<&Path>,
    write_dirs: &[PathBuf],
    command: &str,
    shell: &str,
    args: Vec<String>,
) -> Result<ShellLaunch> {
    if let Some(permit) = permit {
        permit.check()?;
        #[cfg(windows)]
        let executable = Path::new(shell).with_extension("exe");
        #[cfg(not(windows))]
        let executable = PathBuf::from(shell);
        return Ok(ShellLaunch { executable, args });
    }
    if let Some(launch) = LAUNCHER.get() {
        let mut argv = vec![shell.to_owned()];
        argv.extend(args);
        return launch(cwd, grant, write_dirs, command, argv);
    }
    ensure!(
        grant.is_none() && write_dirs.is_empty(),
        "MXC launcher unavailable"
    );
    Ok(ShellLaunch {
        executable: shell.into(),
        args,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn additional_writes_require_review_of_the_exact_directories() -> Result<()> {
        let root = tempfile::tempdir()?;
        let work = root.path().join("project");
        std::fs::create_dir(&work)?;
        let ctx = bot_runtime_core::ToolContext::default();
        ctx.update(|s| {
            s.metadata = Some(json!({"host_context":{"desktopExecution":{
                "workspace":work, "profileWorkspace":work, "shellBackend":"wsl_bash"
            }}}))
        });
        let request = |dir: &Path| json!({"command":"./build", "write_dirs":[dir]});
        let granted = |args: &Value| shell_write_dirs(ctx.fork().metadata().as_ref(), "bash", args);
        let local = request(&work);
        let external = request(root.path());
        assert!(granted(&local)?.is_empty());
        assert!(granted(&external).is_err());
        bind_reviewed(&ctx, "bash", &external);
        assert_eq!(granted(&external)?, vec![root.path().to_owned()]);
        assert!(granted(&request(&root.path().join("other"))).is_err());
        assert!(granted(&json!({"command":"./other","write_dirs":[root.path()]})).is_err());
        Ok(())
    }

    #[test]
    fn reviewed_grant_is_bound_to_the_exact_command_and_tool() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cwd = tmp.path().canonicalize()?;
        let ctx = bot_runtime_core::ToolContext::default();
        ctx.update(|state| {
            state.metadata = Some(json!({"host_context":{"desktopExecution":{
                "workspace":cwd, "profileWorkspace":cwd, "shellBackend":"wsl_bash"
            }}}))
        });
        let grant = |name, args: &Value| shell_grant(ctx.fork().metadata().as_ref(), name, args);
        let local = json!({"command":"rm -rf build"});
        let other = json!({"command":"rm ../out"});
        assert_eq!(grant("bash", &local)?, Some(cwd.clone()));
        assert!(grant("bash", &other).is_err());
        bind_reviewed(&ctx, "bash", &other);
        assert_eq!(grant("bash", &other)?, None);
        assert!(grant("powershell", &other).is_err());
        assert!(grant("bash", &json!({"command":"rm ../other"})).is_err());
        assert_eq!(grant("bash", &local)?, Some(cwd));
        Ok(())
    }
}
