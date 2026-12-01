//! Standard BERT forward pass on MLX (issue #103).
//!
//! Learned absolute position embeddings, multi-head scaled dot-product
//! attention with an additive mask, post-norm residuals, erf-GELU FFN, and
//! mean or CLS pooling per the catalog entry. The precision policy is the one
//! measured in the #74 spike and shared with the Jina architecture: fp16
//! weights and activations, fp32 layer-norm statistics, fp32 attention scores
//! and softmax. Validated against the fp32 ONNX reference of
//! `all-MiniLM-L6-v2` at cosine >= 0.999 by `cached_minilm_mlx`.

use std::path::Path;

use mlx_rs::{
    Array, ops,
    ops::indexing::IndexOp,
    transforms::{compile::compile, eval},
};

use super::{
    CompiledForward, ShapeCache, dense, layer_norm, mask_bias, masked_softmax, mlx_error,
    normalize, pool_and_normalize, split_heads,
};
use crate::models::backends::mlx::weights::bert::{
    BertLayerWeights, BertWeights, EMBEDDING_INPUTS, HEAD_COUNT, HEAD_SIZE, HIDDEN_SIZE,
    LAYER_COUNT,
};
use crate::models::backends::mlx::worker::{MlxForward, TokenBatch};
use crate::models::spi::ModelError;

/// `sqrt(head_size)` with `head_size = 384 / 12 = 32`. `f32::sqrt` is not a
/// const fn, so the value is spelled out; the equality with `(32 as f32)
/// .sqrt()` is pinned by test.
const ATTENTION_SCALE: f32 = 5.656_854;
const FIRST_LAYER_INPUT: usize = EMBEDDING_INPUTS;
const WEIGHT_INPUTS: usize = EMBEDDING_INPUTS + LAYER_COUNT * BertLayerWeights::INPUTS;

/// Pooling tail, from the catalog entry's `pooling` label. A typo in the
/// static catalog is an internal error at load, never a silent default.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BertPooling {
    Mean,
    Cls,
}

impl BertPooling {
    fn from_label(label: &str) -> Result<Self, ModelError> {
        match label {
            "mean" => Ok(Self::Mean),
            "cls" => Ok(Self::Cls),
            other => Err(ModelError::internal(format!(
                "MLX BERT entry has an unsupported pooling label: {other}"
            ))),
        }
    }
}

pub(crate) struct BertMlxForward {
    weight_inputs: Vec<Array>,
    pooling: BertPooling,
    compiled: ShapeCache<CompiledForward>,
}

impl BertMlxForward {
    pub(crate) fn load(
        path: &Path,
        signal: &tokio_util::sync::CancellationToken,
        pooling: &str,
    ) -> Result<Self, ModelError> {
        let pooling = BertPooling::from_label(pooling)?;
        // Same load contract as the Jina architecture: the safetensors reader
        // has no GPU `Load` primitive, so the whole load runs on a CPU stream
        // and cancellation is checked before the uninterruptible eval.
        let weight_inputs = mlx_rs::with_device(mlx_rs::Device::cpu(), || {
            let weights = BertWeights::load(path, signal)?;
            let weight_inputs = weights.flatten();
            if signal.is_cancelled() {
                return Err(ModelError::cancelled("MLX weight load was cancelled"));
            }
            mlx_rs::transforms::eval(weight_inputs.iter()).map_err(mlx_error)?;
            Ok::<_, ModelError>(weight_inputs)
        })?;
        Ok(Self {
            weight_inputs,
            pooling,
            compiled: ShapeCache::new(super::COMPILED_CACHE_ENTRIES),
        })
    }

