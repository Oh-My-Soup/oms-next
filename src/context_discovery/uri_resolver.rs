//! Confined `skill://` and `rule://` [`InternalUriResolver`] bridge for `read_file`.

#![forbid(unsafe_code)]

use std::sync::Arc;

use async_trait::async_trait;
use oms_context_discovery::{
    ContextDiscoveryError, DEFAULT_MAX_FILE_BYTES, Rule, Skill, resolve_rule_uri, resolve_skill_uri,
};
use oms_contracts::ToolInvocation;
use oms_sdk::{SdkError, ToolExecutionContext};
use oms_tool_files::{
    InternalUriRegistry, InternalUriResolver, InternalUriScheme, ParsedInternalUri,
    ResolvedInternalContent, ResolvedInternalResource,
};

struct SkillUriResolver {
    skills: Arc<[Skill]>,
}

#[async_trait]
impl InternalUriResolver for SkillUriResolver {
    async fn resolve(
        &self,
        uri: &ParsedInternalUri,
        _invocation: &ToolInvocation,
        _ctx: &ToolExecutionContext,
    ) -> Result<ResolvedInternalResource, SdkError> {
        let resolved = resolve_skill_uri(&uri.canonical_uri, &self.skills, DEFAULT_MAX_FILE_BYTES)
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
}

#[async_trait]
impl InternalUriResolver for RuleUriResolver {
    async fn resolve(
        &self,
        uri: &ParsedInternalUri,
        _invocation: &ToolInvocation,
        _ctx: &ToolExecutionContext,
    ) -> Result<ResolvedInternalResource, SdkError> {
        let resolved =
            resolve_rule_uri(&uri.canonical_uri, &self.rules).map_err(map_discovery_error)?;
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
/// for the active session.
pub(crate) fn build_context_uri_resolver(
    skills: Vec<Skill>,
    rules: Vec<Rule>,
) -> Arc<dyn InternalUriResolver> {
    let registry = InternalUriRegistry::new()
        .register(
            InternalUriScheme::Skill,
            Arc::new(SkillUriResolver {
                skills: Arc::from(skills),
            }),
        )
        .register(
            InternalUriScheme::Rule,
            Arc::new(RuleUriResolver {
                rules: Arc::from(rules),
            }),
        );
    Arc::new(registry)
}
