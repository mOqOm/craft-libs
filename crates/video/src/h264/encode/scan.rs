//! A cheap whole-clip pre-scan: what each frame of a clip costs, measured before the clip is encoded, for one-pass
//! rate control to plan its bits over the whole clip (see [`FrameScan`]).

use super::lookahead::{self, Complexity, LowRes};
use super::ratecontrol::{self, SCAN_LEVELS, ScanLevels};
use super::{EncoderConfig, Error, GopRule, Nv12Frame, P010Frame, YuvFrame, YuvFrame16, uses_tree};

/// The most entries a scan keeps. Past it, neighbouring entries are merged in pairs (each then covers twice as many
/// frames), so a scan of any length holds at most this many entries of [`SCAN_LEVELS`] numbers: one entry a frame up
/// to 72 minutes at 30 frames a second, one per two frames up to 2.4 hours, and so on.
const MAX_ENTRIES: usize = 1 << 17;

/// What a whole-clip pre-scan found each frame of a clip costs, for one-pass bitrate-targeted rate control
/// ([`RateControl::Cbr`](super::RateControl::Cbr) and [`RateControl::Vbr`](super::RateControl::Vbr) with
/// [`Pass::Single`](super::Pass::Single)) to plan its bits over the whole clip.
///
/// One pass alone cannot know, when it codes the start of a clip, whether the scenes after it are easier or harder:
/// it spreads its bits about evenly over every few seconds, so a clip that turns hard later is coded too finely at
/// its start and too coarsely at its end, and one that turns easy the other way round. With a scan it keeps bits back
/// for the hard scenes that come later and does not overspend on early hard scenes when easier ones follow, and still
/// lands on its target bitrate. (Two passes do this better still, at about twice the encoding time.)
///
/// Feed every frame of the clip to [`FrameScan::push`] (or the push matching the frame type you encode with) in the
/// order you will encode them, then give the scan to [`Encoder::set_scan`](super::Encoder::set_scan) before the first
/// frame and encode as usual. The scan measures each frame's luma, a small fraction of the time encoding takes: on a
/// half-resolution copy its intra cost and its cost predicted from the frame before, as the encoder's lookahead does,
/// and at full resolution the detail the copy averages away. From these it predicts the frame's size at a range of
/// quantisers (a calm block costs next to nothing at a coarse one, a busy one about as much as at a fine one), and the
/// plan follows the sizes at the quantiser at which the clip is predicted to take its bitrate. It keeps the copy of
/// the last frame and eleven numbers per frame (fewer for very long clips: see the crate README). It places the I
/// frames where the encoder will (every `keyint` frames and, with `scenecut`, at scene cuts), so a scene whose I
/// frames take most of its bits, such as a still picture, is planned their share.
///
/// ```no_run
/// use craft_video::h264::{Encoder, EncoderConfig, FrameScan, RateControl, YuvFrame};
/// # fn frames() -> Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> { Vec::new() }
/// let mut cfg = EncoderConfig::new(1920, 1080, 25, 1);
/// cfg.rate = RateControl::Vbr { target_kbps: 8_000, max_kbps: 12_000 };
/// let mut scan = FrameScan::new(&cfg)?;
/// for (y, u, v) in frames() {
///     scan.push(&YuvFrame { y: &y, u: &u, v: &v, y_stride: 1920, uv_stride: 960 })?;
/// }
/// let mut enc = Encoder::new(cfg)?;
/// enc.set_scan(&scan)?;
/// for (i, (y, u, v)) in frames().into_iter().enumerate() {
///     let _packets = enc.encode(&YuvFrame { y: &y, u: &u, v: &v, y_stride: 1920, uv_stride: 960 }, i as i64)?;
/// }
/// let _rest = enc.flush();
/// # Ok::<(), craft_video::h264::Error>(())
/// ```
#[derive(Clone)]
pub struct FrameScan {
    width: usize,
    height: usize,
    bit_depth: u8,
    /// Where the encoder places its IDR frames.
    gop: GopRule,
    /// Every frame is an I frame.
    intra_only: bool,
    /// The rate model prices an I frame by its content, what the frame after it costs predicted from it (the
    /// macroblock tree's presets).
    by_content: bool,
    /// The half-resolution luma of the frame pushed last.
    prev: Option<LowRes>,
    /// The display number of the last IDR frame.
    last_idr: u64,
    /// An I frame's intra cost and predicted sizes, until the frame after it gives its content.
    pending: Option<(f64, ScanLevels)>,
    /// The summed predicted sizes of the frames of each entry (`span` frames each), and the open entry's sums and
    /// count.
    entries: Vec<[f32; SCAN_LEVELS]>,
    span: u64,
    open: (ScanLevels, u64),
    frames: u64,
}

