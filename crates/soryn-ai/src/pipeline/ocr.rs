//! PaddleOCR post-processing — pure Rust, no deps.
//!
//! The feature-gated backend (`crate::vision`) runs the detector and
//! recognizer ONNX sessions; these are the deterministic pieces the
//! default-CI tests pin down: greedy CTC decoding, text-region boxes
//! from the detector's probability map, and bilinear CHW resizing for
//! the recognizer's crops.

/// Axis-aligned text region in detector-map coordinates, `y0, x0, y1, x1`
/// (inclusive-exclusive on the max side).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextBox {
    pub y0: usize,
    pub x0: usize,
    pub y1: usize,
    pub x1: usize,
}

impl TextBox {
    pub fn width(&self) -> usize {
        self.x1 - self.x0
    }

    pub fn height(&self) -> usize {
        self.y1 - self.y0
    }
}

/// Greedy CTC decode: per-frame argmax, collapse repeats, drop blanks.
/// Class 0 is the blank and has no charset entry — `charset[i]` is the
/// character for class id `i + 1` (the PaddleOCR convention this crate
/// uses; the blank line of `charset.txt` is skipped at load).
pub fn ctc_greedy_decode(ids: &[usize], blank: usize, charset: &[char]) -> String {
    debug_assert_eq!(blank, 0, "the blank class is 0 by crate convention");
    let mut text = String::new();
    let mut previous = blank;
    for &id in ids {
        if id != previous && id != blank {
            match id.checked_sub(1).and_then(|index| charset.get(index)) {
                Some(c) => text.push(*c),
                // An id outside the charset is a corrupted frame; skip
                // it (never panic — degradation is the design).
                None => continue,
            }
        }
        previous = id;
    }
    text
}

/// Bounding boxes of connected high-probability regions in the
/// detector's probability map (`prob_map[y * width + x]`), 4-connected
/// flood fill. Deterministic: regions merge in scan order and the
/// returned boxes sort top-to-bottom, then left-to-right (reading
/// order).
pub fn text_boxes(prob_map: &[f32], width: usize, height: usize, threshold: f32) -> Vec<TextBox> {
    debug_assert_eq!(prob_map.len(), width * height);
    let mut visited = vec![false; width * height];
    let mut boxes = Vec::new();
    let mut stack: Vec<(usize, usize)> = Vec::new();

    for start_y in 0..height {
        for start_x in 0..width {
            let start_idx = start_y * width + start_x;
            if visited[start_idx] || prob_map[start_idx] <= threshold {
                continue;
            }
            // Flood fill one region, tracking its bounds.
            let (mut min_y, mut max_y) = (start_y, start_y);
            let (mut min_x, mut max_x) = (start_x, start_x);
            visited[start_idx] = true;
            stack.push((start_x, start_y));
            while let Some((x, y)) = stack.pop() {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                for (nx, ny) in [
                    (x.wrapping_sub(1), y),
                    (x + 1, y),
                    (x, y.wrapping_sub(1)),
                    (x, y + 1),
                ] {
                    if nx >= width || ny >= height {
                        continue;
                    }
                    let neighbor = ny * width + nx;
                    if !visited[neighbor] && prob_map[neighbor] > threshold {
                        visited[neighbor] = true;
                        stack.push((nx, ny));
                    }
                }
            }
            boxes.push(TextBox {
                y0: min_y,
                x0: min_x,
                y1: max_y + 1,
                x1: max_x + 1,
            });
        }
    }
    boxes.sort_by_key(|b| (b.y0, b.x0));
    boxes
}

/// Bilinear resize of CHW planes to `out_w x out_h` (per channel).
/// Deterministic; matches what the recognizer's variable-width input
/// needs when a detector box is cropped. Sample coordinates clamp to
/// the source edges (no extrapolation).
pub fn resize_chw(
    planes: &[f32],
    in_w: usize,
    in_h: usize,
    out_w: usize,
    out_h: usize,
) -> Vec<f32> {
    let in_plane = in_w * in_h;
    let mut out = vec![0.0_f32; out_w * out_h * 3];
    for (channel, out_plane) in out.chunks_exact_mut(out_w * out_h).enumerate() {
        let in_plane_data = &planes[channel * in_plane..(channel + 1) * in_plane];
        for out_y in 0..out_h {
            // Sample at destination-pixel centers, clamped to the edge.
            let src_y = ((out_y as f32 + 0.5) * in_h as f32 / out_h as f32 - 0.5)
                .clamp(0.0, (in_h - 1) as f32);
            let y0 = src_y.floor() as usize;
            let y1 = (y0 + 1).min(in_h - 1);
            let fy = src_y - y0 as f32;
            for out_x in 0..out_w {
                let src_x = ((out_x as f32 + 0.5) * in_w as f32 / out_w as f32 - 0.5)
                    .clamp(0.0, (in_w - 1) as f32);
                let x0 = src_x.floor() as usize;
                let x1 = (x0 + 1).min(in_w - 1);
                let fx = src_x - x0 as f32;
                let value = in_plane_data[y0 * in_w + x0] * (1.0 - fx) * (1.0 - fy)
                    + in_plane_data[y0 * in_w + x1] * fx * (1.0 - fy)
                    + in_plane_data[y1 * in_w + x0] * (1.0 - fx) * fy
                    + in_plane_data[y1 * in_w + x1] * fx * fy;
                out_plane[out_y * out_w + out_x] = value;
            }
        }
    }
    out
}

