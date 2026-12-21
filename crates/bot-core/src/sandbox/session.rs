//! Only the host can confirm a request. Neither a tool argument nor a
//! serialized conversation carries permission to execute a host shell.
use super::{execution_metadata, NoSandbox};
use anyhow::{ensure, Result};
use serde_json::Value;
use std::{
    collections::{hash_map::Entry, HashMap},
    path::Path,
    sync::{Arc, LazyLock, Mutex, OnceLock, Weak},
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ShellSession {
    profile: String,
    id: String,
}

// An empty slot is a pending confirmation. Never share named terminals or
// background tasks across grants, even for sessions with the same workspace.
type Slot = OnceLock<Arc<NoSandbox>>;
static SESSIONS: LazyLock<Mutex<HashMap<ShellSession, Arc<Slot>>>> =
    LazyLock::new(Default::default);

impl ShellSession {
    pub fn new(profile: &str, id: &str) -> Self {
        Self {
            profile: profile.into(),
            id: id.into(),
        }
    }

    pub fn from_metadata(meta: &Value) -> Option<Self> {
        let scope = execution_metadata(Some(meta))?;
        let profile = scope["profileKey"].as_str()?;
        let id = scope["sessionId"].as_str()?;
        if profile.is_empty()
            || id.is_empty()
            || meta["thread_id"].as_str() != Some(id)
            || !meta["host_context"]["desktopA2a"].is_null()
        {
            return None;
        }
        Some(Self::new(profile, id))
    }

    pub fn begin(&self) -> Result<Option<PendingShellApproval>> {
        let mut sessions = SESSIONS.lock().unwrap();
        match sessions.entry(self.clone()) {
            Entry::Occupied(entry) => {
                ensure!(entry.get().get().is_some(), "本会话已有退出沙箱的审批请求");
                Ok(None)
            }
            Entry::Vacant(entry) => {
                let slot = entry.insert(Arc::default());
                Ok(Some(PendingShellApproval(self.clone(), slot.clone())))
            }
        }
    }

    pub fn revoke(&self) {
        SESSIONS.lock().unwrap().remove(self);
    }

    pub fn permit(&self) -> Option<HostShellPermit> {
        let sessions = SESSIONS.lock().unwrap();
        let slot = sessions.get(self)?;
        slot.get()?;
        Some(HostShellPermit(Arc::downgrade(slot)))
    }
}

#[derive(Clone, Debug)]
pub struct HostShellPermit(Weak<Slot>);

impl HostShellPermit {
    pub fn check(&self) -> Result<()> {
        ensure!(
            self.0.upgrade().is_some(),
            "本会话已恢复沙箱，请重新提交命令"
        );
        Ok(())
    }

    pub(super) fn shell(self, cwd: &Path) -> Result<Arc<NoSandbox>> {
        let slot = self
            .0
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("沙箱授权已撤销"))?;
        let mut shell = slot.get().expect("approved slot").local_workspace(cwd);
        shell.host_permit = Some(self);
        Ok(Arc::new(shell))
    }
}

pub struct PendingShellApproval(ShellSession, Arc<Slot>);

impl PendingShellApproval {
    pub fn confirm(self, cwd: &Path) -> Result<()> {
        let sessions = SESSIONS.lock().unwrap();
        ensure!(
            sessions
                .get(&self.0)
                .is_some_and(|current| Arc::ptr_eq(current, &self.1)),
            "本次审批已失效"
        );
        ensure!(
            self.1.set(Arc::new(NoSandbox::new(cwd.to_owned()))).is_ok(),
            "会话已授权"
        );
        Ok(())
    }
}

impl Drop for PendingShellApproval {
    fn drop(&mut self) {
        if self.1.get().is_none() {
            let mut sessions = SESSIONS.lock().unwrap();
            if sessions
                .get(&self.0)
                .is_some_and(|current| Arc::ptr_eq(current, &self.1))
            {
                sessions.remove(&self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{for_shell, managed, Sandbox};
    use serde_json::json;

    #[tokio::test]
    async fn the_grant_changes_launch_only_and_does_not_survive_restore() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let work = dir.path().canonicalize()?;
        let protected = work.join("managed");
        std::fs::create_dir(&protected)?;
        managed::protect_storage(&protected)?;
        let id = "host-shell-revoke";
        let meta = json!({"thread_id":id,"host_context":{"desktopExecution":{
            "profileKey":"studio","sessionId":id,"workspace":work,"profileWorkspace":work
        }}});
        let session = ShellSession::from_metadata(&meta).unwrap();
        let old = session.begin()?.unwrap();
        session.revoke();
        let fresh = session.begin()?.unwrap();
        assert!(old.confirm(&work).is_err());
        fresh.confirm(&work)?;
        let mut delegated = meta.clone();
        delegated["host_context"]["desktopA2a"] = json!({});
        assert!(ShellSession::from_metadata(&delegated).is_none());
        let mut fork = meta.clone();
        fork["thread_id"] = json!("fork");
        assert!(ShellSession::from_metadata(&fork).is_none());
        let base: Arc<dyn Sandbox> = Arc::new(NoSandbox::new(work.clone()));
        let get = |cmd: &str| for_shell(&base, Some(&meta), "bash", &json!({"command":cmd}));
        assert!(get("rm ../external").is_err());
        let shell = get("pwd")?;
        assert!(shell.write("managed/file", b"no").await.is_err());
        #[cfg(unix)]
        {
            let out = shell
                .bash("export SESSION_TEST_VALUE=hello", Some("same"), 5000, None)
                .await?;
            assert_eq!(out.exit_code, 0);
            get("pwd")?
                .bash(
                    "printf %s \"$SESSION_TEST_VALUE\" > managed/file",
                    Some("same"),
                    5000,
                    None,
                )
                .await?;
            assert_eq!(std::fs::read(protected.join("file"))?, b"hello");
        }
        session.revoke();
        assert!(shell.bash("pwd", None, 5000, None).await.is_err());
        assert!(session.permit().is_none());
        session.begin()?.unwrap().confirm(&work)?;
        assert!(shell.bash("pwd", None, 5000, None).await.is_err());
        session.revoke();
        Ok(())
    }
}
