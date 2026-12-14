//! MLX weight layouts and safetensors loading (issues #74 and #103).
//!
//! One module per hosted architecture; the tensor fetch/validate/convert
//! helper here is shared. Every layout enforces the fp16 activation policy at
//! load time and checks the caller's cancellation token between layers, since
//! the file read itself cannot be interrupted.

pub(crate) mod bert;
pub(crate) mod jina;

use std::collections::HashMap;

use mlx_rs::Array;

use crate::models::spi::ModelError;

/// Fetches one tensor, verifies its rank and fixed dimensions, and enforces the
/// fp16 activation policy. `-1` in `expected` marks a free dimension (the
/// embedding vocabulary size is not pinned here).
pub(crate) fn tensor(
    tensors: &HashMap<String, Array>,
    name: &str,
    expected: &[i32],
) -> Result<Array, ModelError> {
    let array = tensors.get(name).ok_or_else(|| {
        ModelError::storage_failure("MLX weights are missing a required tensor")
            .with_cause(format!("tensor={name}"))
    })?;
    let shape = array.shape();
    let matches = shape.len() == expected.len()
        && shape
            .iter()
            .zip(expected)
            .all(|(actual, expected)| *expected < 0 || actual == expected);
    if !matches {
        return Err(
            ModelError::storage_failure("MLX weights have an unexpected tensor shape").with_cause(
                format!("tensor={name} shape={shape:?} expected={expected:?}"),
            ),
        );
    }
    array.as_type::<half::f16>().map_err(|error| {
        ModelError::storage_failure("Unable to convert MLX weights to fp16").with_cause(error)
    })
}

#[cfg(test)]
mod tests;
