//! Reference selection and global placement — docs/PLAN.md §4.4.
//!
//! Turns a pile of pairwise correlations into one timeline. The rules that matter are
//! all refusals: a clip below threshold is never placed, two clips from one camera may
//! never overlap, and a transitive placement is only as trustworthy as the weakest link
//! in its chain. §7.5 makes honest failure the product's core promise, and this is where
//! that promise is actually kept.

use crate::correlate::Correlator;
use crate::drift;
use crate::error::{Error, Result};
use crate::extract::{AnalysisAudio, CachedAudio};
use crate::probe::Probed;
use crate::progress::{CancelToken, Progress, ProgressSink, Stage};
use crate::request::ANALYSIS_RATE;
use crate::result::{Placement, RefusedEvidence, Unsynced, UnsyncedReason, Warning};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// §4.4: a placement disagreeing with `creation_time` by more than this is flagged but
/// kept — correlation beats metadata, because camera clocks are routinely unset.
pub const METADATA_TOLERANCE_SECONDS: f64 = 600.0;

/// A file that probed cleanly, carries audio, and has been extracted.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub probed: Probed,
    pub device: String,
    pub audio: CachedAudio,
}

impl Candidate {
    fn path(&self) -> &Path {
        &self.probed.path
    }
}

/// A transitive match found in pass 2, before it becomes a `Placement`.
struct Transitive {
    offset_seconds: f64,
    psr: f64,
    confidence: f64,
    chain: Vec<String>,
    segments: Vec<crate::correlate::SegmentMatch>,
}

/// Everything placement decided.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub reference: Option<PathBuf>,
    pub placements: Vec<Placement>,
    pub unsynced: Vec<Unsynced>,
}

/// Maps a PSR onto the 0..1 confidence §5 exposes to the UI.
///
/// `1 - min_psr/psr`: zero exactly at the threshold, 0.5 at twice it, asymptotic to one.
/// Anchoring on the threshold rather than an absolute scale means the number keeps its
/// meaning if `MIN_PSR` is retuned — which D-015 says Phase 6 may well do.
#[must_use]
pub fn confidence_from_psr(psr: f64, min_psr: f64) -> f64 {
    if psr <= 0.0 || min_psr <= 0.0 || !psr.is_finite() {
        return 0.0;
    }
    (1.0 - min_psr / psr).clamp(0.0, 1.0)
}

/// D-045: the stricter PSR bar for matches that carry no consistency evidence.
///
/// A clip short enough to correlate as a single whole-clip pass (since D-099, under
/// `MIN_SEGMENTS_FOR_DRIFT × `[`crate::correlate::MIN_SEGMENT_SECONDS`] — or with fewer
/// than [`drift::MIN_SEGMENTS_FOR_DRIFT`] segments for any reason) gives the credibility gate
/// nothing to check: one peak, no segments to agree or disagree. Its PSR is the *only*
/// evidence, so it must clear a higher bar. The factor is multiplicative so §9's
/// `min_psr` knob keeps its meaning: at the default 15 the effective floor is 25.
///
/// Calibration honesty (D-015 stays open): the number comes from the first real corpus,
/// where every observed FALSE placement scored 15.2–19.0 while synthetic TRUE matches
/// score ≫ 25 (the full §8.1 accuracy suites pass unchanged under this factor, which is
/// the regression guard against over-tightening). One service is not a calibration — the
/// factor is provisional and E10's corpus loop refines it — but shipping a floor that
/// refuses every false placement observed so far beats shipping none.
pub const NO_DRIFT_EVIDENCE_PSR_FACTOR: f64 = 5.0 / 3.0;

/// D-049: the *lower* PSR bar for matches whose drift regression vouches for them.
///
/// The second corpus round settled what D-015 left open: on real material the PSR ranges
/// of true and false matches **overlap** — observed true matches at min-segment-PSR
/// 13.3, 13.9, 15.6, 17.6, 19.4, 21.0, 21.9, 25.4, 34.5, 73.1; observed false ones at
/// 15.2, 15.4, 19.0. No threshold on PSR alone can separate them, so PSR stops being the
/// judge where better evidence exists. Every observed false match was killed by the
/// credibility gate (impossible ppm / scattered residuals), and every observed true match
/// carried a physiological clock (−104 … +1.3 ppm, agreeing with PluralEyes' independent
/// measurement to ±2 ppm). What PSR = 15 actually cost was recall: §4.3 scores a clip by
/// its *minimum* segment, so one quiet stretch (banter between songs) dragged a true
/// 23-minute clip to 13.9 and refused it.
///
/// So a match with ≥ 3 segments **and** a credible regression may clear
/// `min_psr × 2/3` (10 at the default): five segments that each found a peak, whose
/// offsets lie on a line only a real clock could draw, are jointly far stronger evidence
/// than any single number. The floor is not zero because one theoretical false mode
/// remains — strongly periodic material could lock sidelobes onto a consistent
/// zero-slope line — and a PSR floor plus the residual limit is what keeps that
/// improbable. The synthetic full tier's `unrelated.wav` (PSR 9.2) still refuses under
/// this factor, which is the standing guard against over-loosening; the corpus loop
/// (E12) watches the periodic-lock mode with real concert material.
pub const CREDIBLE_EVIDENCE_PSR_FACTOR: f64 = 2.0 / 3.0;

/// D-045: is this match good enough to *place*?
///
/// Two ideas, both born from the first real corpus (see D-045):
/// - A match with ≥ 3 segments must have a **credible** drift regression
///   ([`drift::Drift::credible`]): segments that scatter, or imply a physically
///   impossible clock, mean the peaks are not one rigid recording against another —
///   an edited/produced mix used as a reference produced exactly that, at PSR 15.2.
/// - A match with **no** drift evidence (single whole-clip peak or < 3 segments) must
///   clear [`NO_DRIFT_EVIDENCE_PSR_FACTOR`] × `min_psr`, because there is nothing else
///   to catch a lucky sidelobe — a 14 s clip placed an hour from where its metadata put
///   it, at PSR 19.0.
///
/// Which of the two applies is decided by the segment *count*, not by whether the
/// regression happened to succeed: with ≥ 3 segments a `None` from [`drift::measure`] is a
/// failed credibility check, not an absent one, and is refused outright.
///
/// Refusal here lands the clip in `unsynced` as `low_confidence` — which is precisely
/// what it is.
fn admissible(m: &crate::correlate::ClipMatch, clip_samples: usize, min_psr: f64) -> bool {
    match required_psr(m, clip_samples, min_psr) {
        Some(bar) => m.psr >= bar,
        None => false,
    }
}

/// D-104: how far consecutive clips from one camera may run into each other and still count
/// as sequential.
///
/// A camera that splits a long recording writes each file's audio a little past the cut, and
/// the container reports the longer stream. With no slack, 20 ms of tail was "a physical
/// impossibility" and threw out whole chapters of a service. Half a second is far more than a
/// codec tail and far less than two takes that really collide.
pub(crate) const SEQUENTIAL_SLACK_SECONDS: f64 = 0.5;

/// What one clip-against-anchor comparison concluded.
struct Judged {
    m: crate::correlate::ClipMatch,
    /// Samples of the clip the evidence covers: the whole clip, or the overlap (D-103).
    evidence_samples: usize,
    admitted: bool,
}

/// D-103: the shortest overlap worth judging on its own.
///
/// The length above which §4.3 samples a clip at spread-out points instead of tiling it, so
/// an overlap always carries the fullest evidence the engine can ask for. It also keeps a
/// single cut of a produced edit, which is typically shorter, from passing for a recording
/// that merely started early.
const MIN_OVERLAP_SECONDS: f64 = crate::correlate::WHOLE_CLIP_LIMIT_SECONDS;

/// D-103: how far the overlap's own answer may sit from the segment that proposed it. Wide
/// enough for real drift across hours, far too tight for an unrelated peak.
const OVERLAP_AGREEMENT_SECONDS: f64 = 1.0;

/// Matches a clip against an anchor and judges it, allowing for a *partial* overlap.
///
/// §4.3 spreads its segments over the whole clip, which silently assumes the whole clip lies
/// inside the anchor. A camera started before the recorder, or left running after it, breaks
/// that: the segments hanging outside have nothing to match, land anywhere, and the gate
/// reads the scatter as "not a recording". Twenty seconds was enough to lose a whole camera.
///
/// So a refused match gets one more hearing. Its strongest segment proposes an offset; if
/// that offset puts part of the clip outside the anchor, the part *inside* is matched again
/// and judged by [`admissible`] exactly as any clip is. No threshold is different here. Only
/// audio that had nothing to be compared with is left out of the comparison.
fn match_and_judge(
    correlator: &mut Correlator,
    clip: &[f32],
    anchor: &[f32],
    segment_count: usize,
    min_psr: f64,
) -> Option<Judged> {
    let whole = correlator.match_clip(clip, anchor, segment_count)?;
    if admissible(&whole, clip.len(), min_psr) {
        return Some(Judged {
            m: whole,
            evidence_samples: clip.len(),
            admitted: true,
        });
    }
    if let Some((m, evidence_samples)) =
        match_overlap(correlator, &whole, clip, anchor, segment_count)
        && admissible(&m, evidence_samples, min_psr)
    {
        return Some(Judged {
            m,
            evidence_samples,
            admitted: true,
        });
    }
    if let Some(m) = match_consensus(correlator, clip, anchor, min_psr) {
        return Some(Judged {
            m,
            evidence_samples: clip.len(),
            admitted: true,
        });
    }
    Some(Judged {
        m: whole,
        evidence_samples: clip.len(),
        admitted: false,
    })
}

