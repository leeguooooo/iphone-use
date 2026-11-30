//! Fixed-region visual preconditions for deterministic canvas flows.
use base64::Engine;
use serde::{Deserialize, Serialize};

pub const MAX_REFERENCE_BASE64: usize = 48 * 1024;
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ImageAssertion {
    /// PNG reference of the selected region (base64, at most 48 KiB encoded).
    pub reference_png: String,
    /// Fixed normalized [x,y,width,height], top-left origin; default whole frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<[f64; 4]>,
    /// Minimum similarity, 0.5..1, default 0.98. This is pixel evidence, not a semantic guarantee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_similarity: Option<f64>,
}
impl ImageAssertion {
    pub fn region(&self) -> [f64; 4] {
        self.region.unwrap_or([0.0, 0.0, 1.0, 1.0])
    }
    pub fn threshold(&self) -> f64 {
        self.min_similarity.unwrap_or(0.98)
    }
    pub fn validate(&self) -> Result<(), String> {
        let [x, y, w, h] = self.region();
        if ![x, y, w, h].iter().all(|n| n.is_finite())
            || x < 0.0
            || y < 0.0
            || w <= 0.0
            || h <= 0.0
            || x + w > 1.0 + 1e-9
            || y + h > 1.0 + 1e-9
        {
            return Err(
                "image region must be normalized [x,y,width,height] inside the frame".into(),
            );
        }
        if !self.threshold().is_finite() || !(0.5..=1.0).contains(&self.threshold()) {
            return Err("min_similarity must be 0.5..1".into());
        }
        self.reference_bytes().map(|_| ())
    }
    pub fn reference_bytes(&self) -> Result<Vec<u8>, String> {
        if self.reference_png.is_empty() || self.reference_png.len() > MAX_REFERENCE_BASE64 {
            return Err("reference_png must be base64 PNG, at most 48 KiB encoded".into());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&self.reference_png)
            .map_err(|_| "reference_png is not valid base64".to_string())?;
        if png_dimensions(&bytes, 1_048_576).is_none() {
            return Err("reference_png must be a PNG of at most 1048576 pixels".into());
        }
        Ok(bytes)
    }
}
/// Read dimensions before a decoder can allocate the full raster.
pub fn png_dimensions(bytes: &[u8], max_pixels: u64) -> Option<(u32, u32)> {
    if bytes.len() < 33
        || &bytes[..8] != b"\x89PNG\r\n\x1a\n"
        || &bytes[12..16] != b"IHDR"
        || bytes[8..12] != [0, 0, 0, 13]
    {
        return None;
    }
    let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (w > 0 && h > 0 && w <= 8192 && h <= 8192 && (w as u64) * (h as u64) <= max_pixels)
        .then_some((w, h))
}
