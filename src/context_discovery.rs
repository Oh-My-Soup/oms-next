//! Modular workspace context, skills, rules, slash commands, and cache-split system prompt
//! integration via `oms-context-discovery`.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Never scans `$HOME` or escapes VCS repository root ceilings (`CS-48`, `CS-49`).
//! - Remote guest subagents NEVER receive user skills, rules, or `APPEND_SYSTEM.md` from the host
//!   agent directory (`R13`).
//! - Direct and transitive `@import` directives inside `AGENTS.md` / `CLAUDE.md` that resolve
//!   inside `restricted_paths` are skipped unread with a warning (`R13`).
//! - All discovered slash commands are purely declarative Markdown (zero executable code, `R16`).

#![forbid(unsafe_code)]

mod imports;
#[cfg(feature = "tool-files")]
mod uri_resolver;

use std::path::{Path, PathBuf};

use oms_context_discovery::{
    BucketRulesOptions, BuiltSystemPrompt, ContextDiscoveryConfig, DiscoveryContext,
    DiscoveryContextOptions, MAIN_AGENT_RULE_NAME, Rule, RuleDiscoveryConfig, SUB_AGENT_RULE_NAME,
    Skill, SkillDiscoveryConfig, SlashCommand, SlashCommandDiscoveryConfig, SystemPromptBuilder,
    SystemPromptOverrideSource, SystemPromptPlacement, bucket_rules, discover_project_context,
    discover_rules, discover_skills, discover_slash_commands,
};
use oms_contracts::{ContentDigest, PromptPrefixFingerprint};

#[cfg(feature = "tool-files")]
pub(crate) use self::uri_resolver::build_context_uri_resolver;
use crate::config::OmsResult;

/// Who the discovered workspace system prompt is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptRole {
    /// Primary interactive or single-turn agent.
    Main,
    /// Local subagent spawned by the user's own session.
    Subagent,
    /// Remote-node guest subagent confined strictly to workspace files (never sees user skills,
    /// rules, or `APPEND_SYSTEM.md`).
    Guest,
}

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
    /// Skills exposed for `skill://` URI resolution when `read_file` is active.
    pub skills: Vec<Skill>,
    /// Rules exposed for `rule://` URI resolution when `read_file` is active.
    pub rules: Vec<Rule>,
    /// Declarative Markdown slash commands discovered for the workspace/user.
    pub slash_commands: Vec<SlashCommand>,
    /// Non-fatal warnings surfaced during discovery.
    pub warnings: Vec<String>,
}

