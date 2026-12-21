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

type Launcher = fn(&Path, Option<&Path>, &str, Vec<String>) -> Result<ShellLaunch>;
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
    default
        .for_workspace(cwd, grant)
        .context("host does not provide a protected shell")
}

pub(super) fn plan(
    permit: Option<&super::HostShellPermit>,
    cwd: &Path,
    grant: Option<&Path>,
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
        return launch(cwd, grant, command, argv);
    }
    ensure!(grant.is_none(), "MXC launcher unavailable");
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
