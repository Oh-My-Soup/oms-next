//! What a session runs on. It is chosen once and then kept for every new runtime of the session.

#[cfg(any(
    feature = "frontend-tui",
    feature = "frontend-acp",
    feature = "frontend-rpc",
    feature = "mesh"
))]
use super::choice::Named;
use super::{ProviderKind, ResolvedProviderSpec};

/// A provider with a server and a key of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetProvider {
    Direct(ProviderKind),
    /// The provider with this ID in the catalog.
    Catalog(String),
}

#[cfg(any(
    feature = "frontend-tui",
    feature = "frontend-acp",
    feature = "frontend-rpc",
    feature = "mesh"
))]
impl TargetProvider {
    pub(super) const fn named(&self) -> Named {
        match self {
            Self::Direct(kind) => Named::Direct(*kind),
            Self::Catalog(_) => Named::Catalog,
        }
    }
}

/// The provider, the model and the server that were chosen.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub(super) spec: ResolvedProviderSpec,
    /// The effort that comes with the model. The effort of the config counts only without one.
    pub(super) model_effort: Option<String>,
    /// The endpoint from the options or the config. `None` if the provider uses its own.
    pub(super) endpoint: Option<String>,
    /// The server that the catalog had for the model.
    #[cfg(feature = "provider-openai")]
    pub(super) catalog_endpoint: Option<String>,
}

impl Target {
    #[cfg(feature = "context-discovery")]
    pub(crate) fn model_id(&self) -> &str {
        &self.spec.model_id
    }

    pub(super) fn provider(&self) -> TargetProvider {
        if self.spec.from_oms_catalog {
            TargetProvider::Catalog(self.spec.provider_id.clone())
        } else {
            TargetProvider::Direct(self.spec.kind)
        }
    }
}

/// Which provider an endpoint is for if nobody said it.
#[derive(Debug, Clone, Default)]
pub(super) enum EndpointOwner {
    /// The first one that the session chooses.
    #[default]
    First,
    Provider(TargetProvider),
    /// The first choice failed, so nobody knows.
    Nobody,
}

impl EndpointOwner {
    pub(super) fn is(&self, provider: &TargetProvider) -> bool {
        match self {
            Self::First => true,
            Self::Provider(owner) => owner == provider,
            Self::Nobody => false,
        }
    }
}

/// What a session has chosen to run on.
///
/// While something is pinned, the options and the config are not asked for a provider or a model
/// again. So a file or a variable that changes cannot move the session to another server.
#[derive(Debug, Clone, Default)]
pub struct Routing {
    pub(super) endpoint_owner: EndpointOwner,
    pub(super) pinned: Option<Target>,
}

impl Routing {
    /// Keep `target` from now on.
    pub(crate) fn pin(&mut self, target: Target) {
        self.set_endpoint_owner(Some(target.provider()));
        self.pinned = Some(target);
    }

    /// Say which provider was the first one, unless that is known.
    pub(super) fn set_endpoint_owner(&mut self, first: Option<TargetProvider>) {
        if matches!(self.endpoint_owner, EndpointOwner::First) {
            self.endpoint_owner = first.map_or(EndpointOwner::Nobody, EndpointOwner::Provider);
        }
    }

    /// The provider in use.
    #[cfg(feature = "mesh")]
    pub(crate) fn provider(&self) -> Option<TargetProvider> {
        self.pinned.as_ref().map(Target::provider)
    }
}