/// D-105: how many points a long clip is read at when five did not settle it.
const CONSENSUS_SEGMENTS: usize = *crate::correlate::SEGMENT_COUNT_RANGE.end();
/// D-105: the fewest points that must agree, and the share of those inside the anchor.
const CONSENSUS_MIN_AGREEING: usize = 8;
const CONSENSUS_MIN_SHARE: f64 = 2.0 / 3.0;
/// D-105: how far from one clock line a point may sit and still agree with it. Microphones
/// across a church hear the same note tens of milliseconds apart, depending on who plays.
const CONSENSUS_TOLERANCE_SECONDS: f64 = 0.05;

/// The last hearing for a long clip: do most points along it describe one clock?
///
/// The regular gate takes the weakest of five points, so one stretch of applause or silence
/// refused a 90-minute camera whose other points agreed to the millisecond. Unrelated audio
/// cannot produce agreement: each point picks its offset freely from the whole anchor, so
/// eight landing within 50 ms of one line is not luck.
///
/// A produced edit *can* agree with itself for long stretches, which is what the refusal of
/// rival groups is for: two dissenting points that agree with each other are a second cut.
fn match_consensus(
    correlator: &mut Correlator,
    clip: &[f32],
    anchor: &[f32],
    min_psr: f64,
) -> Option<crate::correlate::ClipMatch> {
    let seg = crate::correlate::segment_length(clip.len());
    // Overlapping windows would be the same evidence counted twice.
    if clip.len() < CONSENSUS_SEGMENTS * seg || anchor.len() < seg {
        return None;
    }
    let m = correlator.match_clip(clip, anchor, CONSENSUS_SEGMENTS)?;
    let agreed = consensus(&m.segments, anchor.len(), seg)?;

    let mut psrs: Vec<f64> = agreed.iter().map(|s| s.psr).collect();
    psrs.sort_by(f64::total_cmp);
    let psr = psrs[psrs.len() / 2];
    let clock = drift::measure(&agreed, clip.len())?;
    if !clock.credible() || psr < min_psr * CREDIBLE_EVIDENCE_PSR_FACTOR {
        return None;
    }
    // Read the fitted line where five evenly spread points would have had their median.
    let n = agreed.len() as f64;
    let mean_start = agreed.iter().map(|s| s.start_in_clip as f64).sum::<f64>() / n;
    let mean_offset = agreed.iter().map(|s| s.offset_samples).sum::<f64>() / n;
    let middle = (clip.len() - seg) as f64 / 2.0;
    Some(crate::correlate::ClipMatch {
        offset_samples: mean_offset + clock.ppm * 1e-6 * (middle - mean_start),
        psr,
        mad_ms: clock.residual_mad_ms,
        consistent: true,
        segments: agreed,
    })
}

/// The points describing one believable clock, if they are a clear majority and nothing else
/// in the clip argues for a different one.
fn consensus(
    segments: &[crate::correlate::SegmentMatch],
    anchor_len: usize,
    seg: usize,
) -> Option<Vec<crate::correlate::SegmentMatch>> {
    let tolerance = CONSENSUS_TOLERANCE_SECONDS * f64::from(ANALYSIS_RATE);
    let residual = |s: &crate::correlate::SegmentMatch, at: (f64, f64, f64)| -> f64 {
        (s.offset_samples - (at.1 + at.2 * (s.start_in_clip as f64 - at.0))).abs()
    };

    // Every pair of points proposes a clock; the one most points agree with wins.
    let mut best: Option<(usize, f64, (f64, f64, f64))> = None;
    for (i, a) in segments.iter().enumerate() {
        for b in segments.iter().skip(i + 1) {
            let span = b.start_in_clip as f64 - a.start_in_clip as f64;
            if span <= 0.0 {
                continue;
            }
            let slope = (b.offset_samples - a.offset_samples) / span;
            if slope.abs() * 1e6 > drift::MAX_CREDIBLE_DRIFT_PPM {
                continue;
            }
            let line = (a.start_in_clip as f64, a.offset_samples, slope);
            let near = segments.iter().map(|s| residual(s, line));
            let (count, error) = near
                .filter(|r| *r <= tolerance)
                .fold((0usize, 0.0), |(c, e), r| (c + 1, e + r));
            if best.is_none_or(|(c, e, _)| count > c || (count == c && error < e)) {
                best = Some((count, error, line));
            }
        }
    }
    let (_, _, line) = best?;

    let (agreed, dissent): (
        Vec<&crate::correlate::SegmentMatch>,
        Vec<&crate::correlate::SegmentMatch>,
    ) = segments
        .iter()
        .partition(|s| residual(s, line) <= tolerance);
    // A point whose place on the winning clock lies outside the anchor had nothing to match.
    let heard: Vec<_> = dissent
        .into_iter()
        .filter(|s| {
            let at = s.start_in_clip as f64;
            let start = at + line.1 + line.2 * (at - line.0);
            start >= 0.0 && start + seg as f64 <= anchor_len as f64
        })
        .collect();
    let total = agreed.len() + heard.len();
    if agreed.len() < CONSENSUS_MIN_AGREEING
        || (agreed.len() as f64) < CONSENSUS_MIN_SHARE * total as f64
    {
        return None;
    }
    let rival = heard.iter().enumerate().any(|(i, a)| {
        heard.iter().skip(i + 1).any(|b| {
            (a.offset_samples - b.offset_samples).abs() <= tolerance
                && residual(a, line) > 2.0 * tolerance
        })
    });
    (!rival).then(|| agreed.into_iter().copied().collect())
}

/// The part of a clip that lies inside an anchor when the clip sits at `offset` samples, or
/// `None` when that is all of it, or too little to judge.
fn overlap_window(offset: f64, clip_len: usize, anchor_len: usize) -> Option<(usize, usize)> {
    let lo = (-offset).max(0.0).ceil() as usize;
    let hi = (anchor_len as f64 - offset).max(0.0).min(clip_len as f64) as usize;
    let min = (MIN_OVERLAP_SECONDS * f64::from(ANALYSIS_RATE)) as usize;
    (hi.saturating_sub(lo) > min && hi - lo < clip_len).then_some((lo, hi))
}

/// Re-matches only the overlapping part, with the answer expressed for the whole clip.
fn match_overlap(
    correlator: &mut Correlator,
    whole: &crate::correlate::ClipMatch,
    clip: &[f32],
    anchor: &[f32],
    segment_count: usize,
) -> Option<(crate::correlate::ClipMatch, usize)> {
    let proposal = whole
        .segments
        .iter()
        .max_by(|a, b| a.psr.total_cmp(&b.psr))?
        .offset_samples;
    let (lo, hi) = overlap_window(proposal, clip.len(), anchor.len())?;
    let mut m = correlator.match_clip(clip.get(lo..hi)?, anchor, segment_count)?;

    for s in &mut m.segments {
        s.start_in_clip += lo;
        s.offset_samples -= lo as f64;
    }
    m.offset_samples -= lo as f64;
    if (m.offset_samples - proposal).abs() > OVERLAP_AGREEMENT_SECONDS * f64::from(ANALYSIS_RATE) {
        return None;
    }
    // A drifting clock's offset depends on where in the clip it is read. Everything
    // downstream takes it at the middle of the *clip* (D-042), not of the overlap.
    if let Some(d) = drift::measure(&m.segments, hi - lo) {
        let middle_gap = clip.len() as f64 / 2.0 - (lo + hi) as f64 / 2.0;
        m.offset_samples += d.ppm * 1e-6 * middle_gap;
    }
    Some((m, hi - lo))
}

/// The PSR bar [`admissible`] will hold `m` to, or `None` when no PSR can clear it.
///
/// Split out of `admissible` so the refusal path can *report* the bar it applied
/// ([`RefusedEvidence::required_psr`]) instead of leaving the user to infer it. Keeping
/// one function as the sole authority on which bar applies is the point: a second copy of
/// this decision beside the reporting code is exactly how a gate and its explanation drift
/// apart (D-098).
fn required_psr(m: &crate::correlate::ClipMatch, clip_samples: usize, min_psr: f64) -> Option<f64> {
    // Which bar applies is decided by how much evidence *exists*, not by whether reading
    // it happened to succeed. Those are the same question only until they are not: a
    // regression over enough segments can still come back empty (a degenerate fit, a
    // non-finite slope), and routing that to the no-evidence floor would let the strongest
    // possible sign of a bad match — "the segments do not describe a clock at all" — be
    // answered with "then judge it on PSR alone". D-045's whole point is the opposite.
    if m.segments.len() < drift::MIN_SEGMENTS_FOR_DRIFT {
        return Some(min_psr * NO_DRIFT_EVIDENCE_PSR_FACTOR);
    }
    match drift::measure(&m.segments, clip_samples) {
        // D-049: with a credible clock vouching for the segments, PSR is corroboration,
        // not the judge — the bar drops to CREDIBLE_EVIDENCE_PSR_FACTOR × min_psr.
        Some(d) if d.credible() => Some(min_psr * CREDIBLE_EVIDENCE_PSR_FACTOR),
        // An incredible clock is not a high bar, it is a refusal: no PSR readmits what
        // credibility killed.
        Some(_) => None,
        // Enough segments to check, and the check did not come back: a failed credibility
        // test, not an absent one. §7.5 says refuse.
        None => None,
    }
}

/// Records the evidence behind one rejected match, keeping the strongest seen per clip.
///
/// A clip is typically rejected several times — once against the reference in pass 1, then
/// once per anchor in pass 2 — and the strongest of those is the one worth reporting: it
/// is the closest the engine ever came to placing the file, so it is the number that says
/// whether the bar was nearly met or nowhere near.
fn note_rejection(
    rejected: &mut HashMap<PathBuf, RefusedEvidence>,
    path: &Path,
    m: &crate::correlate::ClipMatch,
    clip_samples: usize,
    min_psr: f64,
    offset_seconds: f64,
) {
    let ev = RefusedEvidence {
        psr: m.psr,
        offset_seconds,
        segments: m.segments.len(),
        required_psr: required_psr(m, clip_samples, min_psr),
    };
    rejected
        .entry(path.to_path_buf())
        .and_modify(|best| {
            if ev.psr > best.psr {
                *best = ev;
            }
        })
        .or_insert(ev);
}

