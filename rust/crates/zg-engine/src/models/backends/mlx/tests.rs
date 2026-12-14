#![allow(clippy::cast_possible_truncation)]

use std::{env, fs, path::PathBuf};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::MlxEmbeddingModel;
use crate::domain::Content;
use crate::domain::model::{EmbeddingResult, ModelConfig};
use crate::models::catalog::{EmbeddingCatalogEntry, MlxConfig, get_embedding_model_catalog_entry};
use crate::models::runtime::ModelComputeRuntime;
use crate::models::spi::{EmbeddingModel, EmbeddingPrepareOptions};

fn mlx_entry(reference: &str) -> MlxConfig {
    let entry = get_embedding_model_catalog_entry(reference)
        .unwrap_or_else(|| panic!("{reference} must be compiled in with --features mlx"));
    let EmbeddingCatalogEntry::Mlx(config) = entry else {
        panic!("{reference} must resolve to the MLX entry");
    };
    config
}

fn entry() -> MlxConfig {
    mlx_entry("local/jina-embeddings-v2-base-code-mlx")
}

#[test]
fn catalog_entry_reports_its_own_backend_identity() {
    let config = entry();
    let model = MlxEmbeddingModel::new(
        config,
        ModelConfig::default(),
        ModelComputeRuntime::shared(),
    )
    .expect("model");
    let info = model.info();
    info.validate().expect("valid model info");
    let expected = match mlx_rs::Device::try_default()
        .expect("default device")
        .get_type()
        .expect("device type")
    {
        mlx_rs::DeviceType::Gpu => "mlx-gpu",
        mlx_rs::DeviceType::Cpu => "mlx-cpu",
    };
    assert_eq!(info.backend.as_deref(), Some(expected));
    assert_eq!(info.dtype.as_deref(), Some("fp16"));
    assert_eq!(info.dimension, 768);
    assert_eq!(info.max_batch_size, 8);
    assert_eq!(
        info.model.reference(),
        "local/jina-embeddings-v2-base-code-mlx"
    );
}

#[test]
fn the_requested_device_selects_the_recorded_backend() {
    let build = |device: crate::domain::model::Device| {
        MlxEmbeddingModel::new(
            entry(),
            ModelConfig {
                device: Some(device),
                ..ModelConfig::default()
            },
            ModelComputeRuntime::shared(),
        )
    };

    let cpu = build(crate::domain::model::Device::Cpu).expect("cpu model");
    assert_eq!(cpu.info().backend.as_deref(), Some("mlx-cpu"));

    let gpu = build(crate::domain::model::Device::Metal).expect("gpu model");
    assert_eq!(gpu.info().backend.as_deref(), Some("mlx-gpu"));

    for unsupported in [
        crate::domain::model::Device::Cuda,
        crate::domain::model::Device::Vulkan,
    ] {
        let model = build(unsupported).expect("unsupported devices fall back to CPU");
        assert_eq!(model.info().backend.as_deref(), Some("mlx-cpu"));
    }

    let auto = build(crate::domain::model::Device::Auto).expect("auto resolves");
    assert!(matches!(
        auto.info().backend.as_deref(),
        Some("mlx-cpu" | "mlx-gpu")
    ));
}

