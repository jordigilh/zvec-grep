//! Shared MLX forward machinery (issues #74 and #103).
//!
//! One backend hosts several architectures: `jina` (ALiBi `JinaBERT`) and
//! `bert` (standard BERT) both implement [`super::worker::MlxForward`] and
//! share the helpers here — the compiled-graph shape cache, the precision
//! policy (fp16 activations, fp32 layer-norm statistics and fp32 attention
//! scores/softmax), and the pooling/normalization tail. The binding precision
//! policy is binding for both: shortcutting the fp32 statistics or scores
//! degrades embedding cosine to ~0.95 on some inputs (measured in the #74
//! spike).
//!
//! The layer stacks are wrapped in `transforms::compile(_, true)`. Weights are
//! passed as graph inputs (not captured) as the transform documentation
//! requires; a fresh compiled graph is installed when the batch or sequence
//! length changes, so shape-dependent reshapes are never reused across shapes.

mod bert;
mod jina;

use half::f16;
use mlx_rs::{
    Array,
    error::Exception,
    ops,
};

use crate::models::spi::ModelError;

pub(super) const EPSILON: f32 = 1e-12;
pub(super) const MASK_BIAS: f32 = -3.402_823_5e38;

type MlxResult<T> = Result<T, Exception>;
pub(super) type CompiledForward =
    Box<dyn for<'a> FnMut(&'a [Array]) -> Result<Vec<Array>, Exception>>;

/// How many compiled graphs to keep. Sequence lengths are bucketed by
/// `TokenBatch::pad`, and the batch dimension is bounded by `max_batch_size`
/// (8 for the largest catalog entry), so eight entries cover every batch size
/// for the current sequence bucket without re-tracing.
pub(super) const COMPILED_CACHE_ENTRIES: usize = 8;

/// Small LRU-ish cache of compiled graphs keyed by exact `(batch, sequence)`.
///
/// `transforms::compile` keeps a per-shape trace cache inside the returned
/// closure, so the closure has to outlive a single call: rebuilding it on every
/// call throws that cache away and pays a full trace each time.
pub(super) struct ShapeCache<T> {
    capacity: usize,
    entries: Vec<((i32, i32), T)>,
}

impl<T> ShapeCache<T> {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Vec::new(),
        }
    }

    pub(super) fn slot(&mut self, key: (i32, i32), build: impl FnOnce() -> T) -> &mut T {
        if let Some(position) = self
            .entries
            .iter()
            .position(|(existing, _)| *existing == key)
        {
            let entry = self.entries.remove(position);
            self.entries.push(entry);
        } else {
            if self.entries.len() >= self.capacity {
                self.entries.remove(0);
            }
            self.entries.push((key, build()));
        }
        &mut self
            .entries
            .last_mut()
            .expect("shape cache entry was just installed")
            .1
    }
}

/// `x @ Wᵀ + b` for a `[out, in]` projection.
pub(super) fn dense(input: &Array, weight: &Array, bias: &Array) -> MlxResult<Array> {
    input.matmul(&weight.transpose_axes(&[1, 0])?)?.add(bias)
}

/// `[b, n, hidden]` -> `[b, heads, n, head_size]`.
pub(super) fn split_heads(
    input: &Array,
    batch_size: i32,
    sequence_length: i32,
    head_count: i32,
    head_size: i32,
) -> MlxResult<Array> {
    input
        .reshape(&[batch_size, sequence_length, head_count, head_size])?
        .transpose_axes(&[0, 2, 1, 3])
}

/// Layer norm with fp32 statistics, returning fp16 (the activation dtype).
pub(super) fn layer_norm(input: &Array, weight: &Array, bias: &Array) -> MlxResult<Array> {
    let input = input.as_type::<f32>()?;
    let mean = input.mean_axis(-1, Some(true))?;
    let centered = input.subtract(&mean)?;
    let variance = centered.multiply(&centered)?.mean_axis(-1, Some(true))?;
    let normalized = centered.divide(&variance.add(Array::from_f32(EPSILON))?.sqrt()?)?;
    normalized
        .multiply(&weight.as_type::<f32>()?)?
        .add(&bias.as_type::<f32>()?)?
        .as_type::<f16>()
}

/// Mean-pool over the attention mask, then L2-normalize in fp32.
///
/// The spike's `pooled`/`normalized` pair; extracted so the masked mean and
/// the normalization are covered by deterministic tests that need neither
/// Metal nor a downloaded model.
pub(super) fn pool_and_normalize(
    hidden: &Array,
    mask_pool: &Array,
    mask_sum: &Array,
) -> MlxResult<Array> {
    let pooled = hidden
        .multiply(mask_pool)?
        .sum_axis(1, Some(true))?
        .divide(mask_sum)?
        .as_type::<f32>()?;
    let norm = pooled.multiply(&pooled)?.sum_axis(-1, Some(true))?.sqrt()?;
    pooled.divide(&norm)
}

/// L2-normalize in fp32 without pooling (the CLS tail).
pub(super) fn normalize(input: &Array) -> MlxResult<Array> {
    let pooled = input.as_type::<f32>()?;
    let norm = pooled.multiply(&pooled)?.sum_axis(-1, Some(true))?.sqrt()?;
    pooled.divide(&norm)
}

/// `(1 - mask) * -FLT_MAX`, laid out to broadcast over `[b, heads, q, k]`.
pub(super) fn mask_bias(
    mask: &Array,
    batch_size: i32,
    sequence_length: i32,
) -> MlxResult<Array> {
    Array::from_f32(1.0)
        .subtract(mask)?
        .multiply(Array::from_f32(MASK_BIAS))?
        .reshape(&[batch_size, 1, 1, sequence_length])
}

/// Softmax in fp32, returning the activation dtype. fp16 scores/softmax lose
/// precision in the masked exponentials (measured in the #74 spike).
pub(super) fn masked_softmax(scores: &Array) -> MlxResult<Array> {
    ops::softmax_axis(scores, -1, None)?.as_type::<f16>()
}

pub(super) fn mlx_error(error: Exception) -> ModelError {
    ModelError::internal("MLX forward pass failed").with_cause(error)
}

#[cfg(test)]
mod tests;
