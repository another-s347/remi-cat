use std::sync::Arc;

use remi_agentloop::prelude::Tool;
use remi_agentloop::tool::registry::DefaultToolRegistry;

use crate::im_tools::register_fetch_tool;
use crate::memory::{
    ContextManageTool, MemoryGetDetailTool, MemoryRecallTool, MemoryUpsertNamedTool,
};
use crate::search::{SearchTool, WebSearchTool};
use crate::tool_tasks::ToolTasksTool;
use crate::tools::{
    ManageYourselfTool, NowTool, RipgrepTool, RootedFsApplyPatchTool, RootedFsCreateTool,
    RootedFsLsTool, RootedFsReadTool, RootedFsRemoveTool, RootedFsWriteTool, SleepTool,
    WorkspaceBashTool, WorkspaceSshTool,
};
use crate::AskUserQuestionTool;

use super::LocalToolDeps;

pub(super) fn register_runtime_tools(
    local_tools: &mut DefaultToolRegistry,
    deps: &LocalToolDeps,
    agent_id: &str,
    include_user_question: bool,
) {
    macro_rules! register_builtin {
        ($name:literal, $tool:expr) => {
            if !deps.disabled_builtin_tools.contains($name)
                && !deps
                    .host_tools
                    .iter()
                    .any(|tool| tool.name() == $name && tool.allows_builtin_override())
            {
                local_tools.register($tool);
            }
        };
    }

    register_builtin!(
        "memory__get_detail",
        MemoryGetDetailTool {
            store: Arc::clone(&deps.memory),
            agent_id: agent_id.to_string(),
        }
    );
    register_builtin!(
        "memory__upsert_named",
        MemoryUpsertNamedTool {
            store: Arc::clone(&deps.memory),
            agent_id: agent_id.to_string(),
            workspace_root: deps.workspace_root.clone(),
        }
    );
    register_builtin!(
        "memory__recall",
        MemoryRecallTool {
            store: Arc::clone(&deps.memory),
            agent_id: agent_id.to_string(),
        }
    );
    register_builtin!(
        "search",
        SearchTool {
            web_search: deps.web_search.clone(),
            skill_store: Arc::clone(&deps.skill_store),
            memory_store: Arc::clone(&deps.memory),
            agent_id: agent_id.to_string(),
        }
    );
    register_builtin!(
        "tool_tasks",
        ToolTasksTool::new(Arc::clone(&deps.tool_tasks))
    );
    let acp_support = deps
        .acp_client_tools
        .as_ref()
        .map(|(provider, support)| {
            let mut support = *support;
            support.fs_read &= !deps.disabled_builtin_tools.contains("fs_read");
            support.fs_write &= !deps.disabled_builtin_tools.contains("fs_write");
            provider.register_tools(local_tools, support);
            support
        })
        .unwrap_or_default();
    if deps.bash_enabled && !acp_support.terminal {
        register_builtin!(
            "bash",
            WorkspaceBashTool::new(Arc::clone(&deps.sandbox), Arc::clone(&deps.redactor),)
                .experimental_pty_by_default(deps.bash_experimental_pty_default)
        );
    }
    register_builtin!("ssh", WorkspaceSshTool::new(Arc::clone(&deps.redactor)));
    if !acp_support.fs_read {
        register_builtin!(
            "fs_read",
            RootedFsReadTool {
                sandbox: Arc::clone(&deps.sandbox),
                redactor: Arc::clone(&deps.redactor),
            }
        );
    }
    if !acp_support.fs_write {
        register_builtin!(
            "fs_write",
            RootedFsWriteTool {
                sandbox: Arc::clone(&deps.sandbox),
            }
        );
    }
    register_builtin!(
        "apply_patch",
        RootedFsApplyPatchTool {
            sandbox: Arc::clone(&deps.sandbox),
        }
    );
    register_builtin!(
        "fs_mkdir",
        RootedFsCreateTool {
            sandbox: Arc::clone(&deps.sandbox),
        }
    );
    register_builtin!(
        "fs_remove",
        RootedFsRemoveTool {
            sandbox: Arc::clone(&deps.sandbox),
        }
    );
    register_builtin!(
        "fs_ls",
        RootedFsLsTool {
            sandbox: Arc::clone(&deps.sandbox),
            redactor: Arc::clone(&deps.redactor),
        }
    );
    register_builtin!(
        "rg",
        RipgrepTool {
            sandbox: Arc::clone(&deps.sandbox),
            redactor: Arc::clone(&deps.redactor),
        }
    );
    if !deps.disabled_builtin_tools.contains("fetch")
        && !deps
            .host_tools
            .iter()
            .any(|tool| tool.name() == "fetch" && tool.allows_builtin_override())
    {
        register_fetch_tool(
            local_tools,
            deps.workspace_root.clone(),
            deps.sandbox.workspace_root_label(),
            deps.sandbox.kind() != "docker",
            deps.im_bridge.clone(),
        );
    }
    register_builtin!("web_search", WebSearchTool { search: deps.web_search.clone() });
    register_builtin!("now", NowTool);
    register_builtin!("sleep", SleepTool);
    register_builtin!("manage_yourself", ManageYourselfTool);
    if include_user_question && !deps.disabled_builtin_tools.contains("ask_user_question") {
        local_tools.register(AskUserQuestionTool::new(Arc::clone(
            &deps.user_question_manager,
        )));
    }
}

pub(super) fn register_context_manage_tool(
    tools: &mut DefaultToolRegistry,
    deps: &LocalToolDeps,
    agent_id: &str,
) {
    if deps
        .host_tools
        .iter()
        .any(|tool| tool.name() == "context__manage" && tool.allows_builtin_override())
    {
        return;
    }
    tools.register(ContextManageTool {
        store: Arc::clone(&deps.memory),
        agent_id: agent_id.to_string(),
    });
}
