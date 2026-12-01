// A hand-written f64 reference implementation of one encoder layer: the
// casts between the MLX i32 shape world and Rust usize/f64 are inherent to
// mirroring the kernel, and the reference is easiest to review as one
// function.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]

use mlx_rs::{Array, transforms::eval};

use super::{ATTENTION_SCALE, BertPooling, gelu_erf, transformer_layer};
use crate::models::backends::mlx::weights::bert::{
    HEAD_COUNT, HEAD_SIZE, HIDDEN_SIZE, INTERMEDIATE_SIZE,
};

fn values(array: &Array) -> Vec<f32> {
    let array = if matches!(array.dtype(), mlx_rs::Dtype::Float16) {
        array.as_type::<f32>().expect("promote fp16 for assertions")
    } else {
        array.clone()
    };
    eval([&array]).expect("evaluate");
    array.as_slice::<f32>().to_vec()
}

fn on_cpu<T>(body: impl FnOnce() -> T) -> T {
    mlx_rs::with_device(mlx_rs::Device::cpu(), body)
}

/// Deterministic pseudo-random values in a small range, so fp16 activations
/// stay well inside their precision and the f64 reference is meaningful.
fn pattern(seed: i32, index: usize) -> f32 {
    let value = (seed.wrapping_mul(7).wrapping_add(index as i32 * 3)) % 13 - 6;
    value as f32 / 100.0
}

fn matrix(rows: usize, columns: usize, seed: i32) -> (Vec<f32>, [i32; 2]) {
    let mut data = Vec::with_capacity(rows * columns);
    for row in 0..rows {
        for column in 0..columns {
            data.push(pattern(seed + row as i32, column));
        }
    }
    (data, [rows as i32, columns as i32])
}

fn vector(size: usize, seed: i32) -> (Vec<f32>, [i32; 1]) {
    let data = (0..size).map(|index| pattern(seed, index)).collect();
    (data, [size as i32])
}

/// The f64 reference for one BERT encoder layer, mirroring
/// `transformer_layer` exactly: scaled dot-product attention, post-norm
/// residuals, erf-GELU FFN. `mask` marks real (1.0) and padded (0.0) keys.
fn reference_layer(
    hidden: &[f64],
    sequence_length: usize,
    layer: &[Vec<f32>],
    layer_shapes: &[[i32; 2]],
    mask: &[f64],
) -> Vec<f64> {
    let size = HIDDEN_SIZE as usize;
    let dense = |input: &[f64], weight_index: usize, bias_index: usize| -> Vec<f64> {
        let (weight, bias) = (&layer[weight_index], &layer[bias_index]);
        let rows = layer_shapes[weight_index][0] as usize;
        let columns = layer_shapes[weight_index][1] as usize;
        (0..rows)
            .map(|row| {
                let mut sum = f64::from(bias[row]);
                for (column, value) in input.iter().enumerate() {
                    sum += *value * f64::from(weight[row * columns + column]);
                }
                sum
            })
            .collect::<Vec<_>>()
    };
    let layer_norm = |input: &[f64], weight_index: usize, bias_index: usize| -> Vec<f64> {
        let mean = input.iter().sum::<f64>() / input.len() as f64;
        let variance = input
            .iter()
            .map(|value| (value - mean).powi(2))
            .sum::<f64>()
            / input.len() as f64;
        input
            .iter()
            .enumerate()
            .map(|(index, value)| {
                (value - mean) / (variance + 1e-12).sqrt() * f64::from(layer[weight_index][index])
                    + f64::from(layer[bias_index][index])
            })
            .collect::<Vec<_>>()
    };
    let gelu = |value: f64| -> f64 { 0.5 * value * (1.0 + erf(value / std::f64::consts::SQRT_2)) };

    // Attention per head.
    let mut attention_out = vec![0.0_f64; sequence_length * size];
    for head in 0..HEAD_COUNT as usize {
        let offset = head * HEAD_SIZE as usize;
        let query = (0..sequence_length)
            .map(|position| {
                dense(&hidden[position * size..(position + 1) * size], 0, 1)
                    [offset..offset + HEAD_SIZE as usize]
                    .to_vec()
            })
            .collect::<Vec<_>>();
        let key = (0..sequence_length)
            .map(|position| {
                dense(&hidden[position * size..(position + 1) * size], 2, 3)
                    [offset..offset + HEAD_SIZE as usize]
                    .to_vec()
            })
            .collect::<Vec<_>>();
        let value = (0..sequence_length)
            .map(|position| {
                dense(&hidden[position * size..(position + 1) * size], 4, 5)
                    [offset..offset + HEAD_SIZE as usize]
                    .to_vec()
            })
            .collect::<Vec<_>>();
        for position in 0..sequence_length {
            let mut scores = Vec::with_capacity(sequence_length);
            for other in 0..sequence_length {
                let mut score = 0.0;
                for index in 0..HEAD_SIZE as usize {
                    score += query[position][index] * key[other][index];
                }
                score /= f64::from(HEAD_SIZE).sqrt();
                if mask[other] == 0.0 {
                    score = f64::NEG_INFINITY;
                }
                scores.push(score);
            }
            let maximum = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let exponentials: Vec<f64> =
                scores.iter().map(|score| (score - maximum).exp()).collect();
            let total: f64 = exponentials.iter().sum();
            for other in 0..sequence_length {
                let probability = exponentials[other] / total;
                for index in 0..HEAD_SIZE as usize {
                    attention_out[position * size + offset + index] +=
                        probability * value[other][index];
                }
            }
        }
    }

    // Post-norm residuals and the FFN.
    let mut normalized = Vec::with_capacity(sequence_length * size);
    for position in 0..sequence_length {
        let projected = dense(&attention_out[position * size..(position + 1) * size], 6, 7);
        let residual: Vec<f64> = projected
            .iter()
            .enumerate()
            .map(|(index, value)| value + hidden[position * size + index])
            .collect();
        normalized.extend(layer_norm(&residual, 8, 9));
    }
    let mut output = Vec::with_capacity(sequence_length * size);
    for position in 0..sequence_length {
        let input = &normalized[position * size..(position + 1) * size];
        let intermediate = dense(input, 10, 11)
            .iter()
            .map(|value| gelu(*value))
            .collect::<Vec<_>>();
        let projected = dense(&intermediate, 12, 13);
        let residual: Vec<f64> = projected
            .iter()
            .enumerate()
            .map(|(index, value)| value + input[index])
            .collect();
        output.extend(layer_norm(&residual, 14, 15));
    }
    output
}

