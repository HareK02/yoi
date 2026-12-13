#![doc = include_str!("../README.md")]

pub mod attachment;
pub mod checkout;
pub mod error;
pub mod failure;
pub mod tracker;

mod bash;
pub mod bash_output;
mod edit;
mod file_target;
mod glob;
mod grep;
mod import_attachment;
mod read;
mod routing;
mod search_target;
pub mod view_image;
mod web;
pub mod workdir_audit;
mod workdir_error;
mod write;

pub use bash::{BashResult, BashTool, bash_tool, routed_bash_tool};
pub use checkout::{CheckoutToolOutput, execute_checkout_tool};
pub use edit::{edit_tool, routed_edit_tool};
pub use error::ToolsError;
pub use glob::{glob_tool, routed_glob_tool};
pub use grep::{grep_tool, routed_grep_tool};
pub use import_attachment::import_attachment_tool;
pub use read::{
    ReadSource, read_tool, routed_read_tool, routed_read_tool_with_attachments,
    routed_read_tool_with_output,
};
pub use tracker::{ChangeStat, Tracker};
pub use view_image::{
    detect_image_mime, read_workdir_bytes, routed_view_image_tool, view_image_tool,
};
pub use web::{WebOperationAuthorizer, WebTools, web_fetch_tool, web_search_tool};
pub use workdir_error::WorkdirToolError;
pub use write::{routed_write_tool, write_tool};

/// Build the filesystem/command tool surface for a single Workdir session.
/// Feature composition selects publication; providers retain operation authorization.
pub fn core_builtin_tools(
    session: workdir::WorkdirSessionHandle,
    tracker: Tracker,
    bash_output: bash_output::BashOutputView,
) -> Vec<agen::tool::ToolDefinition> {
    use workdir::WorkdirSessionCapability;

    let capabilities = session.capabilities();
    let router = routing::singleton_router(session);
    let mut tools = Vec::with_capacity(6);
    if capabilities.supports(WorkdirSessionCapability::Read)
        || capabilities.supports(WorkdirSessionCapability::Command)
    {
        tools.push(read::routed_read_tool_with_output(
            router.clone(),
            tracker.clone(),
            bash_output.clone(),
        ));
    }
    if capabilities.supports(WorkdirSessionCapability::Write) {
        tools.push(write::routed_write_tool(router.clone(), tracker.clone()));
    }
    if capabilities.supports(WorkdirSessionCapability::Edit) {
        tools.push(edit::routed_edit_tool(router.clone(), tracker));
    }
    if capabilities.supports(WorkdirSessionCapability::Glob) {
        tools.push(glob::routed_glob_tool(router.clone()));
    }
    if capabilities.supports(WorkdirSessionCapability::Grep) {
        tools.push(grep::routed_grep_tool(router.clone()));
    }
    if capabilities.supports(WorkdirSessionCapability::Command) {
        tools.push(bash::routed_bash_tool(router, bash_output));
    }
    tools
}

/// Build the stable routed tool surface for a Worker's live attachment set.
///
/// The definitions remain installed while the set is empty or changes at runtime;
/// each invocation resolves `target_workdir` against the router and then lets the
/// selected provider enforce its capabilities.
pub fn routed_builtin_tools(
    router: std::sync::Arc<workdir::WorkdirSessionRouter>,
    tracker: Tracker,
    bash_output: bash_output::BashOutputView,
) -> Vec<agen::tool::ToolDefinition> {
    vec![
        read::routed_read_tool_with_output(router.clone(), tracker.clone(), bash_output.clone()),
        write::routed_write_tool(router.clone(), tracker.clone()),
        edit::routed_edit_tool(router.clone(), tracker),
        glob::routed_glob_tool(router.clone()),
        grep::routed_grep_tool(router.clone()),
        bash::routed_bash_tool(router, bash_output),
    ]
}

