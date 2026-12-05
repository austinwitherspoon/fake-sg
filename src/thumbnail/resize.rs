//! Resize images exactly like ImageMagick's `ResizeImage` in a Q16 (non-HDRI) build.
//!
//! ImageMagick filters one axis and then the other, rounding to 16-bit
//! samples after each pass. It uses a Lanczos (3-lobe windowed sinc) filter,
//! except for enlargements, images with an alpha channel, and colormapped
//! images, which use the Mitchell cubic filter. Color samples are weighted by
//! alpha so transparent pixels don't bleed into their neighbors. The source
//! server's thumbnails match this byte for byte.

use super::Image;

/// ImageMagick's tolerance for nearly zero values.
const EPSILON: f64 = 1.0e-12;

/// The resampling filters ImageMagick chooses between for thumbnails.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Filter {
    Lanczos,
    Mitchell,
}

impl Filter {
    /// How far from a sample point the filter reaches, in source pixels.
    fn support(self) -> f64 {
        match self {
            Self::Lanczos => 3.0,
            Self::Mitchell => 2.0,
        }
    }

    /// Weight for a sample at distance `x`, computed as ImageMagick does.
    fn weight(self, x: f64) -> f64 {
        let x = x.abs();
        match self {
            Self::Lanczos => sinc_fast(x * (1.0 / 3.0)) * sinc_fast(x),
            Self::Mitchell => mitchell(x),
        }
    }
}

/// ImageMagick's polynomial approximation of `sin(pi x) / (pi x)` for Q16 builds.
fn sinc_fast(x: f64) -> f64 {
    if x > 4.0 {
        let a = std::f64::consts::PI * x;
        return a.sin() / a;
    }
    let xx = x * x;
    const C: [f64; 10] = [
        0.173_611_107_357_320_22e-2,
        -3.842_409_211_149_466e-4,
        3.942_011_823_593_181e-5,
        -2.509_633_016_091_172e-6,
        0.111_902_032_818_095_78e-6,
        -3.728_951_014_087_796e-9,
        9.576_941_966_775_726e-11,
        -1.872_085_777_765_907e-12,
        0.253_524_321_426_864_75e-13,
        -1.770_848_050_107_011e-16,
    ];
    let p = C[0]
        + xx * (C[1]
            + xx * (C[2]
                + xx * (C[3]
                    + xx * (C[4]
                        + xx * (C[5] + xx * (C[6] + xx * (C[7] + xx * (C[8] + xx * C[9]))))))));
    (xx - 1.0) * (xx - 4.0) * (xx - 9.0) * (xx - 16.0) * p
}

/// ImageMagick's Mitchell-Netravali cubic (B = C = 1/3).
fn mitchell(x: f64) -> f64 {
    const B: f64 = 1.0 / 3.0;
    const C: f64 = 1.0 / 3.0;
    let two_b = B + B;
    let coefficients = [
        1.0 - (1.0 / 3.0) * B,
        -3.0 + two_b + C,
        2.0 - 1.5 * B - C,
        (4.0 / 3.0) * B + 4.0 * C,
        -8.0 * C - two_b,
        B + 5.0 * C,
        (-1.0 / 6.0) * B - C,
    ];
    if x < 1.0 {
        coefficients[0] + x * (x * (coefficients[1] + x * coefficients[2]))
    } else if x < 2.0 {
        coefficients[3] + x * (coefficients[4] + x * (coefficients[5] + x * coefficients[6]))
    } else {
        0.0
    }
}

/// ImageMagick's `PerceptibleReciprocal`: `1 / x`, avoiding division by nearly zero.
fn reciprocal(x: f64) -> f64 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    if sign * x >= EPSILON {
        1.0 / x
    } else {
        sign / EPSILON
    }
}

/// Round a filtered value to a 16-bit sample like ImageMagick's `ClampToQuantum`.
fn clamp(value: f64) -> u16 {
    if value <= 0.0 {
        0
    } else if value >= 65535.0 {
        65535
    } else {
        (value + 0.5) as u16
    }
}

/// Resize `image` to `width` by `height` pixels.
///
/// `pseudo_class` tells whether ImageMagick read the image with a colormap,
/// which selects the Mitchell filter. An image already at the requested size
/// is returned unchanged, as ImageMagick does.
pub(super) fn resize(image: &Image, width: usize, height: usize, pseudo_class: bool) -> Image {
    if image.width == width && image.height == height {
        return image.clone();
    }
    let x_factor = width as f64 / image.width as f64;
    let y_factor = height as f64 / image.height as f64;
    let filter = if pseudo_class || image.alpha.is_some() || x_factor * y_factor > 1.0 {
        Filter::Mitchell
    } else {
        Filter::Lanczos
    };
    if x_factor > y_factor {
        let wide = filter_pass(image, width, x_factor, filter, true);
        filter_pass(&wide, height, y_factor, filter, false)
    } else {
        let tall = filter_pass(image, height, y_factor, filter, false);
        filter_pass(&tall, width, x_factor, filter, true)
    }
}

/// One output sample's source pixels and their normalized weights.
struct Contribution {
    start: usize,
    weights: Vec<f64>,
}