/// Maclaurin-series erf, accurate enough for the f64 reference:
/// `erf(x) = 2/sqrt(pi) * sum_{n>=0} (-1)^n x^(2n+1) / (n! (2n+1))`.
fn erf(value: f64) -> f64 {
    let sign = if value < 0.0 { -1.0 } else { 1.0 };
    let value = value.abs();
    let mut term = value;
    let mut sum = 0.0;
    for n in 0..100_usize {
        if n > 0 {
            term *= -value * value / n as f64;
        }
        sum += term / (2 * n + 1) as f64;
        if term.abs() < 1e-18 {
            break;
        }
    }
    sign * 2.0 / std::f64::consts::PI.sqrt() * sum
}

fn cosine(left: &[f32], right: &[f64]) -> f64 {
    let dot: f64 = left.iter().zip(right).map(|(a, b)| f64::from(*a) * b).sum();
    let left_norm: f64 = left
        .iter()
        .map(|value| f64::from(*value).powi(2))
        .sum::<f64>()
        .sqrt();
    let right_norm: f64 = right.iter().map(|value| value.powi(2)).sum::<f64>().sqrt();
    dot / (left_norm * right_norm)
}

#[test]
fn gelu_erf_matches_the_reference_value_and_stays_fp16() {
    on_cpu(|| {
        let input = Array::from_slice(&[1.0_f32], &[1])
            .as_type::<half::f16>()
            .expect("fp16");
        let activated = gelu_erf(&input).expect("gelu");
        assert_eq!(
            activated.dtype(),
            mlx_rs::Dtype::Float16,
            "the GELU output must stay fp16 so the following projection stays fp16"
        );
        let value = values(&activated);
        // The erf form gives gelu(1) = 0.8413447; the tanh approximation
        // gives 0.8411919, outside this tolerance.
        assert!(
            (value[0] - 0.841_344_7).abs() < 1e-4,
            "expected gelu(1) = 0.8413447 (fp16 precision), got {}",
            value[0]
        );
        // gelu(-2) = -0.0455002 (erf) vs -0.0453986 (tanh): the difference is
        // ~1e-4, so this tolerance accepts the fp16-rounded erf result and
        // rejects the tanh approximation. GELU is not odd-symmetric; the
        // negative probe is where the two forms separate most.
        let input = Array::from_slice(&[-2.0_f32], &[1])
            .as_type::<half::f16>()
            .expect("fp16");
        let value = values(&gelu_erf(&input).expect("gelu"));
        assert!(
            (value[0] - -0.045_500_2).abs() < 5e-5,
            "expected gelu(-2) = -0.0455002, got {}",
            value[0]
        );
    });
}