/// The `MiniLM` entry (issue #103): its own identity, architecture and limits,
/// distinct from both the ONNX `MiniLM` row and the MLX jina row.
#[test]
fn the_minilm_entry_reports_its_own_identity_and_architecture() {
    let config = mlx_entry("local/all-minilm-l6-v2-mlx");
    assert_eq!(
        config.architecture,
        crate::models::catalog::MlxArchitecture::Bert
    );
    assert_eq!(config.base.pooling, "mean");
    assert_eq!(config.base.max_input_tokens, 256);
    let model = MlxEmbeddingModel::new(
        config,
        ModelConfig {
            device: Some(crate::domain::model::Device::Metal),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::shared(),
    )
    .expect("model");
    let info = model.info();
    info.validate().expect("valid model info");
    assert_eq!(info.backend.as_deref(), Some("mlx-gpu"));
    assert_eq!(info.dtype.as_deref(), Some("fp16"));
    assert_eq!(info.dimension, 384);
    assert_eq!(info.max_batch_size, 4);
    assert_eq!(info.model.reference(), "local/all-minilm-l6-v2-mlx");
    // The jina entry keeps its own architecture: the split is per entry, not a
    // global switch.
    assert_eq!(
        entry().architecture,
        crate::models::catalog::MlxArchitecture::JinaBert
    );
}

/// No MLX entry is ever the implicit choice (issue #103 acceptance): the
/// language routing table never names an MLX reference, so jina stays the
/// Rust default and an MLX model is reachable only by explicit reference.
/// The routing half of the guarantee lives in
/// `pipelines/indexing/language_profile.rs`.
#[test]
fn mlx_entries_ship_no_onnx_fallback_artifacts() {
    for reference in [
        "local/jina-embeddings-v2-base-code-mlx",
        "local/all-minilm-l6-v2-mlx",
    ] {
        let config = mlx_entry(reference);
        assert!(
            !config
                .base
                .download
                .artifacts
                .iter()
                .any(|artifact| artifact.path.starts_with("onnx/")),
            "{reference} must not ship an ONNX fallback artifact"
        );
    }
}

#[tokio::test]
async fn cancelled_prepare_preserves_the_cancellation_code() {
    let cache = tempfile::tempdir().expect("model cache");
    let model = MlxEmbeddingModel::new(
        entry(),
        ModelConfig {
            cache_dir: Some(cache.path().to_owned()),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::shared(),
    )
    .expect("model");
    let signal = CancellationToken::new();
    signal.cancel();
    let error = model
        .prepare(EmbeddingPrepareOptions {
            signal: Some(signal),
            ..EmbeddingPrepareOptions::default()
        })
        .await
        .expect_err("cancelled prepare");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
}

#[tokio::test]
async fn empty_embed_is_rejected_before_loading() {
    let model = MlxEmbeddingModel::new(
        entry(),
        ModelConfig::default(),
        ModelComputeRuntime::shared(),
    )
    .expect("model");
    let error = model
        .embed(&[], crate::models::spi::EmbeddingOptions::default())
        .await
        .expect_err("empty batch");
    assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
}

#[tokio::test]
async fn non_text_content_is_rejected_before_loading() {
    let model = MlxEmbeddingModel::new(
        entry(),
        ModelConfig::default(),
        ModelComputeRuntime::shared(),
    )
    .expect("model");
    let image = crate::domain::ImageContent::new(vec![1, 2, 3], crate::domain::FileFormat::Png)
        .expect("image");
    let error = model
        .embed(
            &[vec![Content::Image(image)]],
            crate::models::spi::EmbeddingOptions::default(),
        )
        .await
        .expect_err("image content");
    assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
}

/// End-to-end numerics gate for the `MiniLM` MLX entry, mirroring
/// `cached_jina_mlx`.
///
/// Prerequisites (the artifacts are downloaded into the model cache on first
/// run; the fixtures are committed):
/// 1. `ZVEC_GREP_TEST_MODEL_CACHE` points at a model cache containing the
///    pinned `sentence-transformers/all-MiniLM-L6-v2` artifacts at revision
///    `1110a243fdf4706b3f48f1d95db1a4f5529b4d41` (`model.safetensors`,
///    `tokenizer.json`, `config.json`, `tokenizer_config.json`).
/// 2. The fp32 ONNX references live in
///    `benchmarks/mlx-gpu/fixtures/minilm_mlx_numerics.json`; set
///    `ZVEC_GREP_MLX_FIXTURES` to replay a freshly dumped sidecar instead.
/// 3. A working MLX Metal device (Apple Silicon, Xcode + Metal Toolchain).
#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with the pinned MiniLM MLX artifacts, \
            ZVEC_GREP_MLX_FIXTURES from minilm_mlx_spike.py --dump-fixtures, and a Metal GPU"]
async fn cached_minilm_mlx() {
    let cache = PathBuf::from(
        env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
            .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache"),
    );
    let fixtures_path = env::var_os("ZVEC_GREP_MLX_FIXTURES").map_or_else(
        || {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../benchmarks/mlx-gpu/fixtures/minilm_mlx_numerics.json")
        },
        PathBuf::from,
    );
    let model = MlxEmbeddingModel::new(
        mlx_entry("local/all-minilm-l6-v2-mlx"),
        ModelConfig {
            cache_dir: Some(cache),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::shared(),
    )
    .expect("model");
    model
        .prepare(EmbeddingPrepareOptions::default())
        .await
        .expect("prepare real MLX model");
    assert!(
        matches!(
            model.device_type().await.expect("worker device"),
            mlx_rs::DeviceType::Gpu
        ),
        "the numerics gate must run on Metal, not a CPU fallback"
    );

    let fixtures = read_fixtures(&fixtures_path);
    assert!(
        !fixtures.ids.is_empty()
            && fixtures.ids.len() == fixtures.attention_mask.len()
            && fixtures.ids.len() == fixtures.reference.len(),
        "fixtures must have the same nonzero number of ids, masks and references"
    );
    let expected_inputs = fixtures.ids.len();
    let sequences = fixtures
        .ids
        .iter()
        .zip(&fixtures.attention_mask)
        .map(|(ids, mask)| {
            // Same right-padding assumption as the jina gate; see its comment.
            assert!(
                mask.windows(2).all(|pair| pair[0] >= pair[1]),
                "fixture masks must be right-padded (1s then 0s)"
            );
            let length = mask.iter().filter(|&&value| value == 1).count();
            ids.iter()
                .take(length)
                .map(|&id| u32::try_from(id).expect("token id fits u32"))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let vectors = model
        .embed_token_ids(sequences)
        .await
        .expect("real MLX inference");
    assert_eq!(vectors.len(), expected_inputs);

    let result = EmbeddingResult {
        vectors: vectors.clone(),
        truncated: Vec::new(),
    };
    crate::models::spi::validate_result(model.info(), expected_inputs, &result)
        .expect("validated MLX result");

    for (index, (vector, reference)) in vectors.iter().zip(&fixtures.reference).enumerate() {
        let cosine = cosine_similarity(vector, reference);
        println!("input {index}: cosine {cosine:.8}");
        assert!(
            cosine >= 0.999,
            "input {index}: cosine {cosine} below 0.999"
        );
    }
}

/// Metal-vs-CPU parity gate for the `MiniLM` MLX entry: the same token ids must
/// produce the same embeddings on both devices, with a real GPU assertion so
/// a silent CPU fallback fails the gate.
#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with the pinned MiniLM MLX artifacts and a Metal GPU"]
async fn cached_minilm_mlx_gpu_matches_cpu() {
    let cache_dir = PathBuf::from(
        env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
            .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache"),
    );
    let build = |device: crate::domain::model::Device| {
        MlxEmbeddingModel::new(
            mlx_entry("local/all-minilm-l6-v2-mlx"),
            ModelConfig {
                cache_dir: Some(cache_dir.clone()),
                device: Some(device),
                ..ModelConfig::default()
            },
            ModelComputeRuntime::shared(),
        )
        .expect("model")
    };
    let gpu = build(crate::domain::model::Device::Metal);
    let cpu = build(crate::domain::model::Device::Cpu);
    for model in [&gpu, &cpu] {
        model
            .prepare(EmbeddingPrepareOptions::default())
            .await
            .expect("prepare real MLX model");
    }
    assert!(
        matches!(
            gpu.device_type().await.expect("gpu device"),
            mlx_rs::DeviceType::Gpu
        ),
        "the parity gate must run the GPU model on Metal"
    );
    assert!(
        matches!(
            cpu.device_type().await.expect("cpu device"),
            mlx_rs::DeviceType::Cpu
        ),
        "the reference model must run on the CPU"
    );

    let sequences = vec![
        vec![101, 2175, 1012, 102],
        vec![101, 8667, 2026, 2601, 1012, 102],
        vec![101, 2054, 102],
    ];
    let gpu_vectors = gpu
        .embed_token_ids(sequences.clone())
        .await
        .expect("gpu inference");
    let cpu_vectors = cpu.embed_token_ids(sequences).await.expect("cpu inference");
    assert_eq!(gpu_vectors.len(), cpu_vectors.len());
    for (index, (gpu_vector, cpu_vector)) in gpu_vectors.iter().zip(&cpu_vectors).enumerate() {
        let cosine = cosine_similarity(gpu_vector, cpu_vector);
        println!("input {index}: GPU-vs-CPU cosine {cosine:.8}");
        assert!(
            cosine >= 0.9999,
            "input {index}: Metal and CPU disagree (cosine {cosine})"
        );
    }
}

/// End-to-end numerics gate for the jina MLX entry (issue #74), unchanged by
/// the architecture split.
///
/// Prerequisites (the artifacts are downloaded into the model cache on first
/// run; the fixtures are committed):
/// 1. `ZVEC_GREP_TEST_MODEL_CACHE` points at a model cache containing the
///    pinned `jinaai/jina-embeddings-v2-base-code` artifacts at revision
///    `516f4baf13dec4ddddda8631e019b5737c8bc250` (`model.safetensors`,
///    `tokenizer.json`, `config.json`, `tokenizer_config.json`).
/// 2. The fp32 ONNX references live in
///    `benchmarks/mlx-gpu/fixtures/jina_mlx_numerics.json`.
/// 3. A working MLX Metal device (Apple Silicon, Xcode + Metal Toolchain).
#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with the pinned jina MLX artifacts, \
            ZVEC_GREP_MLX_FIXTURES from jina_mlx_spike.py --dump-fixtures, and a Metal GPU"]
async fn cached_jina_mlx() {
    let cache = PathBuf::from(
        env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
            .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache"),
    );
    let fixtures_path = env::var_os("ZVEC_GREP_MLX_FIXTURES").map_or_else(
        || {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../benchmarks/mlx-gpu/fixtures/jina_mlx_numerics.json")
        },
        PathBuf::from,
    );
    let model = MlxEmbeddingModel::new(
        entry(),
        ModelConfig {
            cache_dir: Some(cache),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::shared(),
    )
    .expect("model");
    model
        .prepare(EmbeddingPrepareOptions::default())
        .await
        .expect("prepare real MLX model");
    assert!(
        matches!(
            model.device_type().await.expect("worker device"),
            mlx_rs::DeviceType::Gpu
        ),
        "the numerics gate must run on Metal, not a CPU fallback"
    );

    let fixtures = read_fixtures(&fixtures_path);
    assert!(
        !fixtures.ids.is_empty()
            && fixtures.ids.len() == fixtures.attention_mask.len()
            && fixtures.ids.len() == fixtures.reference.len(),
        "fixtures must have the same nonzero number of ids, masks and references"
    );
    let expected_inputs = fixtures.ids.len();
    let sequences = fixtures
        .ids
        .iter()
        .zip(&fixtures.attention_mask)
        .map(|(ids, mask)| {
            // The gate trims by mask weight, which assumes right-padded
            // tokenizer output (1s then 0s); a non-contiguous fixture mask
            // would silently drop real tokens, so the assumption fails loudly.
            assert!(
                mask.windows(2).all(|pair| pair[0] >= pair[1]),
                "fixture masks must be right-padded (1s then 0s)"
            );
            let length = mask.iter().filter(|&&value| value == 1).count();
            ids.iter()
                .take(length)
                .map(|&id| u32::try_from(id).expect("token id fits u32"))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let vectors = model
        .embed_token_ids(sequences)
        .await
        .expect("real MLX inference");
    assert_eq!(vectors.len(), expected_inputs);

    let result = EmbeddingResult {
        vectors: vectors.clone(),
        truncated: Vec::new(),
    };
    crate::models::spi::validate_result(model.info(), expected_inputs, &result)
        .expect("validated MLX result");

    for (index, (vector, reference)) in vectors.iter().zip(&fixtures.reference).enumerate() {
        let cosine = cosine_similarity(vector, reference);
        println!("input {index}: cosine {cosine:.8}");
        assert!(
            cosine >= 0.999,
            "input {index}: cosine {cosine} below 0.999"
        );
    }
}

/// Metal-vs-CPU parity gate for the jina MLX entry (issue #74), unchanged by
/// the architecture split.
#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with the pinned jina MLX artifacts and a Metal GPU"]
async fn cached_jina_mlx_gpu_matches_cpu() {
    let cache_dir = PathBuf::from(
        env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
            .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache"),
    );
    let build = |device: crate::domain::model::Device| {
        MlxEmbeddingModel::new(
            entry(),
            ModelConfig {
                cache_dir: Some(cache_dir.clone()),
                device: Some(device),
                ..ModelConfig::default()
            },
            ModelComputeRuntime::shared(),
        )
        .expect("model")
    };
    let gpu = build(crate::domain::model::Device::Metal);
    let cpu = build(crate::domain::model::Device::Cpu);
    for model in [&gpu, &cpu] {
        model
            .prepare(EmbeddingPrepareOptions::default())
            .await
            .expect("prepare real MLX model");
    }
    assert!(
        matches!(
            gpu.device_type().await.expect("gpu device"),
            mlx_rs::DeviceType::Gpu
        ),
        "the parity gate must run the GPU model on Metal"
    );
    assert!(
        matches!(
            cpu.device_type().await.expect("cpu device"),
            mlx_rs::DeviceType::Cpu
        ),
        "the reference model must run on the CPU"
    );

    let sequences = vec![
        vec![1, 2345, 678, 2],
        vec![1, 99, 100, 101, 102, 2],
        vec![1, 7, 2],
    ];
    let gpu_vectors = gpu
        .embed_token_ids(sequences.clone())
        .await
        .expect("gpu inference");
    let cpu_vectors = cpu.embed_token_ids(sequences).await.expect("cpu inference");
    assert_eq!(gpu_vectors.len(), cpu_vectors.len());
    for (index, (gpu_vector, cpu_vector)) in gpu_vectors.iter().zip(&cpu_vectors).enumerate() {
        let cosine = cosine_similarity(gpu_vector, cpu_vector);
        println!("input {index}: GPU-vs-CPU cosine {cosine:.8}");
        assert!(
            cosine >= 0.9999,
            "input {index}: Metal and CPU disagree (cosine {cosine})"
        );
    }
}

struct Fixtures {
    ids: Vec<Vec<i64>>,
    attention_mask: Vec<Vec<i64>>,
    reference: Vec<Vec<f32>>,
}

fn read_fixtures(path: &std::path::Path) -> Fixtures {
    let bytes = fs::read(path).expect("read MLX numerics fixtures");
    let value: Value = serde_json::from_slice(&bytes).expect("parse MLX numerics fixtures");
    let rows_i64 = |key: &str| -> Vec<Vec<i64>> {
        value[key]
            .as_array()
            .unwrap_or_else(|| panic!("fixture field {key} is an array"))
            .iter()
            .map(|row| {
                row.as_array()
                    .unwrap_or_else(|| panic!("fixture field {key} rows are arrays"))
                    .iter()
                    .map(|value| value.as_i64().unwrap_or_else(|| panic!("{key} is integer")))
                    .collect()
            })
            .collect()
    };
    let reference = value["reference"]
        .as_array()
        .expect("fixture reference is an array")
        .iter()
        .map(|row| {
            row.as_array()
                .expect("fixture reference rows are arrays")
                .iter()
                .map(|value| {
                    value
                        .as_f64()
                        .map(|value| value as f32)
                        .expect("reference is numeric")
                })
                .collect()
        })
        .collect();
    Fixtures {
        ids: rows_i64("ids"),
        attention_mask: rows_i64("attention_mask"),
        reference,
    }
}

fn cosine_similarity(left: &[f32], right: &[f32]) -> f64 {
    assert_eq!(left.len(), right.len());
    let dot = left
        .iter()
        .zip(right)
        .map(|(a, b)| f64::from(*a) * f64::from(*b))
        .sum::<f64>();
    let left_norm = left
        .iter()
        .map(|value| f64::from(*value).powi(2))
        .sum::<f64>()
        .sqrt();
    let right_norm = right
        .iter()
        .map(|value| f64::from(*value).powi(2))
        .sum::<f64>()
        .sqrt();
    dot / (left_norm * right_norm)
}
