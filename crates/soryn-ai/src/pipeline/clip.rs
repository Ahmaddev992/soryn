//! CLIP vision-tower pre/post-processing — pure Rust, no deps.
//!
//! The feature-gated backend (`crate::vision`) decodes/resizes the image
//! with the `image` crate and runs the ONNX session; the math here is
//! the part the default-CI shape tests pin down.

/// Per-channel ImageNet-style mean/std used by CLIP preprocessing.
pub const CLIP_MEAN: [f32; 3] = [0.481_454_66, 0.457_827_5, 0.408_210_73];
pub const CLIP_STD: [f32; 3] = [0.268_629_54, 0.261_302_6, 0.275_777_1];

/// CHW planes from an RGB8 buffer (row-major, `width * height` per
/// plane), scaled to [0, 1].
pub fn chw_planes(rgb: &[u8], width: usize, height: usize) -> Vec<f32> {
    assert_eq!(rgb.len(), width * height * 3, "RGB buffer size mismatch");
    let mut planes = vec![0.0_f32; width * height * 3];
    for (pixel, chunk) in rgb.chunks_exact(3).enumerate() {
        for (channel, value) in chunk.iter().enumerate() {
            planes[channel * width * height + pixel] = f32::from(*value) / 255.0;
        }
    }
    planes
}

/// In-place per-channel mean/std normalization of CHW planes.
pub fn clip_normalize(
    planes: &mut [f32],
    width: usize,
    height: usize,
    mean: &[f32; 3],
    std: &[f32; 3],
) {
    let plane = width * height;
    assert_eq!(planes.len(), plane * 3, "plane size mismatch");
    for (channel, planes) in planes.chunks_exact_mut(plane).enumerate() {
        for value in planes.iter_mut() {
            *value = (*value - mean[channel]) / std[channel];
        }
    }
}

/// Matrix projection (row-major `projection`: `hidden x embed`), the
/// host-side half of a CLIP vision-tower-only export: the tower emits
/// `hidden` features per image, the projection maps them into the joint
/// embedding space.
pub fn apply_projection(
    features: &[f32],
    projection: &[f32],
    hidden: usize,
    embed: usize,
) -> Vec<f32> {
    assert_eq!(
        features.len(),
        hidden,
        "feature width must match projection rows"
    );
    assert_eq!(
        projection.len(),
        hidden * embed,
        "projection must be hidden x embed, row-major"
    );
    let mut out = vec![0.0_f32; embed];
    for (out_index, out_value) in out.iter_mut().enumerate() {
        let column = out_index;
        *out_value = (0..hidden)
            .map(|row| features[row] * projection[row * embed + column])
            .sum();
    }
    out
}

/// L2-normalize in place; a zero vector stays zero.
pub fn l2_normalize(vector: &mut [f32]) {
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in vector.iter_mut() {
            *value /= norm;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chw_planes_split_channels_first() {
        // 2x2 image: R=0,1,2,3 G=10,11,12,13 B=20,21,22,23.
        let rgb: Vec<u8> = (0..4).flat_map(|p| [p, p + 10, p + 20]).collect();
        let planes = chw_planes(&rgb, 2, 2);
        assert_eq!(planes.len(), 12);
        assert_eq!(&planes[..4], &[0.0, 1.0 / 255.0, 2.0 / 255.0, 3.0 / 255.0]);
        assert_eq!(
            &planes[4..8],
            &[10.0 / 255.0, 11.0 / 255.0, 12.0 / 255.0, 13.0 / 255.0]
        );
        assert_eq!(
            &planes[8..],
            &[20.0 / 255.0, 21.0 / 255.0, 22.0 / 255.0, 23.0 / 255.0]
        );
    }

    #[test]
    fn clip_normalize_applies_mean_and_std_per_channel() {
        // 1x1 image, [0.5, 0.5, 0.5] after [0,1] scaling.
        let mut planes = vec![0.5, 0.5, 0.5];
        clip_normalize(&mut planes, 1, 1, &CLIP_MEAN, &CLIP_STD);
        for (channel, value) in planes.iter().enumerate() {
            let expected = (0.5 - CLIP_MEAN[channel]) / CLIP_STD[channel];
            assert!((value - expected).abs() < 1e-6);
        }
    }

    #[test]
    fn projection_maps_hidden_to_embed() {
        // hidden = 2, embed = 3; projection rows [1,0,0],[0,1,0] pick
        // features and a third column mixes them.
        let projection = [1.0, 0.0, 0.5, 0.0, 1.0, 0.5];
        let out = apply_projection(&[2.0, 3.0], &projection, 2, 3);
        assert_eq!(out.len(), 3);
        assert_eq!(out, vec![2.0, 3.0, 2.5]);
    }

    #[test]
    fn l2_normalize_handles_zero_and_unit_inputs() {
        let mut zero = vec![0.0, 0.0, 0.0];
        l2_normalize(&mut zero);
        assert_eq!(zero, vec![0.0, 0.0, 0.0]);

        let mut vector = vec![3.0, 4.0];
        l2_normalize(&mut vector);
        assert!((vector[0] - 0.6).abs() < 1e-6);
        assert!((vector[1] - 0.8).abs() < 1e-6);
    }
}
