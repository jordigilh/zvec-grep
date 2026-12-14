//! Supported embedding model definitions and reference resolution.

mod entries;
mod resolution;
mod types;

pub(crate) use entries::get_embedding_model_catalog_entry;
#[cfg(test)]
pub(crate) use entries::list_embedding_models;
pub(crate) use resolution::{ResolveEmbeddingReferenceOptions, resolve_embedding_reference};
pub(crate) use types::{
    BekkoConfig, EmbeddingCatalogEntry, LlamaCppConfig, Model2VecConfig, Model2VecDtype,
    QwenConfig, TransformersConfig,
};
#[cfg(feature = "mlx")]
pub(crate) use types::{MlxArchitecture, MlxConfig};
