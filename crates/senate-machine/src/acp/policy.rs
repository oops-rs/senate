//! Senate's ACP permission policy adapter over [`agentamer::acp::Policy`].
//!
//! `trust_senate_tools` narrows automatic approval to single-use (`AllowOnce`)
//! invocations of exact tools in [`crate::mcp::SenateMcp`]'s catalog, and only
//! when Senate itself injected the `"senate"` MCP server into the ACP session.
//! Peer-controlled `raw_input` fields (such as `{"server": "senate"}`),
//! persistent `AllowAlways` grants, edit/execute tool categories, and unverified
//! lookalike names never receive automatic approval.

use agentamer::acp::{
    PermissionMode, PermissionOptionKind, PermissionOutcome, PermissionRequest, Policy, ToolKind,
    Verdict,
};

/// Exact tool names registered on [`crate::mcp::SenateMcp`], kept sorted.
///
/// Verified against `SenateMcp::tools()` in unit tests so it cannot drift.
pub const SENATE_MCP_TOOLS: &[&str] = &[
    "agenda",
    "answer",
    "appointment",
    "ask",
    "card",
    "catch_up",
    "chair",
    "checkpoint",
    "conference",
    "directory",
    "duty",
    "escalate",
    "handover",
    "handover_result",
    "inbox",
    "join",
    "joint",
    "launch_profiles",
    "memory_search",
    "open_committee",
    "order",
    "parent_context",
    "post",
    "proposal",
    "propose_decision",
    "receipt",
    "request_appointment",
    "search",
    "secretary",
    "secretary_cover",
    "secretary_work",
    "spawn",
    "speaker",
    "status",
    "take",
    "terminal",
    "thread",
    "whoami",
];

/// Process, desk, role, and person-acting tools that [`crate::daemon::managed_acp`]
/// refuses for managed ACP seats; excluded from automatic approval when `managed_only` is set.
pub const MANAGED_EXCLUDED_MCP_TOOLS: &[&str] = &[
    "appointment",
    "chair",
    "handover",
    "handover_result",
    "join",
    "open_committee",
    "request_appointment",
    "secretary",
    "secretary_cover",
    "secretary_work",
    "spawn",
    "speaker",
    "take",
    "terminal",
];

const EXACT_PREFIXES: &[&str] = &[
    "mcp__senate__",
    "mcp_senate_",
    "senate__",
    "senate/",
    "senate.",
];

/// Extract the exact Senate MCP tool name from a permission request's title,
/// if and only if the category is safe and the title names the `"senate"` MCP
/// server followed by a registered [`SENATE_MCP_TOOLS`] entry.
pub fn matched_senate_mcp_tool(
    request: &PermissionRequest,
    managed_only: bool,
) -> Option<&'static str> {
    if !matches!(
        request.tool_call.kind,
        ToolKind::Read | ToolKind::Search | ToolKind::Think | ToolKind::Fetch
    ) {
        return None;
    }
    let title = request.tool_call.title.trim();
    let candidate = EXACT_PREFIXES
        .iter()
        .find_map(|prefix| title.strip_prefix(prefix))
        .or_else(|| {
            let rest = title.strip_prefix("senate:")?;
            Some(rest.strip_prefix(' ').unwrap_or(rest))
        })?;
    let idx = SENATE_MCP_TOOLS.binary_search(&candidate).ok()?;
    let tool = SENATE_MCP_TOOLS[idx];
    if managed_only && MANAGED_EXCLUDED_MCP_TOOLS.binary_search(&tool).is_ok() {
        return None;
    }
    Some(tool)
}

