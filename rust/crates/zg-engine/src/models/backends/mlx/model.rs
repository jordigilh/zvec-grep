//! Opt-in Apple-GPU embedding backend (issue #74).
//!
//! `mlx_rs::Array` is `!Send`, so the loaded weights and the compiled forward
//! live on a dedicated worker thread ([`MlxWorker`]). The public API only moves
//! plain token ids in and vectors out. The runtime still owns admission and the
//! execution budget; this backend adds one execution thread, not a scheduler.

use std::{env, path::PathBuf, sync::Arc};

use async_trait::async_trait;
use tokenizers::{Tokenizer, TruncationParams, utils::truncation::TruncationDirection};
use tokio::{fs, sync::Mutex};
use tokio_util::sync::CancellationToken;

use crate::{
    domain::Content,
    domain::model::{
        Device, EmbeddingModelInfo, EmbeddingResult, ModelConfig, ModelInfo, ModelProgress,
    },
    models::{
        artifacts::{
            ArtifactHttpClient, ArtifactSource, ModelDownloadProgressReporter, ResolveArtifacts,
            resolve_model_artifacts,
        },
        catalog::{MlxArchitecture, MlxConfig, TransformersConfig},
        runtime::ModelComputeRuntime,
        spi::{
            EmbeddingModel, EmbeddingOptions, EmbeddingPrepareOptions, ModelError, input_text,
            validate_inputs, validate_result,
        },
    },
};

use super::{
    forward::bert::BertMlxForward, forward::jina::JinaMlxForward, worker::MlxWorker,
};

/// Fixed artifact names for the `JinaBERT` MLX entry.
const WEIGHTS_ARTIFACT: &str = "model.safetensors";
const TOKENIZER_ARTIFACT: &str = "tokenizer.json";

pub(crate) struct MlxEmbeddingModel {
    entry: MlxConfig,
    info: EmbeddingModelInfo,
    model_cache_dir: PathBuf,
    compute_runtime: ModelComputeRuntime,
    client: ArtifactHttpClient,
    state: Mutex<Option<Arc<LoadedMlxModel>>>,
    /// Device resolved from `ModelConfig::device`; also the device the worker
    /// thread is pinned to, so `info.backend` never overstates the execution path.
    device: mlx_rs::DeviceType,
}

struct LoadedMlxModel {
    tokenizer: Arc<Tokenizer>,
    worker: MlxWorker,
}

/// MLX runs on the Apple GPU or the CPU. `None`/`Auto` take whatever MLX
/// resolves as its default device, `Metal` is explicit, and device kinds MLX
/// has no backend for fall back to the CPU (the recorded identity follows the
/// fallback, so an index can never claim a device it did not use).
fn resolve_device(device: Option<Device>) -> Result<mlx_rs::DeviceType, ModelError> {
    match device {
        // Ask MLX itself: with the metal feature this is the GPU, and on a
        // CPU-only build the same call resolves to the CPU, so neither choice
        // is hard-coded from the request.
        None | Some(Device::Auto) => mlx_rs::Device::try_default()
            .and_then(|device| device.get_type())
            .map_err(|error| {
                ModelError::internal("Unable to resolve the MLX default device").with_cause(error)
            }),
        Some(Device::Metal) => Ok(mlx_rs::DeviceType::Gpu),
        // No MLX backend for these; fall back to CPU like the other local
        // backends do rather than failing the operation.
        Some(Device::Cpu | Device::Cuda | Device::Vulkan) => Ok(mlx_rs::DeviceType::Cpu),
    }
}

impl MlxEmbeddingModel {
    pub(crate) fn new(
        entry: MlxConfig,
        options: ModelConfig,
        compute_runtime: ModelComputeRuntime,
    ) -> Result<Self, ModelError> {
        let device = resolve_device(options.device)?;
        let backend = match device {
            mlx_rs::DeviceType::Gpu => "mlx-gpu",
            mlx_rs::DeviceType::Cpu => "mlx-cpu",
        };
        let model_cache_dir = options
            .cache_dir
            .or_else(|| env::var_os("ZVEC_GREP_MODEL_CACHE").map(PathBuf::from))
            .unwrap_or_else(default_model_cache_dir);
        Ok(Self {
            info: EmbeddingModelInfo {
                model: ModelInfo {
                    provider: entry.base.provider.to_owned(),
                    name: entry.base.model.to_owned(),
                    endpoint: None,
                },
                dimension: entry.base.dimension,
                metric: entry.base.metric,
                max_batch_size: entry.base.max_batch_size,
                max_input_tokens: Some(entry.base.max_input_tokens),
                max_image_bytes: None,
                backend: Some(backend.to_owned()),
                dtype: Some(entry.base.dtype.to_owned()),
            },
            entry,
            model_cache_dir,
            compute_runtime,
            client: ArtifactHttpClient::new(),
            state: Mutex::new(None),
            device,
        })
    }

