//! Named model presets (`--preset`, `/modelpreset`, `[model_presets.<name>]` in `config.toml`).
//!
//! Presets store ONLY secret-free provider/model/effort selectors and never allow endpoint or
//! credential overrides (`R19`).

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

use crate::{
    config::{OmsNextConfig, OmsResult},
    runtime_stack::RuntimeLaunchOptions,
};

/// Maximum length of a model preset name (`CS-37`).
const MAX_PRESET_NAME_LEN: usize = 64;

/// Maximum length of a model preset description (`CS-37`).
const MAX_PRESET_DESCRIPTION_LEN: usize = 256;

/// Valid reasoning/thinking effort identifiers.
const VALID_EFFORTS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Named secret-free model selection preset persisted in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPreset {
    /// Optional explicit provider identifier (e.g. `"anthropic"`, `"openai"`, `"google"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Model identifier (e.g. `"claude-sonnet-4-6"`, `"gpt-5"`).
    pub model: String,
    /// Optional thinking/reasoning effort (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Optional short human-readable note describing the preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl ModelPreset {
    /// Format as a compact `provider/model[:effort]` selector string.
    pub fn selector_display(&self) -> String {
        let base = match self
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            Some(provider) => format!("{provider}/{}", self.model.trim()),
            None => self.model.trim().to_owned(),
        };
        match self
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            Some(effort) => format!("{base}:{effort}"),
            None => base,
        }
    }

    /// Validate preset fields fail-closed (`CS-34`).
    pub fn validate(&self) -> OmsResult<()> {
        if self.model.trim().is_empty() {
            return Err("model preset `model` must not be empty".to_owned());
        }
        if let Some(effort) = self
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            let lower = effort.to_ascii_lowercase();
            if !VALID_EFFORTS.contains(&lower.as_str()) {
                return Err(format!(
                    "invalid preset effort `{effort}` (expected one of: {})",
                    VALID_EFFORTS.join(", ")
                ));
            }
        }
        if let Some(desc) = &self.description {
            if desc.len() > MAX_PRESET_DESCRIPTION_LEN {
                return Err(format!(
                    "model preset description exceeds {MAX_PRESET_DESCRIPTION_LEN} bytes"
                ));
            }
        }
        Ok(())
    }
}

/// Validate and normalize a preset name (`[A-Za-z0-9][A-Za-z0-9_-]{0,63}`).
pub fn validate_preset_name(raw: &str) -> OmsResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("model preset name must not be empty".to_owned());
    }
    if trimmed.len() > MAX_PRESET_NAME_LEN {
        return Err(format!(
            "model preset name `{trimmed}` exceeds maximum length of {MAX_PRESET_NAME_LEN} characters"
        ));
    }
    let mut bytes = trimmed.bytes();
    let Some(first) = bytes.next() else {
        return Err("model preset name must not be empty".to_owned());
    };
    if !first.is_ascii_alphanumeric()
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(format!(
            "invalid model preset name `{trimmed}` (use ASCII letters, digits, `-`, or `_`)"
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Parse a `provider/model[:effort]` or `model[:effort]` selector into a [`ModelPreset`].
pub fn parse_preset_spec(raw: &str, description: Option<String>) -> OmsResult<ModelPreset> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "model preset target must not be empty (expected `[provider/]model[:effort]`)"
                .to_owned(),
        );
    }
    let (without_effort, effort) = match trimmed.rsplit_once(':') {
        Some((head, tail)) if VALID_EFFORTS.contains(&tail.to_ascii_lowercase().as_str()) => {
            (head.trim(), Some(tail.to_ascii_lowercase()))
        }
        _ => (trimmed, None),
    };
    let (provider, model) = match without_effort.split_once('/') {
        Some((prov, mdl)) if !prov.trim().is_empty() && !mdl.trim().is_empty() => (
            Some(prov.trim().to_ascii_lowercase()),
            mdl.trim().to_owned(),
        ),
        Some(_) => {
            return Err(format!(
                "invalid model preset target `{raw}` (expected `[provider/]model[:effort]`)"
            ));
        }
        None => (None, without_effort.to_owned()),
    };
    let preset = ModelPreset {
        provider,
        model,
        effort,
        description: description
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty()),
    };
    preset.validate()?;
    Ok(preset)
}

/// Resolve and apply a named preset from `cfg.model_presets` onto `opts`.
///
/// Explicit `--provider`, `--model`, and `--effort` overrides already set on `opts` take
/// precedence over the preset fields.
pub fn apply_preset_to_launch<'a>(
    preset_name: &str,
    cfg: &'a OmsNextConfig,
    opts: &mut RuntimeLaunchOptions,
) -> OmsResult<&'a ModelPreset> {
    let normalized = validate_preset_name(preset_name)?;
    let Some(preset) = cfg.model_presets.get(&normalized) else {
        let available: Vec<&str> = cfg.model_presets.keys().map(String::as_str).collect();
        let hint = if available.is_empty() {
            "No presets are configured yet; add `[model_presets.<name>]` in config.toml or run `/modelpreset set <name> <provider/model[:effort]>`."
                .to_owned()
        } else {
            format!("Configured presets: {}", available.join(", "))
        };
        return Err(format!("unknown model preset `{normalized}`. {hint}"));
    };
    preset.validate()?;
    if opts.provider_override.is_none() {
        opts.provider_override.clone_from(&preset.provider);
    }
    if opts.model_override.is_none() {
        opts.model_override = Some(preset.model.clone());
    }
    if opts.thinking_effort_override.is_none() {
        opts.thinking_effort_override.clone_from(&preset.effort);
    }
    Ok(preset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_parsing_handles_provider_model_and_effort_combinations() {
        let full = parse_preset_spec(
            "anthropic/claude-sonnet-4-6:high",
            Some("coding".to_owned()),
        )
        .unwrap();
        assert_eq!(full.provider.as_deref(), Some("anthropic"));
        assert_eq!(full.model, "claude-sonnet-4-6");
        assert_eq!(full.effort.as_deref(), Some("high"));
        assert_eq!(full.selector_display(), "anthropic/claude-sonnet-4-6:high");

        let bare = parse_preset_spec("gpt-5:medium", None).unwrap();
        assert_eq!(bare.provider, None);
        assert_eq!(bare.model, "gpt-5");
        assert_eq!(bare.effort.as_deref(), Some("medium"));

        let colon_tag = parse_preset_spec("ollama/qwen3:32b", None).unwrap();
        assert_eq!(colon_tag.provider.as_deref(), Some("ollama"));
        assert_eq!(colon_tag.model, "qwen3:32b");
        assert_eq!(colon_tag.effort, None);

        assert!(parse_preset_spec("anthropic/", None).is_err());
        assert!(parse_preset_spec("", None).is_err());
    }
}