    fn run(&mut self, batch: &TokenBatch) -> Result<Vec<Vec<f32>>, ModelError> {
        let batch_size = i32::try_from(batch.batch_size)
            .map_err(|_| ModelError::internal("MLX batch size does not fit an i32"))?;
        let sequence_length = i32::try_from(batch.sequence_length)
            .map_err(|_| ModelError::internal("MLX sequence length does not fit an i32"))?;

        // Embedding lookup outside the compiled graph: word + absolute
        // position + token-type (always segment 0 for single sequences), then
        // the embedding LayerNorm.
        let ids = Array::from_slice(&batch.input_ids, &[batch_size, sequence_length]);
        let positions: Vec<u32> = (0..u32::try_from(sequence_length)
            .map_err(|_| ModelError::internal("MLX sequence length does not fit a u32"))?)
            .collect();
        let positions = Array::from_slice(&positions, &[sequence_length]);
        let type_ids = Array::from_slice(&[0_u32], &[1]);
        let mut hidden = self.weight_inputs[0]
            .take_axis(&ids, 0)
            .map_err(mlx_error)?
            .add(
                &self.weight_inputs[1]
                    .take_axis(&positions, 0)
                    .map_err(mlx_error)?,
            )
            .map_err(mlx_error)?
            .add(
                &self.weight_inputs[2]
                    .take_axis(&type_ids, 0)
                    .map_err(mlx_error)?,
            )
            .map_err(mlx_error)?;
        hidden = layer_norm(&hidden, &self.weight_inputs[3], &self.weight_inputs[4])
            .map_err(mlx_error)?;

        let mask = Array::from_slice(&batch.attention_mask, &[batch_size, sequence_length]);
        let mask_bias = mask_bias(&mask, batch_size, sequence_length).map_err(mlx_error)?;
        let mask_pool = mask
            .reshape(&[batch_size, sequence_length, 1])
            .map_err(mlx_error)?;
        let mask_sum = mask
            .sum_axis(1, Some(true))
            .map_err(mlx_error)?
            .reshape(&[batch_size, 1, 1])
            .map_err(mlx_error)?;

        let mut inputs = Vec::with_capacity(WEIGHT_INPUTS + 4);
        inputs.push(hidden);
        inputs.push(mask_bias);
        inputs.push(mask_pool);
        inputs.push(mask_sum);
        inputs.extend(self.weight_inputs.iter().cloned());
        let pooling = self.pooling;
        let function = self.compiled.slot((batch_size, sequence_length), move || {
            build_compiled(pooling)
        });
        let mut outputs = function(&inputs).map_err(mlx_error)?;
        let output = outputs
            .pop()
            .ok_or_else(|| ModelError::internal("MLX forward returned no output"))?;
        eval([&output]).map_err(mlx_error)?;

        let dimension = usize::try_from(HIDDEN_SIZE)
            .map_err(|_| ModelError::internal("invalid MLX hidden size"))?;
        let data = output.as_slice::<f32>();
        if data.len() != batch.batch_size * dimension {
            return Err(ModelError::internal(format!(
                "MLX forward returned {} values for {} vectors of {dimension}",
                data.len(),
                batch.batch_size
            )));
        }
        Ok(data.chunks_exact(dimension).map(<[f32]>::to_vec).collect())
    }
}

impl MlxForward for BertMlxForward {
    fn forward(&mut self, batch: &TokenBatch) -> Result<Vec<Vec<f32>>, ModelError> {
        self.run(batch)
    }
}

fn build_compiled(pooling: BertPooling) -> CompiledForward {
    let function = move |args: &[Array]| -> mlx_rs::error::Result<Vec<Array>> {
        let hidden = &args[0];
        let mask_bias = &args[1];
        let mask_pool = &args[2];
        let mask_sum = &args[3];
        let weights = &args[4..];
        let shape = hidden.shape();
        let batch_size = shape[0];
        let sequence_length = shape[1];
        let hidden = transformer_layers(weights, hidden, mask_bias, batch_size, sequence_length)?;
        let pooled = pool(&hidden, pooling, mask_pool, mask_sum)?;
        Ok(vec![pooled])
    };
    Box::new(compile(function, true))
}

