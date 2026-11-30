//! Fresh-frame fixed-region checks; never expose reference/frame pixel data.
use crate::redaction::Image;
use core::image_assertion::ImageAssertion;
use serde_json::{json, Value};

pub struct Prepared {
    reference: Image,
    region: [f64; 4],
    threshold: f64,
}
pub fn prepare(request: &ImageAssertion) -> Result<Prepared, String> {
    request.validate()?;
    let bytes = request.reference_bytes()?;
    let reference =
        crate::redaction::decode_png(&bytes).ok_or("reference_png could not be decoded")?;
    if reference.rgba.chunks_exact(4).any(|pixel| pixel[3] != 255) {
        return Err("reference_png must be opaque".into());
    }
    let samples = sample(&reference, [0, 0, reference.width, reference.height]);
    if variance(&samples) < 1.0 {
        return Err("reference_png has insufficient visual detail for a precondition".into());
    }
    Ok(Prepared {
        reference,
        region: request.region(),
        threshold: request.threshold(),
    })
}
fn luma(p: &[f64; 3]) -> f64 {
    p[0] * 0.299 + p[1] * 0.587 + p[2] * 0.114
}
fn variance(pixels: &[[f64; 3]]) -> f64 {
    let mean = pixels.iter().map(luma).sum::<f64>() / pixels.len() as f64;
    pixels.iter().map(|p| (luma(p) - mean).powi(2)).sum::<f64>() / pixels.len() as f64
}
fn sample(image: &Image, rect: [u32; 4]) -> Vec<[f64; 3]> {
    sample_grid(image, rect, 128.min(rect[2]), 128.min(rect[3]))
}
fn sample_grid(image: &Image, [x, y, w, h]: [u32; 4], nx: u32, ny: u32) -> Vec<[f64; 3]> {
    let mut out = Vec::with_capacity((nx * ny) as usize);
    for gy in 0..ny {
        for gx in 0..nx {
            let px = x + ((gx as f64 + 0.5) * w as f64 / nx as f64).floor() as u32;
            let py = y + ((gy as f64 + 0.5) * h as f64 / ny as f64).floor() as u32;
            let at = ((py * image.width + px) * 4) as usize;
            out.push([
                image.rgba[at] as f64,
                image.rgba[at + 1] as f64,
                image.rgba[at + 2] as f64,
            ]);
        }
    }
    out
}
pub fn compare(prepared: &Prepared, png: &[u8]) -> Result<Value, &'static str> {
    if png.len() > 16 * 1024 * 1024
        || core::image_assertion::png_dimensions(png, 16_777_216).is_none()
    {
        return Err("capture_invalid");
    }
    let image = crate::redaction::decode_png(png).ok_or("capture_decode_failed")?;
    let [x, y, w, h] = prepared.region;
    let x = (x * image.width as f64).floor() as u32;
    let y = (y * image.height as f64).floor() as u32;
    let right = (((prepared.region[0] + w) * image.width as f64).ceil() as u32).min(image.width);
    let bottom = (((prepared.region[1] + h) * image.height as f64).ceil() as u32).min(image.height);
    let rect = [x, y, right.saturating_sub(x), bottom.saturating_sub(y)];
    if rect[2] < 2 || rect[3] < 2 {
        return Err("region_too_small");
    }
    let rw = prepared.reference.width;
    let rh = prepared.reference.height;
    let aspect = (rect[2] as f64 / rect[3] as f64) / (rw as f64 / rh as f64);
    let mut reason = "pixels_differ";
    let score = if (aspect - 1.0).abs() > 0.03 {
        reason = "aspect_ratio_changed";
        0.0
    } else {
        let nx = 128.min(rw).min(rect[2]);
        let ny = 128.min(rh).min(rect[3]);
        let a = sample_grid(&prepared.reference, [0, 0, rw, rh], nx, ny);
        let b = sample_grid(&image, rect, nx, ny);
        let ma = a.iter().map(luma).sum::<f64>() / a.len() as f64;
        let mb = b.iter().map(luma).sum::<f64>() / b.len() as f64;
        let (mut cross, mut va, mut vb, mut difference) = (0.0, 0.0, 0.0, 0.0);
        for (a, b) in a.iter().zip(&b) {
            let da = luma(a) - ma;
            let db = luma(b) - mb;
            cross += da * db;
            va += da * da;
            vb += db * db;
            difference += a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum::<f64>();
        }
        if va < 1e-9 || vb < 1e-9 {
            reason = "region_uniform";
            0.0
        } else {
            (cross / (va * vb).sqrt())
                .clamp(0.0, 1.0)
                .min(1.0 - difference / (a.len() as f64 * 3.0 * 255.0))
        }
    };
    let matched = score >= prepared.threshold;
    Ok(
        json!({"read":true,"source":"fresh_region_image","matched":matched,"similarity":score,
        "min_similarity":prepared.threshold,"checked_region":prepared.region,
        "matched_region":if matched {Some(prepared.region)} else {None},"pixel_region":rect,
        "frame_size":[image.width,image.height],"reason":if matched {"matched"} else {reason}}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    fn menu() -> Image {
        let mut rgba = Vec::new();
        for y in 0..32 {
            for x in 0..32 {
                rgba.extend_from_slice(&[
                    (x * 7) as u8,
                    (y * 5) as u8,
                    if x < 10 && y > 15 { 240 } else { 20 },
                    255,
                ]);
            }
        }
        Image {
            width: 32,
            height: 32,
            rgba,
        }
    }
    #[test]
    fn fixed_landscape_region_matches_normal_menu_and_rejects_visitor_layout_without_pixels_in_result(
    ) {
        let reference = menu();
        let bytes = crate::redaction::encode_png(&reference).unwrap();
        let request = ImageAssertion {
            reference_png: base64::engine::general_purpose::STANDARD.encode(bytes),
            region: Some([0.5, 0.0, 0.5, 1.0]),
            min_similarity: None,
        };
        let prepared = prepare(&request).unwrap();
        let mut frame = Image {
            width: 64,
            height: 32,
            rgba: vec![40; 64 * 32 * 4],
        };
        for y in 0..32usize {
            for x in 0..32usize {
                frame.rgba[(y * 64 + x + 32) * 4..(y * 64 + x + 33) * 4]
                    .copy_from_slice(&reference.rgba[(y * 32 + x) * 4..(y * 32 + x + 1) * 4]);
            }
        }
        let result = compare(&prepared, &crate::redaction::encode_png(&frame).unwrap()).unwrap();
        assert_eq!(result["matched"], true, "{result}");
        assert!(result["similarity"].as_f64().unwrap() > 0.9999);
        assert_eq!(result["matched_region"], json!([0.5, 0.0, 0.5, 1.0]));
        assert_eq!(result["pixel_region"], json!([32, 0, 32, 32]));
        for y in 0..32usize {
            for x in 0..32usize {
                frame.rgba[(y * 64 + x + 32) * 4..(y * 64 + x + 33) * 4]
                    .copy_from_slice(&reference.rgba[(x * 32 + y) * 4..(x * 32 + y + 1) * 4]);
            }
        }
        let result = compare(&prepared, &crate::redaction::encode_png(&frame).unwrap()).unwrap();
        assert_eq!(
            result["matched"], false,
            "visitor layout must not satisfy normal menu: {result}"
        );
        assert!(result["matched_region"].is_null());
        assert!(compare(&prepared, b"corrupt capture").is_err());
        assert!(!result.to_string().contains("base64") && !result.to_string().contains("rgba"));
        let flat = Image {
            width: 32,
            height: 32,
            rgba: vec![255; 32 * 32 * 4],
        };
        let flat_request = ImageAssertion {
            reference_png: base64::engine::general_purpose::STANDARD
                .encode(crate::redaction::encode_png(&flat).unwrap()),
            region: None,
            min_similarity: None,
        };
        assert!(
            prepare(&flat_request).is_err(),
            "a featureless reference cannot protect a next action"
        );
    }
}