/// Discover workspace context, skills, rules, and declarative slash commands anchored at
/// `workspace`, and render a modular cache-split system prompt combining `base_append_instructions`.
///
/// - When `role == PromptRole::Guest`, skips discovery completely so user skills, rules, and
///   `APPEND_SYSTEM.md` never leak to remote guest subagents.
/// - Filters context files and `@import` targets against `restricted_paths` before reading them.
/// - Only emits `<skills>` and `<domain-rules>` URI references when `include_uri_resources` is
///   `true` (meaning `read_file` has registered `skill://` and `rule://` resolvers).
#[expect(
    clippy::too_many_arguments,
    reason = "context discovery binds workspace, agent dir, model, tools, base instructions, role, restricted paths, and URI resolver availability once"
)]
pub fn build_workspace_system_prompt(
    workspace: &Path,
    agent_dir: Option<&Path>,
    model_id: &str,
    active_tool_ids: &[String],
    base_append_instructions: &str,
    role: PromptRole,
    restricted_paths: &[String],
    include_uri_resources: bool,
) -> OmsResult<DiscoveredWorkspacePrompt> {
    if role == PromptRole::Guest {
        let static_prefix = base_append_instructions.to_owned();
        let blocks = if static_prefix.trim().is_empty() {
            Vec::new()
        } else {
            vec![static_prefix.clone()]
        };
        let digest = ContentDigest::sha256_of(static_prefix.as_bytes());
        let static_prefix_fingerprint =
            PromptPrefixFingerprint::new(format!("sha256:{}", digest.as_hex()))
                .map_err(|error| format!("invalid guest prompt fingerprint: {error}"))?;
        let built = BuiltSystemPrompt {
            static_prefix,
            dynamic_project_context: None,
            blocks,
            placement: SystemPromptPlacement::SystemRole,
            messages: Vec::new(),
            static_prefix_fingerprint,
            full_digest: digest,
            override_source: SystemPromptOverrideSource::BundledDefault,
            model_role: None,
            warnings: Vec::new(),
        };
        return Ok(DiscoveredWorkspacePrompt {
            built,
            combined_instructions: base_append_instructions.to_owned(),
            skill_count: 0,
            rule_count: 0,
            skills: Vec::new(),
            rules: Vec::new(),
            slash_commands: Vec::new(),
            warnings: Vec::new(),
        });
    }

    let is_subagent = role == PromptRole::Subagent;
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

    let context_cfg = ContextDiscoveryConfig {
        expand_at_imports: false,
        exclude_agents_md: is_subagent,
        ..ContextDiscoveryConfig::default()
    };
    let project_ctx = discover_project_context(&ctx, &context_cfg)
        .map_err(|error| format!("project context discovery failed: {error}"))?;
    warnings.extend(project_ctx.warnings);
    let expanded_context = imports::expand_context_files_with_restricted_paths(
        project_ctx.files,
        &project_ctx.workspace_root,
        restricted_paths,
    )?;
    warnings.extend(expanded_context.warnings);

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

    let exposed_skills = if include_uri_resources {
        skills
    } else {
        Vec::new()
    };
    let exposed_domain_rules = if include_uri_resources {
        domain_rules
    } else {
        Vec::new()
    };
    let skill_count = exposed_skills.len();
    let rule_count = generic_rules
        .len()
        .saturating_add(exposed_domain_rules.len());
    let mut uri_rules = Vec::with_capacity(rule_count);
    uri_rules.extend(generic_rules.iter().cloned());
    uri_rules.extend(exposed_domain_rules.iter().cloned());

    let mut builder = SystemPromptBuilder::new(ctx)
        .with_model(model_id)
        .with_tools(active_tool_ids.to_vec())
        .with_context_files(expanded_context.files)
        .with_generic_rules(generic_rules)
        .with_exclude_agents_md(is_subagent);

    if include_uri_resources {
        builder = builder
            .with_skills(exposed_skills.clone())
            .with_domain_rules(exposed_domain_rules);
    }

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
        skills: exposed_skills,
        rules: uri_rules,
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
            PromptRole::Main,
            &[],
            true,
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

    #[test]
    fn guest_subagent_skips_host_agent_dir_discovery_completely() {
        let repo = temp_repo("guest");
        let agent_dir = repo.join(".isolated-agent");
        fs::create_dir_all(agent_dir.join("skills/private-skill")).unwrap();
        fs::write(
            agent_dir.join("APPEND_SYSTEM.md"),
            "HOST-ONLY-PRIVATE-INSTRUCTIONS-XYZ",
        )
        .unwrap();
        fs::write(
            agent_dir.join("skills/private-skill/SKILL.md"),
            "---\nname: private-skill\ndescription: Private host skill\n---\nSecret body.\n",
        )
        .unwrap();

        let prompt = build_workspace_system_prompt(
            &repo,
            Some(&agent_dir),
            "claude-sonnet-4-6",
            &["read_file".to_owned()],
            "Guest workspace only.",
            PromptRole::Guest,
            &[],
            true,
        )
        .unwrap();

        assert_eq!(prompt.combined_instructions, "Guest workspace only.");
        assert_eq!(prompt.skill_count, 0);
        assert_eq!(prompt.rule_count, 0);
        assert!(!prompt.combined_instructions.contains("HOST-ONLY-PRIVATE"));
        assert!(!prompt.combined_instructions.contains("private-skill"));

        fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn agents_md_imports_in_restricted_paths_are_skipped_with_warning() {
        let repo = temp_repo("restricted-imports");
        let agent_dir = repo.join(".isolated-agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(repo.join("secrets")).unwrap();
        fs::create_dir_all(repo.join("docs")).unwrap();
        fs::write(repo.join("secrets/key.md"), "SUPER_SECRET_CREDENTIAL_999").unwrap();
        fs::write(
            repo.join("docs/public.md"),
            "Public guidance.\n@../secrets/key.md\n",
        )
        .unwrap();
        fs::write(
            repo.join("AGENTS.md"),
            "# Rules\n@secrets/key.md\n@docs/public.md\n",
        )
        .unwrap();

        let prompt = build_workspace_system_prompt(
            &repo,
            Some(&agent_dir),
            "claude-sonnet-4-6",
            &["read_file".to_owned()],
            "Base instructions.",
            PromptRole::Main,
            &["secrets".to_owned()],
            false,
        )
        .unwrap();

        assert!(
            !prompt
                .combined_instructions
                .contains("SUPER_SECRET_CREDENTIAL_999"),
            "restricted @import leaked into prompt: {}",
            prompt.combined_instructions
        );
        assert!(
            prompt.combined_instructions.contains("Public guidance."),
            "non-restricted import should still expand: {}",
            prompt.combined_instructions
        );
        assert!(
            prompt
                .warnings
                .iter()
                .any(|warning| warning.contains("restricted_paths")),
            "expected warning for restricted @import: {:?}",
            prompt.warnings
        );
        assert!(
            !prompt.combined_instructions.contains("skill://")
                && !prompt.combined_instructions.contains("rule://"),
            "URI references must be omitted when include_uri_resources is false"
        );

        fs::remove_dir_all(&repo).unwrap();
    }
}
