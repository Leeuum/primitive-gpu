//! The model: target, current canvas, shape history, and the search.
//!
//! The search runs in big batches so the
//! GPU can score many candidates at once:
//!   1. `chains` groups of `random` random shapes are scored in one batch;
//!      the best of each group seeds one hill-climbing chain.
//!   2. All chains climb in lockstep. Each round, every live chain tries
//!      `k` mutations of its current shape; the best one is kept if it beats
//!      the chain. A chain stops after `age` tries without improvement.
//!   3. The best chain's shape is added to the canvas.

use crate::constraints::{Constraints, Rules};
use crate::core::{Metric, compute_color, delta_lines, difference_full, difference_partial, draw_lines, score_of};
use crate::gpu::{Gpu, GpuCand, GpuDesc, GpuSpan, SLOTS, SearchJob};
use std::collections::VecDeque;
use std::sync::mpsc;
use crate::raster::Scratch;
use crate::rng::Rng;
use crate::shapes::Shape;
use rayon::prelude::*;
use std::time::Instant;
use tiny_skia::{Color as SkColor, Paint, Pixmap, Transform};

#[derive(Clone, Copy, Debug)]
pub struct State {
    pub shape: Shape,
    pub alpha: i32,
    pub mutate_alpha: bool,
}

impl State {
    fn new(shape: Shape, alpha: i32) -> State {
        if alpha == 0 {
            State { shape, alpha: 128, mutate_alpha: true }
        } else {
            State { shape, alpha, mutate_alpha: false }
        }
    }

