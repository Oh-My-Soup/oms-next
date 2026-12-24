//! What the command line, a command or the config says about the provider and the model.

use super::{ProviderKind, kind::is_oms_catalog};
use crate::config::OmsResult;

/// A provider as the user names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Named {
    Direct(ProviderKind),
    /// The catalog. The model says which of its providers.
    Catalog,
}

/// Where a [`Choice`] comes from.
#[derive(Clone, Copy)]
pub(super) enum Origin {
    User,
    Config,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Choice<'a> {
    pub(super) provider: Option<Named>,
    /// Without the prefix `oms-catalog/`, which the catalog itself does not know.
    pub(super) model: Option<&'a str>,
}

impl<'a> Choice<'a> {
    pub(super) fn read(
        provider: Option<&str>,
        model: Option<&'a str>,
        origin: Origin,
    ) -> OmsResult<Self> {
        let named = match non_empty(provider) {
            Some(raw) => Some(parse_provider(raw, origin)?),
            None => None,
        };
        let model = non_empty(model);
        let in_catalog = model
            .and_then(split_prefix)
            .filter(|(prefix, _)| is_oms_catalog(prefix));
        let Some((prefix, rest)) = in_catalog else {
            return Ok(Self {
                provider: named,
                model,
            });
        };
        if let Some(Named::Direct(kind)) = named {
            return Err(format!(
                "the model `{prefix}/{rest}` is one of the catalog, but the provider is `{}`; leave the provider out, or make it `oms-catalog`",
                kind.as_str()
            ));
        }
        Ok(Self {
            provider: Some(Named::Catalog),
            model: Some(rest),
        })
    }

    pub(super) const fn is_present(&self) -> bool {
        self.provider.is_some() || self.model.is_some()
    }

    /// The built-in provider in front of the model, and the text that names it.
    pub(super) fn prefix(&self) -> Option<(&'a str, ProviderKind)> {
        let (prefix, _) = self.model.and_then(split_prefix)?;
        ProviderKind::parse(prefix).map(|kind| (prefix, kind))
    }

    /// The provider that is named, also in front of the model.
    pub(super) fn named(&self) -> Option<Named> {
        self.provider
            .or_else(|| self.prefix().map(|(_, kind)| Named::Direct(kind)))
    }
}

pub(super) fn non_empty(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

fn split_prefix(model: &str) -> Option<(&str, &str)> {
    let (prefix, rest) = model.split_once('/')?;
    let rest = rest.trim();
    (!rest.is_empty()).then_some((prefix, rest))
}

fn parse_provider(raw: &str, origin: Origin) -> OmsResult<Named> {
    if is_oms_catalog(raw) {
        return Ok(Named::Catalog);
    }
    ProviderKind::parse(raw).map(Named::Direct).ok_or_else(|| {
        let what = match origin {
            Origin::User => format!("unknown provider `{raw}`"),
            Origin::Config => format!("unknown default_provider `{raw}` in config"),
        };
        format!(
            "{what} (expected one of: openai, anthropic, google, bedrock, ollama, azure, vertex, openrouter, xai, copilot, oms-catalog)"
        )
    })
}