/// §4.4 reference selection: longest audio, dedicated audio files preferred on ties,
/// path as the final tiebreaker.
///
/// In the target scenario this lands on the mixer or recorder feed essentially always —
/// it is the one device running for the whole service. The wav/flac preference breaks
/// ties toward the recorder rather than a camera when both ran the full length.
#[must_use]
pub fn select_reference<'a>(
    candidates: &'a [Candidate],
    override_path: Option<&Path>,
) -> Option<&'a Candidate> {
    if let Some(want) = override_path {
        // An explicit choice is honoured even if it is a poor one — advanced mode exists
        // for the cases the heuristic gets wrong.
        if let Some(c) = candidates.iter().find(|c| c.path() == want) {
            return Some(c);
        }
    }
    candidates.iter().max_by(|a, b| {
        a.audio
            .samples
            .cmp(&b.audio.samples)
            .then_with(|| is_dedicated_audio(a).cmp(&is_dedicated_audio(b)))
            // Reversed so the *smallest* path wins, keeping the choice stable and
            // independent of directory iteration order (§3).
            .then_with(|| b.path().cmp(a.path()))
    })
}

fn is_dedicated_audio(c: &Candidate) -> bool {
    c.probed.video.is_none()
}

/// Runs both placement passes and assembles the result.
#[allow(clippy::too_many_lines)]
pub fn place(
    candidates: &[Candidate],
    override_path: Option<&Path>,
    min_psr: f64,
    segment_count: usize,
    fps: f64,
    progress: &dyn ProgressSink,
    cancel: &CancelToken,
) -> Result<Placed> {
    let Some(reference) = select_reference(candidates, override_path) else {
        return Ok(Placed {
            reference: None,
            placements: Vec::new(),
            unsynced: Vec::new(),
        });
    };
    let ref_path = reference.path().to_path_buf();
    let ref_audio = reference.audio.load()?;

    let mut correlator = Correlator::new();
    let mut placements: Vec<Placement> = Vec::new();
    let mut unresolved: Vec<&Candidate> = Vec::new();
    // D-098: the best match each clip was *refused* on, kept so the refusal can say why.
    // Keyed by path because a clip can be rejected once against the reference and again
    // against every anchor in pass 2; the strongest of those is the one worth reporting,
    // since it is the closest the engine ever came to placing the file.
    let mut rejected: HashMap<PathBuf, RefusedEvidence> = HashMap::new();

    // The reference defines the origin, so it is placed at zero by construction.
    placements.push(Placement {
        file: ref_path.clone(),
        device: reference.device.clone(),
        offset_seconds: 0.0,
        confidence: 1.0,
        psr: f64::INFINITY,
        drift_ppm: None,
        projected_end_error_ms: None,
        chain: Vec::new(),
        warnings: Vec::new(),
    });

    // ---- Pass 1: everything against the reference -------------------------------
    let total = candidates.len();
    for (i, candidate) in candidates.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        progress.report(Progress {
            stage: Stage::Correlating,
            completed: i,
            total,
        });
        if candidate.path() == ref_path {
            continue;
        }

        let audio = candidate.audio.load()?;
        match match_and_judge(
            &mut correlator,
            audio.samples(),
            ref_audio.samples(),
            segment_count,
            min_psr,
        ) {
            // D-045: PSR alone is not sufficient evidence — see `admissible`.
            Some(Judged {
                m, admitted: true, ..
            }) => {
                placements.push(build_placement(Resolved {
                    candidate,
                    offset_samples: m.offset_samples,
                    psr: m.psr,
                    confidence: confidence_from_psr(m.psr, min_psr),
                    chain: Vec::new(),
                    segments: &m.segments,
                    clip_samples: audio.len(),
                    fps,
                }));
            }
            other => {
                if let Some(Judged {
                    m,
                    evidence_samples,
                    ..
                }) = other
                {
                    note_rejection(
                        &mut rejected,
                        candidate.path(),
                        &m,
                        evidence_samples,
                        min_psr,
                        m.offset_samples / f64::from(ANALYSIS_RATE),
                    );
                }
                unresolved.push(candidate);
            }
        }
    }

    // ---- Pass 2: transitive, against clips already on the timeline ---------------
    //
    // A camera at the back may share almost nothing with the desk feed but plenty with
    // the camera beside it. §4.4 tries the largest placed clips first and stops early on
    // a strong match, because a longer anchor gives more material to correlate against.
    if !unresolved.is_empty() {
        // P-6: index candidates by path once, so the anchor lookups below are O(1) instead
        // of a `candidates.iter().find()` per (clip, anchor) pair, and the sort's duration
        // comes from this index rather than a linear scan inside the comparator.
        let by_path: HashMap<&Path, &Candidate> =
            candidates.iter().map(|c| (c.path(), c)).collect();
        let duration =
            |path: &Path| -> f64 { by_path.get(path).map_or(0.0, |c| c.probed.duration_seconds) };

        let mut anchors: Vec<(PathBuf, f64, f64, Vec<String>)> = placements
            .iter()
            .map(|p| {
                (
                    p.file.clone(),
                    p.offset_seconds,
                    p.confidence,
                    p.chain.clone(),
                )
            })
            .collect();
        anchors.sort_by(|a, b| {
            duration(&b.0)
                .total_cmp(&duration(&a.0))
                .then_with(|| a.0.cmp(&b.0))
        });

        // P-6/F10: a per-run cache of anchor analysis audio, filled lazily on first use and
        // reused across every unresolved clip — so each distinct anchor's cache file is
        // read at most once here, not re-loaded on every (clip, anchor) pair as before.
        // The reference is deliberately *not* stored in it: it is already resident as
        // `ref_audio` and is reused by reference, so the dominant (and only very-long)
        // stream is never duplicated. Peak resident = reference + anchors actually touched
        // + one in-flight clip; the largest-first order with early-exit usually touches
        // only a few big anchors. See docs/DECISIONS.md D-034 for the memory argument.
        let mut anchor_cache: HashMap<PathBuf, AnalysisAudio> = HashMap::new();

        let still_unresolved: Vec<&Candidate> = unresolved.clone();
        unresolved.clear();

        for candidate in still_unresolved {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let audio = candidate.audio.load()?;
            let mut best: Option<Transitive> = None;

            for (anchor_path, anchor_offset, anchor_confidence, anchor_chain) in &anchors {
                if anchor_path == candidate.path() {
                    continue;
                }
                let anchor_samples: &[f32] = if anchor_path == &ref_path {
                    // The reference is already loaded once (above); reuse it in place.
                    ref_audio.samples()
                } else {
                    use std::collections::hash_map::Entry;
                    match anchor_cache.entry(anchor_path.clone()) {
                        Entry::Occupied(e) => e.into_mut().samples(),
                        Entry::Vacant(e) => {
                            let Some(anchor) = by_path.get(anchor_path.as_path()) else {
                                continue;
                            };
                            e.insert(anchor.audio.load()?).samples()
                        }
                    }
                };
                let Some(Judged {
                    m,
                    evidence_samples,
                    admitted,
                }) = match_and_judge(
                    &mut correlator,
                    audio.samples(),
                    anchor_samples,
                    segment_count,
                    min_psr,
                )
                else {
                    continue;
                };
                // D-045: same gates as pass 1 — an inadmissible anchor match is a
                // non-match; the next anchor may still produce a real one.
                if !admitted {
                    // D-098: still the closest this clip came via this anchor. The offset
                    // is expressed in sequence time (anchor's own offset plus the lag), so
                    // a reported near-miss is comparable with the placements around it.
                    note_rejection(
                        &mut rejected,
                        candidate.path(),
                        &m,
                        evidence_samples,
                        min_psr,
                        anchor_offset + m.offset_samples / f64::from(ANALYSIS_RATE),
                    );
                    continue;
                }

                // §4.4 tries the largest anchors first precisely so the best evidence is
                // seen first; keeping whichever anchor happened to be tried *last* would
                // throw that ordering away and let the faintest witness in the room decide
                // the placement. Strictly-greater, so an exact tie keeps the earlier —
                // i.e. the larger — anchor, which is also what keeps this deterministic.
                if best.as_ref().is_some_and(|b| m.psr <= b.psr) {
                    continue;
                }

                let mut chain = anchor_chain.clone();
                chain.push(anchor_path.to_string_lossy().into_owned());
                // §4.4: "A transitive placement's confidence is the minimum along its
                // chain." Uncertainty accumulates; it never washes out.
                let confidence = confidence_from_psr(m.psr, min_psr).min(*anchor_confidence);
                let offset = anchor_offset + m.offset_samples / f64::from(ANALYSIS_RATE);

                // A strong match cannot be beaten by anything still to come: every anchor
                // already tried scored below the strong bar, and the list only gets smaller
                // from here.
                let strong = m.psr >= min_psr * 4.0;
                best = Some(Transitive {
                    offset_seconds: offset,
                    psr: m.psr,
                    confidence,
                    chain,
                    segments: m.segments.clone(),
                });
                if strong {
                    break; // early exit on a convincing match (§4.4)
                }
            }

            if let Some(t) = best {
                placements.push(build_placement(Resolved {
                    candidate,
                    offset_samples: t.offset_seconds * f64::from(ANALYSIS_RATE),
                    psr: t.psr,
                    confidence: t.confidence,
                    chain: t.chain,
                    segments: &t.segments,
                    clip_samples: audio.len(),
                    fps,
                }));
            } else {
                unresolved.push(candidate);
            }
        }
    }

    // ---- Everything still unmatched is refused, not guessed ----------------------
    let mut unsynced: Vec<Unsynced> = unresolved
        .iter()
        .map(|c| Unsynced {
            file: c.path().to_path_buf(),
            reason: UnsyncedReason::LowConfidence,
            // D-098: whatever the correlator did see, so "low confidence" is a
            // measurement the user can check rather than a verdict they must trust.
            evidence: rejected.get(c.path()).copied(),
        })
        .collect();

    // ---- Same-device overlap (§4.4) ----------------------------------------------
    let evicted = evict_device_overlaps(&mut placements, candidates);
    unsynced.extend(evicted);

    // ---- Metadata sanity check (§4.4) --------------------------------------------
    annotate_metadata_mismatches(&mut placements, candidates, &ref_path);

    Ok(Placed {
        reference: Some(ref_path),
        placements,
        unsynced,
    })
}

