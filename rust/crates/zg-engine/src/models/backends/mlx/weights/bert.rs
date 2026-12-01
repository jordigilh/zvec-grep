//! Standard BERT weight layout and safetensors load for the MLX backend
//! (issue #103). Tensor names follow the HF `BertModel` checkpoint layout of
//! `sentence-transformers/all-MiniLM-L6-v2`.

use std::{collections::HashMap, path::Path};

use mlx_rs::Array;
use tokio_util::sync::CancellationToken;

use super::tensor;
use crate::models::spi::ModelError;

pub(crate) const HIDDEN_SIZE: i32 = 384;
pub(crate) const LAYER_COUNT: usize = 6;
pub(crate) const HEAD_COUNT: i32 = 12;
pub(crate) const HEAD_SIZE: i32 = HIDDEN_SIZE / HEAD_COUNT;
pub(crate) const INTERMEDIATE_SIZE: i32 = 1_536;
/// `max_position_embeddings` of the pinned checkpoint. Every padded bucket
/// the catalog's 256-token cap can produce fits inside it.
pub(crate) const POSITION_COUNT: i32 = 512;
/// Embedding tensors the compiled forward takes as inputs: word, position,
/// token type, and the embedding `LayerNorm` pair.
pub(crate) const EMBEDDING_INPUTS: usize = 5;

pub(crate) struct BertWeights {
    pub(crate) word_embeddings: Array,
    pub(crate) position_embeddings: Array,
    pub(crate) token_type_embeddings: Array,
    pub(crate) embedding_ln_weight: Array,
    pub(crate) embedding_ln_bias: Array,
    pub(crate) layers: Vec<BertLayerWeights>,
}

pub(crate) struct BertLayerWeights {
    pub(crate) query_weight: Array,
    pub(crate) query_bias: Array,
    pub(crate) key_weight: Array,
    pub(crate) key_bias: Array,
    pub(crate) value_weight: Array,
    pub(crate) value_bias: Array,
    pub(crate) attention_output_weight: Array,
    pub(crate) attention_output_bias: Array,
    pub(crate) attention_output_ln_weight: Array,
    pub(crate) attention_output_ln_bias: Array,
    pub(crate) intermediate_weight: Array,
    pub(crate) intermediate_bias: Array,
    pub(crate) output_weight: Array,
    pub(crate) output_bias: Array,
    pub(crate) output_ln_weight: Array,
    pub(crate) output_ln_bias: Array,
}

impl BertWeights {
    /// Flattens every weight into the exact order the compiled forward expects
    /// as graph inputs: embedding tensors first, then each layer in
    /// [`BertLayerWeights::flatten`] order. The first [`EMBEDDING_INPUTS`]
    /// arrays are used outside the compiled graph; they stay in the flat
    /// layout so the ordering has a single definition.
    pub(crate) fn flatten(&self) -> Vec<Array> {
        let mut inputs =
            Vec::with_capacity(EMBEDDING_INPUTS + LAYER_COUNT * BertLayerWeights::INPUTS);
        inputs.push(self.word_embeddings.clone());
        inputs.push(self.position_embeddings.clone());
        inputs.push(self.token_type_embeddings.clone());
        inputs.push(self.embedding_ln_weight.clone());
        inputs.push(self.embedding_ln_bias.clone());
        for layer in &self.layers {
            inputs.extend(layer.flatten());
        }
        inputs
    }

    /// Loads and validates the fp16 BERT tensors from a safetensors file.
    ///
    /// The file read cannot be interrupted, so cancellation is checked before
    /// it, between layers, and again before the embedding conversion.
    pub(crate) fn load(path: &Path, signal: &CancellationToken) -> Result<Self, ModelError> {
        if signal.is_cancelled() {
            return Err(ModelError::cancelled("MLX weight load was cancelled"));
        }
        let tensors = Array::load_safetensors(path).map_err(|error| {
            ModelError::storage_failure("Unable to load MLX safetensors weights").with_cause(error)
        })?;
        if signal.is_cancelled() {
            return Err(ModelError::cancelled("MLX weight load was cancelled"));
        }
        Self::from_tensors(&tensors, signal)
    }