#[test]
fn the_attention_scale_is_sqrt_of_the_head_size() {
    assert!((ATTENTION_SCALE - (f64::from(HEAD_SIZE).sqrt() as f32)).abs() < 1e-6);
    assert_eq!(HEAD_COUNT * HEAD_SIZE, HIDDEN_SIZE);
}

/// The CLS tail takes position 0 and ignores every later position; the mean
/// tail averages over the mask. Both normalize in fp32.
#[test]
fn cls_pooling_takes_position_zero_and_ignores_later_positions() {
    on_cpu(|| {
        // Position 0 is [3, 4], position 1 is a decoy.
        let hidden = Array::from_slice(&[3.0_f32, 4.0, 99.0, 99.0], &[1, 2, 2]);
        let mask_pool = Array::from_slice(&[1.0_f32, 1.0], &[1, 2, 1]);
        let mask_sum = Array::from_slice(&[2.0_f32], &[1, 1, 1]);

        let cls = values(
            &super::pool(&hidden, BertPooling::Cls, &mask_pool, &mask_sum).expect("cls pool"),
        );
        assert!(
            (cls[0] - 0.6).abs() < 1e-6,
            "cls must normalize position 0, got {cls:?}"
        );
        assert!(
            (cls[1] - 0.8).abs() < 1e-6,
            "cls must normalize position 0, got {cls:?}"
        );

        // The decoy position must not move the CLS output.
        let perturbed = Array::from_slice(&[3.0_f32, 4.0, -7.0, -9.0], &[1, 2, 2]);
        let perturbed_cls = values(
            &super::pool(&perturbed, BertPooling::Cls, &mask_pool, &mask_sum).expect("cls pool"),
        );
        assert_eq!(cls, perturbed_cls, "cls must ignore positions after 0");

        // The mean tail over both positions: mean = [51, 51.5], normalized.
        let mean = values(
            &super::pool(&hidden, BertPooling::Mean, &mask_pool, &mask_sum).expect("mean pool"),
        );
        let expected_norm = (51.0_f32 * 51.0 + 51.5 * 51.5).sqrt();
        assert!(
            (mean[0] - 51.0 / expected_norm).abs() < 1e-6,
            "got {mean:?}"
        );
        assert!(
            (mean[1] - 51.5 / expected_norm).abs() < 1e-6,
            "got {mean:?}"
        );
    });
}

#[test]
fn pooling_labels_parse_and_an_unknown_one_is_an_internal_error() {
    assert_eq!(
        BertPooling::from_label("mean").expect("mean"),
        BertPooling::Mean
    );
    assert_eq!(
        BertPooling::from_label("cls").expect("cls"),
        BertPooling::Cls
    );
    let error = BertPooling::from_label("max").expect_err("unknown pooling");
    assert_eq!(error.code(), crate::EngineError::INTERNAL);
}

