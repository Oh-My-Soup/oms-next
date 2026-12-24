//! Modular workspace context, skills, rules, slash commands, and cache-split system prompt
//! integration via `oms-context-discovery`.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Never scans `$HOME` or escapes VCS repository root ceilings (`CS-48`, `CS-49`).
//! - All discovered slash commands are purely declarative Markdown (zero executable code, `R16`).

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use oms_context_discovery::{
    BucketRulesOptions, BuiltSystemPrompt, DiscoveryContext, DiscoveryContextOptions,
    MAIN_AGENT_RULE_NAME, RuleDiscoveryConfig, SUB_AGENT_RULE_NAME, SkillDiscoveryConfig,
    SlashCommand, SlashCommandDiscoveryConfig, SystemPromptBuilder, bucket_rules, discover_rules,
    discover_skills, discover_slash_commands,
};

use crate::config::OmsResult;

/// Summary of workspace resources discovered under VCS and `$HOME`/temp ceilings.
#[derive(Debug, Clone)]
pub struct DiscoveredWorkspacePrompt {
    /// Rendered cache-split modular system prompt (static prefix + dynamic project context).
    pub built: BuiltSystemPrompt,
    /// Combined system instructions text ready for `SessionCoordinatorConfig::system_instructions`.
    pub combined_instructions: String,
    /// Number of discovered skills injected into `<skills>`.
    pub skill_count: usize,
    /// Number of discovered rules (`generic + domain`).
    pub rule_count: usize,
    /// Declarative Markdown slash commands discovered for the workspace/user.
    pub slash_commands: Vec<SlashCommand>,
    /// Non-fatal warnings surfaced during discovery.
    pub warnings: Vec<String>,
}

/// Discover workspace context, skills, rules, and declarative slash commands anchored at
/// `workspace`, and render a modular cache-split system prompt combining `base_append_instructions`.
pub fn build_workspace_system_prompt(
    workspace: &Path,
    agent_dir: Option<&Path>,
    model_id: &str,
    active_tool_ids: &[String],
    base_append_instructions: &str,
    is_subagent: bool,
) -> OmsResult<DiscoveredWorkspacePrompt> {
    let abs_workspace = std::path::absolute(workspace).map_err(|error| {
        format!(
            "failed resolving workspace `{}` for context discovery: {error}",
            workspace.display()
        )
    })?;
    let options = DiscoveryContextOptions {
        agent_dir: agent_dir.map(PathBuf::from),
        ..DiscoveryContextOptions::default()
    };
    let ctx = DiscoveryContext::with_options(&abs_workspace, options)
        .map_err(|error| format!("context discovery initialization failed: {error}"))?;

    let mut warnings = Vec::new();

    let skill_result = discover_skills(&ctx, &SkillDiscoveryConfig::default());
    warnings.extend(skill_result.warnings);
    let skills = skill_result.skills;

    let rule_result = discover_rules(&ctx, &RuleDiscoveryConfig::default());
    warnings.extend(rule_result.warnings);
    let agent_name = if is_subagent {
        SUB_AGENT_RULE_NAME
    } else {
        MAIN_AGENT_RULE_NAME
    };
    let buckets = bucket_rules(
        &rule_result.rules,
        &BucketRulesOptions {
            agent_name: Some(agent_name.to_owned()),
            ..BucketRulesOptions::default()
        },
    );
    warnings.extend(buckets.warnings);
    let generic_rules = buckets.generic_rules;
    let domain_rules = buckets.domain_rules;

    let cmd_result = discover_slash_commands(&ctx, &SlashCommandDiscoveryConfig::default());
    warnings.extend(cmd_result.warnings);
    let slash_commands = cmd_result.commands;

    let skill_count = skills.len();
    let rule_count = generic_rules.len().saturating_add(domain_rules.len());

    let mut builder = SystemPromptBuilder::new(ctx)
        .with_model(model_id)
        .with_tools(active_tool_ids.to_vec())
        .with_skills(skills)
        .with_generic_rules(generic_rules)
        .with_domain_rules(domain_rules)
        .with_exclude_agents_md(is_subagent);

    if !base_append_instructions.trim().is_empty() {
        builder = builder.with_generated_append_parts(vec![base_append_instructions.to_owned()]);
    }

    let built = builder
        .build()
        .map_err(|error| format!("system prompt builder failed: {error}"))?;
    warnings.extend(built.warnings.iter().cloned());

    let combined_instructions = built.blocks.join("\n\n");

    Ok(DiscoveredWorkspacePrompt {
        built,
        combined_instructions,
        skill_count,
        rule_count,
        slash_commands,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    fn temp_repo(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oms-next-ctx-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(dir.join(".git")).unwrap();
        dir
    }

    #[test]
    fn workspace_system_prompt_discovers_agents_md_and_preserves_handle_instructions() {
        let repo = temp_repo("agents");
        let agent_dir = repo.join(".isolated-agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            repo.join("AGENTS.md"),
            "# Repo Guidance\nAlways run cargo clippy with --deny warnings.\n",
        )
        .unwrap();

        let prompt = build_workspace_system_prompt(
            &repo,
            Some(&agent_dir),
            "claude-sonnet-4-6",
            &["read_file".to_owned(), "edit".to_owned()],
            "Authorized workspace filesystem root_handle is \"workspace\".",
            false,
        )
        .unwrap();

        assert_ne!(prompt.built.static_prefix, "");
        assert!(
            prompt
                .combined_instructions
                .contains("Always run cargo clippy with --deny warnings."),
            "{}",
            prompt.combined_instructions
        );
        assert!(
            prompt
                .combined_instructions
                .contains("root_handle is \"workspace\""),
            "{}",
            prompt.combined_instructions
        );

        fs::remove_dir_all(&repo).unwrap();
    }
}
