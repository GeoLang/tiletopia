//! Point cloud colorization from orthophotos.

use serde::{Deserialize, Serialize};

/// An orthoimage with geographic bounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrthoImage {
    /// Geographic bounds [min_x, min_y, max_x, max_y].
    pub bounds: [f64; 4],
    pub width: u32,
    pub height: u32,
    /// RGB data, row-major.
    #[serde(skip)]
    pub data: Vec<u8>,
}

/// Result of colorization for a single point.
#[derive(Debug, Clone, Copy)]
pub struct PointColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    /// Confidence (0.0–1.0), based on angle/distance to image.
    pub confidence: f32,
}

impl Default for PointColor {
    fn default() -> Self {
        Self {
            r: 128,
            g: 128,
            b: 128,
            confidence: 0.0,
        }
    }
}

/// Colorize points from an orthoimage (nadir/top-down projection).
pub fn colorize_from_ortho(points: &[[f64; 3]], ortho: &OrthoImage) -> Vec<PointColor> {
    let x_scale = ortho.width as f64 / (ortho.bounds[2] - ortho.bounds[0]);
    let y_scale = ortho.height as f64 / (ortho.bounds[3] - ortho.bounds[1]);

    points
        .iter()
        .map(|p| {
            let px = ((p[0] - ortho.bounds[0]) * x_scale).floor() as i64;
            let py = ((ortho.bounds[3] - p[1]) * y_scale).floor() as i64; // flip Y

            if px < 0 || py < 0 || px >= ortho.width as i64 || py >= ortho.height as i64 {
                return PointColor::default();
            }

            let idx = ((py as u32 * ortho.width + px as u32) * 3) as usize;
            if idx + 2 >= ortho.data.len() {
                return PointColor::default();
            }

            PointColor {
                r: ortho.data[idx],
                g: ortho.data[idx + 1],
                b: ortho.data[idx + 2],
                confidence: 1.0,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_colorize_from_ortho() {
        // 4x4 red image
        let mut data = vec![0u8; 4 * 4 * 3];
        for i in (0..data.len()).step_by(3) {
            data[i] = 255; // R
            data[i + 1] = 0;
            data[i + 2] = 0;
        }
        let ortho = OrthoImage {
            bounds: [0.0, 0.0, 4.0, 4.0],
            width: 4,
            height: 4,
            data,
        };
        let points = vec![[1.0, 1.0, 0.0], [2.0, 2.0, 5.0]];
        let colors = colorize_from_ortho(&points, &ortho);
        assert_eq!(colors.len(), 2);
        assert_eq!(colors[0].r, 255);
        assert_eq!(colors[0].g, 0);
        assert_eq!(colors[0].confidence, 1.0);
    }

    #[test]
    fn test_colorize_out_of_bounds() {
        let ortho = OrthoImage {
            bounds: [0.0, 0.0, 4.0, 4.0],
            width: 4,
            height: 4,
            data: vec![128; 4 * 4 * 3],
        };
        let points = vec![[-0.5, 2.0, 0.0], [10.0, 10.0, 0.0]];
        let colors = colorize_from_ortho(&points, &ortho);
        assert_eq!(colors[0].confidence, 0.0);
        assert_eq!(colors[1].confidence, 0.0);
    }
}