/// The pooling tail per the catalog label: masked mean or the CLS token,
/// L2-normalized in fp32 either way. Extracted so both tails are covered by
/// deterministic CPU tests.
fn pool(
    hidden: &Array,
    pooling: BertPooling,
    mask_pool: &Array,
    mask_sum: &Array,
) -> mlx_rs::error::Result<Array> {
    match pooling {
        // Mean-pool over the mask, then L2-normalize in fp32, matching the
        // sentence-transformers ONNX pipeline.
        BertPooling::Mean => pool_and_normalize(hidden, mask_pool, mask_sum),
        // CLS token, then L2-normalize. The slice uses a constant index,
        // so the graph stays shapeless.
        BertPooling::Cls => normalize(&hidden.index((.., 0, ..))),
    }
}

fn transformer_layers(
    weights: &[Array],
    hidden: &Array,
    mask_bias: &Array,
    batch_size: i32,
    sequence_length: i32,
) -> mlx_rs::error::Result<Array> {
    let mut hidden = hidden.clone();
    for layer in 0..LAYER_COUNT {
        let layer = &weights[FIRST_LAYER_INPUT + layer * BertLayerWeights::INPUTS..];
        hidden = transformer_layer(layer, &hidden, mask_bias, batch_size, sequence_length)?;
    }
    Ok(hidden)
}

fn transformer_layer(
    layer: &[Array],
    hidden: &Array,
    mask_bias: &Array,
    batch_size: i32,
    sequence_length: i32,
) -> mlx_rs::error::Result<Array> {
    let query = dense(hidden, &layer[0], &layer[1])?;
    let key = dense(hidden, &layer[2], &layer[3])?;
    let value = dense(hidden, &layer[4], &layer[5])?;
    let query = split_heads(&query, batch_size, sequence_length, HEAD_COUNT, HEAD_SIZE)?;
    let key = split_heads(&key, batch_size, sequence_length, HEAD_COUNT, HEAD_SIZE)?;
    let value = split_heads(&value, batch_size, sequence_length, HEAD_COUNT, HEAD_SIZE)?;

    let scores = query
        .as_type::<f32>()?
        .matmul(&key.as_type::<f32>()?.transpose_axes(&[0, 1, 3, 2])?)?
        .divide(Array::from_f32(ATTENTION_SCALE))?
        .add(mask_bias)?;
    let probabilities = masked_softmax(&scores)?;
    let attention = probabilities
        .matmul(&value)?
        .transpose_axes(&[0, 2, 1, 3])?
        .reshape(&[batch_size, sequence_length, HIDDEN_SIZE])?;

    // Post-norm residual: x = LN(Wo·attention + bo + x), then
    // x = LN(Wdown·gelu(Wi·x + bi) + bdown + x).
    let attention_out = layer_norm(
        &dense(&attention, &layer[6], &layer[7])?.add(hidden)?,
        &layer[8],
        &layer[9],
    )?;
    let intermediate = gelu_erf(&dense(&attention_out, &layer[10], &layer[11])?)?;
    let feed_forward = dense(&intermediate, &layer[12], &layer[13])?;
    layer_norm(&feed_forward.add(&attention_out)?, &layer[14], &layer[15])
}

/// The erf form of GELU that HF BERT uses (`hidden_act: gelu`), with the
/// fp32-constants promotion the precision policy requires.
fn gelu_erf(input: &Array) -> mlx_rs::error::Result<Array> {
    let scaled = input.divide(Array::from_f32(std::f32::consts::SQRT_2))?;
    let activated = ops::erf(&scaled)?
        .add(Array::from_f32(1.0))?
        .multiply(input)?
        .multiply(Array::from_f32(0.5))?;
    match input.dtype() {
        mlx_rs::Dtype::Float16 => activated.as_type::<half::f16>(),
        _ => Ok(activated),
    }
}

#[cfg(test)]
mod tests;