    /// Device the worker actually runs on, queried on the owning thread. The
    /// numerics gate uses it to prove the test ran on Metal, not a CPU fallback.
    #[cfg(test)]
    pub(crate) async fn device_type(&self) -> Result<mlx_rs::DeviceType, ModelError> {
        let loaded = self.ensure_loaded(None, None, 0).await?;
        loaded.worker.device_type().await
    }

    async fn ensure_loaded(
        &self,
        on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
        signal: Option<&CancellationToken>,
        _execution_concurrency: usize,
    ) -> Result<Arc<LoadedMlxModel>, ModelError> {
        // Waiting for another caller's load must stay cancellable: a cancelled
        // waiter returns without cancelling the load it was waiting on.
        let mut state = match signal {
            Some(signal) => tokio::select! {
                biased;
                () = signal.cancelled() => {
                    return Err(ModelError::cancelled("MLX model preparation was cancelled"));
                }
                state = self.state.lock() => state,
            },
            None => self.state.lock().await,
        };
        if signal.is_some_and(CancellationToken::is_cancelled) {
            return Err(ModelError::cancelled("MLX model preparation was cancelled"));
        }
        if let Some(loaded) = &*state {
            return Ok(Arc::clone(loaded));
        }
        let loaded = Arc::new(self.load(on_progress, signal).await?);
        *state = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    async fn load(
        &self,
        on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
        signal: Option<&CancellationToken>,
    ) -> Result<LoadedMlxModel, ModelError> {
        let reporter = ModelDownloadProgressReporter::new(
            self.entry.base.reference,
            on_progress,
            self.entry
                .base
                .download
                .artifacts
                .iter()
                .map(|artifact| artifact.path.to_owned()),
        );
        reporter.start();
        let hugging_face = self
            .model_cache_dir
            .join(self.entry.base.download.hugging_face.repo)
            .join(self.entry.base.download.hugging_face.revision);
        let sources = std::iter::once(ArtifactSource::hugging_face(
            self.entry.base.download.hugging_face,
            hugging_face,
        ))
        .chain(
            self.entry
                .base
                .download
                .fallback_source(&self.model_cache_dir, "mlx"),
        )
        .collect();
        let resolved = resolve_model_artifacts(
            &self.client,
            ResolveArtifacts {
                model: self.entry.base.reference,
                sources,
                artifacts: self.entry.download.artifacts,
                reporter: &reporter,
                signal,
            },
        )
        .await?;
        let weights_path = resolved
            .paths
            .get(WEIGHTS_ARTIFACT)
            .cloned()
            .ok_or_else(|| {
                ModelError::storage_failure("Resolved MLX safetensors artifact is missing")
            })?;
        let tokenizer_path = resolved
            .paths
            .get(TOKENIZER_ARTIFACT)
            .cloned()
            .ok_or_else(|| {
                ModelError::storage_failure("Resolved MLX tokenizer artifact is missing")
            })?;

        let bytes = fs::read(&tokenizer_path).await.map_err(|error| {
            ModelError::storage_failure("Unable to read MLX tokenizer").with_cause(error)
        })?;
        let tokenizer = Arc::new(prepare_tokenizer(&bytes, self.entry.base)?);
        let pooling = self.entry.base.pooling;

        // The architecture picks the numerics; the worker, batching and
        // compiled-graph policy are shared. Both loaders stay on the worker
        // thread, so no array crosses it.
        let worker = match self.entry.architecture {
            MlxArchitecture::JinaBert => MlxWorker::try_spawn(
                move |signal| JinaMlxForward::load(&weights_path, signal),
                self.entry.base.max_batch_size,
                self.device,
            )?,
            MlxArchitecture::Bert => MlxWorker::try_spawn(
                move |signal| BertMlxForward::load(&weights_path, signal, pooling),
                self.entry.base.max_batch_size,
                self.device,
            )?,
        };
        worker.prepare(signal.cloned()).await?;
        reporter.finish();
        Ok(LoadedMlxModel { tokenizer, worker })
    }

    /// Test-only entry point for the numerics gate: bypasses tokenization so the
    /// spike's fixture token ids can be replayed through the real forward.
    #[cfg(test)]
    pub(super) async fn embed_token_ids(
        &self,
        sequences: Vec<Vec<u32>>,
    ) -> Result<Vec<Vec<f32>>, ModelError> {
        let loaded = {
            let state = self.state.lock().await;
            state
                .as_ref()
                .cloned()
                .ok_or_else(|| ModelError::internal("MLX model is not prepared"))?
        };
        loaded.worker.embed(sequences, None).await
    }
}

#[async_trait]
impl EmbeddingModel for MlxEmbeddingModel {
    fn info(&self) -> &EmbeddingModelInfo {
        &self.info
    }