pub fn routed_builtin_tools_for_current_capabilities(
    router: std::sync::Arc<workdir::WorkdirSessionRouter>,
    tracker: Tracker,
    bash_output: bash_output::BashOutputView,
) -> Vec<agen::tool::ToolDefinition> {
    use workdir::WorkdirSessionCapability;

    let capabilities = router.capabilities();
    let mut tools = Vec::with_capacity(6);
    if capabilities.supports(WorkdirSessionCapability::Read)
        || capabilities.supports(WorkdirSessionCapability::Command)
    {
        tools.push(read::routed_read_tool_with_output(
            router.clone(),
            tracker.clone(),
            bash_output.clone(),
        ));
    }
    if capabilities.supports(WorkdirSessionCapability::Write) {
        tools.push(write::routed_write_tool(router.clone(), tracker.clone()));
    }
    if capabilities.supports(WorkdirSessionCapability::Edit) {
        tools.push(edit::routed_edit_tool(router.clone(), tracker));
    }
    if capabilities.supports(WorkdirSessionCapability::Glob) {
        tools.push(glob::routed_glob_tool(router.clone()));
    }
    if capabilities.supports(WorkdirSessionCapability::Grep) {
        tools.push(grep::routed_grep_tool(router.clone()));
    }
    if capabilities.supports(WorkdirSessionCapability::Command) {
        tools.push(bash::routed_bash_tool(router, bash_output));
    }
    tools
}

pub fn read_only_builtin_tools(
    session: workdir::WorkdirSessionHandle,
) -> Vec<agen::tool::ToolDefinition> {
    debug_assert_eq!(
        session.capabilities(),
        workdir::WorkdirSessionCapabilities::READ_ONLY,
        "read-only tool projection requires a read-only Workdir session"
    );
    core_builtin_tools(session, Tracker::new(), bash_output::BashOutputView::new())
}

pub fn read_only_routed_builtin_tools(
    source: std::sync::Arc<workdir::WorkdirSessionRouter>,
) -> Vec<agen::tool::ToolDefinition> {
    let router = std::sync::Arc::new(workdir::WorkdirSessionRouter::new());
    for alias in source.aliases() {
        let Ok(selected) = source.resolve(Some(alias.as_str())) else {
            continue;
        };
        router
            .attach(
                alias,
                std::sync::Arc::new(workdir::ReadOnlyWorkdirSession::new(selected.session)),
            )
            .expect("read-only projection preserves unique aliases");
    }
    let tracker = Tracker::new();
    vec![
        read::routed_read_tool(router.clone(), tracker),
        glob::routed_glob_tool(router.clone()),
        grep::routed_grep_tool(router),
    ]
}

pub fn web_builtin_tools(
    web_config: Option<manifest::WebConfig>,
) -> Vec<agen::tool::ToolDefinition> {
    vec![
        web_search_tool(web::WebTools::new(web_config.clone())),
        web_fetch_tool(web::WebTools::new(web_config)),
    ]
}

#[cfg(test)]
mod workdir_tool_tests {
    use super::*;
    use manifest::{Scope, SharedScope};
    use std::sync::Arc;
    use tempfile::TempDir;
    use workdir::{LocalWorkdirSession, WorkdirSessionCapabilities, WorkdirSessionHandle};

    #[test]
    fn read_only_workdir_exposes_only_observation_tools() {
        let dir = TempDir::new().unwrap();
        let session: WorkdirSessionHandle = Arc::new(LocalWorkdirSession::materialized(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            SharedScope::new(Scope::writable(dir.path()).unwrap()),
            WorkdirSessionCapabilities::READ_ONLY,
        ));
        let names = core_builtin_tools(session, Tracker::new(), bash_output::BashOutputView::new())
            .into_iter()
            .map(|definition| definition().0.name)
            .collect::<Vec<_>>();

        assert_eq!(names, ["Read", "Glob", "Grep"]);
    }
}
