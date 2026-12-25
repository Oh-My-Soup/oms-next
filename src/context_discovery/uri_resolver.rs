//! Confined `skill://` and `rule://` [`InternalUriResolver`] bridge for `read_file`.

#![forbid(unsafe_code)]

use std::sync::Arc;

use async_trait::async_trait;
use oms_context_discovery::{
    ContextDiscoveryError, DEFAULT_MAX_FILE_BYTES, RestrictedPathMatcher, Rule, Skill,
    resolve_rule_uri, resolve_skill_uri,
};
use oms_contracts::ToolInvocation;
use oms_sdk::{SdkError, ToolExecutionContext};
use oms_tool_files::{
    InternalUriRegistry, InternalUriResolver, InternalUriScheme, ParsedInternalUri,
    ResolvedInternalContent, ResolvedInternalResource,
};

struct SkillUriResolver {
    skills: Arc<[Skill]>,
    restricted: RestrictedPathMatcher,
}

#[async_trait]
impl InternalUriResolver for SkillUriResolver {
    async fn resolve(
        &self,
        uri: &ParsedInternalUri,
        _invocation: &ToolInvocation,
        _ctx: &ToolExecutionContext,
    ) -> Result<ResolvedInternalResource, SdkError> {
        let resolved = resolve_skill_uri(
            &uri.canonical_uri,
            &self.skills,
            &self.restricted,
            DEFAULT_MAX_FILE_BYTES,
        )
        .map_err(map_discovery_error)?;
        Ok(ResolvedInternalResource {
            display_path: resolved.uri,
            media_type: Some(resolved.content_type),
            content: ResolvedInternalContent::Text(resolved.content),
            metadata: serde_json::json!({
                "skill_name": resolved.skill_name,
                "rel_path": resolved.rel_path,
                "truncated": resolved.truncated,
            }),
        })
    }
}

struct RuleUriResolver {
    rules: Arc<[Rule]>,
    restricted: RestrictedPathMatcher,
}

#[async_trait]
impl InternalUriResolver for RuleUriResolver {
    async fn resolve(
        &self,
        uri: &ParsedInternalUri,
        _invocation: &ToolInvocation,
        _ctx: &ToolExecutionContext,
    ) -> Result<ResolvedInternalResource, SdkError> {
        let resolved = resolve_rule_uri(&uri.canonical_uri, &self.rules, &self.restricted)
            .map_err(map_discovery_error)?;
        Ok(ResolvedInternalResource {
            display_path: resolved.uri,
            media_type: Some("text/markdown".to_owned()),
            content: ResolvedInternalContent::Text(resolved.content),
            metadata: serde_json::json!({
                "rule_name": resolved.rule_name,
            }),
        })
    }
}

fn map_discovery_error(error: ContextDiscoveryError) -> SdkError {
    match error {
        ContextDiscoveryError::UnknownSkill { .. } | ContextDiscoveryError::UnknownRule { .. } => {
            SdkError::NotFound(error.to_string())
        }
        ContextDiscoveryError::PathConfinementViolation { .. } => {
            SdkError::CapabilityDenied(error.to_string())
        }
        other => SdkError::InvalidArgument(other.to_string()),
    }
}