impl std::fmt::Debug for FrameScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameScan")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bit_depth", &self.bit_depth)
            .field("frames", &self.frames)
            .finish_non_exhaustive()
    }
}

/// The luma plane of one input picture.
#[derive(Clone, Copy)]
enum Luma<'a> {
    /// 8-bit samples.
    Eight(&'a [u8]),
    /// Samples at the bit depth, in the low bits.
    Deep(&'a [u16]),
    /// Samples at the bit depth, in the high bits (P010).
    High(&'a [u16]),
}

impl Luma<'_> {
    fn len(self) -> usize {
        match self {
            Luma::Eight(p) => p.len(),
            Luma::Deep(p) | Luma::High(p) => p.len(),
        }
    }
}

impl FrameScan {
    /// An empty scan for the pictures an encoder built from `cfg` takes (its size and bit depth). The same checks as
    /// [`EncoderConfig::level_idc`]: a configuration an encoder would reject gets its error here too.
    pub fn new(cfg: &EncoderConfig) -> Result<Self, Error> {
        cfg.level_idc()?;
        Ok(FrameScan {
            width: cfg.width as usize,
            height: cfg.height as usize,
            bit_depth: cfg.bit_depth,
            gop: GopRule::of(cfg),
            intra_only: cfg.intra_only,
            by_content: uses_tree(cfg),
            prev: None,
            last_idr: 0,
            pending: None,
            entries: Vec::new(),
            span: 1,
            open: ([0.0; SCAN_LEVELS], 0),
            frames: 0,
        })
    }

    /// The number of frames pushed.
    pub fn len(&self) -> u64 {
        self.frames
    }

    /// No frame has been pushed.
    pub fn is_empty(&self) -> bool {
        self.frames == 0
    }

    /// Measure the next frame of the clip, an 8-bit picture as [`Encoder::encode`](super::Encoder::encode) takes it.
    /// Only the luma plane is read: [`Error::BadFrame`] when it is smaller than the configured size (or its stride
    /// arithmetic would overflow).
    pub fn push(&mut self, frame: &YuvFrame) -> Result<(), Error> {
        self.push_luma(Luma::Eight(frame.y), frame.y_stride)
    }

    /// Measure the next frame, a picture at the configured bit depth as
    /// [`Encoder::encode16`](super::Encoder::encode16) takes it: [`Error::DeepInput`] for a scan of an 8-bit
    /// configuration, and the errors of [`Self::push`].
    pub fn push16(&mut self, frame: &YuvFrame16) -> Result<(), Error> {
        if self.bit_depth <= 8 {
            return Err(Error::DeepInput);
        }
        self.push_luma(Luma::Deep(frame.y), frame.y_stride)
    }

    /// Measure the next frame, an NV12 picture as [`Encoder::encode_nv12`](super::Encoder::encode_nv12) takes it, with
    /// the errors of [`Self::push`].
    pub fn push_nv12(&mut self, frame: &Nv12Frame) -> Result<(), Error> {
        self.push_luma(Luma::Eight(frame.y), frame.y_stride)
    }

    /// Measure the next frame, a P010 picture as [`Encoder::encode_p010`](super::Encoder::encode_p010) takes it, with
    /// the errors of [`Self::push16`].
    pub fn push_p010(&mut self, frame: &P010Frame) -> Result<(), Error> {
        if self.bit_depth <= 8 {
            return Err(Error::DeepInput);
        }
        self.push_luma(Luma::High(frame.y), frame.y_stride)
    }

    fn push_luma(&mut self, luma: Luma, stride: usize) -> Result<(), Error> {
        let (cur, detail) = self.lowres(luma, stride)?;
        let blocks = lookahead::block_costs(&cur, &self.prev.iter().collect::<Vec<_>>());
        self.prev = Some(cur);
        // the costs the lookahead sums (see `lookahead::complexity`), so the I frames fall where the encoder puts them
        let cplx =
            blocks.iter().fold(Complexity::default(), |c, &(i, b)| Complexity { intra: c.intra + u64::from(i), inter: c.inter + u64::from(b) });
        // The sizes the frame is predicted to take at each of the scan's quantisers, coded intra and as it is predicted
        // from the frame before: a block coded intra by its intra cost and its detail, one predicted better than it is
        // coded intra by its inter cost.
        let (mut intra_size, mut inter_size) = ([0.0; SCAN_LEVELS], [0.0; SCAN_LEVELS]);
        for (&(i, b), &d) in blocks.iter().zip(&detail) {
            let coded_intra = ratecontrol::scan_intra_cost(f64::from(i), f64::from(d));
            ratecontrol::scan_add_block(&mut intra_size, coded_intra);
            ratecontrol::scan_add_block(&mut inter_size, if b < i { f64::from(b) } else { coded_intra });
        }
        let display = self.frames;
        self.frames = self.frames.saturating_add(1);
        let (intra, inter) = (cplx.intra as f64, cplx.inter as f64);
        // an I frame by its intra size (and, with the macroblock tree, how much of it the frames after it keep), any
        // other by its size predicted from the frame before
        if let Some((i, size)) = self.pending.take() {
            self.record(&ratecontrol::scan_i_frame(&size, i, Some(inter)));
        }
        let idr = self.gop.is_idr(display, display.saturating_sub(self.last_idr), cplx);
        if idr {
            self.last_idr = display;
        }
        if self.intra_only || (idr && !self.by_content) {
            self.record(&ratecontrol::scan_i_frame(&intra_size, intra, None));
        } else if idr {
            self.pending = Some((intra, intra_size));
        } else {
            self.record(&inter_size);
        }
        Ok(())
    }

    /// Add one frame's predicted sizes, merging the entries in pairs when there are [`MAX_ENTRIES`].
    fn record(&mut self, size: &ScanLevels) {
        for (o, s) in self.open.0.iter_mut().zip(size) {
            *o += s;
        }
        self.open.1 += 1;
        if self.open.1 < self.span {
            return;
        }
        self.entries.push(self.open.0.map(|s| s as f32));
        self.open = ([0.0; SCAN_LEVELS], 0);
        if self.entries.len() >= MAX_ENTRIES {
            self.entries = self.entries.chunks(2).map(|p| std::array::from_fn(|j| p.iter().map(|e| e[j]).sum())).collect();
            self.span = self.span.saturating_mul(2);
        }
    }

    /// The picture size the scan measures.
    pub(super) fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// The summed predicted sizes of each entry, the open one last, and how many frames an entry covers (the last one
    /// fewer). A last frame that is an I frame is predicted by its intra size alone.
    pub(super) fn levels(&self) -> (Vec<[f32; SCAN_LEVELS]>, u64) {
        let mut done = self.clone();
        if let Some((i, size)) = done.pending.take() {
            done.record(&ratecontrol::scan_i_frame(&size, i, None));
        }
        let (sum, n) = done.open;
        if n > 0 {
            done.entries.push(sum.map(|s| s as f32));
        }
        (done.entries, done.span)
    }

    /// The half-resolution luma of a picture, as the encoder's lookahead makes it of the macroblock-aligned picture
    /// (the last column and row repeated): each sample the rounded mean of a 2x2 block, scaled to 8 bits. With it, the
    /// detail of each macroblock the half resolution leaves out, in raster order: over its 2x2 blocks, the sum of the
    /// absolute differences between their rows, between their columns and across them, at 8 bits.
    fn lowres(&self, luma: Luma, stride: usize) -> Result<(LowRes, Vec<u32>), Error> {
        let (w, h) = (self.width, self.height);
        let fits = w > 0 && h > 0 && stride >= w && stride.checked_mul(h - 1).and_then(|n| n.checked_add(w)).is_some_and(|n| luma.len() >= n);
        if !fits {
            return Err(Error::BadFrame);
        }
        let bits = u32::from(self.bit_depth).clamp(8, 16);
        let shift = match luma {
            Luma::Eight(_) => 0,
            Luma::Deep(_) | Luma::High(_) => bits - 8,
        };
        let max = (1u32 << bits) - 1;
        let sample = |x: usize, y: usize| -> i32 {
            let i = y.min(h - 1) * stride + x.min(w - 1);
            let s = match luma {
                Luma::Eight(p) => p.get(i).map_or(0, |&s| u32::from(s)),
                Luma::Deep(p) => p.get(i).map_or(0, |&s| u32::from(s).min(max)),
                Luma::High(p) => p.get(i).map_or(0, |&s| u32::from(s) >> (16 - bits)),
            };
            s as i32
        };
        let (lw, lh) = (w.div_ceil(16) * 8, h.div_ceil(16) * 8);
        let bw = lw / 8;
        let mut data = vec![0u8; lw * lh];
        let mut detail = vec![0u32; bw * (lh / 8)];
        // eight rows of half-resolution samples and the detail of the macroblocks they cover
        let rows = |by: usize, out: &mut [u8], det: &mut [u32]| {
            for (r, line) in out.chunks_mut(lw).enumerate() {
                let y = 8 * by + r;
                for (x, o) in line.iter_mut().enumerate() {
                    let (a, b) = (sample(2 * x, 2 * y), sample(2 * x + 1, 2 * y));
                    let (c, d) = (sample(2 * x, 2 * y + 1), sample(2 * x + 1, 2 * y + 1));
                    *o = (((a + b + c + d) as u32 + (2 << shift)) >> (2 + shift)).min(255) as u8;
                    let haar = (a + b - c - d).unsigned_abs() + (a - b + c - d).unsigned_abs() + (a - b - c + d).unsigned_abs();
                    if let Some(m) = det.get_mut(x / 8) {
                        *m = m.saturating_add(haar >> shift);
                    }
                }
            }
        };
        #[cfg(feature = "threads")]
        {
            use rayon::prelude::*;
            data.par_chunks_mut(lw * 8).zip(detail.par_chunks_mut(bw.max(1))).enumerate().for_each(|(by, (r, d))| rows(by, r, d));
        }
        #[cfg(not(feature = "threads"))]
        for (by, (r, d)) in data.chunks_mut(lw * 8).zip(detail.chunks_mut(bw.max(1))).enumerate() {
            rows(by, r, d);
        }
        Ok((LowRes { w: lw, h: lh, data }, detail))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Detail the half resolution averages away (a checkerboard of single samples is flat there) still makes a frame
    /// predicted larger than a flat one.
    #[test]
    fn a_scan_sees_detail_the_half_resolution_leaves_out() {
        let (w, h) = (64usize, 64usize);
        let size = |y: &[u8]| {
            let cfg = EncoderConfig::new(w as u32, h as u32, 25, 1);
            let mut scan = FrameScan::new(&cfg).unwrap_or_else(|e| panic!("{e}"));
            let uv = vec![128u8; w * h / 4];
            scan.push(&YuvFrame { y, u: &uv, v: &uv, y_stride: w, uv_stride: w / 2 }).unwrap_or_else(|e| panic!("{e}"));
            scan.levels().0.first().map_or(0.0, |e| f64::from(e[0]))
        };
        let flat = vec![128u8; w * h];
        let checker: Vec<u8> = (0..w * h).map(|i| if (i % w + i / w) % 2 == 0 { 64 } else { 192 }).collect();
        let (lo, hi) = (size(&flat), size(&checker));
        assert!(hi > 10.0 * lo.max(1.0), "checkerboard {hi:.0}, flat {lo:.0}");
    }

    /// A scan longer than [`MAX_ENTRIES`] frames keeps at most that many entries and still sums every frame's sizes.
    #[test]
    fn a_long_scan_merges_its_entries_and_keeps_their_sum() {
        let cfg = EncoderConfig::new(16, 16, 25, 1);
        let mut scan = FrameScan::new(&cfg).unwrap_or_else(|e| panic!("{e}"));
        let n = 2 * MAX_ENTRIES as u64 + 5;
        let size = |k: u64| -> ScanLevels { std::array::from_fn(|j| ((k % 7) as f64 + 1.0) * (j + 1) as f64) };
        for k in 0..n {
            scan.record(&size(k));
        }
        scan.frames = n;
        let (w, span) = scan.levels();
        assert!(w.len() <= MAX_ENTRIES && span == 4, "{} entries of {span} frames", w.len());
        for j in 0..SCAN_LEVELS {
            let want: f64 = (0..n).map(|k| size(k)[j]).sum();
            let got: f64 = w.iter().map(|e| f64::from(e[j])).sum();
            assert!((got / want - 1.0).abs() < 1e-4, "level {j}: {got} against {want}");
        }
        assert_eq!(scan.len(), n);
    }
}
