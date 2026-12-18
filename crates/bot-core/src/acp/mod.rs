pub mod backend;
pub mod client_tools;
pub mod tools;

pub use backend::{AcpBackend, AcpLocalRunner};
pub use client_tools::{AcpClientToolProvider, AcpClientToolSupport};
pub use tools::AcpChatTool;

use std::sync::Arc;

use crate::approval::ToolApprovalManager;

pub fn register_acp_tools(
    registry: &mut remi_agentloop::tool::registry::DefaultToolRegistry,
    backend: Arc<AcpBackend>,
    approval_manager: Arc<ToolApprovalManager>,
) {
    register_acp_tools_with_reviewer(registry, backend, approval_manager, None)
}

pub(crate) fn register_acp_tools_with_reviewer(
    registry: &mut remi_agentloop::tool::registry::DefaultToolRegistry,
    backend: Arc<AcpBackend>,
    approval_manager: Arc<ToolApprovalManager>,
    reviewer: Option<Arc<crate::approval::ModelApprovalReviewer>>,
) {
    if backend.active_tool_available() {
        let name = backend.active_tool_name();
        let description = backend.active_tool_description();
        registry.register(
            AcpChatTool::new(backend, approval_manager, name, description).with_reviewer(reviewer),
        );
    }
}