/// Everything needed to turn a match into a §5 `Placement`.
struct Resolved<'a> {
    candidate: &'a Candidate,
    offset_samples: f64,
    psr: f64,
    confidence: f64,
    chain: Vec<String>,
    segments: &'a [crate::correlate::SegmentMatch],
    clip_samples: usize,
    fps: f64,
}

fn build_placement(r: Resolved<'_>) -> Placement {
    let Resolved {
        candidate,
        offset_samples,
        psr,
        confidence,
        chain,
        segments,
        clip_samples,
        fps,
    } = r;
    let mut warnings = Vec::new();
    let measured = drift::measure(segments, clip_samples);

    if let Some(d) = measured
        && d.exceeds_half_frame(fps)
    {
        warnings.push(Warning::Drift {
            projected_end_error_ms: d.projected_end_error_ms,
        });
    }
    Placement {
        file: candidate.path().to_path_buf(),
        device: candidate.device.clone(),
        offset_seconds: offset_samples / f64::from(ANALYSIS_RATE),
        confidence,
        psr,
        drift_ppm: measured.map(|d| d.ppm),
        projected_end_error_ms: measured.map(|d| d.projected_end_error_ms),
        chain,
        warnings,
    }
}

/// §4.4: "clips from one device must not overlap in time (cameras record sequentially).
/// An overlap forces the lower-confidence clip to `unsynced`."
///
/// This is a physical impossibility check, and it is one of the few places the engine can
/// *know* it made a mistake rather than merely being unsure.
fn evict_device_overlaps(
    placements: &mut Vec<Placement>,
    candidates: &[Candidate],
) -> Vec<Unsynced> {
    // P-6: one O(1) duration index, so the end-time lookups below are not a linear scan of
    // `candidates` per compared pair.
    let duration: HashMap<&Path, f64> = candidates
        .iter()
        .map(|c| (c.path(), c.probed.duration_seconds))
        .collect();
    let duration_of = |path: &Path| -> f64 { duration.get(path).copied().unwrap_or(0.0) };

    let mut by_device: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, p) in placements.iter().enumerate() {
        by_device.entry(p.device.clone()).or_default().push(i);
    }

    let mut evict: Vec<usize> = Vec::new();
    for indices in by_device.values() {
        let mut sorted = indices.clone();
        // Deterministic order: by offset, then path.
        sorted.sort_by(|a, b| {
            placements[*a]
                .offset_seconds
                .total_cmp(&placements[*b].offset_seconds)
                .then_with(|| placements[*a].file.cmp(&placements[*b].file))
        });

        // D-050: a multitrack recorder dump is exempt. §4.4's rule rests on a physical
        // impossibility — one camera cannot record two overlapping clips — but a folder
        // of per-channel exports (Ch01…Ch16, Tr1/Tr2/TrL_R) breaks the "folder = one
        // device" assumption the other way: THREE or more clips that each cover ≥ 90 %
        // of one another cannot come from one camera either, and are exactly what a
        // multitrack session looks like. Evicting them to a single channel (observed on
        // the 2013 corpus: 9 of 16 board channels thrown away) discards audio the user
        // deliberately exported; keeping them puts each channel on its own lane, which
        // is what a music edit wants. Two full-overlap clips stay under the rule — that
        // shape IS producible by one device family (the Insta360's dual-lens pair), and
        // there the eviction is correct.
        let is_multitrack_dump = sorted.len() >= 3
            && sorted.iter().enumerate().all(|(i, &a)| {
                sorted.iter().skip(i + 1).all(|&b| {
                    let (sa, sb) = (placements[a].offset_seconds, placements[b].offset_seconds);
                    let (ea, eb) = (
                        sa + duration_of(&placements[a].file),
                        sb + duration_of(&placements[b].file),
                    );
                    let overlap = ea.min(eb) - sa.max(sb);
                    let shorter = (ea - sa).min(eb - sb);
                    shorter > 0.0 && overlap >= 0.9 * shorter
                })
            });
        if is_multitrack_dump {
            continue;
        }

        // A sweep against the last *surviving* clip, not a walk over neighbouring pairs.
        // The distinction is load-bearing: one long clip can swallow several later ones,
        // and comparing only neighbours stops looking the moment the clip in the middle is
        // evicted — leaving the camera recording two clips at once, which is the exact
        // impossibility this check exists to catch.
        let mut held: Option<usize> = None;
        for &next in &sorted {
            let Some(current) = held else {
                held = Some(next);
                continue;
            };
            let end = placements[current].offset_seconds + duration_of(&placements[current].file);
            if end <= placements[next].offset_seconds + SEQUENTIAL_SLACK_SECONDS {
                held = Some(next);
                continue;
            }
            // Drop the one we believe less. Ties break on path so the outcome does
            // not depend on iteration order.
            let loser = if placements[current].confidence < placements[next].confidence {
                current
            } else if placements[next].confidence < placements[current].confidence {
                next
            } else if placements[current].file > placements[next].file {
                current
            } else {
                next
            };
            evict.push(loser);
            // Whichever survives defines the occupied span the rest are measured against.
            if loser == current {
                held = Some(next);
            }
        }
    }

    evict.sort_unstable();
    evict.dedup();
    let mut out = Vec::new();
    for i in evict.into_iter().rev() {
        let p = placements.remove(i);
        // No `evidence`: this clip cleared the gate and was placed. It is here because
        // another clip from the same device occupied the same time, which is a fact about
        // the pair, not a measurement that refused this file.
        out.push(Unsynced::new(p.file, UnsyncedReason::DeviceOverlap));
    }
    out
}

/// §4.4's metadata sanity check. The placement is kept; only a warning is attached.
fn annotate_metadata_mismatches(
    placements: &mut [Placement],
    candidates: &[Candidate],
    ref_path: &Path,
) {
    let Some(ref_time) = candidates
        .iter()
        .find(|c| c.path() == ref_path)
        .and_then(|c| c.probed.creation_time())
        .and_then(parse_iso8601_epoch)
    else {
        return;
    };

    for p in placements.iter_mut() {
        if p.file == ref_path {
            continue;
        }
        let Some(clip_time) = candidates
            .iter()
            .find(|c| c.path() == p.file)
            .and_then(|c| c.probed.creation_time())
            .and_then(parse_iso8601_epoch)
        else {
            continue;
        };
        let expected = clip_time - ref_time;
        let delta = p.offset_seconds - expected;
        if delta.abs() > METADATA_TOLERANCE_SECONDS {
            p.warnings.push(Warning::MetadataMismatch {
                delta_seconds: delta,
            });
        }
    }
}

