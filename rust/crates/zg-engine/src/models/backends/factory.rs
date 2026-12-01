use std::sync::Arc;

use super::{
    bekko::BekkoEmbeddingModel, llama_cpp::LlamaCppEmbeddingModel,
    model2vec::Model2VecEmbeddingModel, qwen::QwenEmbeddingModel,
    transformers::TransformersEmbeddingModel,
};
use crate::domain::model::ModelConfig;
use crate::models::{
    catalog::{EmbeddingCatalogEntry, get_embedding_model_catalog_entry},
    runtime::ModelComputeRuntime,
    spi::{EmbeddingModel, ModelError},
};

#[cfg(feature = "mlx")]
use super::mlx::MlxEmbeddingModel;

/// Creates a catalog-backed embedding model.
///
/// `None` for `options` is the Rust equivalent of omitting the optional
/// TypeScript options object.
///
/// # Errors
///
/// Returns an error for unknown references or invalid backend options.
pub fn create_embedding_model(
    reference: &str,
    options: Option<ModelConfig>,
    compute_runtime: ModelComputeRuntime,
) -> Result<Arc<dyn EmbeddingModel>, ModelError> {
    let entry = get_embedding_model_catalog_entry(reference).ok_or_else(|| {
        ModelError::new(
            crate::EngineError::NOT_FOUND,
            "Embedding model is not in the zvec-grep catalog",
            Some(format!("embedding={reference}")),
        )
    })?;
    let options = options.unwrap_or_default();
    match entry {
        EmbeddingCatalogEntry::Bekko(config) => Ok(Arc::new(BekkoEmbeddingModel::new(
            config,
            options,
            compute_runtime,
        ))),
        EmbeddingCatalogEntry::Model2Vec(config) => Ok(Arc::new(Model2VecEmbeddingModel::new(
            config,
            options,
            compute_runtime,
        ))),
        EmbeddingCatalogEntry::Qwen(config) => {
            Ok(Arc::new(QwenEmbeddingModel::new(config, options)?))
        }
        EmbeddingCatalogEntry::Transformers(config) => Ok(Arc::new(
            TransformersEmbeddingModel::new(config, options, compute_runtime),
        )),
        EmbeddingCatalogEntry::LlamaCpp(config) => Ok(Arc::new(LlamaCppEmbeddingModel::new(
            config,
            options,
            compute_runtime,
        )?)),
        #[cfg(feature = "mlx")]
        EmbeddingCatalogEntry::Mlx(config) => Ok(Arc::new(MlxEmbeddingModel::new(
            config,
            options,
            compute_runtime,
        )?)),
    }
}

#[cfg(test)]
mod tests {
    use super::create_embedding_model;

    #[test]
    fn all_catalog_backends_produce_valid_model_info() {
        for entry in crate::models::catalog::list_embedding_models() {
            let options = matches!(entry, super::EmbeddingCatalogEntry::Qwen(_)).then(|| {
                super::ModelConfig {
                    api_key: Some("test".to_owned()),
                    endpoint: Some("https://models.example.test/embeddings".to_owned()),
                    ..super::ModelConfig::default()
                }
            });
            let expected_endpoint = options
                .as_ref()
                .and_then(|options| options.endpoint.clone());
            let model = create_embedding_model(
                entry.reference(),
                options,
                crate::models::runtime::ModelComputeRuntime::shared(),
            )
            .expect("catalog backend should construct without loading model assets");
            model.info().validate().expect("valid catalog model info");
            assert_eq!(model.info().model.reference(), entry.reference());
            assert_eq!(model.info().dimension, entry.dimension());
            assert_eq!(model.info().model.endpoint, expected_endpoint);
        }

        let unknown = create_embedding_model(
            "missing",
            None,
            crate::models::runtime::ModelComputeRuntime::shared(),
        )
        .err()
        .expect("unknown model should fail catalog lookup");
        assert_eq!(unknown.code(), crate::EngineError::NOT_FOUND);
    }

    /// Identity isolation (issue #103): an index built with the MLX MiniLM
    /// entry refuses the q4 ONNX MiniLM reader and the MLX jina reader, and
    /// vice versa. Constructed through the factory so the recorded identities
    /// are the real ones, without loading any model assets.
    #[cfg(feature = "mlx")]
    #[test]
    fn minilm_mlx_identity_is_isolated_in_both_directions() {
        let build = |reference: &str| {
            create_embedding_model(
                reference,
                None,
                crate::models::runtime::ModelComputeRuntime::shared(),
            )
            .expect("model constructs without loading artifacts")
            .info()
            .clone()
        };
        let minilm_mlx = build("local/all-minilm-l6-v2-mlx");
        let minilm_q4 = build("local/all-minilm-l6-v2");
        let jina_mlx = build("local/jina-embeddings-v2-base-code-mlx");

        // The three recorded identities are pairwise distinct, and the q4
        // row is the ONNX CPU path while the MLX rows are the GPU one.
        let mlx_identity = minilm_mlx.backend_identity();
        let q4_identity = minilm_q4.backend_identity();
        assert_ne!(mlx_identity, q4_identity);
        assert_ne!(mlx_identity, jina_mlx.backend_identity());
        assert_ne!(q4_identity, jina_mlx.backend_identity());
        assert!(minilm_q4.backend.as_deref().is_some_and(|b| b.starts_with("onnx-")));
        assert_eq!(minilm_q4.dtype.as_deref(), Some("q4"));
        assert_eq!(minilm_mlx.dtype.as_deref(), Some("fp16"));

        // The backend identity alone must refuse the cross-backend pairs:
        // this is the check the store and the indexed-search service run
        // against a recorded index identity.
        for (index, reader) in [
            (&minilm_mlx, &q4_identity),
            (&minilm_q4, &mlx_identity),
        ] {
            let error = index
                .ensure_backend_compatible(reader.as_ref())
                .err()
                .expect("a foreign backend identity must be refused");
            assert_eq!(error.code(), crate::EngineError::INDEX_BACKEND_MISMATCH);
        }

        // Full index compatibility is refused in both directions for every
        // pair (model capsule or backend identity, whichever fires first),
        // and the same identity reopens.
        for (index, reader) in [
            (&minilm_mlx, &minilm_q4),
            (&minilm_q4, &minilm_mlx),
            (&minilm_mlx, &jina_mlx),
            (&jina_mlx, &minilm_mlx),
        ] {
            assert!(
                index.ensure_index_compatible(reader).is_err(),
                "a foreign reader must be refused"
            );
        }
        minilm_mlx
            .ensure_index_compatible(&minilm_mlx)
            .expect("the same identity reopens");
    }
}
