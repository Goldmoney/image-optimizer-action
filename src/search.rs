//! Find the smallest encode whose perceptual scores meet the constraints.
//!
//! The constraint set is collapsed into one signed *margin* (≥ 0 ⇔ pass):
//!   min(eff − target, full − floor, k·(butter_max − butter))
//! and we bracket the knob value where the margin crosses zero, using
//! secant (regula falsi) steps when both bracket ends are scored and an
//! adaptive step otherwise. Score(q) is *roughly* monotonic, so the answer is
//! always the smallest file among encodes that were actually scored and passed.

use crate::codecs::LossyCodec;
use crate::meta::Metadata;
use crate::metric::{Reference, Scores};
use crate::pixels::Pixels;
use anyhow::Result;
use std::time::Instant;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Constraints {
    pub target: f64,
    pub full_res_floor: f64,
    pub butteraugli_max: Option<f64>,
}

impl Constraints {
    pub fn margin(&self, s: &Scores, dpr: f32) -> f64 {
        let mut m = s.eff - self.target;
        if dpr > 1.0 {
            m = m.min(s.full - self.full_res_floor);
        }
        if let (Some(max), Some(b)) = (self.butteraugli_max, s.butteraugli) {
            // ~1 butteraugli unit ≈ 10 SSIMULACRA2 points near the operating point.
            m = m.min((max - b) * 10.0);
        }
        m
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Probe {
    pub q: f32,
    pub encode_ms: u128,
    pub score_ms: u128,
    pub bytes: usize,
    pub scores: Scores,
    pub pass: bool,
    /// Set when the encoder (or decoder) failed at this setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct Outcome {
    pub codec: &'static str,
    pub probes: Vec<Probe>,
    /// Index into `probes` + encoded bytes of the winner.
    pub best: Option<(usize, Vec<u8>)>,
    pub millis: u128,
}

impl Outcome {
    /// The first error, when the encoder failed at every setting it tried
    /// (which says nothing about the file itself).
    pub fn all_failed(&self) -> Option<&str> {
        let first = self.probes.first()?.error.as_deref()?;
        self.probes.iter().all(|p| p.error.is_some()).then_some(first)
    }
}

pub fn evaluate(
    codec: &dyn LossyCodec,
    img: &Pixels,
    meta: &Metadata,
    reference: &Reference,
    q: f32,
    full_gate: Option<f64>,
) -> Result<(Vec<u8>, Scores, u128, u128)> {
    let t = Instant::now();
    let data = codec.encode(img, q, meta)?;
    let decoded = Pixels::decode(&data)?.0;
    let encode_ms = t.elapsed().as_millis();
    let t = Instant::now();
    let scores = reference.score(&decoded, full_gate)?;
    Ok((data, scores, encode_ms, t.elapsed().as_millis()))
}

/// Bracket end: (q, margin, bytes).
type End = (f32, f64, usize);

struct State {
    probes: Vec<Probe>,
    best: Option<(usize, Vec<u8>)>,
    lo: Option<End>,
    hi: Option<End>,
    /// Knob values whose verdict is final for the current phase.
    seen: Vec<f32>,
}

/// Granularity of every quality knob (the search stops when the bracket is
/// this narrow).
const STEP: f32 = 1.0;

/// Stop refining once the remaining possible gain is below this fraction.
const MIN_GAIN: f64 = 0.02;

pub fn search(
    codec: &dyn LossyCodec,
    img: &Pixels,
    meta: &Metadata,
    reference: &Reference,
    c: &Constraints,
    max_iters: usize,
) -> Result<Outcome> {
    let t0 = Instant::now();
    let dpr = reference.dpr();
    let mut st = State { probes: Vec::new(), best: None, lo: None, hi: None, seen: Vec::new() };

    // Phase 1: effective-scale constraints only (full-res scoring is ~4× the
    // cost and rarely binding), never computing the full-res score.
    let eff_only = Constraints { full_res_floor: f64::NEG_INFINITY, ..*c };
    run(codec, img, meta, reference, &eff_only, Some(f64::INFINITY), codec.start(), max_iters, &mut st);

    // Phase 2: verify the full-res floor on the winner; if it fails, search
    // upwards with the full constraint set. Phase-1 failures stay failures.
    // Without a floor (CDN quality search) the check can't fail: skip it.
    if dpr > 1.0
        && c.full_res_floor > f64::NEG_INFINITY
        && let Some((i, data)) = &st.best
    {
        // Display-scale scores are known from phase 1: compute only full-res.
        let mut s = st.probes[*i].scores;
        s.full = reference.full_score(&Pixels::decode(data)?.0)?;
        st.probes[*i].scores = s;
        if c.margin(&s, dpr) < 0.0 {
            let start = st.probes[*i].q + STEP;
            st.probes[*i].pass = false;
            st.best = None;
            st.hi = None;
            // Phase-1 passes were judged without the floor: re-probe them if needed.
            st.seen = st.probes.iter().filter(|p| !p.pass).map(|p| p.q).collect();
            run(codec, img, meta, reference, c, Some(c.target), start, max_iters, &mut st);
        }
    }
    Ok(Outcome { codec: codec.name(), probes: st.probes, best: st.best, millis: t0.elapsed().as_millis() })
}

#[allow(clippy::too_many_arguments)]
fn run(
    codec: &dyn LossyCodec,
    img: &Pixels,
    meta: &Metadata,
    reference: &Reference,
    c: &Constraints,
    full_gate: Option<f64>,
    start: f32,
    max_iters: usize,
    st: &mut State,
) {
    let (qmin, qmax) = codec.range();
    let step = STEP;
    let dpr = reference.dpr();
    let snap = |q: f32| ((q / step).round() * step).clamp(qmin, qmax);
    let mut q = snap(start);

    for _ in 0..max_iters {
        if st.seen.contains(&q) {
            break;
        }
        st.seen.push(q);
        // An encoder error at one setting counts as a failed probe, not a failed file.
        let (data, scores, encode_ms, score_ms, m, error) = match evaluate(codec, img, meta, reference, q, full_gate) {
            Ok((d, s, e, t)) => {
                let m = c.margin(&s, dpr);
                (d, s, e, t, m, None)
            }
            Err(e) => {
                eprintln!("  {} q={q}: {e:#}", codec.name());
                (Vec::new(), Scores { eff: f64::NAN, full: f64::NAN, butteraugli: None }, 0, 0, -1.0, Some(format!("{e:#}")))
            }
        };
        let pass = m >= 0.0;
        let bytes = data.len();
        st.probes.push(Probe { q, encode_ms, score_ms, bytes, scores, pass, error });
        if pass {
            if st.best.as_ref().is_none_or(|(_, b)| bytes < b.len()) {
                st.best = Some((st.probes.len() - 1, data));
            }
            if st.hi.is_none_or(|(hq, _, _)| q < hq) {
                st.hi = Some((q, m, bytes));
            }
        } else if st.lo.is_none_or(|(lq, _, _)| q > lq) {
            st.lo = Some((q, m, bytes));
        }

        q = match (st.lo, st.hi) {
            (Some((lq, lm, lb)), Some((hq, hm, hb))) => {
                // Anything between the bracket ends is at best `lb` bytes; stop
                // when that can't beat the current winner by MIN_GAIN.
                if hq - lq <= step || (lb > 0 && (hb as f64 - lb as f64) < MIN_GAIN * hb as f64) {
                    break;
                }
                // Regula falsi, kept away from the ends so the bracket shrinks.
                let t = (-lm / (hm - lm)).clamp(0.15, 0.85) as f32;
                let nq = snap(lq + (hq - lq) * t);
                if nq <= lq || nq >= hq { snap((lq + hq) / 2.0) } else { nq }
            }
            // Only passes so far: go lower. Margin m ≥ 0 points tell us how far.
            (None, Some((hq, hm, _))) => {
                if hq <= qmin {
                    break;
                }
                snap(hq - (hm as f32 * 1.5).clamp(4.0, 30.0))
            }
            // Only failures so far: go higher.
            (Some((lq, lm, _)), None) => {
                if lq >= qmax {
                    break; // even max quality fails
                }
                snap(lq + (-lm as f32 * 1.5).clamp(4.0, 30.0))
            }
            (None, None) => unreachable!(),
        };
    }
}
