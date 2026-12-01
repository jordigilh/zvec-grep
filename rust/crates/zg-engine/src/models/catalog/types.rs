use crate::domain::model::Metric;
use crate::models::artifacts::ArtifactDownloadConfig;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EmbeddingCatalogEntry {
    LlamaCpp(LlamaCppConfig),
    Qwen(QwenConfig),
    Transformers(TransformersConfig),
    Model2Vec(Model2VecConfig),
    Bekko(BekkoConfig),
    /// Opt-in Apple-GPU backend (issue #74). Present only in `--features mlx`
    /// builds; shares the transformer config shape but reports its own backend
    /// identity so an MLX index is never confused with an ONNX one.
    #[cfg(feature = "mlx")]
    Mlx(MlxConfig),
}

impl EmbeddingCatalogEntry {
    #[cfg(test)]
    pub(crate) const fn backend(self) -> &'static str {
        match self {
            Self::LlamaCpp(_) => "llama-cpp",
            Self::Qwen(_) => "qwen",
            Self::Transformers(_) => "transformers",
            Self::Model2Vec(_) => "model2vec",
            Self::Bekko(_) => "bekko",
            #[cfg(feature = "mlx")]
            Self::Mlx(_) => "mlx-gpu",
        }
    }

    pub(crate) const fn reference(self) -> &'static str {
        match self {
            Self::LlamaCpp(entry) => entry.reference,
            Self::Qwen(entry) => entry.reference,
            Self::Transformers(entry) => entry.reference,
            Self::Model2Vec(entry) => entry.reference,
            Self::Bekko(entry) => entry.reference,
            #[cfg(feature = "mlx")]
            Self::Mlx(entry) => entry.base.reference,
        }
    }

    #[cfg(test)]
    pub(crate) const fn dimension(self) -> usize {
        match self {
            Self::LlamaCpp(entry) => entry.dimension,
            Self::Qwen(entry) => entry.dimension,
            Self::Transformers(entry) => entry.dimension,
            Self::Model2Vec(entry) => entry.dimension,
            Self::Bekko(entry) => entry.dimension,
            #[cfg(feature = "mlx")]
            Self::Mlx(entry) => entry.base.dimension,
        }
    }

    #[cfg(test)]
    pub(crate) const fn llama_cpp_config(self) -> Option<LlamaCppConfig> {
        if let Self::LlamaCpp(entry) = self {
            Some(entry)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) const fn transformers_config(self) -> Option<TransformersConfig> {
        if let Self::Transformers(entry) = self {
            Some(entry)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) const fn model2vec_config(self) -> Option<Model2VecConfig> {
        if let Self::Model2Vec(entry) = self {
            Some(entry)
        } else {
            None
        }
    }
}

/// Pinned Bekko row-wise INT8 lookup + FP32 mean graph, evaluated directly on CPU.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BekkoConfig {
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) download: &'static ArtifactDownloadConfig,
    pub(crate) model_file: &'static str,
    pub(crate) vocabulary_size: usize,
    pub(crate) dimension: usize,
    pub(crate) metric: Metric,
    pub(crate) max_input_tokens: usize,
    pub(crate) max_batch_size: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LlamaCppConfig {
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) uri: &'static str,
    pub(crate) cache_file: &'static str,
    pub(crate) download: &'static ArtifactDownloadConfig,
    pub(crate) dimension: usize,
    pub(crate) metric: Metric,
    pub(crate) format: &'static str,
    pub(crate) context_size: usize,
    pub(crate) max_batch_size: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct QwenConfig {
    pub(crate) kind: &'static str,
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) dimension: usize,
    pub(crate) metric: Metric,
    pub(crate) default_endpoint: &'static str,
    pub(crate) max_batch_size: usize,
    pub(crate) max_input_tokens: usize,
    pub(crate) max_image_bytes: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TransformersConfig {
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) repo: &'static str,
    pub(crate) revision: &'static str,
    pub(crate) download: &'static ArtifactDownloadConfig,
    pub(crate) dtype: &'static str,
    pub(crate) add_special_tokens: bool,
    pub(crate) dimension: usize,
    pub(crate) metric: Metric,
    pub(crate) pooling: &'static str,
    pub(crate) normalize: bool,
    pub(crate) query_prefix: Option<&'static str>,
    pub(crate) document_prefix: Option<&'static str>,
    pub(crate) max_input_tokens: usize,
    pub(crate) max_batch_size: usize,
}

/// An opt-in MLX catalog entry (issues #74 and #103): the transformer-shaped
/// base config plus the forward architecture the MLX backend runs it with.
/// The architecture is catalog metadata, not a string match in the backend,
/// so an entry cannot silently run the wrong numerics.
#[cfg(feature = "mlx")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MlxConfig {
    pub(crate) base: TransformersConfig,
    pub(crate) architecture: MlxArchitecture,
}

/// Forward architectures hosted by the MLX backend. Adding one is a catalog
/// change plus a `MlxForward` implementation; the worker, batching and
/// compiled-graph cache are shared.
#[cfg(feature = "mlx")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MlxArchitecture {
    /// `JinaBERT` (issue #74): `ALiBi` attention, qk-LayerNorm, gated GLU FFN.
    JinaBert,
    /// Standard BERT (issue #103): learned absolute positions, scaled
    /// dot-product attention with an additive mask, erf-GELU FFN, mean or CLS
    /// pooling per catalog.
    Bert,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Model2VecConfig {
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) repo: &'static str,
    pub(crate) revision: &'static str,
    pub(crate) download: &'static ArtifactDownloadConfig,
    /// Numeric dtype of the pinned safetensors tensor, part of the backend
    /// identity like the transformers and llama.cpp dtype labels. Typed so a
    /// catalog typo cannot compile; the loader cross-checks it against the
    /// artifact header at load time.
    pub(crate) dtype: Model2VecDtype,
    pub(crate) model_file: &'static str,
    pub(crate) embedding_tensor: &'static str,
    pub(crate) tokenizer_file: &'static str,
    pub(crate) dimension: usize,
    pub(crate) metric: Metric,
    pub(crate) normalize: bool,
    pub(crate) max_input_tokens: usize,
    pub(crate) max_batch_size: usize,
    pub(crate) default_concurrency: usize,
    pub(crate) query_prefix: Option<&'static str>,
    pub(crate) document_prefix: Option<&'static str>,
}

/// Numeric dtype of a model2vec safetensors tensor: the closed set the
/// loader parses from the artifact header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Model2VecDtype {
    F16,
    F32,
}

impl Model2VecDtype {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::F16 => "f16",
            Self::F32 => "f32",
        }
    }
}
