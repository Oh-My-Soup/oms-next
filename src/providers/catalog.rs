//! The model catalog in `~/.oms/agent`, read at most once for every choice of a provider.

#[cfg(feature = "provider-openai")]
use std::cell::OnceCell;
use std::path::PathBuf;

#[cfg(feature = "provider-openai")]
use oms_model_catalog::ModelCatalog;

use super::discovery::has_oms_catalog;
use crate::config::OmsResult;
#[cfg(not(feature = "provider-openai"))]
use crate::modules::format_enable_hint;

pub(super) struct CatalogFiles {
    dir: Option<PathBuf>,
    #[cfg(feature = "provider-openai")]
    files: OnceCell<Option<ModelCatalog>>,
}

impl CatalogFiles {
    pub(super) const fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            #[cfg(feature = "provider-openai")]
            files: OnceCell::new(),
        }
    }

    /// Whether there is a catalog, also one that cannot be read. Does not read it.
    pub(super) fn exists(&self) -> bool {
        self.dir.as_deref().is_some_and(has_oms_catalog)
    }
}

#[cfg(feature = "provider-openai")]
impl CatalogFiles {
    /// The catalog, or `None` if there is none. One that cannot be used is an error.
    pub(super) fn get(&self) -> OmsResult<Option<&ModelCatalog>> {
        if let Some(files) = self.files.get() {
            return Ok(files.as_ref());
        }
        let files = match &self.dir {
            Some(dir) => ModelCatalog::read(dir).map_err(|error| self.problem(&error))?,
            None => None,
        };
        Ok(self.files.get_or_init(|| files).as_ref())
    }

    /// The catalog that the user or the config asks for.
    pub(super) fn required(&self) -> OmsResult<&ModelCatalog> {
        self.get()?.ok_or_else(|| match &self.dir {
            Some(dir) => format!(
                "explicit `oms-catalog` provider requested, but catalog file `{}` does not exist",
                dir.join("models.yml").display()
            ),
            None => "explicit `oms-catalog` provider requested, but cannot resolve `~/.oms/agent` directory (HOME / OMS_AGENT_DIR unset)".to_owned(),
        })
    }

    pub(super) fn has_provider(&self, name: &str) -> OmsResult<bool> {
        Ok(self
            .get()?
            .is_some_and(|catalog| catalog.has_provider(name)))
    }

    /// The provider of the model that `selector` leads to.
    pub(super) fn provider_of(&self, selector: Option<&str>) -> OmsResult<String> {
        self.required()?
            .find(selector)
            .map(|(provider_id, _)| provider_id)
            .map_err(|error| self.problem(&error))
    }

    /// The text for an error of the catalog.
    pub(super) fn problem(&self, error: &dyn std::fmt::Display) -> String {
        let path = self.dir.as_ref().map_or_else(
            || "models.yml".to_owned(),
            |dir| dir.join("models.yml").display().to_string(),
        );
        format!("failed resolving model from `oms-catalog` (`{path}`): {error}")
    }
}

/// Without the module nobody can say what is in the catalog.
#[cfg(not(feature = "provider-openai"))]
impl CatalogFiles {
    /// Fails if there is a catalog.
    pub(super) fn require_none(&self) -> OmsResult<()> {
        if self.exists() {
            return Err(format!(
                "Detected `~/.oms/agent/models.yml`, but `provider-openai` is not enabled in this lean build.\n{}",
                format_enable_hint("provider-openai", None)
            ));
        }
        Ok(())
    }

    pub(super) fn has_provider(&self, _name: &str) -> OmsResult<bool> {
        self.require_none().map(|()| false)
    }

    pub(super) fn provider_of(&self, _selector: Option<&str>) -> OmsResult<String> {
        self.require_none()?;
        Err(format_enable_hint("provider-openai", None))
    }
}