/// Parses `2026-07-27T10:00:00.000000Z` to Unix seconds.
///
/// Hand-rolled rather than adding `chrono` for one field: this is the only date in the
/// engine, it is only ever used for a ±10-minute sanity check, and a desktop app is
/// better off with one fewer dependency tree. Uses Howard Hinnant's days-from-civil
/// algorithm, which is exact for the proleptic Gregorian calendar.
#[must_use]
pub fn parse_iso8601_epoch(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> { s.get(from..to)?.parse().ok() };

    let year = num(0, 4)?;
    let month = num(5, 7)?;
    let day = num(8, 10)?;
    let hour = num(11, 13)?;
    let minute = num(14, 16)?;
    let second = num(17, 19)?;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }

    // Fractional seconds, when present. Ignored beyond parsing: a ±10-minute check has
    // no use for microseconds.
    let fraction = if bytes.get(19) == Some(&b'.') {
        let digits: String = s[20..].chars().take_while(char::is_ascii_digit).collect();
        format!("0.{digits}").parse::<f64>().unwrap_or(0.0)
    } else {
        0.0
    };

    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3600 + minute * 60 + second) as f64 + fraction)
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{AudioStream, VideoStream};
    use crate::rational::Rational;
    use std::collections::BTreeMap;

    fn candidate(path: &str, device: &str, seconds: f64, video: bool) -> Candidate {
        let samples = (seconds * f64::from(ANALYSIS_RATE)) as usize;
        Candidate {
            probed: Probed {
                path: PathBuf::from(path),
                duration_seconds: seconds,
                format_name: "test".into(),
                audio: Some(AudioStream {
                    codec: "pcm".into(),
                    sample_rate: 48_000,
                    channels: 1,
                }),
                video: video.then(|| VideoStream {
                    codec: "h264".into(),
                    width: 1920,
                    height: 1080,
                    fps: Rational::new(25, 1),
                }),
                tags: BTreeMap::new(),
            },
            device: device.into(),
            audio: CachedAudio {
                source: PathBuf::from(path),
                cache_path: PathBuf::from(path),
                samples,
            },
        }
    }

    #[test]
    fn the_reference_is_the_longest_file() {
        let c = vec![
            candidate("/a.mp4", "cam", 100.0, true),
            candidate("/b.wav", "rec", 300.0, false),
            candidate("/c.mp4", "cam2", 200.0, true),
        ];
        assert_eq!(
            select_reference(&c, None).unwrap().path(),
            Path::new("/b.wav")
        );
    }

    #[test]
    fn ties_prefer_a_dedicated_audio_file() {
        // The mixer feed and a camera both ran the whole service; §4.4 wants the feed.
        let c = vec![
            candidate("/cam.mp4", "cam", 300.0, true),
            candidate("/rec.wav", "rec", 300.0, false),
        ];
        assert_eq!(
            select_reference(&c, None).unwrap().path(),
            Path::new("/rec.wav")
        );
    }

    #[test]
    fn ties_fall_back_to_path_order_deterministically() {
        let c = vec![
            candidate("/z.wav", "a", 300.0, false),
            candidate("/a.wav", "b", 300.0, false),
        ];
        assert_eq!(
            select_reference(&c, None).unwrap().path(),
            Path::new("/a.wav")
        );
        // Reversed input must not change the answer.
        let reversed: Vec<Candidate> = c.into_iter().rev().collect();
        assert_eq!(
            select_reference(&reversed, None).unwrap().path(),
            Path::new("/a.wav")
        );
    }

    #[test]
    fn an_override_wins_even_over_a_better_candidate() {
        let c = vec![
            candidate("/long.wav", "rec", 300.0, false),
            candidate("/short.mp4", "cam", 10.0, true),
        ];
        let chosen = select_reference(&c, Some(Path::new("/short.mp4"))).unwrap();
        assert_eq!(chosen.path(), Path::new("/short.mp4"));
    }

    #[test]
    fn an_override_naming_an_absent_file_falls_back_to_the_heuristic() {
        let c = vec![candidate("/a.wav", "rec", 50.0, false)];
        let chosen = select_reference(&c, Some(Path::new("/missing.wav"))).unwrap();
        assert_eq!(chosen.path(), Path::new("/a.wav"));
    }

    #[test]
    fn confidence_is_anchored_on_the_threshold() {
        assert_eq!(confidence_from_psr(15.0, 15.0), 0.0);
        assert!((confidence_from_psr(30.0, 15.0) - 0.5).abs() < 1e-9);
        assert!(confidence_from_psr(500.0, 15.0) > 0.95);
        // Below threshold clamps rather than going negative.
        assert_eq!(confidence_from_psr(5.0, 15.0), 0.0);
        assert_eq!(confidence_from_psr(f64::NAN, 15.0), 0.0);
        assert_eq!(confidence_from_psr(-1.0, 15.0), 0.0);
    }

    fn clip_match(psr: f64, segments: &[(usize, f64)]) -> crate::correlate::ClipMatch {
        crate::correlate::ClipMatch {
            offset_samples: 100.0,
            psr,
            segments: segments
                .iter()
                .map(|(start, off)| crate::correlate::SegmentMatch {
                    start_in_clip: *start,
                    offset_samples: *off,
                    psr,
                })
                .collect(),
            mad_ms: 0.0,
            consistent: true,
        }
    }

    #[test]
    fn a_nan_score_is_refused_rather_than_slipping_through_the_gate() {
        // Every comparison in `admissible` is written so that NaN *fails* it. That is not
        // an accident of style: flip `psr >= min` to `!(psr < min)` and a NaN score becomes
        // an admitted one — a clip placed on no evidence whatsoever, which is precisely the
        // silent wrongness §7.5 exists to refuse. Pinned on both arms of the D-045 gate.
        let long = clip_match(f64::NAN, &[(0, 0.0), (1_000, 0.0), (2_000, 0.0)]);
        assert!(!admissible(&long, 3_000, 15.0), "≥3 segments, NaN psr");
        let short = clip_match(f64::NAN, &[(0, 0.0)]);
        assert!(!admissible(&short, 3_000, 15.0), "single segment, NaN psr");
    }

    #[test]
    fn a_regression_that_cannot_be_read_is_a_refusal_not_a_free_pass() {
        // Three segments is enough evidence to *check*, so a check that comes back empty
        // is a failed credibility test — the strongest possible sign that these peaks do
        // not describe one rigid recording against another. Routing it to the no-evidence
        // floor would answer "these segments are not a clock at all" with "then judge it on
        // PSR alone", which is the opposite of what D-045 is for.
        //
        // Both ways `drift::measure` can decline on a long-enough match:
        let non_finite = clip_match(1_000.0, &[(0, 0.0), (1_000, f64::NAN), (2_000, 0.0)]);
        assert!(drift::measure(&non_finite.segments, 3_000).is_none());
        assert!(
            !admissible(&non_finite, 3_000, 15.0),
            "a non-finite regression must refuse, however high the PSR"
        );

        let no_lever_arm = clip_match(1_000.0, &[(500, 0.0), (500, 5.0), (500, -5.0)]);
        assert!(drift::measure(&no_lever_arm.segments, 3_000).is_none());
        assert!(
            !admissible(&no_lever_arm, 3_000, 15.0),
            "a degenerate fit must refuse too"
        );

        // The genuinely short clip is untouched: it keeps the no-evidence floor.
        let short = clip_match(15.0 * NO_DRIFT_EVIDENCE_PSR_FACTOR, &[(0, 0.0)]);
        assert!(admissible(&short, 3_000, 15.0));
    }

    #[test]
    fn a_credible_clock_lowers_the_bar_and_an_incredible_one_never_does() {
        // D-049, pinned with the second corpus round's own numbers. A true 23-minute
        // clip scored min-segment-PSR 13.9 with a −31 ppm clock and was refused at the
        // flat bar of 15; the observed FALSE matches (15.2–19.0) all carried impossible
        // clocks. Evidence-graded admission: credible drift + psr ≥ min_psr × 2/3.
        let clip = 1_380 * crate::request::ANALYSIS_RATE as usize; // ~23 min
        let slope = -31e-6;
        let on_a_line: Vec<(usize, f64)> = (0..5)
            .map(|i| {
                let start = i * clip / 5;
                (start, slope * start as f64)
            })
            .collect();

        // The Tobias case: PSR 13.9, physiological −31 ppm → now admitted.
        let true_match = clip_match(13.9, &on_a_line);
        assert!(
            admissible(&true_match, clip, 15.0),
            "a credible clock at psr 13.9 must clear the 2/3 bar (10)"
        );

        // Below the credible-evidence floor: refused even with a perfect clock — the
        // periodic-lock guard. (The full tier's unrelated.wav at 9.2 sits here.)
        let too_weak = clip_match(15.0 * CREDIBLE_EVIDENCE_PSR_FACTOR - 0.01, &on_a_line);
        assert!(
            !admissible(&too_weak, clip, 15.0),
            "the floor holds even when the line is perfect"
        );

        // The corpus's false shape: strong-enough PSR, impossible clock → refused. The
        // lowered bar must never readmit what credibility killed.
        let scattered: Vec<(usize, f64)> =
            [(0usize, -68.0), (1, 33.0), (2, -95.0), (3, 8.0), (4, -12.0)]
                .iter()
                .map(|(i, off_s)| {
                    (
                        i * clip / 5,
                        off_s * f64::from(crate::request::ANALYSIS_RATE),
                    )
                })
                .collect();
        let false_match = clip_match(19.0, &scattered);
        assert!(
            !admissible(&false_match, clip, 15.0),
            "an impossible clock refuses regardless of PSR"
        );

        // And the flat old bar no longer gates a credible match between 10 and 15,
        // but DOES still bind through the user's knob: raise min_psr and the 2/3
        // floor rises with it (§9 semantics preserved).
        assert!(!admissible(&true_match, clip, 21.0), "13.9 < 21×2/3 = 14");
    }

    #[test]
    fn the_d045_gates_admit_exactly_at_their_limits() {
        // D-045's two bounds are inclusive by construction (`<=`), and the no-evidence
        // floor is a `>=`. A clip sitting exactly on a limit is admitted, not refused —
        // worth pinning because "at the limit" is where a later re-tuning is most likely
        // to change behaviour without anyone noticing.
        let min_psr = 15.0;
        let floor = min_psr * NO_DRIFT_EVIDENCE_PSR_FACTOR;

        // Single segment, PSR exactly on the no-evidence floor.
        assert!(admissible(&clip_match(floor, &[(0, 0.0)]), 3_000, min_psr));
        // A hair under is refused; f64 makes that boundary exact.
        let under = f64::from_bits(floor.to_bits() - 1);
        assert!(!admissible(&clip_match(under, &[(0, 0.0)]), 3_000, min_psr));

        // Three segments on a line of exactly MAX_CREDIBLE_DRIFT_PPM, zero residual.
        let slope = drift::MAX_CREDIBLE_DRIFT_PPM * 1e-6;
        let on_the_ppm_limit: Vec<(usize, f64)> = (0..3)
            .map(|i| (i * 100_000, slope * (i * 100_000) as f64))
            .collect();
        let m = clip_match(min_psr, &on_the_ppm_limit);
        let d = drift::measure(&m.segments, 300_000).unwrap();
        assert!(
            (d.ppm - drift::MAX_CREDIBLE_DRIFT_PPM).abs() < 1e-6,
            "fixture should sit on the limit, measured {} ppm",
            d.ppm
        );
        assert!(admissible(&m, 300_000, min_psr), "exactly at the ppm limit");

        // ...and with ≥3 segments the *ordinary* min_psr applies, not the stricter floor.
        assert!(
            min_psr < floor,
            "the two bars must differ for this to prove anything"
        );
    }

    fn placement(file: &str, device: &str, offset: f64, confidence: f64) -> Placement {
        Placement {
            file: PathBuf::from(file),
            device: device.into(),
            offset_seconds: offset,
            confidence,
            psr: 50.0,
            drift_ppm: None,
            projected_end_error_ms: None,
            chain: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn overlapping_clips_from_one_device_evict_the_weaker() {
        // A camera cannot record two clips at once; one of these is wrong.
        let candidates = vec![
            candidate("/a.mp4", "cam", 60.0, true),
            candidate("/b.mp4", "cam", 60.0, true),
        ];
        let mut placements = vec![
            placement("/a.mp4", "cam", 0.0, 0.9),
            placement("/b.mp4", "cam", 30.0, 0.4), // starts before /a ends
        ];
        let evicted = evict_device_overlaps(&mut placements, &candidates);
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].file, PathBuf::from("/b.mp4"));
        assert_eq!(evicted[0].reason, UnsyncedReason::DeviceOverlap);
        assert_eq!(placements.len(), 1);
    }

    /// Fifteen points a minute apart, at the given offsets in seconds.
    fn points(offsets: [f64; 15]) -> Vec<crate::correlate::SegmentMatch> {
        offsets
            .iter()
            .enumerate()
            .map(|(i, o)| crate::correlate::SegmentMatch {
                start_in_clip: i * 60 * ANALYSIS_RATE as usize,
                offset_samples: o * f64::from(ANALYSIS_RATE),
                psr: 14.0,
            })
            .collect()
    }

    fn agreeing(offsets: [f64; 15]) -> Option<usize> {
        let rate = ANALYSIS_RATE as usize;
        consensus(&points(offsets), 5_000 * rate, 20 * rate).map(|a| a.len())
    }

    #[test]
    fn a_clear_majority_outvotes_stray_points_but_not_a_second_cut() {
        let mut o = [250.0; 15];
        assert_eq!(agreeing(o), Some(15));
        // Applause, silence and a door: three strays that agree with nobody.
        (o[2], o[7], o[11]) = (1_900.0, -700.0, 3_100.0);
        assert_eq!(agreeing(o), Some(12));
        // Two of them now agree with each other, which is what a cut looks like.
        o[7] = 1_900.0;
        assert_eq!(agreeing(o), None);
    }

    #[test]
    fn points_outside_the_anchor_do_not_count_against_the_majority() {
        // The clip starts 200 s before the anchor: its first four points heard nothing.
        let mut o = [-200.0; 15];
        (o[0], o[1], o[2], o[3]) = (900.0, 2_000.0, 31.0, 1_200.0);
        assert_eq!(agreeing(o), Some(11));
    }

    #[test]
    fn scattered_points_never_reach_a_majority() {
        let o = std::array::from_fn(|i| ((i * 7_919) % 4_001) as f64);
        assert_eq!(agreeing(o), None);
    }

    #[test]
    fn chapters_whose_tails_run_into_each_other_are_all_kept() {
        let names = ["/GX01.mp4", "/GX02.mp4", "/GX03.mp4"];
        let candidates: Vec<_> = names
            .iter()
            .map(|n| candidate(n, "cam", 200.02, true))
            .collect();
        let mut placements = vec![
            placement(names[0], "cam", 50.0, 0.7),
            placement(names[1], "cam", 250.0, 0.8),
            placement(names[2], "cam", 450.0, 0.9),
        ];
        assert!(evict_device_overlaps(&mut placements, &candidates).is_empty());
        assert_eq!(placements.len(), 3);
    }

    #[test]
    fn clips_from_different_devices_may_overlap_freely() {
        // Two cameras filming the same moment is the entire point of the product.
        let candidates = vec![
            candidate("/a.mp4", "cam-1", 60.0, true),
            candidate("/b.mp4", "cam-2", 60.0, true),
        ];
        let mut placements = vec![
            placement("/a.mp4", "cam-1", 0.0, 0.9),
            placement("/b.mp4", "cam-2", 0.0, 0.9),
        ];
        assert!(evict_device_overlaps(&mut placements, &candidates).is_empty());
        assert_eq!(placements.len(), 2);
    }

    #[test]
    fn sequential_clips_from_one_device_are_fine() {
        let candidates = vec![
            candidate("/a.mp4", "cam", 30.0, true),
            candidate("/b.mp4", "cam", 30.0, true),
        ];
        let mut placements = vec![
            placement("/a.mp4", "cam", 0.0, 0.9),
            placement("/b.mp4", "cam", 30.0, 0.9), // starts exactly as /a ends
        ];
        assert!(evict_device_overlaps(&mut placements, &candidates).is_empty());
    }

    #[test]
    fn one_long_clip_evicts_every_later_clip_it_swallows() {
        // §4.4's same-device rule is about *physical* impossibility, so it has to hold
        // between every pair, not just between neighbours in offset order. A 120 s clip
        // that swallows two shorter ones is the shape that exposes the difference: once
        // the middle clip is evicted, a neighbour-only scan never compares the long clip
        // against the third, and the camera ends up recording two clips at once.
        let candidates = vec![
            candidate("/long.mp4", "cam", 120.0, true),
            candidate("/mid.mp4", "cam", 5.0, true),
            candidate("/late.mp4", "cam", 5.0, true),
        ];
        let mut placements = vec![
            placement("/long.mp4", "cam", 0.0, 0.9),
            placement("/mid.mp4", "cam", 10.0, 0.4),
            placement("/late.mp4", "cam", 30.0, 0.4),
        ];
        let evicted = evict_device_overlaps(&mut placements, &candidates);
        let mut gone: Vec<&str> = evicted
            .iter()
            .filter_map(|u| u.file.to_str())
            .collect::<Vec<_>>();
        gone.sort_unstable();
        assert_eq!(
            gone,
            vec!["/late.mp4", "/mid.mp4"],
            "both clips inside /long.mp4's span must go"
        );
        assert_eq!(placements.len(), 1);
        assert_eq!(placements[0].file, PathBuf::from("/long.mp4"));
    }

    #[test]
    fn a_multitrack_dump_keeps_every_channel() {
        // D-050: ≥3 clips in one folder-device that each cover ≥90 % of one another
        // cannot come from one camera — they are a recorder's per-channel exports
        // (the 2013 corpus lost 9 of 16 board channels to the old rule). Keep them all.
        let candidates: Vec<Candidate> = (1..=4)
            .map(|i| candidate(&format!("/Ch{i:02}.wav"), "lyd", 3600.0, false))
            .collect();
        let mut placements: Vec<Placement> = (1..=4)
            .map(|i| placement(&format!("/Ch{i:02}.wav"), "lyd", (i as f64) * 0.3, 0.8))
            .collect();
        let evicted = evict_device_overlaps(&mut placements, &candidates);
        assert!(evicted.is_empty(), "channels must all survive: {evicted:?}");
        assert_eq!(placements.len(), 4);
    }

    #[test]
    fn a_dual_lens_pair_is_still_evicted_and_partial_overlaps_still_enforce() {
        // Two full-overlap clips ARE producible by one device family (Insta360 _00/_10),
        // so the 2-clique keeps the old rule…
        let candidates = vec![
            candidate("/VID_00.insv", "360", 1740.0, true),
            candidate("/VID_10.insv", "360", 1740.0, true),
        ];
        let mut placements = vec![
            placement("/VID_00.insv", "360", 100.0, 0.9),
            placement("/VID_10.insv", "360", 100.0, 0.4),
        ];
        let evicted = evict_device_overlaps(&mut placements, &candidates);
        assert_eq!(evicted.len(), 1, "the dual-lens twin still evicts");

        // …and three clips that overlap only PARTIALLY (not ≥90 % mutually) are a real
        // same-camera impossibility, not a multitrack dump — the sweep still runs.
        let candidates = vec![
            candidate("/a.mp4", "cam", 100.0, true),
            candidate("/b.mp4", "cam", 100.0, true),
            candidate("/c.mp4", "cam", 100.0, true),
        ];
        let mut placements = vec![
            placement("/a.mp4", "cam", 0.0, 0.9),
            placement("/b.mp4", "cam", 60.0, 0.5),
            placement("/c.mp4", "cam", 120.0, 0.5),
        ];
        let evicted = evict_device_overlaps(&mut placements, &candidates);
        assert!(
            !evicted.is_empty(),
            "chained partial overlaps must still enforce §4.4"
        );
    }

    #[test]
    fn eviction_keeps_scanning_from_the_surviving_clip() {
        // The mirror case: when the *earlier* clip is the one evicted, the later clip
        // becomes the span everything after it is compared against. Here /weak is long
        // but unconvincing, /strong sits inside it and wins, and /third overlaps
        // /strong — so /third must go too, and /weak must not resurrect as the yardstick.
        let candidates = vec![
            candidate("/weak.mp4", "cam", 200.0, true),
            candidate("/strong.mp4", "cam", 60.0, true),
            candidate("/third.mp4", "cam", 60.0, true),
        ];
        let mut placements = vec![
            placement("/weak.mp4", "cam", 0.0, 0.2),
            placement("/strong.mp4", "cam", 10.0, 0.95),
            placement("/third.mp4", "cam", 40.0, 0.5),
        ];
        let evicted = evict_device_overlaps(&mut placements, &candidates);
        assert_eq!(placements.len(), 1);
        assert_eq!(placements[0].file, PathBuf::from("/strong.mp4"));
        assert_eq!(evicted.len(), 2);
    }

    #[test]
    fn overlap_eviction_is_deterministic_when_confidence_ties() {
        let candidates = vec![
            candidate("/a.mp4", "cam", 60.0, true),
            candidate("/b.mp4", "cam", 60.0, true),
        ];
        let run = || {
            let mut p = vec![
                placement("/a.mp4", "cam", 0.0, 0.7),
                placement("/b.mp4", "cam", 10.0, 0.7),
            ];
            let e = evict_device_overlaps(&mut p, &candidates);
            e[0].file.clone()
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn metadata_disagreement_warns_but_keeps_the_placement() {
        // Correlation beats metadata: an unset camera clock must not veto a good sync.
        let mut a = candidate("/ref.wav", "rec", 300.0, false);
        a.probed
            .tags
            .insert("creation_time".into(), "2026-07-27T10:00:00.000000Z".into());
        let mut b = candidate("/cam.mp4", "cam", 100.0, true);
        b.probed
            .tags
            .insert("creation_time".into(), "2026-07-27T13:00:00.000000Z".into());
        let candidates = vec![a, b];

        // Metadata says +3 h; correlation says +5 s.
        let mut placements = vec![
            placement("/ref.wav", "rec", 0.0, 1.0),
            placement("/cam.mp4", "cam", 5.0, 0.9),
        ];
        annotate_metadata_mismatches(&mut placements, &candidates, Path::new("/ref.wav"));

        assert_eq!(placements.len(), 2, "placement must be kept");
        assert!(matches!(
            placements[1].warnings.first(),
            Some(Warning::MetadataMismatch { .. })
        ));
    }

    #[test]
    fn metadata_agreement_produces_no_warning() {
        let mut a = candidate("/ref.wav", "rec", 300.0, false);
        a.probed
            .tags
            .insert("creation_time".into(), "2026-07-27T10:00:00Z".into());
        let mut b = candidate("/cam.mp4", "cam", 100.0, true);
        b.probed
            .tags
            .insert("creation_time".into(), "2026-07-27T10:01:00Z".into());
        let candidates = vec![a, b];

        let mut placements = vec![
            placement("/ref.wav", "rec", 0.0, 1.0),
            placement("/cam.mp4", "cam", 60.0, 0.9),
        ];
        annotate_metadata_mismatches(&mut placements, &candidates, Path::new("/ref.wav"));
        assert!(placements[1].warnings.is_empty());
    }

    #[test]
    fn missing_metadata_is_simply_not_checked() {
        let candidates = vec![
            candidate("/ref.wav", "rec", 300.0, false),
            candidate("/cam.mp4", "cam", 100.0, true),
        ];
        let mut placements = vec![
            placement("/ref.wav", "rec", 0.0, 1.0),
            placement("/cam.mp4", "cam", 9999.0, 0.9),
        ];
        annotate_metadata_mismatches(&mut placements, &candidates, Path::new("/ref.wav"));
        assert!(placements[1].warnings.is_empty());
    }

    /// Deterministic broadband noise, the same generator `correlate`'s tests use.
    fn noise(n: usize, seed: u64) -> Vec<f32> {
        let mut s = seed | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0
            })
            .collect()
    }

    /// A candidate whose analysis audio really is on disk, so `place()` runs unmodified.
    ///
    /// The cache format is raw `f32le` (see `extract::CachedAudio::load`), which is all
    /// `place` ever reads — no ffmpeg and no media file is involved.
    fn cached_candidate(
        dir: &Path,
        name: &str,
        device: &str,
        samples: &[f32],
        video: bool,
    ) -> Candidate {
        let cache_path = dir.join(format!("{name}.f32"));
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&cache_path, &bytes).unwrap();
        let source = PathBuf::from(format!("/media/{name}"));
        let mut c = candidate(
            &source.to_string_lossy(),
            device,
            samples.len() as f64 / f64::from(ANALYSIS_RATE),
            video,
        );
        c.audio = CachedAudio {
            source,
            cache_path,
            samples: samples.len(),
        };
        c
    }

    #[test]
    fn pass_two_keeps_the_strongest_anchor_not_the_last_one_tried() {
        // §4.4 orders pass 2 "largest placed clips first, early exit on strong PSR" — an
        // ordering that only means anything if a later, weaker anchor cannot displace an
        // earlier, stronger one.
        //
        // The shoot: a recorder R; two cameras A1 and A2 that each hear R plus a second
        // room Q; and a clip X recorded in room Q alone. X shares nothing with R (so pass 1
        // refuses it) but is present in both cameras — cleanly in A1, faintly in A2. A1 is
        // also the longer camera, so pass 2 reaches it first. Both anchor matches clear the
        // gate and neither is "strong", so pass 2 genuinely has to choose between them.
        let dir = std::env::temp_dir()
            .join("sundaysync-place")
            .join("pass2-strongest-anchor");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let rate = ANALYSIS_RATE as usize;
        let r = noise(30 * rate, 1);
        let q = noise(30 * rate, 2);
        let mix = |a: &[f32], b: &[f32], g: f32| -> Vec<f32> {
            a.iter()
                .zip(b.iter())
                .map(|(x, y)| x * g + y * (1.0 - g))
                .collect()
        };
        // A1: 20 s, 70 % recorder / 30 % room Q, starting 2 s into the service.
        let a1 = mix(&r[2 * rate..22 * rate], &q[0..20 * rate], 0.70);
        // A2: 15 s, only 20 % room Q, starting 5 s in — a fainter witness to X.
        let a2 = mix(&r[5 * rate..20 * rate], &q[3 * rate..18 * rate], 0.80);
        // X: 8 s of room Q alone. Truth: 6 s into A1 (⇒ 8 s), 3 s into A2 (⇒ 8 s).
        let x = q[6 * rate..14 * rate].to_vec();

        let candidates = vec![
            cached_candidate(&dir, "rec.wav", "rec", &r, false),
            cached_candidate(&dir, "a1.mp4", "cam-a", &a1, true),
            cached_candidate(&dir, "a2.mp4", "cam-b", &a2, true),
            cached_candidate(&dir, "x.mp4", "cam-c", &x, true),
        ];

        // Chosen so both anchor matches are admissible (≥ min_psr × 5/3) and neither is
        // "strong" (≥ min_psr × 4) — the only window in which the choice is exercised.
        let min_psr = 38.0;
        let mut c = Correlator::new();
        let via_a1 = c
            .match_clip(&x, &a1, crate::correlate::SEGMENT_COUNT)
            .unwrap();
        let via_a2 = c
            .match_clip(&x, &a2, crate::correlate::SEGMENT_COUNT)
            .unwrap();
        for (label, m) in [("A1", &via_a1), ("A2", &via_a2)] {
            assert!(
                m.psr >= min_psr * NO_DRIFT_EVIDENCE_PSR_FACTOR && m.psr < min_psr * 4.0,
                "{label} psr {} must sit between the gate and the strong-match exit",
                m.psr
            );
        }
        assert!(
            via_a1.psr > via_a2.psr,
            "the larger anchor must also be the stronger one for this test to mean anything"
        );

        let placed = place(
            &candidates,
            None,
            min_psr,
            crate::correlate::SEGMENT_COUNT,
            25.0,
            &crate::progress::NoProgress,
            &crate::progress::CancelToken::new(),
        )
        .unwrap();

        let x_placed = placed
            .placements
            .iter()
            .find(|p| p.file == Path::new("/media/x.mp4"))
            .expect("X should be placed transitively");
        assert_eq!(
            x_placed.chain,
            vec!["/media/a1.mp4".to_string()],
            "pass 2 must keep the strongest anchor, not the last one it tried"
        );
        assert!(
            (x_placed.psr - via_a1.psr).abs() < 1e-9,
            "recorded psr {} should be the strongest anchor's {}",
            x_placed.psr,
            via_a1.psr
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_reported_bar_is_the_bar_that_was_actually_applied() {
        // D-098. `required_psr` exists so a refusal can state the bar it was held to, which
        // is only worth printing if it is the *same* bar `admissible` used. The two are one
        // function precisely so they cannot disagree — this pins that they don't, across
        // all three shapes, by checking the reported bar predicts the verdict exactly.
        let min_psr = 15.0;
        let clip = 1_380 * crate::request::ANALYSIS_RATE as usize;
        let on_a_line: Vec<(usize, f64)> = (0..5)
            .map(|i| {
                let start = i * clip / 5;
                (start, -31e-6 * start as f64)
            })
            .collect();
        let scattered: Vec<(usize, f64)> =
            [(0usize, -68.0), (1, 33.0), (2, -95.0), (3, 8.0), (4, -12.0)]
                .iter()
                .map(|(i, off_s)| (i * clip / 5, off_s * f64::from(ANALYSIS_RATE)))
                .collect();

        // Short clip: no drift evidence exists, so the strict 5/3 bar (25) is reported.
        let short = clip_match(30.0, &[(0, 0.0)]);
        assert_eq!(
            required_psr(&short, 3_000, min_psr),
            Some(min_psr * NO_DRIFT_EVIDENCE_PSR_FACTOR),
            "a single-segment match must report the strict no-evidence bar"
        );

        // Credible clock: the generous 2/3 bar (10) is reported.
        let credible = clip_match(13.9, &on_a_line);
        assert_eq!(
            required_psr(&credible, clip, min_psr),
            Some(min_psr * CREDIBLE_EVIDENCE_PSR_FACTOR),
            "a credible clock must report the lowered bar"
        );

        // Incredible clock: no bar at all — no PSR readmits what credibility killed.
        // Reporting `Some(something_huge)` here would be a lie of a different kind: it
        // would tell the user a louder clip would have been placed, and it would not.
        let incredible = clip_match(19.0, &scattered);
        assert_eq!(
            required_psr(&incredible, clip, min_psr),
            None,
            "an impossible clock is a refusal, not a high bar"
        );

        // And the reported bar predicts `admissible` exactly, which is the whole contract.
        for (label, m, samples) in [
            ("short", &short, 3_000),
            ("credible", &credible, clip),
            ("incredible", &incredible, clip),
        ] {
            let verdict = required_psr(m, samples, min_psr).is_some_and(|bar| m.psr >= bar);
            assert_eq!(
                verdict,
                admissible(m, samples, min_psr),
                "{label}: the reported bar must predict the verdict"
            );
        }
    }

    #[test]
    fn a_short_true_match_now_earns_the_graded_tier() {
        // D-099, and the whole point of it. Before this rule a clip under 45 s was one
        // whole-clip segment, so `required_psr` took its first branch and held the clip to
        // min_psr × 5/3 = 25. D-049's evidence-graded bar (× 2/3 = 10) needs three
        // segments and was therefore unreachable for every short clip that exists — on the
        // September calibration wedding, 166 refusals with evidence and not one of them
        // reached 25, while the population ran right up to 24.96
        // (docs/CALIBRATION-2026-09.md §4, §8).
        //
        // The fixture: a 24 s clip that genuinely is a stretch of the reference, buried
        // deep enough in independent noise that its whole-clip PSR lands *below* the old
        // strict bar. Under the old rule that is a refusal. Under D-099 it is three tiles,
        // a credible clock, and a placement judged on evidence.
        let rate = ANALYSIS_RATE as usize;
        let min_psr = 15.0;
        let reference = noise(600 * rate, 77);
        let lag = 137 * rate;
        let interference = noise(24 * rate, 9_001);
        let clip: Vec<f32> = reference[lag..lag + 24 * rate]
            .iter()
            .zip(interference.iter())
            .map(|(a, b)| a + 20.0 * b)
            .collect();

        let mut correlator = crate::correlate::Correlator::new();

        // (a) The old rule, measured rather than asserted from memory: the whole-clip
        // correlation — which is exactly what `segment_length` used to return here —
        // scores between the user's own threshold and the strict no-evidence bar. It
        // would have been refused, and the user would never have learned why.
        let whole = correlator
            .find(&clip, &reference)
            .expect("the whole-clip correlation must still find the match");
        assert!(
            whole.psr >= min_psr && whole.psr < min_psr * NO_DRIFT_EVIDENCE_PSR_FACTOR,
            "the fixture must sit in the band the old rule refused: got psr {:.2}, needed \
             {min_psr} ≤ psr < {}",
            whole.psr,
            min_psr * NO_DRIFT_EVIDENCE_PSR_FACTOR
        );

        // (b) The new rule: three tiles, a credible clock, the graded bar.
        let m = correlator
            .match_clip(&clip, &reference, crate::correlate::SEGMENT_COUNT)
            .expect("a true match must correlate");
        assert_eq!(
            m.segments.len(),
            crate::drift::MIN_SEGMENTS_FOR_DRIFT,
            "a 24 s clip must arrive at the gate with three segments"
        );
        let d = crate::drift::measure(&m.segments, clip.len())
            .expect("three tiles of one rigid recording must yield a regression");
        assert!(d.credible(), "the clock must be credible: {d:?}");
        assert_eq!(
            required_psr(&m, clip.len(), min_psr),
            Some(min_psr * CREDIBLE_EVIDENCE_PSR_FACTOR),
            "the applied bar must be D-049's graded one, not the no-evidence one"
        );
        assert!(
            admissible(&m, clip.len(), min_psr),
            "psr {:.2} against a bar of {} must place",
            m.psr,
            min_psr * CREDIBLE_EVIDENCE_PSR_FACTOR
        );
        assert!(
            (m.offset_samples - lag as f64).abs() < 2.0,
            "and it must place in the RIGHT spot: got {}, truth {lag}",
            m.offset_samples
        );

        // (c) Honesty about the number that moved. `ClipMatch.psr` is the *minimum* over
        // segments, so a tiled short clip's PSR is its weakest tile — here it comes out
        // LOWER than the whole-clip figure in (a), and below the user's own min_psr. That
        // is not a loophole, it is D-049 working as written: where a credible clock exists,
        // PSR is corroboration rather than the judge. No constant was changed to get here.
        assert!(
            m.psr < whole.psr,
            "tiling is expected to LOWER the reported psr ({:.2} vs {:.2}) — if it ever \
             raises it, the reasoning in D-099 needs re-reading",
            m.psr,
            whole.psr
        );
    }

    #[test]
    fn a_short_clip_that_is_not_a_true_match_is_still_refused_by_credibility() {
        // The counterpart, and the reason D-099 is safe to ship: the new path must not be
        // a way in. Unrelated audio of exactly the same length takes exactly the same
        // tiling, and must be refused — by the credibility gate (no PSR is enough), not by
        // squeaking under a lowered floor.
        let rate = ANALYSIS_RATE as usize;
        let min_psr = 15.0;
        let reference = noise(600 * rate, 77);
        let clip = noise(24 * rate, 4_242);

        let m = crate::correlate::Correlator::new()
            .match_clip(&clip, &reference, crate::correlate::SEGMENT_COUNT)
            .expect("the correlator answers; the gate is what refuses");
        assert_eq!(m.segments.len(), crate::drift::MIN_SEGMENTS_FOR_DRIFT);
        assert_eq!(
            required_psr(&m, clip.len(), min_psr),
            None,
            "three tiles of unrelated audio land on three unrelated peaks — no clock joins \
             them, so no PSR readmits the clip (psr was {:.2})",
            m.psr
        );
        assert!(!admissible(&m, clip.len(), min_psr));
    }

    #[test]
    fn a_refused_clip_carries_the_measurement_that_refused_it() {
        // D-098, found on the K calibration corpus: the baseline wedding refused 166 of 180
        // files as `low_confidence`, and the JSON said nothing else about any of them. That
        // makes the two cases a user must act on differently — "unrelated material" and
        // "missed the bar by a hair" — indistinguishable, and makes the standing question
        // of whether the bar is right unanswerable from a run.
        //
        // The shoot: a recorder R, and a clip X of entirely unrelated material. X cannot be
        // placed; the point is what the refusal *says*.
        let dir = std::env::temp_dir()
            .join("sundaysync-place")
            .join("refusal-carries-evidence");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let rate = ANALYSIS_RATE as usize;
        let r = noise(60 * rate, 11);
        // Unrelated material, 20 s. Since D-099 that is the *tiling* regime, not the
        // whole-clip one — so this clip now arrives at the gate carrying three segments,
        // and the assertions below check that the extra evidence made the refusal
        // stronger rather than looser.
        let x = noise(20 * rate, 22);

        let candidates = vec![
            cached_candidate(&dir, "rec.wav", "rec", &r, false),
            cached_candidate(&dir, "x.mp4", "cam-a", &x, true),
        ];

        let placed = place(
            &candidates,
            None,
            15.0,
            crate::correlate::SEGMENT_COUNT,
            25.0,
            &crate::progress::NoProgress,
            &crate::progress::CancelToken::new(),
        )
        .unwrap();

        let refused = placed
            .unsynced
            .iter()
            .find(|u| u.file == Path::new("/media/x.mp4"))
            .expect("unrelated material must be refused, not placed");
        assert_eq!(refused.reason, UnsyncedReason::LowConfidence);

        let ev = refused
            .evidence
            .expect("a refusal the correlator actually measured must carry that measurement");
        assert!(
            ev.psr.is_finite() && ev.psr > 0.0,
            "the rejected match's PSR must be reported, got {}",
            ev.psr
        );
        assert!(
            ev.psr < 15.0 * NO_DRIFT_EVIDENCE_PSR_FACTOR,
            "unrelated material must score below the bar it was held to, got {}",
            ev.psr
        );
        // D-099: 20 s is between MIN_SEGMENTS_FOR_DRIFT × MIN_SEGMENT_SECONDS and
        // WHOLE_CLIP_LIMIT_SECONDS, so the clip is tiled into three and the evidence says
        // three. Before D-099 this read `1` and the reported bar was the strict 25 — which
        // is exactly the number the calibration report needed and could not get.
        assert_eq!(
            ev.segments,
            crate::drift::MIN_SEGMENTS_FOR_DRIFT,
            "a 20 s clip is tiled, not correlated whole"
        );
        // And the bar it reports is the one the D-045 credibility gate actually applied:
        // three tiles of unrelated noise land on three unrelated peaks, which no clock can
        // join, so there is no PSR that would have placed this. Reporting the strict 25
        // here would tell the user a louder clip would have been placed. It would not.
        assert_eq!(
            ev.required_psr, None,
            "unrelated material must be refused by the credibility gate it can now reach, \
             not by a PSR floor — it scored {:.2} on three tiles",
            ev.psr
        );
        assert!(
            ev.offset_seconds.is_finite(),
            "the rejected offset must be reportable so a near-miss at the right place is visible"
        );

        // And the reference itself, which was never refused, carries nothing.
        assert!(
            placed
                .unsynced
                .iter()
                .all(|u| u.file != Path::new("/media/rec.wav"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iso8601_parsing_matches_known_epochs() {
        assert_eq!(parse_iso8601_epoch("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(
            parse_iso8601_epoch("2000-01-01T00:00:00Z"),
            Some(946_684_800.0)
        );
        assert_eq!(
            parse_iso8601_epoch("2026-07-27T00:00:00Z"),
            Some(1_785_110_400.0)
        );
        // Leap day, the classic off-by-one in hand-rolled date code.
        assert_eq!(
            parse_iso8601_epoch("2024-02-29T12:00:00Z"),
            Some(1_709_208_000.0)
        );
        // Fractional seconds parse but do not disturb the whole part.
        let frac = parse_iso8601_epoch("1970-01-01T00:00:01.500000Z").unwrap();
        assert!((frac - 1.5).abs() < 1e-9);
    }

    #[test]
    fn malformed_timestamps_are_none_not_a_panic() {
        for bad in [
            "",
            "not a date",
            "2026-13-01T00:00:00Z",
            "2026-07-32T00:00:00Z",
            "2026-07-27T25:00:00Z",
            "2026-07",
        ] {
            assert_eq!(parse_iso8601_epoch(bad), None, "{bad}");
        }
    }
}