/// One full encoder layer, MLX fp16 against the f64 reference, including a
/// padded key that the additive mask must exclude from every softmax.
#[test]
fn a_transformer_layer_matches_the_f64_reference_and_ignores_padded_keys() {
    on_cpu(|| {
        let sequence_length = 3_usize;
        let size = HIDDEN_SIZE as usize;
        // Layer tensors in flatten order: q,k,v (weight+bias each),
        // attention output (dense + LN), intermediate, output (dense + LN).
        let (query_weight, query_shape) = matrix(size, size, 11);
        let (query_bias, _) = vector(size, 12);
        let (key_weight, key_shape) = matrix(size, size, 13);
        let (key_bias, _) = vector(size, 14);
        let (value_weight, value_shape) = matrix(size, size, 15);
        let (value_bias, _) = vector(size, 16);
        let (attention_weight, attention_shape) = matrix(size, size, 17);
        let (attention_bias, _) = vector(size, 18);
        let (attention_ln_weight, _) = vector(size, 19);
        let (attention_ln_bias, _) = vector(size, 20);
        let (intermediate_weight, intermediate_shape) =
            matrix(INTERMEDIATE_SIZE as usize, size, 21);
        let (intermediate_bias, _) = vector(INTERMEDIATE_SIZE as usize, 22);
        let (output_weight, output_shape) = matrix(size, INTERMEDIATE_SIZE as usize, 23);
        let (output_bias, _) = vector(size, 24);
        let (output_ln_weight, _) = vector(size, 25);
        let (output_ln_bias, _) = vector(size, 26);

        let layer: Vec<Array> = [
            (&query_weight, query_shape.to_vec()),
            (&query_bias, vec![size as i32]),
            (&key_weight, key_shape.to_vec()),
            (&key_bias, vec![size as i32]),
            (&value_weight, value_shape.to_vec()),
            (&value_bias, vec![size as i32]),
            (&attention_weight, attention_shape.to_vec()),
            (&attention_bias, vec![size as i32]),
            (&attention_ln_weight, vec![size as i32]),
            (&attention_ln_bias, vec![size as i32]),
            (&intermediate_weight, intermediate_shape.to_vec()),
            (&intermediate_bias, vec![INTERMEDIATE_SIZE]),
            (&output_weight, output_shape.to_vec()),
            (&output_bias, vec![size as i32]),
            (&output_ln_weight, vec![size as i32]),
            (&output_ln_bias, vec![size as i32]),
        ]
        .into_iter()
        .map(|(data, shape)| Array::from_slice(data, &shape))
        .map(|array| array.as_type::<half::f16>().expect("fp16 weights"))
        .collect();

        let hidden_values: Vec<f32> = (0..sequence_length * size)
            .map(|index| pattern(31, index))
            .collect();
        let hidden = Array::from_slice(&hidden_values, &[1, sequence_length as i32, HIDDEN_SIZE])
            .as_type::<half::f16>()
            .expect("fp16 hidden");

        // The third key is padding: the additive mask must remove it from
        // every softmax, so the layer output may not depend on it.
        let mask = [1.0_f32, 1.0, 0.0];
        let mask_array = Array::from_slice(&mask, &[1, sequence_length as i32]);
        let bias =
            super::super::mask_bias(&mask_array, 1, sequence_length as i32).expect("mask bias");

        let output =
            transformer_layer(&layer, &hidden, &bias, 1, sequence_length as i32).expect("layer");
        let output_values = values(&output);

        let layer_reference = vec![
            query_weight,
            query_bias,
            key_weight,
            key_bias,
            value_weight,
            value_bias,
            attention_weight,
            attention_bias,
            attention_ln_weight,
            attention_ln_bias,
            intermediate_weight,
            intermediate_bias,
            output_weight,
            output_bias,
            output_ln_weight,
            output_ln_bias,
        ];
        let shapes = [
            query_shape,
            [size as i32, 1],
            key_shape,
            [size as i32, 1],
            value_shape,
            [size as i32, 1],
            attention_shape,
            [size as i32, 1],
            [size as i32, 1],
            [size as i32, 1],
            intermediate_shape,
            [INTERMEDIATE_SIZE, 1],
            output_shape,
            [size as i32, 1],
            [size as i32, 1],
            [size as i32, 1],
        ];
        let reference = reference_layer(
            &hidden_values
                .iter()
                .map(|value| f64::from(*value))
                .collect::<Vec<_>>(),
            sequence_length,
            &layer_reference,
            &shapes,
            &[1.0, 1.0, 0.0],
        );

        assert_eq!(output_values.len(), reference.len());
        let similarity = cosine(&output_values, &reference);
        assert!(
            similarity >= 0.999,
            "the layer must match the f64 reference (cosine {similarity})"
        );

        // Dependence on the padded key: perturbing the hidden state at the
        // padded position must not move the first two positions' outputs.
        let mut perturbed = hidden_values.clone();
        perturbed[2 * size..3 * size].fill(0.5);
        let perturbed_hidden =
            Array::from_slice(&perturbed, &[1, sequence_length as i32, HIDDEN_SIZE])
                .as_type::<half::f16>()
                .expect("fp16 hidden");
        let perturbed_output =
            transformer_layer(&layer, &perturbed_hidden, &bias, 1, sequence_length as i32)
                .expect("layer");
        let perturbed_values = values(&perturbed_output);
        for index in 0..2 * size {
            assert!(
                (output_values[index] - perturbed_values[index]).abs() < 1e-4,
                "position {index} changed when only the padded key moved: {} vs {}",
                output_values[index],
                perturbed_values[index]
            );
        }
    });
}
