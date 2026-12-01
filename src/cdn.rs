//! Per-asset `quality` for an image CDN that re-encodes on the fly
//! (Shopify/Oxygen: `?quality=N`, WebP, default 86).
//!
//! The CDN's encoder is simulated with libwebp at its defaults (`CdnWebp`,
//! validated against the live CDN). For each committed file we find the
//! lowest quality whose simulated output still scores at least `cdn.target`
//! against the committed file, at the DPR it is viewed at. The CDN serves the
//! committed file itself when that is smaller than its own encode.

use crate::codecs::webp::CdnWebp;
use crate::codecs::LossyCodec;
use crate::config::Settings;
use crate::metric::Reference;
use crate::pixels::Source;
use crate::run::dpr_from_name;
use crate::search::{self, Constraints};
use anyhow::Result;
use std::path::Path;

#[derive(serde::Serialize, Clone, Debug)]
pub struct CdnQuality {
    pub key: String,
    /// Lowest quality reaching the target; None if even the maximum doesn't.
    pub quality: Option<u32>,
    pub bytes: usize,
    pub score: f64,
    pub dpr: f32,
    pub source_bytes: usize,
    /// The committed file is smaller than the CDN's encode, so it is served as is.
    pub passthrough: bool,
}

/// `reference`: score against this file instead of the committed one (e.g.
/// the original upload, to compare delivery strategies).
pub fn quality_for(key: &str, path: &Path, st: &Settings, at: Option<f32>, reference: Option<&Path>) -> Result<CdnQuality> {
    let src = Source::load(path)?;
    let dpr = st.cdn_dpr.unwrap_or_else(|| dpr_from_name(path));
    let reference = match reference {
        Some(r) => {
            let rs = Source::load(r)?;
            Reference::new(&rs.pixels, dpr, false, rs.meta.icc.as_deref())?
        }
        None => Reference::new(&src.pixels, dpr, false, src.meta.icc.as_deref())?,
    };
    let meta = Default::default();
    let (quality, bytes, score) = match at {
        Some(q) => {
            // Only `eff` is reported: skip the full-resolution score.
            let (data, s, _, _) = search::evaluate(&CdnWebp, &src.pixels, &meta, &reference, q, Some(f64::INFINITY))?;
            (Some(q as u32), data.len(), s.eff)
        }
        None => {
            let c = Constraints { target: st.cdn_target, full_res_floor: f64::NEG_INFINITY, butteraugli_max: None };
            let o = search::search(&CdnWebp, &src.pixels, &meta, &reference, &c, 8)?;
            match o.best {
                Some((i, d)) => (Some(o.probes[i].q as u32), d.len(), o.probes[i].scores.eff),
                None => {
                    let top = CdnWebp.range().1;
                    let (d, s, _, _) = search::evaluate(&CdnWebp, &src.pixels, &meta, &reference, top, Some(f64::INFINITY))?;
                    (None, d.len(), s.eff)
                }
            }
        }
    };
    Ok(CdnQuality {
        key: key.to_string(),
        quality,
        bytes,
        score,
        dpr,
        source_bytes: src.data.len(),
        passthrough: src.data.len() <= bytes,
    })
}
