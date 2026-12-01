use std::collections::HashMap;

use mlx_rs::{Array, Dtype};

use super::tensor;
use crate::models::spi::ModelError;

fn code(error: &ModelError) -> &'static str {
    error.code()
}

#[test]
fn an_unexpected_tensor_shape_is_a_structured_storage_failure() {
    let mut tensors = HashMap::new();
    tensors.insert(
        "embedding".to_owned(),
        Array::from_slice(&[0.0_f32, 1.0, 2.0], &[3]),
    );
    let error = tensor(&tensors, "embedding", &[2]).expect_err("wrong shape");
    assert_eq!(code(&error), crate::EngineError::STORAGE_FAILURE);
}

#[test]
fn loaded_tensors_are_converted_to_fp16() {
    let mut tensors = HashMap::new();
    tensors.insert(
        "embedding".to_owned(),
        Array::from_slice(&vec![0.5_f32; 16], &[4, 4]),
    );
    let array = tensor(&tensors, "embedding", &[4, 4]).expect("valid tensor");
    assert_eq!(array.dtype(), Dtype::Float16);
}