/// Compute ImageMagick's per-output contributions along one axis.
fn contributions(input: usize, output: usize, factor: f64, filter: Filter) -> Vec<Contribution> {
    let mut scale = (1.0 / factor + EPSILON).max(1.0);
    let mut support = scale * filter.support();
    if support < 0.5 {
        support = 0.5;
        scale = 1.0;
    }
    let scale = reciprocal(scale);
    (0..output)
        .map(|x| {
            let bisect = (x as f64 + 0.5) / factor + EPSILON;
            let start = (bisect - support + 0.5).max(0.0) as usize;
            let stop = (bisect + support + 0.5).min(input as f64) as usize;
            let mut weights: Vec<f64> = (start..stop)
                .map(|n| filter.weight(scale * (n as f64 - bisect + 0.5)))
                .collect();
            let density: f64 = weights.iter().sum();
            if density != 0.0 && density != 1.0 {
                let density = reciprocal(density);
                for weight in &mut weights {
                    *weight *= density;
                }
            }
            Contribution { start, weights }
        })
        .collect()
}

/// Filter along one axis: across rows when `horizontal`, otherwise down columns.
fn filter_pass(image: &Image, size: usize, factor: f64, filter: Filter, horizontal: bool) -> Image {
    let (width, height) = if horizontal {
        (size, image.height)
    } else {
        (image.width, size)
    };
    let input = if horizontal {
        image.width
    } else {
        image.height
    };
    let channels = image.channels;
    let mut color = vec![0u16; width * height * channels];
    let mut alpha = image.alpha.as_ref().map(|_| vec![0u16; width * height]);
    let source_index = |position: usize, line: usize| {
        if horizontal {
            line * image.width + position
        } else {
            position * image.width + line
        }
    };
    let lines = if horizontal { height } else { width };
    for (out, contribution) in contributions(input, size, factor, filter)
        .iter()
        .enumerate()
    {
        for line in 0..lines {
            let target = if horizontal {
                line * width + out
            } else {
                out * width + line
            };
            let pixels = contribution
                .weights
                .iter()
                .enumerate()
                .map(|(j, weight)| (*weight, source_index(contribution.start + j, line)));
            match (&image.alpha, &mut alpha) {
                (Some(source_alpha), Some(alpha)) => {
                    let mut sums = [0.0f64; 3];
                    let mut gamma = 0.0;
                    let mut alpha_sum = 0.0;
                    for (weight, index) in pixels {
                        let a = f64::from(source_alpha[index]);
                        alpha_sum += weight * a;
                        let blend = weight * (1.0 / 65535.0) * a;
                        gamma += blend;
                        for (c, sum) in sums.iter_mut().enumerate().take(channels) {
                            *sum += blend * f64::from(image.color[index * channels + c]);
                        }
                    }
                    let gamma = reciprocal(gamma);
                    for (c, sum) in sums.iter().enumerate().take(channels) {
                        color[target * channels + c] = clamp(gamma * sum);
                    }
                    alpha[target] = clamp(alpha_sum);
                }
                _ => {
                    let mut sums = [0.0f64; 3];
                    for (weight, index) in pixels {
                        for (c, sum) in sums.iter_mut().enumerate().take(channels) {
                            *sum += weight * f64::from(image.color[index * channels + c]);
                        }
                    }
                    for (c, sum) in sums.iter().enumerate().take(channels) {
                        color[target * channels + c] = clamp(*sum);
                    }
                }
            }
        }
    }
    Image {
        width,
        height,
        channels,
        color,
        alpha,
    }
}

#[cfg(test)]
mod tests {
    //! Check filter shapes and the source's handling of transparency.

    use super::*;

    /// Keep the filters' defining values: one at the center, zero past the support.
    #[test]
    fn filters_have_expected_shapes() {
        assert!((Filter::Lanczos.weight(0.0) - 1.0).abs() < 1e-7);
        assert!(Filter::Lanczos.weight(1.0).abs() < 1e-7);
        assert!((Filter::Mitchell.weight(0.0) - 8.0 / 9.0).abs() < 1e-12);
        assert_eq!(Filter::Mitchell.weight(2.0), 0.0);
    }

    /// Keep a half-transparent color's full strength and make fully transparent pixels black.
    #[test]
    fn alpha_weighting_matches_source() {
        let image = |alpha: u16| Image {
            width: 2,
            height: 2,
            channels: 3,
            color: [65535, 0, 0].repeat(4),
            alpha: Some(vec![alpha; 4]),
        };
        let half = resize(&image(32896), 4, 4, false);
        assert_eq!(&half.color[..3], &[65535, 0, 0]);
        let clear = resize(&image(0), 4, 4, false);
        assert_eq!(&clear.color[..3], &[0, 0, 0]);
    }

    /// Return an image at its current size unchanged.
    #[test]
    fn same_size_is_unchanged() {
        let image = Image {
            width: 3,
            height: 1,
            channels: 1,
            color: vec![1, 2, 3],
            alpha: None,
        };
        assert_eq!(resize(&image, 3, 1, false), image);
    }
}