/// Build the [`Policy`] for a Senate ACP session along with the human-readable
/// base mode description (captured before attaching any custom decider, since
/// [`Policy::describe`] returns `"host decision"` once a decider is attached).
pub fn senate_policy(
    mode: PermissionMode,
    trust_senate_tools: bool,
    servers: &[serde_json::Value],
    managed_only: bool,
) -> (Policy, String) {
    let base = Policy::new(mode);
    let description = base.describe().to_string();
    if !trust_senate_tools || !servers.iter().any(|s| s["name"] == "senate") {
        return (base, description);
    }
    let fallback = Policy::new(mode);
    let policy = base.with_decider(move |request| {
        if matched_senate_mcp_tool(request, managed_only).is_some() {
            return match request.option(PermissionOptionKind::AllowOnce) {
                Some(option) => Verdict::Answer(PermissionOutcome::Selected {
                    option_id: option.option_id.clone(),
                }),
                None if managed_only => Verdict::Answer(PermissionOutcome::Cancelled),
                None => Verdict::Ask,
            };
        }
        fallback.decide(request)
    });
    (policy, description)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::ipc::SessionSelector;
    use crate::mcp::SenateMcp;
    use serde_json::{Value, json};
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn injected() -> Vec<Value> {
        vec![json!({"name": "senate"})]
    }

    fn request_with(
        kind: &str,
        title: &str,
        raw_input: Option<Value>,
        options: Value,
    ) -> PermissionRequest {
        let mut tool_call = json!({
            "toolCallId": "call-1",
            "title": title,
            "kind": kind,
        });
        if let Some(input) = raw_input {
            tool_call["rawInput"] = input;
        }
        PermissionRequest::parse(&json!({
            "toolCall": tool_call,
            "options": options,
        }))
        .unwrap()
    }

    fn standard_options() -> Value {
        json!([
            {"optionId": "once", "name": "Allow once", "kind": "allow_once"},
            {"optionId": "always", "name": "Allow always", "kind": "allow_always"},
            {"optionId": "no", "name": "Reject", "kind": "reject_once"}
        ])
    }

    fn selected(id: &str) -> Verdict {
        Verdict::Answer(PermissionOutcome::Selected {
            option_id: id.into(),
        })
    }

    #[test]
    fn catalog_matches_registered_senate_mcp_tools_exactly() {
        assert!(
            SENATE_MCP_TOOLS.windows(2).all(|w| w[0] < w[1]),
            "SENATE_MCP_TOOLS must stay strictly sorted"
        );
        assert!(
            MANAGED_EXCLUDED_MCP_TOOLS.windows(2).all(|w| w[0] < w[1]),
            "MANAGED_EXCLUDED_MCP_TOOLS must stay strictly sorted"
        );
        for &excluded in MANAGED_EXCLUDED_MCP_TOOLS {
            assert!(
                SENATE_MCP_TOOLS.binary_search(&excluded).is_ok(),
                "excluded tool {excluded} missing from SENATE_MCP_TOOLS"
            );
        }

        let mcp = SenateMcp::new(PathBuf::from("/dev/null"), SessionSelector::default());
        let registered: BTreeSet<String> = mcp
            .tools()
            .into_iter()
            .map(|t| t.name.into_owned())
            .collect();
        let catalog: BTreeSet<String> = SENATE_MCP_TOOLS
            .iter()
            .copied()
            .map(str::to_owned)
            .collect();
        assert_eq!(registered.len(), 38);
        assert_eq!(catalog, registered);
    }

    #[test]
    fn description_is_preserved_before_attaching_decider() {
        for mode in PermissionMode::ALL {
            let expected = Policy::new(mode).describe().to_string();
            let (_, plain_desc) = senate_policy(mode, false, &injected(), false);
            let (trusted_policy, trusted_desc) = senate_policy(mode, true, &injected(), false);
            assert_eq!(plain_desc, expected);
            assert_eq!(trusted_desc, expected);
            assert_ne!(trusted_desc, "host decision");
            assert_eq!(trusted_policy.describe(), "host decision");
        }
    }

    #[test]
    fn provenance_requires_both_opt_in_and_injected_senate_mcp() {
        let req = request_with("read", "mcp__senate__whoami", None, standard_options());

        // Not opted in.
        let (p1, _) = senate_policy(PermissionMode::Ask, false, &injected(), false);
        assert_eq!(p1.decide(&req), Verdict::Ask);

        // Opted in, but Senate MCP was NOT injected into the session.
        let (p2, _) = senate_policy(PermissionMode::Ask, true, &[], false);
        assert_eq!(p2.decide(&req), Verdict::Ask);

        let (p3, _) = senate_policy(PermissionMode::ReadOnly, true, &[], true);
        assert_eq!(
            p3.decide(&req),
            Policy::new(PermissionMode::ReadOnly).decide(&req)
        );

        // Both opted in and Senate MCP injected.
        let (p4, _) = senate_policy(PermissionMode::Ask, true, &injected(), false);
        assert_eq!(p4.decide(&req), selected("once"));
    }

    #[test]
    fn accepts_exact_prefixes_and_rejects_spoofs_dangerous_kinds_and_persistent_grants() {
        let (interactive, _) = senate_policy(PermissionMode::Ask, true, &injected(), false);
        let (managed, _) = senate_policy(PermissionMode::ReadOnly, true, &injected(), true);

        for valid_title in [
            "mcp__senate__whoami",
            "mcp_senate_answer",
            "senate__status",
            "senate/directory",
            "senate.thread",
            "senate:catch_up",
            "senate: inbox",
            "  mcp__senate__post  ",
        ] {
            let req = request_with("read", valid_title, None, standard_options());
            assert_eq!(interactive.decide(&req), selected("once"), "{valid_title}");
            assert_eq!(managed.decide(&req), selected("once"), "{valid_title}");
        }

        // Spoof attempts must never receive trust.
        for spoof in [
            request_with("other", "mcp__senate__whoami", None, standard_options()),
            request_with("future", "mcp__senate__whoami", None, standard_options()),
            request_with(
                "other",
                "custom_tool",
                Some(json!({"server": "senate", "tool": "whoami"})),
                standard_options(),
            ),
            request_with("other", "senate", None, standard_options()),
            request_with("other", "mcp__senatex__whoami", None, standard_options()),
            request_with(
                "other",
                "mcp__senate__unknown_tool",
                None,
                standard_options(),
            ),
            request_with("other", "senate: rm -rf /", None, standard_options()),
            request_with("other", "senate:  whoami", None, standard_options()),
            request_with("other", "SENATE/whoami", None, standard_options()),
            request_with(
                "other",
                "mcp__senate__whoami extra",
                None,
                standard_options(),
            ),
            request_with("execute", "mcp__senate__whoami", None, standard_options()),
            request_with("edit", "mcp__senate__whoami", None, standard_options()),
            request_with("delete", "mcp__senate__whoami", None, standard_options()),
            request_with("move", "mcp__senate__whoami", None, standard_options()),
            request_with(
                "switch_mode",
                "mcp__senate__whoami",
                None,
                standard_options(),
            ),
        ] {
            assert_eq!(
                interactive.decide(&spoof),
                Verdict::Ask,
                "interactive spoof should ask: {}",
                spoof.tool_call.title
            );
            assert_eq!(
                managed.decide(&spoof),
                selected("no"),
                "managed spoof should reject: {}",
                spoof.tool_call.title
            );
        }

        // Managed seats exclude process, desk, role, and person tools.
        for &excluded in MANAGED_EXCLUDED_MCP_TOOLS {
            let title = format!("mcp__senate__{excluded}");
            let req = request_with("read", &title, None, standard_options());
            assert_eq!(interactive.decide(&req), selected("once"), "{title}");
            assert!(matched_senate_mcp_tool(&req, true).is_none());
        }

        // Never auto-select AllowAlways when AllowOnce is absent.
        let persistent_only = request_with(
            "read",
            "mcp__senate__whoami",
            None,
            json!([{"optionId": "always", "name": "Always", "kind": "allow_always"}]),
        );
        assert_eq!(interactive.decide(&persistent_only), Verdict::Ask);
        assert_eq!(
            managed.decide(&persistent_only),
            Verdict::Answer(PermissionOutcome::Cancelled)
        );
    }
}
