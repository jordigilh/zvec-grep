use mlx_rs::{Array, transforms::eval};

use super::{alibi, gated_activation};
use crate::models::backends::mlx::weights::jina::HEAD_COUNT;

fn values(array: &mlx_rs::Array) -> Vec<f32> {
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

#[test]
fn gated_activation_multiplies_the_gate_by_gelu_of_the_up_projection() {
    on_cpu(|| {
        // gate = 2, up = 1 -> 2 * gelu(1) = 2 * 0.8413447 = 1.6826895.
        // The common swapped form gelu(gate) * up would give 1.9544997 instead, so
        // this asserts the ordering, not just "some activation happened".
        let gate = Array::from_slice(&[2.0_f32], &[1])
            .as_type::<half::f16>()
            .expect("fp16 gate");
        let up = Array::from_slice(&[1.0_f32], &[1])
            .as_type::<half::f16>()
            .expect("fp16 up");
        let gated = gated_activation(&gate, &up).expect("gated activation");
        assert_eq!(
            gated.dtype(),
            mlx_rs::Dtype::Float16,
            "the gate product must stay fp16 so the down projection stays fp16"
        );
        let value = values(&gated);
        assert!(
            (value[0] - 1.682_689_5).abs() < 1e-3,
            "expected gate * gelu(up) = 1.6826895 (fp16 precision), got {}",
            value[0]
        );
    });
}

#[test]
fn alibi_uses_the_twelve_recovered_slopes() {
    on_cpu(|| {
        let bias = alibi(3).expect("alibi");
        assert_eq!(bias.shape(), &[1, HEAD_COUNT, 3, 3]);
        let data = values(&bias);
        let head = (3 * 3) as usize;
        // Head 0 slope is -0.5, so distance 0 -> 0, 1 -> -0.5, 2 -> -1.0.
        assert!(data[0].abs() < 1e-6);
        assert!((data[1] - -0.5).abs() < 1e-6);
        assert!((data[2] - -1.0).abs() < 1e-6);
        // Ninth head (index 8) uses -2^-0.5.
        let ninth = data[8 * head..9 * head].to_vec();
        assert!((ninth[1] - -0.707_106_77).abs() < 1e-5);
    });
}