    pub(crate) fn from_tensors(
        tensors: &HashMap<String, Array>,
        signal: &CancellationToken,
    ) -> Result<Self, ModelError> {
        let mut layers = Vec::with_capacity(LAYER_COUNT);
        for index in 0..LAYER_COUNT {
            if signal.is_cancelled() {
                return Err(ModelError::cancelled("MLX weight load was cancelled"));
            }
            layers.push(BertLayerWeights::from_tensors(tensors, index)?);
        }
        Self::assemble(tensors, layers, signal)
    }

    /// Completes the weight set once every layer is converted. The cancellation
    /// check comes first: a token cancelled during the final layer must not
    /// spend work converting the embedding tensors.
    fn assemble(
        tensors: &HashMap<String, Array>,
        layers: Vec<BertLayerWeights>,
        signal: &CancellationToken,
    ) -> Result<Self, ModelError> {
        if signal.is_cancelled() {
            return Err(ModelError::cancelled("MLX weight load was cancelled"));
        }
        Ok(Self {
            word_embeddings: tensor(
                tensors,
                "embeddings.word_embeddings.weight",
                &[-1, HIDDEN_SIZE],
            )?,
            position_embeddings: tensor(
                tensors,
                "embeddings.position_embeddings.weight",
                // Rows are pinned to the checkpoint's
                // `max_position_embeddings` (512): a shorter table would
                // surface as an out-of-range position lookup at embed time
                // instead of this structured load failure, and every bucket
                // the tokenizer can produce (multiples of 128 up to the
                // 256-token cap) stays within it.
                &[POSITION_COUNT, HIDDEN_SIZE],
            )?,
            token_type_embeddings: tensor(
                tensors,
                "embeddings.token_type_embeddings.weight",
                &[-1, HIDDEN_SIZE],
            )?,
            embedding_ln_weight: tensor(tensors, "embeddings.LayerNorm.weight", &[HIDDEN_SIZE])?,
            embedding_ln_bias: tensor(tensors, "embeddings.LayerNorm.bias", &[HIDDEN_SIZE])?,
            layers,
        })
    }
}

impl BertLayerWeights {
    /// Number of tensors per layer, in `flatten` order.
    pub(crate) const INPUTS: usize = 16;

    /// Flattens this layer in the exact order the compiled forward indexes.
    fn flatten(&self) -> [Array; Self::INPUTS] {
        [
            self.query_weight.clone(),
            self.query_bias.clone(),
            self.key_weight.clone(),
            self.key_bias.clone(),
            self.value_weight.clone(),
            self.value_bias.clone(),
            self.attention_output_weight.clone(),
            self.attention_output_bias.clone(),
            self.attention_output_ln_weight.clone(),
            self.attention_output_ln_bias.clone(),
            self.intermediate_weight.clone(),
            self.intermediate_bias.clone(),
            self.output_weight.clone(),
            self.output_bias.clone(),
            self.output_ln_weight.clone(),
            self.output_ln_bias.clone(),
        ]
    }