/// Paddle-style input normalization: scale to [-1, 1] (`(x/255 - 0.5) /
/// 0.5`) in place over CHW planes.
pub fn paddle_normalize(planes: &mut [f32]) {
    for value in planes.iter_mut() {
        *value = (*value / 255.0 - 0.5) / 0.5;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctc_collapses_repeats_and_drops_blanks() {
        // charset: 0 -> blank, 1 'a', 2 'b', 3 'c'.
        let charset = ['a', 'b', 'c'];
        // "aab" spoken slowly: a a-blank b-blank-b...
        let ids = [1, 1, 1, 0, 0, 2, 2, 0, 1, 1];
        assert_eq!(ctc_greedy_decode(&ids, 0, &charset), "aba");
    }

    #[test]
    fn ctc_separates_repeated_characters_with_blank() {
        let charset = ['a', 'b', 'c'];
        // "aa" needs a blank between the two a-frames.
        let ids = [1, 0, 1];
        assert_eq!(ctc_greedy_decode(&ids, 0, &charset), "aa");
        // Without the blank, consecutive same-class frames are one 'a'.
        let ids = [1, 1, 1];
        assert_eq!(ctc_greedy_decode(&ids, 0, &charset), "a");
    }

    #[test]
    fn ctc_out_of_charset_ids_are_skipped() {
        let charset = ['a', 'b', 'c'];
        let ids = [1, 99, 2];
        assert_eq!(ctc_greedy_decode(&ids, 0, &charset), "ab");
    }

    #[test]
    fn text_boxes_find_both_regions_in_reading_order() {
        // 8x6 map; two bright rectangles: top-left and bottom-right.
        let mut map = vec![0.0_f32; 8 * 6];
        for y in 1..3 {
            for x in 1..4 {
                map[y * 8 + x] = 0.9;
            }
        }
        for y in 4..6 {
            for x in 5..8 {
                map[y * 8 + x] = 0.9;
            }
        }
        let boxes = text_boxes(&map, 8, 6, 0.5);
        assert_eq!(
            boxes,
            vec![
                TextBox {
                    y0: 1,
                    x0: 1,
                    y1: 3,
                    x1: 4
                },
                TextBox {
                    y0: 4,
                    x0: 5,
                    y1: 6,
                    x1: 8
                },
            ]
        );
    }

    #[test]
    fn text_boxes_quiet_maps_yield_no_boxes() {
        let map = vec![0.0_f32; 8 * 6];
        assert!(text_boxes(&map, 8, 6, 0.5).is_empty());
    }

    #[test]
    fn resize_chw_upscales_uniform_planes_unchanged() {
        // A uniform plane must stay uniform at any scale — the bilinear
        // weights always sum to one.
        let mut planes = vec![0.0; 2 * 2 * 3];
        for channel in 0..3 {
            for pixel in 0..4 {
                planes[channel * 4 + pixel] = (channel as f32 + 1.0) * 0.25;
            }
        }
        let out = resize_chw(&planes, 2, 2, 5, 3);
        assert_eq!(out.len(), 5 * 3 * 3);
        for channel in 0..3 {
            for value in &out[channel * 15..(channel + 1) * 15] {
                let expected = (channel as f32 + 1.0) * 0.25;
                assert!(
                    (value - expected).abs() < 1e-6,
                    "channel {channel}: {value}"
                );
            }
        }
    }

    #[test]
    fn resize_chw_preserves_edge_values_without_extrapolation() {
        // 1x2 gradient [0, 255] scaled to 4x1: output stays within the
        // input's range, no negative-fraction overshoot.
        let planes = vec![0.0, 255.0, 0.0, 0.0, 0.0, 0.0];
        let out = resize_chw(&planes, 2, 1, 4, 1);
        for value in &out[..4] {
            assert!(
                value.is_finite() && *value >= 0.0 && *value <= 255.0,
                "overshoot: {value}"
            );
        }
        assert!((out[0] - 0.0).abs() < 1e-4);
        assert!((out[3] - 255.0).abs() < 1e-4);
    }

    #[test]
    fn paddle_normalize_maps_zero_and_full_scale() {
        let mut planes = vec![0.0, 127.5, 255.0];
        paddle_normalize(&mut planes);
        assert!((planes[0] - (-1.0)).abs() < 1e-6);
        assert!(planes[1].abs() < 1e-6);
        assert!((planes[2] - 1.0).abs() < 1e-6);
    }
}