/// Build an [`InternalUriResolver`] registry serving `skill://` and `rule://` resources discovered
/// for the active session, without anything that `restricted` matches.
pub(crate) fn build_context_uri_resolver(
    skills: Vec<Skill>,
    rules: Vec<Rule>,
    restricted: RestrictedPathMatcher,
) -> Arc<dyn InternalUriResolver> {
    let registry = InternalUriRegistry::new()
        .register(
            InternalUriScheme::Skill,
            Arc::new(SkillUriResolver {
                skills: Arc::from(skills),
                restricted: restricted.clone(),
            }),
        )
        .register(
            InternalUriScheme::Rule,
            Arc::new(RuleUriResolver {
                rules: Arc::from(rules),
                restricted,
            }),
        );
    Arc::new(registry)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use oms_contracts::{BranchId, LogicalCallId, SessionId, TurnId};
    use oms_sdk::{CancelSignal, DenyAllHostCapProxy, EarlierSettled, ProgressReporter};

    use super::*;
    use crate::context_discovery::{PromptRole, build_workspace_system_prompt};

    async fn read(resolver: &dyn InternalUriResolver, uri: &str) -> Result<String, SdkError> {
        let (scheme, target) = uri.split_once("://").unwrap();
        let uri =
            ParsedInternalUri::new(InternalUriScheme::parse(scheme).unwrap(), target).unwrap();
        let invocation = ToolInvocation {
            logical_call_id: LogicalCallId::initial(),
            tool_id: "read_file".to_owned(),
            arguments_json: serde_json::Value::Null,
            session_id: SessionId::initial(),
            branch_id: BranchId::initial(),
            turn_id: TurnId::initial(),
            binding: None,
            granted_capabilities: Vec::new(),
        };
        let ctx = ToolExecutionContext {
            host_caps: Arc::new(DenyAllHostCapProxy::new("no files")),
            progress: ProgressReporter::noop(LogicalCallId::initial()),
            cancel: CancelSignal::never(),
            earlier_settled: EarlierSettled::default(),
        };
        let resource = resolver.resolve(&uri, &invocation, &ctx).await?;
        match resource.content {
            ResolvedInternalContent::Text(text) => Ok(text),
            ResolvedInternalContent::Blocks(blocks) => panic!("no text: {blocks:?}"),
        }
    }

    /// The entries are relative to the workspace, which is not the root of the repository here.
    #[tokio::test]
    async fn restricted_skills_rules_and_commands_are_out_of_reach() {
        let root =
            std::env::temp_dir().join(format!("oms-next-restricted-uri-{}", std::process::id()));
        let workspace = root.join("repo/app");
        for (path, text) in [
            ("skills/open/SKILL.md", "---\ndescription: Open\n---\nBody."),
            ("skills/open/notes.txt", "NOTES"),
            ("skills/open/keys/one.txt", "SECRET"),
            (
                "skills/closed/SKILL.md",
                "---\ndescription: Closed\n---\nSECRET",
            ),
            ("rules/open.md", "---\ndescription: Open\n---\nRULE"),
            ("rules/closed.md", "---\ndescription: Closed\n---\nSECRET"),
            ("commands/open-command.md", "Open."),
            ("commands/closed-command.md", "SECRET"),
        ] {
            let file = workspace.join(".oms").join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        fs::create_dir_all(root.join("repo/.git")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();

        let restricted_paths = [
            ".oms/skills/closed",
            ".oms/skills/open/keys",
            ".oms/rules/closed.md",
            ".oms/commands/closed-command.md",
        ]
        .map(str::to_owned);
        let prompt = build_workspace_system_prompt(
            &workspace,
            Some(&root.join("home")),
            Some(&root.join("home/agent")),
            "claude-sonnet-4-6",
            &["read_file".to_owned()],
            "",
            PromptRole::Main,
            &restricted_paths,
            true,
        )
        .unwrap();

        let commands: Vec<&str> = prompt
            .slash_commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();
        assert!(commands.contains(&"open-command"), "{commands:?}");
        assert!(!commands.contains(&"closed-command"), "{commands:?}");
        assert!(!prompt.combined_instructions.contains("Closed"));

        let resolver = build_context_uri_resolver(prompt.skills, prompt.rules, prompt.restricted);
        for uri in [
            "skill://closed",
            "skill://open/keys/one.txt",
            "rule://closed",
        ] {
            let result = read(resolver.as_ref(), uri).await;
            assert!(result.is_err(), "{uri}: {result:?}");
        }
        assert_eq!(
            read(resolver.as_ref(), "skill://open/notes.txt")
                .await
                .unwrap(),
            "NOTES"
        );
        assert_eq!(
            read(resolver.as_ref(), "rule://open").await.unwrap(),
            "RULE"
        );

        fs::remove_dir_all(&root).unwrap();
    }
}