    fn from_tensors(tensors: &HashMap<String, Array>, index: usize) -> Result<Self, ModelError> {
        let prefix = format!("encoder.layer.{index}");
        let attention = format!("{prefix}.attention.self");
        let attention_output = format!("{prefix}.attention.output");
        let intermediate = format!("{prefix}.intermediate.dense");
        let output = format!("{prefix}.output");
        Ok(Self {
            query_weight: tensor(
                tensors,
                &format!("{attention}.query.weight"),
                &[HIDDEN_SIZE, HIDDEN_SIZE],
            )?,
            query_bias: tensor(tensors, &format!("{attention}.query.bias"), &[HIDDEN_SIZE])?,
            key_weight: tensor(
                tensors,
                &format!("{attention}.key.weight"),
                &[HIDDEN_SIZE, HIDDEN_SIZE],
            )?,
            key_bias: tensor(tensors, &format!("{attention}.key.bias"), &[HIDDEN_SIZE])?,
            value_weight: tensor(
                tensors,
                &format!("{attention}.value.weight"),
                &[HIDDEN_SIZE, HIDDEN_SIZE],
            )?,
            value_bias: tensor(tensors, &format!("{attention}.value.bias"), &[HIDDEN_SIZE])?,
            attention_output_weight: tensor(
                tensors,
                &format!("{attention_output}.dense.weight"),
                &[HIDDEN_SIZE, HIDDEN_SIZE],
            )?,
            attention_output_bias: tensor(
                tensors,
                &format!("{attention_output}.dense.bias"),
                &[HIDDEN_SIZE],
            )?,
            attention_output_ln_weight: tensor(
                tensors,
                &format!("{attention_output}.LayerNorm.weight"),
                &[HIDDEN_SIZE],
            )?,
            attention_output_ln_bias: tensor(
                tensors,
                &format!("{attention_output}.LayerNorm.bias"),
                &[HIDDEN_SIZE],
            )?,
            intermediate_weight: tensor(
                tensors,
                &format!("{intermediate}.weight"),
                &[INTERMEDIATE_SIZE, HIDDEN_SIZE],
            )?,
            intermediate_bias: tensor(
                tensors,
                &format!("{intermediate}.bias"),
                &[INTERMEDIATE_SIZE],
            )?,
            output_weight: tensor(
                tensors,
                &format!("{output}.dense.weight"),
                &[HIDDEN_SIZE, INTERMEDIATE_SIZE],
            )?,
            output_bias: tensor(tensors, &format!("{output}.dense.bias"), &[HIDDEN_SIZE])?,
            output_ln_weight: tensor(
                tensors,
                &format!("{output}.LayerNorm.weight"),
                &[HIDDEN_SIZE],
            )?,
            output_ln_bias: tensor(tensors, &format!("{output}.LayerNorm.bias"), &[HIDDEN_SIZE])?,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, path::Path};

    use mlx_rs::{Array, Dtype};

    use super::{
        BertWeights, EMBEDDING_INPUTS, HIDDEN_SIZE, INTERMEDIATE_SIZE, LAYER_COUNT, POSITION_COUNT,
        tensor,
    };
    use crate::models::spi::ModelError;

    fn code(error: &ModelError) -> &'static str {
        error.code()
    }

    #[test]
    fn a_missing_file_is_a_structured_storage_failure() {
        let error = BertWeights::load(
            Path::new("/nonexistent/model.safetensors"),
            &tokio_util::sync::CancellationToken::new(),
        )
        .err()
        .expect("missing weights");
        assert_eq!(code(&error), crate::EngineError::STORAGE_FAILURE);
    }

    #[test]
    fn a_missing_layer_tensor_is_a_structured_storage_failure() {
        let error =
            BertWeights::from_tensors(&HashMap::new(), &tokio_util::sync::CancellationToken::new())
                .err()
                .expect("empty tensor map");
        assert_eq!(code(&error), crate::EngineError::STORAGE_FAILURE);
        assert!(
            error
                .cause()
                .expect("missing tensor detail")
                .contains("encoder.layer.0.attention.self.query.weight")
        );
    }

    #[test]
    fn cancellation_between_layers_stops_the_load() {
        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        let error = BertWeights::from_tensors(&HashMap::new(), &signal)
            .err()
            .expect("cancelled load");
        assert_eq!(code(&error), crate::EngineError::CANCELLED);
    }

    #[test]
    fn cancellation_before_the_embedding_conversion_stops_the_assemble_step() {
        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        let error = BertWeights::assemble(&HashMap::new(), Vec::new(), &signal)
            .err()
            .expect("cancelled assembly");
        assert_eq!(code(&error), crate::EngineError::CANCELLED);
    }

    #[test]
    fn the_flattened_layout_has_one_shared_definition() {
        // Embedding tensors plus the per-layer block, in the order the
        // compiled forward indexes: a wrong count here misaligns the graph
        // inputs silently, so it is pinned by test.
        let expected = EMBEDDING_INPUTS + LAYER_COUNT * 16;
        assert_eq!(expected, 101);
    }

    /// Pins the name-to-slot wiring: every tensor is filled with a unique
    /// tag assigned in `flatten` order, so a swapped name in `from_tensors`
    /// (the copied-wrong-twice risk the f64 layer reference cannot catch)
    /// surfaces as a tag at the wrong slot. Needs neither Metal nor a
    /// download.
    ///
    /// The tags are small integers — exactly representable in fp16 — so exact
    /// equality is the assertion, not a precision shortcut.
    #[test]
    #[allow(
        clippy::too_many_lines,
        clippy::cast_sign_loss,
        clippy::float_cmp,
        reason = "the slot table is 101 long lines by construction, and the \
                  integer tags round-trip fp16 exactly"
    )]
    fn flatten_orders_slots_by_the_documented_tensor_names() {
        let mut tensors = HashMap::new();
        let mut expected_tags = Vec::new();
        let mut tag = 0.0_f32;
        let mut add = |tensors: &mut HashMap<String, Array>,
                       expected_tags: &mut Vec<f32>,
                       name: String,
                       shape: &[i32]| {
            tag += 1.0;
            let length = shape.iter().map(|dimension| *dimension as usize).product();
            tensors.insert(name, Array::from_slice(&vec![tag; length], shape));
            expected_tags.push(tag);
        };
        let hidden = [HIDDEN_SIZE];
        let square = [HIDDEN_SIZE, HIDDEN_SIZE];
        let intermediate = [INTERMEDIATE_SIZE, HIDDEN_SIZE];
        let down = [HIDDEN_SIZE, INTERMEDIATE_SIZE];

        add(
            &mut tensors,
            &mut expected_tags,
            "embeddings.word_embeddings.weight".into(),
            &[16, HIDDEN_SIZE],
        );
        add(
            &mut tensors,
            &mut expected_tags,
            "embeddings.position_embeddings.weight".into(),
            &[512, HIDDEN_SIZE],
        );
        add(
            &mut tensors,
            &mut expected_tags,
            "embeddings.token_type_embeddings.weight".into(),
            &[2, HIDDEN_SIZE],
        );
        add(
            &mut tensors,
            &mut expected_tags,
            "embeddings.LayerNorm.weight".into(),
            &hidden,
        );
        add(
            &mut tensors,
            &mut expected_tags,
            "embeddings.LayerNorm.bias".into(),
            &hidden,
        );
        for layer in 0..LAYER_COUNT {
            let prefix = format!("encoder.layer.{layer}.");
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.self.query.weight"),
                &square,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.self.query.bias"),
                &hidden,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.self.key.weight"),
                &square,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.self.key.bias"),
                &hidden,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.self.value.weight"),
                &square,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.self.value.bias"),
                &hidden,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.output.dense.weight"),
                &square,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.output.dense.bias"),
                &hidden,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.output.LayerNorm.weight"),
                &hidden,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}attention.output.LayerNorm.bias"),
                &hidden,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}intermediate.dense.weight"),
                &intermediate,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}intermediate.dense.bias"),
                &[INTERMEDIATE_SIZE],
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}output.dense.weight"),
                &down,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}output.dense.bias"),
                &hidden,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}output.LayerNorm.weight"),
                &hidden,
            );
            add(
                &mut tensors,
                &mut expected_tags,
                format!("{prefix}output.LayerNorm.bias"),
                &hidden,
            );
        }

        let weights =
            BertWeights::from_tensors(&tensors, &tokio_util::sync::CancellationToken::new())
                .expect("tagged weights load");
        let flat = weights.flatten();
        assert_eq!(flat.len(), expected_tags.len());
        for (slot, (array, expected)) in flat.iter().zip(&expected_tags).enumerate() {
            let promoted = array.as_type::<f32>().expect("promote fp16 tag");
            let data = promoted.as_slice::<f32>();
            assert!(
                data.iter().all(|value| *value == *expected),
                "slot {slot} holds tag {} but the flatten order expects {expected}",
                data.first().copied().unwrap_or_default()
            );
        }
    }

    #[test]
    fn position_embeddings_are_pinned_to_the_checkpoint_table() {
        let mut tensors = HashMap::new();
        tensors.insert(
            "embeddings.position_embeddings.weight".to_owned(),
            Array::from_slice(
                &vec![0.25_f32; 512 * HIDDEN_SIZE as usize],
                &[512, HIDDEN_SIZE],
            ),
        );
        let array = tensor(
            &tensors,
            "embeddings.position_embeddings.weight",
            &[POSITION_COUNT, HIDDEN_SIZE],
        )
        .expect("valid tensor");
        assert_eq!(array.dtype(), Dtype::Float16);
        // A short position table must fail the load structurally rather than
        // surface as an out-of-range position lookup at embed time.
        let error = tensor(
            &tensors,
            "embeddings.position_embeddings.weight",
            &[POSITION_COUNT - 1, HIDDEN_SIZE],
        )
        .expect_err("short position table");
        assert_eq!(code(&error), crate::EngineError::STORAGE_FAILURE);
    }
}
