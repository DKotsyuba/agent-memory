//! Compact normalized vectors for the CLI's read-only semantic scan.

use anyhow::{Result, ensure};

/// Per-vector signed-byte coordinates with their reciprocal norm.
pub(crate) struct Quantized {
    pub(crate) values: Vec<i8>,
    pub(crate) inverse_norm: f32,
}

impl Quantized {
    /// Quantize relative to the largest absolute coordinate and normalize the resulting vector.
    pub(crate) fn new(values: &[f32]) -> Result<Self> {
        crate::embedding::validate(values)?;
        let peak = values
            .iter()
            .map(|value| value.abs())
            .fold(0.0_f32, f32::max);
        let values: Vec<i8> = values
            .iter()
            .map(|value| ((*value / peak) * 127.0).round() as i8)
            .collect();
        let squared = values
            .iter()
            .map(|&value| i32::from(value).pow(2))
            .sum::<i32>();
        Ok(Self {
            values,
            inverse_norm: 1.0 / (squared as f32).sqrt(),
        })
    }

    /// Keep a little-endian norm followed by the signed-byte vector.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.values.len() + 4);
        bytes.extend(self.inverse_norm.to_le_bytes());
        bytes.extend(self.values.iter().map(|&value| value as u8));
        bytes
    }
}

/// Read the stored normalized scale and coordinates without allocating a row.
pub(crate) fn layout(bytes: &[u8], dimensions: usize) -> Result<(f32, &[u8])> {
    ensure!(
        (1..=4096).contains(&dimensions) && bytes.len() == dimensions + 4,
        "invalid compact vector dimensions"
    );
    let (norm, row) = bytes.split_at(4);
    let inverse = f32::from_le_bytes(norm.try_into()?);
    ensure!(
        inverse.is_finite() && inverse > 0.0,
        "invalid compact vector norm"
    );
    Ok((inverse, row))
}

/// Wide integer accumulation allows packed dot products to vectorize without relaxing float ordering.
pub(crate) fn dot(a: &[i8], b: &[i8]) -> i32 {
    a.iter()
        .zip(b)
        .map(|(&a, &b)| i32::from(a) * i32::from(b))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-trip compact coordinates with bounded cosine error and signed values.
    #[test]
    fn quantized_signed_cosine() -> Result<()> {
        let a = Quantized::new(&[0.4, -0.6, 0.2, 0.1])?;
        let b = Quantized::new(&[-0.3, 0.5, -0.1, -0.1])?;
        let stored = a.encode();
        let (scale, coords) = layout(&stored, 4)?;
        assert_eq!(
            coords.iter().map(|&c| c as i8).collect::<Vec<_>>(),
            a.values
        );
        let measured = dot(&a.values, &b.values) as f32 * scale * b.inverse_norm;
        let expected = (-0.12_f32 - 0.30 - 0.02 - 0.01) / (0.57_f32.sqrt() * 0.36_f32.sqrt());
        assert!((measured - expected).abs() < 0.01);
        assert!(layout(&stored, 3).is_err());
        Ok(())
    }
}