    fn do_move(&mut self, w: i32, h: i32, rng: &mut Rng, rules: Option<&Rules>) {
        self.shape.mutate_with(w, h, rng, rules);
        if self.mutate_alpha {
            self.alpha = (self.alpha + rng.intn(21) - 10).clamp(1, 255);
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SearchConfig {
    pub chains: usize,
    pub random: usize,
    pub age: usize,
    pub k: usize,
    /// Draw candidates on the GPU where the shape kind allows it.
    pub gpu_draw: bool,
    /// Run the whole search on the GPU where the shape kind allows it
    /// (`Model::search_gpu`). Needs `gpu_draw`; off while `check` is on.
    pub gpu_search: bool,
    /// Also score every batch exactly on the CPU and compare.
    pub check: bool,
    /// How gaps are counted. Fixed when the model is made (the GPU
    /// programs are built for it); `set_search` keeps it.
    pub metric: Metric,
}

struct Batch {
    states: Vec<State>,
    span_chunks: Vec<Vec<GpuSpan>>,
    descs: Vec<GpuDesc>,
    /// Shape records; non-empty means the GPU-drawing path.
    cands: Vec<GpuCand>,
    /// Sizes of the batches that were joined into this one. `-check` keeps
    /// its numbers per original batch.
    parts: Vec<usize>,
}

/// One CPU task's share of a batch.
#[derive(Default)]
struct Part {
    states: Vec<State>,
    spans: Vec<GpuSpan>,
    descs: Vec<GpuDesc>,
    /// CPU seconds: make, draw, pack.
    tm: [f64; 3],
}

/// Self-check of the GPU search: for each shape it found, the error change
/// the GPU expected against the exact one from `Model::add`.
#[derive(Default, Clone, Copy, Debug)]
pub struct SearchCheck {
    /// Shapes of the exact kinds (1 to 5).
    pub shapes: usize,
    /// Shapes of the exact kinds whose expected and exact error change
    /// differ at all. Always a bug.
    pub differ: usize,
    pub max_abs_diff: i64,
    /// Shapes of kinds 6 to 8 (curves, rotated ellipses, polygons), whose
    /// GPU drawing is close to the CPU's but not exact.
    pub near_shapes: usize,
    /// Largest |expected - exact| / |exact| of those.
    pub near_max_rel: f64,
}

/// Hill-climb rounds in the first GPU search job of a step, and in each
/// job after it. Rounds after every chain has stopped cost little.
/// Measured on monalisa, 2000 triangles: 12 + 4 was fastest (8 + 4, 10 + 3
/// and 16 + 4 were within 2 %; 4 + 2 was 13 % slower).
const GPU_ROUNDS_FIRST: usize = 12;
const GPU_ROUNDS_MORE: usize = 4;

/// `-check` results: GPU error change compared with the exact CPU one.
#[derive(Default, Clone, Copy, Debug)]
pub struct CheckStats {
    pub candidates: usize,
    /// Candidates whose GPU and CPU error change differ at all.
    pub differ: usize,
    pub sum_abs_diff: f64,
    pub max_abs_diff: i64,
    pub sum_abs_exact: f64,
    pub batches: usize,
    /// Batches where the GPU's best candidate is not the CPU's best.
    pub winner_differs: usize,
    /// Summed exact loss from picking the GPU's best instead of the CPU's.
    pub winner_loss: f64,
    /// Summed exact improvement of the CPU's best (to compare the loss to).
    pub winner_gain: f64,
}

impl CheckStats {
    fn add(&mut self, gpu: &[i64], exact: &[i64]) {
        if gpu.is_empty() {
            return;
        }
        for (&g, &e) in gpu.iter().zip(exact) {
            let d = (g - e).abs();
            self.candidates += 1;
            self.differ += (d != 0) as usize;
            self.sum_abs_diff += d as f64;
            self.max_abs_diff = self.max_abs_diff.max(d);
            self.sum_abs_exact += e.abs() as f64;
        }
        let argmin = |v: &[i64]| v.iter().enumerate().min_by_key(|(_, &x)| x).map(|(i, _)| i).unwrap();
        let (gi, ei) = (argmin(gpu), argmin(exact));
        self.batches += 1;
        if exact[gi] != exact[ei] {
            self.winner_differs += 1;
            self.winner_loss += (exact[gi] - exact[ei]) as f64;
        }
        self.winner_gain += (-exact[ei]).max(0) as f64;
    }
}

/// Time spent in one search phase (random or climb), for `-vv`.
/// `make`, `draw` and `pack` are CPU time summed over all threads;
/// the rest are wall-clock time on the main thread.
#[derive(Default, Clone, Copy, Debug)]
pub struct PhaseTimes {
    /// Wall time of the whole phase.
    pub total: f64,
    /// Wall time inside `prepare` (the parallel CPU work plus merging).
    pub prepare: f64,
    /// CPU time creating or mutating shapes.
    pub make: f64,
    /// CPU time rasterizing shapes into scanlines.
    pub draw: f64,
    /// CPU time turning scanlines into GPU spans.
    pub pack: f64,
    /// Wall time copying the batch into the GPU upload area and submitting.
    pub upload: f64,
    /// Wall time the CPU waits for GPU results.
    pub wait: f64,
    pub candidates: usize,
    pub batches: usize,
    pub bytes: u64,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Timings {
    pub random: PhaseTimes,
    pub climb: PhaseTimes,
    /// Wall time committing shapes (`Model::add`).
    pub commit: f64,
}

/// Batches up to this size are prepared on the calling thread.
const SERIAL_MAX: usize = 1024;
/// Most preview canvases that `Model::canvas_at` keeps.
const MARKS: usize = 16;
/// Fewest shapes between two saved preview canvases.
const MARK_MIN: usize = 64;

/// Make several batches of GPU shape records and join them into one batch.
/// Batch `b` holds `counts[b]` states made by `gen(b, i, rng)` and uses
/// `seeds[b]`. Each batch is cut into pieces with their own random
/// generators, so the shapes do not depend on how the batches are joined.
/// Returns the batch and the CPU seconds spent.
fn make_cands<F>(w: i32, h: i32, counts: &[usize], seeds: &[u64], serial: bool, gen: F) -> (Batch, f64)
where
    F: Fn(usize, usize, &mut Rng) -> State + Sync,
{
    let total: usize = counts.iter().sum();
    let filler = State { shape: Shape::Rectangle { x1: 0, y1: 0, x2: 0, y2: 0 }, alpha: 0, mutate_alpha: false };
    let mut states = vec![filler; total];
    let mut cands = vec![GpuCand::default(); total];
    // One task per piece: (batch, seed, first index in the batch, outputs).
    let mut tasks: Vec<(usize, u64, usize, &mut [State], &mut [GpuCand])> = Vec::new();
    let (mut srest, mut crest) = (states.as_mut_slice(), cands.as_mut_slice());
    for (b, (&n, &seed)) in counts.iter().zip(seeds).enumerate() {
        let chunk = (n / (rayon::current_num_threads() * 4)).clamp(1, 64);
        let (sb, sr) = srest.split_at_mut(n);
        let (cb, cr) = crest.split_at_mut(n);
        (srest, crest) = (sr, cr);
        for (c, (ss, cs)) in sb.chunks_mut(chunk).zip(cb.chunks_mut(chunk)).enumerate() {
            tasks.push((b, seed ^ (c as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15), c * chunk, ss, cs));
        }
    }
    let fill = |(b, seed, base, ss, cs): (usize, u64, usize, &mut [State], &mut [GpuCand])| {
        let mut rng = Rng::new(seed);
        for (j, (s, cd)) in ss.iter_mut().zip(cs.iter_mut()).enumerate() {
            let st = gen(b, base + j, &mut rng);
            *cd = st.shape.gpu_record(w, h, st.alpha).expect("shape kind not drawable on GPU");
            *s = st;
        }
    };
    let ta = Instant::now();
    let cpu = if serial {
        tasks.into_iter().for_each(fill);
        ta.elapsed().as_secs_f64()
    } else {
        tasks
            .into_par_iter()
            .with_min_len(4)
            .map(|t| {
                let ta = Instant::now();
                fill(t);
                ta.elapsed().as_secs_f64()
            })
            .sum()
    };
    (Batch { states, span_chunks: Vec::new(), descs: Vec::new(), cands, parts: counts.to_vec() }, cpu)
}

/// What decides the random shapes of one step: (shape mode, alpha, how
/// many, the creative rules).
type RandomKey = (i32, i32, usize, Option<Rules>);

/// How many shapes go in each batch of the random phase.
fn random_counts(n: usize) -> Vec<usize> {
    let parts = n.div_ceil(2000).clamp(1, 8);
    let per = n.div_ceil(parts);
    (0..parts).map(|p| per.min(n - (p * per).min(n))).filter(|&c| c > 0).collect()
}

/// The random shapes of one step on the GPU-drawing path, as one or two GPU
/// jobs, with the CPU seconds spent. Needs one seed per `random_counts`
/// entry. Random shapes do not depend on the canvas, so this can run before
/// the step it is for.
fn random_jobs(w: i32, h: i32, key: &RandomKey, seeds: &[u64]) -> (Vec<Batch>, f64) {
    let (shape_type, alpha, n) = (key.0, key.1, key.2);
    let rules = key.3.as_ref();
    let counts = random_counts(n);
    let mid = counts.len().div_ceil(2);
    let mut jobs = Vec::new();
    let mut cpu = 0.0;
    for (cs, ss) in [(&counts[..mid], &seeds[..mid]), (&counts[mid..], &seeds[mid..])] {
        if !cs.is_empty() {
            let (b, t) = make_cands(w, h, cs, ss, false, |_, _, rng| State::new(Shape::random_with(shape_type, w, h, rng, rules), alpha));
            jobs.push(b);
            cpu += t;
        }
    }
    (jobs, cpu)
}

/// Canvas size and scale for a picture of `w` x `h` drawn with a long side
/// of `size`: (width, height, scale).
pub fn output_size(w: i32, h: i32, size: u32) -> (u32, u32, f64) {
    let aspect = w as f64 / h as f64;
    if aspect >= 1.0 {
        (size, (size as f64 / aspect) as u32, size as f64 / w as f64)
    } else {
        ((size as f64 * aspect) as u32, size, size as f64 / h as f64)
    }
}

/// A working-size canvas filled with the background color (premultiplied).
fn blank_current(w: i32, h: i32, bg: [u8; 4]) -> Vec<u8> {
    let premul = |c: u8| (c as u32 * bg[3] as u32 / 255) as u8;
    let px = [premul(bg[0]), premul(bg[1]), premul(bg[2]), bg[3]];
    px.iter().copied().cycle().take((w * h * 4) as usize).collect()
}

/// The score of a flat canvas in the picture's average color: how much
/// contrast the picture has. It does not depend on the background setting
/// or on what is drawn so far.
fn contrast_of(m: Metric, target: &[u8], w: i32, h: i32) -> f64 {
    let flat = blank_current(w, h, crate::load::average_color(target));
    score_of(m, difference_full(m, target, &flat), w, h)
}

/// An output canvas filled with the background color.
pub fn blank_canvas(sw: u32, sh: u32, bg: [u8; 4]) -> Pixmap {
    let mut pm = Pixmap::new(sw, sh).expect("output size must be > 0");
    pm.fill(SkColor::from_rgba8(bg[0], bg[1], bg[2], bg[3]));
    pm
}

fn shape_transform(scale: f64) -> Transform {
    let s = scale as f32;
    Transform::from_scale(s, s).pre_translate(0.5, 0.5)
}

fn shape_paint(c: [u8; 4]) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(c[0], c[1], c[2], c[3]);
    p.anti_alias = true;
    p
}

/// Draw shapes with their colors on an output canvas, `scale` output
/// pixels per working pixel.
pub fn draw_shapes(pm: &mut Pixmap, shapes: &[Shape], colors: &[[u8; 4]], scale: f64) {
    let t = shape_transform(scale);
    for (s, &c) in shapes.iter().zip(colors) {
        s.draw(pm, &shape_paint(c), t);
    }
}

/// The shapes as an SVG file of `sw` x `sh`, `scale` output pixels per
/// working pixel.
pub fn svg_of(sw: u32, sh: u32, scale: f64, bg: [u8; 4], shapes: &[Shape], colors: &[[u8; 4]]) -> String {
    let bg_opacity = if bg[3] == 255 { String::new() } else { format!(" fill-opacity=\"{:.6}\"", bg[3] as f64 / 255.0) };
    let mut lines = vec![
        format!("<svg xmlns=\"http://www.w3.org/2000/svg\" version=\"1.1\" width=\"{}\" height=\"{}\">", sw, sh),
        format!(
            "<rect x=\"0\" y=\"0\" width=\"{}\" height=\"{}\" fill=\"#{:02x}{:02x}{:02x}\"{} />",
            sw, sh, bg[0], bg[1], bg[2], bg_opacity
        ),
        format!("<g transform=\"scale({:.6}) translate(0.5 0.5)\">", scale),
    ];
    for (s, c) in shapes.iter().zip(colors) {
        let attrs = format!(
            "fill=\"#{:02x}{:02x}{:02x}\" fill-opacity=\"{:.6}\"",
            c[0],
            c[1],
            c[2],
            c[3] as f64 / 255.0
        );
        lines.push(s.svg(&attrs));
    }
    lines.push("</g>".into());
    lines.push("</svg>".into());
    lines.join("\n")
}

struct Chain {
    state: State,
    energy: f64,
    age: usize,
}

pub struct Model {
    pub w: i32,
    pub h: i32,
    pub sw: u32,
    pub sh: u32,
    pub scale: f64,
    pub bg: [u8; 4],
    target: Vec<u8>,
    current: Vec<u8>,
    total: u64,
    pub score: f64,
    /// `contrast_of` the target picture. Only for the caller's stop rule.
    pub contrast: f64,
    pub shapes: Vec<Shape>,
    pub colors: Vec<[u8; 4]>,
    pub scores: Vec<f64>,
    pub canvas: Pixmap,
    gpu: Gpu,
    rng: Rng,
    scratch: Scratch,
    pub counter: usize,
    cfg: SearchConfig,
    /// The creative rules, and what they come to for the current step.
    cons: Constraints,
    rules: Option<Rules>,
    pub times: Timings,
    pub check: CheckStats,
    pub search_check: SearchCheck,
    check_pending: [Option<(Vec<i64>, Vec<usize>)>; SLOTS],
    /// GPU drawing is used for the current step.
    gpu_draw_now: bool,
    /// The current step sends few, large GPU jobs and prepares small batches
    /// on one thread (see `climb_joined`). Only a speed choice: the shapes
    /// and scores are the same either way.
    joined: bool,
    /// Which phase the timers currently add to: false = random, true = climb.
    climbing: bool,
    /// Random shapes for the next step, being made in the background.
    pregen: Option<(RandomKey, mpsc::Receiver<(Vec<Batch>, f64)>)>,
    /// Saved preview canvases for `canvas_at`: the first holds the picture
    /// after `marks_every` shapes, the next after twice as many, and so on.
    marks: Vec<Pixmap>,
    marks_every: usize,
}

/// Video "reuse" mode: the share of its last gain that a reused shape must
/// still give to stay (see `Model::reuse_shapes`).
pub const KEEP_SHARE: f64 = 0.5;
/// Video "reuse" mode with nudging: a shape stops moving after this many
/// tries in a row without a gain.
const NUDGE_AGE: usize = 30;

/// Place in the shape list of try `i` of a `reuse_pass` (it must have stayed).
fn kept_at(gains: &[Option<i64>], i: usize) -> usize {
    gains[..i].iter().filter(|g| g.is_some()).count()
}

impl Model {
    pub fn new(target: Vec<u8>, w: i32, h: i32, bg: [u8; 4], size: u32, cfg: SearchConfig, seed: u64) -> Result<Model, String> {
        let (sw, sh, scale) = output_size(w, h, size);
        let current = blank_current(w, h, bg);
        let m = cfg.metric;
        let total = difference_full(m, &target, &current);
        let gpu = Gpu::new(&target, &current, w as u32, h as u32, m)?;
        let canvas = Self::new_canvas(sw.max(1), sh.max(1), bg);
        let contrast = contrast_of(m, &target, w, h);
        Ok(Model {
            w,
            h,
            sw,
            sh,
            scale,
            bg,
            target,
            current,
            total,
            score: score_of(m, total, w, h),
            contrast,
            shapes: Vec::new(),
            colors: Vec::new(),
            scores: Vec::new(),
            canvas,
            gpu,
            rng: Rng::new(seed),
            scratch: Scratch::default(),
            counter: 0,
            cfg,
            cons: Constraints::default(),
            rules: None,
            times: Timings::default(),
            check: CheckStats::default(),
            search_check: SearchCheck::default(),
            check_pending: Default::default(),
            gpu_draw_now: false,
            joined: false,
            climbing: false,
            pregen: None,
            marks: Vec::new(),
            marks_every: 0,
        })
    }

    pub fn gpu_name(&self) -> &str {
        &self.gpu.adapter_name
    }

    fn new_canvas(sw: u32, sh: u32, bg: [u8; 4]) -> Pixmap {
        blank_canvas(sw, sh, bg)
    }

    fn base_transform(&self) -> Transform {
        shape_transform(self.scale)
    }

    fn paint(c: [u8; 4]) -> Paint<'static> {
        shape_paint(c)
    }

    /// The working-size canvas (premultiplied RGBA8).
    pub fn current(&self) -> &[u8] {
        &self.current
    }

    /// The working-size target picture (premultiplied RGBA8).
    pub fn target(&self) -> &[u8] {
        &self.target
    }

    /// Change the search tuning between steps. The `check` and `gpu_draw`
    /// fields are kept as they are.
    pub fn set_search(&mut self, cfg: SearchConfig) {
        self.cfg = SearchConfig {
            check: self.cfg.check,
            gpu_draw: self.cfg.gpu_draw,
            gpu_search: self.cfg.gpu_search,
            metric: self.cfg.metric,
            ..cfg
        };
    }

    /// Set the creative rules for the shapes found from now on.
    pub fn set_constraints(&mut self, cons: Constraints) {
        self.cons = cons;
    }

    /// Swap in a new picture of the same size (the next frame of a video)
    /// and start again from `start` (the working canvas and the preview
    /// canvas), or from the background color when `start` is None. Clears
    /// the shape list. The random shapes made in the background are kept:
    /// they depend only on the size, mode and alpha.
    pub fn set_target(&mut self, target: Vec<u8>, bg: [u8; 4], start: Option<(Vec<u8>, Pixmap)>) {
        assert_eq!(target.len(), self.target.len(), "set_target needs a picture of the same size");
        self.target = target;
        self.contrast = contrast_of(self.cfg.metric, &self.target, self.w, self.h);
        self.bg = bg;
        self.reset(start);
        self.gpu.set_target(&self.target, &self.current);
    }

    /// Start again from `start`, or from the background color when it is
    /// None, and clear the shape list. Keeps the target picture. Does not
    /// upload anything to the GPU; the caller does that.
    fn reset(&mut self, start: Option<(Vec<u8>, Pixmap)>) {
        let bg = self.bg;
        let (current, canvas) = match start {
            Some((c, p)) => (c, p),
            None => (blank_current(self.w, self.h, bg), Self::new_canvas(self.sw.max(1), self.sh.max(1), bg)),
        };
        self.current = current;
        self.canvas = canvas;
        self.marks.clear();
        self.total = difference_full(self.cfg.metric, &self.target, &self.current);
        self.score = score_of(self.cfg.metric, self.total, self.w, self.h);
        self.shapes.clear();
        self.colors.clear();
        self.scores.clear();
    }

    /// Start a new build of the same picture on the GPU setup that already
    /// exists. Gives the same shapes as a new `Model` with this seed.
    pub fn restart(&mut self, bg: [u8; 4], seed: u64) {
        self.bg = bg;
        self.rng = Rng::new(seed);
        self.pregen = None;
        self.counter = 0;
        self.times = Timings::default();
        self.check = CheckStats::default();
        self.check_pending = Default::default();
        self.reset(None);
        self.gpu.set_current(&self.current);
    }

    /// Put back saved shapes after `set_target`: draws them with the exact
    /// CPU code and the saved colors (no search), then uploads the canvas
    /// once.
    pub fn load_shapes(&mut self, shapes: &[Shape], colors: &[[u8; 4]], scores: &[f64]) {
        let (w, h) = (self.w, self.h);
        let t = self.base_transform();
        for (s, &c) in shapes.iter().zip(colors) {
            s.rasterize(w, h, &mut self.scratch);
            draw_lines(&mut self.current, w, c, &self.scratch.lines);
            s.draw(&mut self.canvas, &Self::paint(c), t);
        }
        self.shapes.extend_from_slice(shapes);
        self.colors.extend_from_slice(colors);
        self.scores.extend_from_slice(scores);
        self.total = difference_full(self.cfg.metric, &self.target, &self.current);
        self.score = score_of(self.cfg.metric, self.total, w, h);
        self.gpu.set_current(&self.current);
    }

    /// Video "reuse" mode, right after `set_target`: try the previous
    /// frame's shapes again on this frame, in their old layer order, each
    /// with a new best color. A shape stays only when it lowers the score
    /// by at least `KEEP_SHARE` of what it lowered it by on the last frame
    /// (`scores` are that frame's scores; the first shape only has to lower
    /// it). So shapes that the motion has made weak make room for new ones.
    /// At most `limit` shapes stay: when more would, the ones that help
    /// least are left out and the rest are tried again. Uses the exact CPU
    /// code and uploads the canvas once. Returns how many shapes stayed.
    ///
    /// With `nudge`, each shape first tries small random moves (as in the
    /// hill climb, on the CPU) so that it follows the motion. `alpha` is
    /// the alpha setting (0 = the moves may change it too).
    pub fn reuse_shapes(&mut self, shapes: &[Shape], colors: &[[u8; 4]], scores: &[f64], limit: usize, nudge: bool, alpha: i32) -> usize {
        let start = (self.current.clone(), self.canvas.clone(), self.total);
        let need = |i: usize| if i == 0 || i >= scores.len() { 0.0 } else { (scores[i - 1] - scores[i]).max(0.0) * KEEP_SHARE };
        let mut tries: Vec<(Shape, i32, f64)> = shapes.iter().zip(colors).enumerate().map(|(i, (s, c))| (*s, c[3].max(1) as i32, need(i))).collect();
        let gains = self.reuse_pass(&tries, nudge, alpha == 0);
        if self.shapes.len() > limit {
            let mut best: Vec<usize> = (0..tries.len()).filter(|&i| gains[i].is_some()).collect();
            best.sort_by_key(|&i| gains[i]);
            best.truncate(limit);
            best.sort_unstable();
            // The nudged shapes. The second pass does not move them again.
            tries = best.iter().map(|&i| (self.shapes[kept_at(&gains, i)], self.colors[kept_at(&gains, i)][3] as i32, tries[i].2)).collect();
            (self.current, self.canvas, self.total) = start;
            self.shapes.clear();
            self.colors.clear();
            self.scores.clear();
            self.score = score_of(self.cfg.metric, self.total, self.w, self.h);
            self.reuse_pass(&tries, false, alpha == 0);
        }
        self.gpu.set_current(&self.current);
        self.shapes.len()
    }

    /// One pass of `reuse_shapes`: adds each shape that lowers the error
    /// and returns its error change (None = left out).
    fn reuse_pass(&mut self, tries: &[(Shape, i32, f64)], nudge: bool, mutate_alpha: bool) -> Vec<Option<i64>> {
        let (w, h, m) = (self.w, self.h, self.cfg.metric);
        let t = self.base_transform();
        let mut gains = Vec::with_capacity(tries.len());
        for &(shape, alpha, need) in tries {
            let mut st = State { shape, alpha, mutate_alpha };
            st.shape.rasterize(w, h, &mut self.scratch);
            let mut d = delta_lines(m, &self.target, &self.current, w, &self.scratch.lines, alpha);
            if nudge {
                let rules = self.cons.resolve(w, h, self.shapes.len());
                let mut age = 0;
                while age < NUDGE_AGE {
                    let mut c = st;
                    c.do_move(w, h, &mut self.rng, rules.as_ref());
                    c.shape.rasterize(w, h, &mut self.scratch);
                    let dc = delta_lines(m, &self.target, &self.current, w, &self.scratch.lines, c.alpha);
                    if dc < d {
                        (st, d, age) = (c, dc, 0);
                    } else {
                        age += 1;
                    }
                }
                st.shape.rasterize(w, h, &mut self.scratch);
            }
            let (shape, alpha) = (st.shape, st.alpha);
            let lines = &self.scratch.lines;
            let after = score_of(m, (self.total as i64 + d).max(0) as u64, w, h);
            // A moving mask: a shape that is not in the allowed area any more
            // is left out.
            let outside = self.cons.mask.as_ref().is_some_and(|m| !shape.inside(m));
            if outside || d >= 0 || self.score - after < need {
                gains.push(None);
                continue;
            }
            let color = compute_color(&self.target, &self.current, w, lines, alpha);
            draw_lines(&mut self.current, w, color, lines);
            self.total = (self.total as i64 + d).max(0) as u64;
            self.score = score_of(m, self.total, w, h);
            self.shapes.push(shape);
            self.colors.push(color);
            self.scores.push(self.score);
            shape.draw(&mut self.canvas, &Self::paint(color), t);
            gains.push(Some(d));
        }
        gains
    }

    /// Keep only the first `n` shapes. Starts again from the background
    /// color, so it is only right when the picture started from it.
    pub fn truncate(&mut self, n: usize) {
        if n >= self.shapes.len() {
            return;
        }
        let shapes: Vec<Shape> = self.shapes[..n].to_vec();
        let colors: Vec<[u8; 4]> = self.colors[..n].to_vec();
        let scores: Vec<f64> = self.scores[..n].to_vec();
        // The target is unchanged, so only the canvas needs uploading,
        // which load_shapes does.
        self.reset(None);
        self.load_shapes(&shapes, &colors, &scores);
    }

    /// The preview canvas as it looked after the first `n` shapes.
    /// Starts from the nearest saved canvas, so that dragging along the
    /// timeline does not draw every shape again each time.
    pub fn canvas_at(&mut self, n: usize) -> Pixmap {
        let n = n.min(self.shapes.len());
        if n == self.shapes.len() {
            return self.canvas.clone();
        }
        let every = (self.shapes.len() / MARKS).max(MARK_MIN);
        if every != self.marks_every {
            self.marks.clear();
            self.marks_every = every;
        }
        let blank = Self::new_canvas(self.sw.max(1), self.sh.max(1), self.bg);
        let want = n / every;
        while self.marks.len() < want {
            let k = self.marks.len();
            let mut p = self.marks.last().unwrap_or(&blank).clone();
            draw_shapes(&mut p, &self.shapes[k * every..(k + 1) * every], &self.colors[k * every..(k + 1) * every], self.scale);
            self.marks.push(p);
        }
        let mut p = if want == 0 { blank } else { self.marks[want - 1].clone() };
        draw_shapes(&mut p, &self.shapes[want * every..n], &self.colors[want * every..n], self.scale);
        p
    }

    /// GPU-drawing path: make several batches in one go and join them into
    /// one batch for a single GPU job (see `make_cands`). Each batch gets its
    /// own seed.
    fn prepare_cands<F>(&mut self, counts: &[usize], gen: F) -> Batch
    where
        F: Fn(usize, usize, &mut Rng) -> State + Sync,
    {
        let t0 = Instant::now();
        let seeds: Vec<u64> = counts.iter().map(|_| self.rng.next_u64()).collect();
        // A small batch is done sooner on this thread than the other threads
        // can be woken up.
        let serial = self.joined && counts.iter().sum::<usize>() <= SERIAL_MAX;
        let (b, cpu) = make_cands(self.w, self.h, counts, &seeds, serial, gen);
        let pt = self.phase_times();
        pt.make += cpu;
        pt.prepare += t0.elapsed().as_secs_f64();
        b
    }

    /// Create `n` states with `gen(i, rng)` and get them ready for the GPU:
    /// rasterized into spans (CPU-drawing path) or turned into shape records
    /// (GPU-drawing path). Runs in parallel on the CPU, in chunks that each
    /// get their own random generator.
    fn prepare<F>(&mut self, n: usize, gen: F) -> Batch
    where
        F: Fn(usize, &mut Rng) -> State + Sync,
    {
        if self.gpu_draw_now {
            return self.prepare_cands(&[n], |_, i, rng| gen(i, rng));
        }
        // Enough pieces that every CPU thread gets several.
        let chunk = (n / (rayon::current_num_threads() * 4)).clamp(1, 64);
        let (w, h) = (self.w, self.h);
        let seed = self.rng.next_u64();
        let t0 = Instant::now();
        let parts: Vec<Part> = (0..n.div_ceil(chunk))
            .into_par_iter()
            .map_init(Scratch::default, |sc, c| {
                let mut rng = Rng::new(seed ^ (c as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
                let range = c * chunk..((c + 1) * chunk).min(n);
                let mut p = Part { states: Vec::with_capacity(range.len()), ..Default::default() };
                for i in range {
                    let ta = Instant::now();
                    let st = gen(i, &mut rng);
                    let tb = Instant::now();
                    p.tm[0] += (tb - ta).as_secs_f64();
                    st.shape.rasterize(w, h, sc);
                    let tc = Instant::now();
                    p.tm[1] += (tc - tb).as_secs_f64();
                    let off = p.spans.len() as u32;
                    let mut start = 0u32;
                    for l in sc.lines.iter().filter(|l| l.x2 >= l.x1) {
                        p.spans.push(GpuSpan { y: l.y as u32, x1: l.x1 as u32, alpha: l.alpha, start });
                        start += (l.x2 - l.x1 + 1) as u32;
                    }
                    p.descs.push(GpuDesc {
                        span_offset: off,
                        span_count: p.spans.len() as u32 - off,
                        pixel_count: start,
                        alpha: st.alpha as u32,
                    });
                    p.states.push(st);
                    p.tm[2] += tc.elapsed().as_secs_f64();
                }
                p
            })
            .collect();
        let mut b = Batch {
            states: Vec::with_capacity(n),
            span_chunks: Vec::with_capacity(parts.len()),
            descs: Vec::with_capacity(n),
            cands: Vec::new(),
            parts: vec![n],
        };
        let mut base = 0u32;
        let pt = self.phase_times();
        for p in parts {
            pt.make += p.tm[0];
            pt.draw += p.tm[1];
            pt.pack += p.tm[2];
            b.states.extend_from_slice(&p.states);
            b.descs.extend(p.descs.into_iter().map(|mut d| {
                d.span_offset += base;
                d
            }));
            base += p.spans.len() as u32;
            b.span_chunks.push(p.spans);
        }
        pt.prepare += t0.elapsed().as_secs_f64();
        b
    }

    fn phase_times(&mut self) -> &mut PhaseTimes {
        if self.climbing {
            &mut self.times.climb
        } else {
            &mut self.times.random
        }
    }

    /// Send a prepared batch to a GPU slot. Returns its states.
    fn submit(&mut self, slot: usize, b: Batch) -> Vec<State> {
        if self.cfg.check {
            self.check_pending[slot] = Some((self.exact_deltas(&b.states), b.parts.clone()));
        }
        let t0 = Instant::now();
        let bytes = if b.cands.is_empty() {
            self.gpu.submit(slot, &b.span_chunks, &b.descs);
            let spans: usize = b.span_chunks.iter().map(|c| c.len()).sum();
            spans * std::mem::size_of::<GpuSpan>() + b.descs.len() * std::mem::size_of::<GpuDesc>()
        } else {
            self.gpu.submit_cands(slot, &b.cands);
            std::mem::size_of_val(b.cands.as_slice())
        };
        let pt = self.phase_times();
        pt.upload += t0.elapsed().as_secs_f64();
        pt.candidates += b.states.len();
        pt.batches += 1;
        pt.bytes += bytes as u64;
        self.counter += b.states.len();
        b.states
    }

    /// Exact CPU error change for each state (for `-check`).
    fn exact_deltas(&self, states: &[State]) -> Vec<i64> {
        let (w, h) = (self.w, self.h);
        let (target, current) = (&self.target, &self.current);
        let m = self.cfg.metric;
        states
            .par_iter()
            .map_init(Scratch::default, |sc, st| {
                st.shape.rasterize(w, h, sc);
                delta_lines(m, target, current, w, &sc.lines, st.alpha)
            })
            .collect()
    }

    /// Wait for a GPU slot; return the score each of its states would give.
    fn collect(&mut self, slot: usize) -> Vec<f64> {
        let (w, h) = (self.w, self.h);
        let total = self.total as i64;
        let m = self.cfg.metric;
        let t0 = Instant::now();
        let res = self.gpu.collect(slot);
        self.phase_times().wait += t0.elapsed().as_secs_f64();
        if let Some((exact, parts)) = self.check_pending[slot].take() {
            let gpu: Vec<i64> = res.iter().map(|r| r.delta()).collect();
            let mut at = 0;
            for n in parts {
                self.check.add(&gpu[at..at + n], &exact[at..at + n]);
                at += n;
            }
        }
        res.iter().map(|r| score_of(m, (total + r.delta()).max(0) as u64, w, h)).collect()
    }

    /// Score `n` random states, split into a few batches so the CPU can
    /// prepare one while the GPU scores another.
    fn score_random(&mut self, n: usize, shape_type: i32, alpha: i32) -> (Vec<State>, Vec<f64>) {
        let (w, h) = (self.w, self.h);
        let parts = n.div_ceil(2000).clamp(1, 8);
        let per = n.div_ceil(parts);
        let mut states = Vec::with_capacity(n);
        let mut energies = Vec::with_capacity(n);
        if self.joined {
            let t0 = Instant::now();
            let key: RandomKey = (shape_type, alpha, n, self.rules.clone());
            // The rules can depend on the shape number (shrinking size).
            let next_key: RandomKey = (shape_type, alpha, n, self.cons.resolve(w, h, self.shapes.len() + 1));
            let seed_count = random_counts(n).len();
            // Use the shapes made in the background during the last step,
            // if they are of the kind this step needs.
            let (jobs, cpu) = match self.pregen.take() {
                Some((k, rx)) if k == key => rx.recv().expect("background shape maker stopped"),
                _ => {
                    let seeds: Vec<u64> = (0..seed_count).map(|_| self.rng.next_u64()).collect();
                    random_jobs(w, h, &key, &seeds)
                }
            };
            // Start on the random shapes of the next step now, on the other
            // CPU threads, on the guess that it asks for the same kind. They
            // are ready long before this step's hill climb ends.
            let seeds: Vec<u64> = (0..seed_count).map(|_| self.rng.next_u64()).collect();
            let (tx, rx) = mpsc::sync_channel(1);
            let job_key = next_key.clone();
            rayon::spawn(move || {
                let _ = tx.send(random_jobs(w, h, &job_key, &seeds));
            });
            self.pregen = Some((next_key, rx));
            let pt = self.phase_times();
            pt.make += cpu;
            pt.prepare += t0.elapsed().as_secs_f64();
            let slots = jobs.len();
            for (slot, b) in jobs.into_iter().enumerate() {
                states.extend(self.submit(slot, b));
            }
            for slot in 0..slots {
                energies.extend(self.collect(slot));
            }
            return (states, energies);
        }
        let mut inflight: VecDeque<(usize, Vec<State>)> = VecDeque::new();
        let rules = self.rules.clone();
        for p in 0..parts {
            let cnt = per.min(n - (p * per).min(n));
            if cnt == 0 {
                break;
            }
            let b = self.prepare(cnt, |_, rng| State::new(Shape::random_with(shape_type, w, h, rng, rules.as_ref()), alpha));
            if inflight.len() == SLOTS {
                let (slot, st) = inflight.pop_front().unwrap();
                states.extend(st);
                energies.extend(self.collect(slot));
            }
            let slot = p % SLOTS;
            let st = self.submit(slot, b);
            inflight.push_back((slot, st));
        }
        while let Some((slot, st)) = inflight.pop_front() {
            states.extend(st);
            energies.extend(self.collect(slot));
        }
        (states, energies)
    }

    /// Start the next hill-climb round for chain group `g` in GPU slot `g`.
    fn climb_round(&mut self, chains: &[Chain], g: usize, groups: usize) -> Option<(Vec<usize>, Vec<State>)> {
        let (w, h, k, max_age) = (self.w, self.h, self.cfg.k.max(1), self.cfg.age);
        let live: Vec<usize> = (g..chains.len()).step_by(groups).filter(|&i| chains[i].age < max_age).collect();
        if live.is_empty() {
            return None;
        }
        let parents: Vec<State> = live.iter().map(|&i| chains[i].state).collect();
        let rules = self.rules.clone();
        let b = self.prepare(live.len() * k, |j, rng| {
            let mut s = parents[j / k];
            s.do_move(w, h, rng, rules.as_ref());
            s
        });
        let states = self.submit(g, b);
        Some((live, states))
    }

    /// Hill climb on the GPU-drawing path. The chains are split into the
    /// same groups, with the same seeds, as in `climb`, so the result is the
    /// same; but each round sends all groups to the GPU as one job, because
    /// the fixed cost of a GPU job is far larger than the work in it.
    fn climb_joined(&mut self, chains: &mut [Chain]) {
        let (w, h, k, max_age) = (self.w, self.h, self.cfg.k.max(1), self.cfg.age);
        let groups = SLOTS.min(chains.len());
        let rules = self.rules.clone();
        loop {
            let live: Vec<Vec<usize>> = (0..groups)
                .map(|g| (g..chains.len()).step_by(groups).filter(|&i| chains[i].age < max_age).collect())
                .filter(|l: &Vec<usize>| !l.is_empty())
                .collect();
            if live.is_empty() {
                break;
            }
            let parents: Vec<Vec<State>> = live.iter().map(|l| l.iter().map(|&i| chains[i].state).collect()).collect();
            let counts: Vec<usize> = live.iter().map(|l| l.len() * k).collect();
            let b = self.prepare_cands(&counts, |g, j, rng| {
                let mut s = parents[g][j / k];
                s.do_move(w, h, rng, rules.as_ref());
                s
            });
            let batch = self.submit(0, b);
            let e = self.collect(0);
            for (j, &i) in live.iter().flatten().enumerate() {
                let (bi, be) = e[j * k..(j + 1) * k]
                    .iter()
                    .enumerate()
                    .fold((0, f64::MAX), |acc, (n, &v)| if v < acc.1 { (n, v) } else { acc });
                if be < chains[i].energy {
                    chains[i].state = batch[j * k + bi];
                    chains[i].energy = be;
                    chains[i].age = 0;
                } else {
                    chains[i].age += k;
                }
            }
        }
    }

    /// Hill climb all chains. Chains are split into one group per GPU slot,
    /// so one group's next round is prepared while the other is scored.
    fn climb(&mut self, chains: &mut [Chain]) {
        if self.joined {
            return self.climb_joined(chains);
        }
        let k = self.cfg.k.max(1);
        let groups = SLOTS.min(chains.len());
        let mut pending: Vec<_> = (0..groups).map(|g| self.climb_round(chains, g, groups)).collect();
        loop {
            let mut any = false;
            for g in 0..groups {
                let Some((live, batch)) = pending[g].take() else {
                    continue;
                };
                any = true;
                let e = self.collect(g);
                for (j, &i) in live.iter().enumerate() {
                    let (bi, be) = e[j * k..(j + 1) * k]
                        .iter()
                        .enumerate()
                        .fold((0, f64::MAX), |acc, (n, &v)| if v < acc.1 { (n, v) } else { acc });
                    if be < chains[i].energy {
                        chains[i].state = batch[j * k + bi];
                        chains[i].energy = be;
                        chains[i].age = 0;
                    } else {
                        chains[i].age += k;
                    }
                }
                pending[g] = self.climb_round(chains, g, groups);
            }
            if !any {
                break;
            }
        }
    }

    /// Random phase and hill climb on the CPU side: the CPU makes every
    /// candidate and the GPU scores them. Returns the best state.
    fn search_cpu(&mut self, shape_type: i32, alpha: i32) -> State {
        let (m, n) = (self.cfg.chains.max(1), self.cfg.random.max(1));
        self.climbing = false;
        let t0 = Instant::now();
        let (states, e) = self.score_random(m * n, shape_type, alpha);
        self.times.random.total += t0.elapsed().as_secs_f64();
        let mut chains: Vec<Chain> = (0..m)
            .map(|c| {
                let (bi, be) = e[c * n..(c + 1) * n]
                    .iter()
                    .enumerate()
                    .fold((0, f64::MAX), |acc, (i, &v)| if v < acc.1 { (i, v) } else { acc });
                Chain { state: states[c * n + bi], energy: be, age: 0 }
            })
            .collect();
        self.climbing = true;
        let t0 = Instant::now();
        self.climb(&mut chains);
        self.times.climb.total += t0.elapsed().as_secs_f64();
        chains
            .iter()
            .min_by(|a, b| a.energy.total_cmp(&b.energy))
            .map(|c| c.state)
            .unwrap()
    }

    /// The whole search on the GPU (search.wgsl): the CPU sends a few jobs
    /// and gets the chains back, and never sees a candidate. Returns the
    /// best state and the error change the GPU expects from it. The time
    /// counts as climb time; the GPU wait is all of it.
    fn search_gpu(&mut self, shape_type: i32, alpha: i32) -> (State, i64) {
        let (m, n, k, max_age) = (self.cfg.chains.max(1), self.cfg.random.max(1), self.cfg.k.max(1), self.cfg.age);
        let t0 = Instant::now();
        let job = SearchJob {
            seed: self.rng.next_u64(),
            mode: shape_type as u32,
            alpha: alpha as u32,
            chains: m as u32,
            random: n as u32,
            k: k as u32,
            max_age: max_age as u32,
        };
        let rules = self.rules.as_ref();
        let mut chains = self.gpu.search(&job, true, GPU_ROUNDS_FIRST, rules);
        let mut jobs = 1;
        while chains.iter().any(|c| (c.age as usize) < max_age) {
            chains = self.gpu.search(&job, false, GPU_ROUNDS_MORE, rules);
            jobs += 1;
        }
        // The first chain with the lowest energy, as in `search_cpu`.
        let best = chains.iter().min_by_key(|c| c.energy()).unwrap();
        let rounds: usize = chains.iter().map(|c| c.rounds as usize).sum();
        let dt = t0.elapsed().as_secs_f64();
        self.times.random.candidates += m * n;
        self.times.random.batches += 1;
        let ct = &mut self.times.climb;
        ct.total += dt;
        ct.wait += dt;
        ct.candidates += rounds * k;
        ct.batches += jobs;
        self.counter += m * n + rounds * k;
        let state = State { shape: Shape::from_gpu_search(&best.s), alpha: best.s[6], mutate_alpha: best.s[7] != 0 };
        (state, best.energy())
    }

    /// Find and add one shape (plus `repeat` extra ones). Returns the number
    /// of candidates scored.
    pub fn step(&mut self, shape_type: i32, alpha: i32, repeat: usize) -> usize {
        self.counter = 0;
        self.rules = self.cons.resolve(self.w, self.h, self.shapes.len());
        self.gpu_draw_now = self.cfg.gpu_draw && Shape::gpu_supported(shape_type);
        // Curves (mode 6) cost much more CPU time per candidate than the
        // other kinds, so they keep the older scheme: every batch is prepared
        // on all threads while the GPU scores the batch before it.
        self.joined = self.gpu_draw_now && shape_type != 6;
        let use_gpu = self.cfg.gpu_search
            && self.gpu_draw_now
            && !self.cfg.check
            && Shape::gpu_search_supported(shape_type);
        let best = if use_gpu {
            let (best, expected) = self.search_gpu(shape_type, alpha);
            let before = self.total as i64;
            self.add(best);
            let exact = self.total as i64 - before;
            let d = (exact - expected).abs();
            let sc = &mut self.search_check;
            if matches!(best.shape, Shape::Quadratic { .. } | Shape::RotatedEllipse { .. } | Shape::Polygon { .. }) {
                sc.near_shapes += 1;
                sc.near_max_rel = sc.near_max_rel.max(d as f64 / exact.unsigned_abs().max(1) as f64);
            } else {
                sc.shapes += 1;
                sc.differ += (d != 0) as usize;
                sc.max_abs_diff = sc.max_abs_diff.max(d);
            }
            best
        } else {
            let best = self.search_cpu(shape_type, alpha);
            self.add(best);
            best
        };

        let mut state = best;
        for _ in 0..repeat {
            let t0 = Instant::now();
            let b = self.prepare(1, |_, _| state);
            self.submit(0, b);
            let energy = self.collect(0)[0];
            let mut one = [Chain { state, energy, age: 0 }];
            self.climb(&mut one);
            self.times.climb.total += t0.elapsed().as_secs_f64();
            if one[0].energy >= self.score {
                break;
            }
            state = one[0].state;
            self.add(state);
        }
        self.counter
    }

    /// End-of-run self-check: the running error (updated shape by shape)
    /// and the error recomputed from the whole canvas. They must be equal;
    /// a difference means the running score drifted. Returns None if they
    /// match, else (running score, recomputed score, running error,
    /// recomputed error).
    pub fn self_check(&self) -> Option<(f64, f64, u64, u64)> {
        let m = self.cfg.metric;
        let exact = difference_full(m, &self.target, &self.current);
        (exact != self.total).then(|| (self.score, score_of(m, exact, self.w, self.h), self.total, exact))
    }

    /// Commit a shape: exact CPU color and error, then update the GPU copy.
    pub fn add(&mut self, st: State) {
        let t0 = Instant::now();
        self.add_inner(st);
        self.times.commit += t0.elapsed().as_secs_f64();
    }

    fn add_inner(&mut self, st: State) {
        let (w, h) = (self.w, self.h);
        st.shape.rasterize(w, h, &mut self.scratch);
        let lines = &self.scratch.lines;
        let color = compute_color(&self.target, &self.current, w, lines, st.alpha);
        let before = self.current.clone();
        draw_lines(&mut self.current, w, color, lines);
        self.total = difference_partial(self.cfg.metric, &self.target, &before, &self.current, w, self.total, lines);
        self.score = score_of(self.cfg.metric, self.total, w, h);
        self.shapes.push(st.shape);
        self.colors.push(color);
        self.scores.push(self.score);
        self.gpu.set_current(&self.current);
        let t = self.base_transform();
        st.shape.draw(&mut self.canvas, &Self::paint(color), t);
    }

    pub fn svg(&self) -> String {
        svg_of(self.sw, self.sh, self.scale, self.bg, &self.shapes, &self.colors)
    }

    /// Output-size frames, one each time the score improved by `score_delta`.
    pub fn frames(&self, score_delta: f64) -> Vec<Pixmap> {
        let mut pm = Self::new_canvas(self.canvas.width(), self.canvas.height(), self.bg);
        let mut out = vec![pm.clone()];
        let t = self.base_transform();
        let mut previous = 10.0;
        for (i, s) in self.shapes.iter().enumerate() {
            s.draw(&mut pm, &Self::paint(self.colors[i]), t);
            let score = self.scores[i];
            if previous - score >= score_delta {
                previous = score;
                out.push(pm.clone());
            }
        }
        out
    }
}