    async fn prepare(&self, options: EmbeddingPrepareOptions) -> Result<(), ModelError> {
        self.ensure_loaded(
            options.on_progress,
            options.signal.as_ref(),
            options.execution_concurrency,
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            error
                .wrap(
                    "MLX model preparation failed",
                    Some(format!(
                        "model={} repo={}",
                        self.entry.base.reference, self.entry.base.repo
                    )),
                )
                .shared()
        })
    }

    async fn embed(
        &self,
        inputs: &[Vec<Content>],
        options: EmbeddingOptions,
    ) -> Result<EmbeddingResult, ModelError> {
        validate_inputs(&self.info, inputs, |content| {
            matches!(content, Content::Text(_))
        })?;
        let execution_concurrency = options.execution_concurrency.max(1);
        let loaded = self
            .ensure_loaded(
                options.on_progress.clone(),
                options.signal.as_ref(),
                execution_concurrency,
            )
            .await
            .map_err(|error| {
                error
                    .wrap(
                        "MLX embedding failed",
                        Some(format!(
                            "model={} repo={}",
                            self.entry.base.reference, self.entry.base.repo
                        )),
                    )
                    .shared()
            })?;
        let prefix = match options.purpose {
            crate::domain::model::EmbeddingPurpose::Document => self.entry.base.document_prefix,
            crate::domain::model::EmbeddingPurpose::Query => self.entry.base.query_prefix,
        };
        let texts = inputs
            .iter()
            .map(|input| {
                let text = input_text(input)?;
                Ok(match prefix {
                    Some(prefix) => format!("{prefix}{text}"),
                    None => text.into_owned(),
                })
            })
            .collect::<Result<Vec<_>, ModelError>>()?;
        let tokenizer = Arc::clone(&loaded.tokenizer);
        let entry = self.entry.base;
        let (ids, truncated) = self
            .compute_runtime
            .run(move || encode_texts(&tokenizer, &texts, entry))
            .await??;
        let vectors = loaded.worker.embed(ids, options.signal).await?;
        let result = EmbeddingResult { vectors, truncated };
        validate_result(&self.info, inputs.len(), &result)?;
        Ok(result)
    }
}

fn prepare_tokenizer(bytes: &[u8], entry: TransformersConfig) -> Result<Tokenizer, ModelError> {
    let mut tokenizer =
        Tokenizer::from_bytes(bytes).map_err(|error| tokenization_error(entry, error))?;
    tokenizer.with_padding(None);
    // Truncate to the cap before the post-processor adds special tokens, which
    // is what the transformers/ORT path does. Truncation leaves the dropped
    // remainder in `Encoding::get_overflowing`, which `encode_texts` uses to
    // flag the input instead of slicing tokens after the fact.
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: entry.max_input_tokens,
            direction: TruncationDirection::Right,
            ..TruncationParams::default()
        }))
        .map_err(|error| tokenization_error(entry, error))?;
    Ok(tokenizer)
}

fn encode_texts(
    tokenizer: &Tokenizer,
    texts: &[String],
    entry: TransformersConfig,
) -> Result<(Vec<Vec<u32>>, Vec<usize>), ModelError> {
    let encodings = tokenizer
        .encode_batch(texts.to_vec(), entry.add_special_tokens)
        .map_err(|error| tokenization_error(entry, error))?;
    let mut ids = Vec::with_capacity(encodings.len());
    let mut truncated = Vec::new();
    for (index, encoding) in encodings.iter().enumerate() {
        if !encoding.get_overflowing().is_empty() {
            truncated.push(index);
        }
        ids.push(encoding.get_ids().to_vec());
    }
    Ok((ids, truncated))
}

fn tokenization_error(entry: TransformersConfig, cause: impl std::fmt::Display) -> ModelError {
    ModelError::new(
        crate::EngineError::INTERNAL,
        "MLX tokenization failed",
        Some(format!("model={} repo={}", entry.reference, entry.repo)),
    )
    .with_cause(cause)
}

fn default_model_cache_dir() -> PathBuf {
    env::var_os("ZVEC_GREP_HOME")
        .map(PathBuf::from)
        .or_else(user_home_dir)
        .unwrap_or_else(|| PathBuf::from(".zvec-grep"))
        .join("models")
}

#[cfg(windows)]
fn user_home_dir() -> Option<PathBuf> {
    env::var_os("USERPROFILE").map(PathBuf::from)
}

#[cfg(not(windows))]
fn user_home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".zvec-grep"))
}
