//! Resolution: from a work (a space of possibilities) to an edition (one draw).
//! After this step no undrawn distribution remains — except `~~` grains,
//! which are deterministic functions of the point and the seed.

use std::collections::HashMap;
use std::f64::consts::{PI, TAU};
use std::sync::Arc;

use rand::{Rng, RngCore, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::ast::*;
use crate::error::{Error, Res, Span};
use crate::library::Module;

pub const MAX_ATTEMPTS: u32 = 1000;
const MAX_DEPTH: usize = 16;
pub const RENDER_KINDS: &[&str] = &["image", "sound", "video", "sculpture", "midi"];
const EVENT_ATTRS: &[&str] = &["x", "y", "t", "intensity", "size"];

// ───────────────────────────── distributions ─────────────────────────────

#[derive(Clone, Debug)]
pub enum Dist {
    Uniform(f64, f64),
    Normal(f64, f64),
    Beta(f64, f64),
    Poisson(f64),
    Exponential(f64),
}

// The samplers are written here on top of `libm` (pure Rust maths) rather
// than taken from a library that calls the platform's maths: `sin`, `exp` or
// `ln` can differ in their last bit between operating systems and WebAssembly,
// and a draw must give the same value everywhere for a seed to replay the same
// edition in the browser and on the command line.

/// Uniform in (0, 1], never 0, so it can go through `ln`.
fn open01<R: Rng + ?Sized>(r: &mut R) -> f64 {
    1.0 - r.random::<f64>()
}

/// Standard normal (Box–Muller).
fn std_normal<R: Rng + ?Sized>(r: &mut R) -> f64 {
    let (u, v) = (open01(r), r.random::<f64>());
    libm::sqrt(-2.0 * libm::log(u)) * libm::cos(TAU * v)
}

/// Gamma(k, 1), Marsaglia & Tsang (2000).
fn gamma<R: Rng + ?Sized>(k: f64, r: &mut R) -> f64 {
    if k < 1.0 {
        return gamma(k + 1.0, r) * libm::pow(open01(r), 1.0 / k);
    }
    let d = k - 1.0 / 3.0;
    let c = 1.0 / libm::sqrt(9.0 * d);
    loop {
        let x = std_normal(r);
        let v = 1.0 + c * x;
        if v <= 0.0 {
            continue;
        }
        let v = v * v * v;
        let u = open01(r);
        if libm::log(u) < 0.5 * x * x + d - d * v + d * libm::log(v) {
            return d * v;
        }
    }
}

/// Poisson: multiplication for small λ, transformed rejection (Hörmann's PTRS) otherwise.
fn poisson<R: Rng + ?Sized>(lambda: f64, r: &mut R) -> f64 {
    if lambda < 30.0 {
        let limit = libm::exp(-lambda);
        let (mut k, mut p) = (0.0, r.random::<f64>());
        while p > limit {
            k += 1.0;
            p *= r.random::<f64>();
        }
        return k;
    }
    let slam = libm::sqrt(lambda);
    let loglam = libm::log(lambda);
    let b = 0.931 + 2.53 * slam;
    let a = -0.059 + 0.02483 * b;
    let inv_alpha = 1.1239 + 1.1328 / (b - 3.4);
    let vr = 0.9277 - 3.6224 / (b - 2.0);
    loop {
        let u = r.random::<f64>() - 0.5;
        let v = open01(r);
        let us = 0.5 - u.abs();
        let k = libm::floor((2.0 * a / us + b) * u + lambda + 0.43);
        if us >= 0.07 && v <= vr {
            return k;
        }
        if k < 0.0 || (us < 0.013 && v > us) {
            continue;
        }
        let lhs = libm::log(v) + libm::log(inv_alpha) - libm::log(a / (us * us) + b);
        if lhs <= -lambda + k * loglam - libm::lgamma(k + 1.0) {
            return k;
        }
    }
}

impl Dist {
    /// Parameters are validated at construction.
    pub fn draw<R: Rng + ?Sized>(&self, r: &mut R) -> f64 {
        match *self {
            Dist::Uniform(a, b) => a + (b - a) * r.random::<f64>(),
            Dist::Normal(m, s) => m + s * std_normal(r),
            Dist::Beta(a, b) => {
                let (x, y) = (gamma(a, r), gamma(b, r));
                x / (x + y)
            }
            Dist::Poisson(l) => poisson(l, r),
            Dist::Exponential(l) => -libm::log(open01(r)) / l,
        }
    }
}

// ───────────────────────────── fields ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Builtin {
    Sin,
    Cos,
    Tan,
    Abs,
    Sqrt,
    Exp,
    Ln,
    Floor,
    Fract,
    Sign,
    Min,
    Max,
    Atan2,
    Step,
    Clamp,
    Mix,
    Smoothstep,
    Distance,
    Noise,
}

impl Builtin {
    fn lookup(name: &str) -> Option<(Builtin, usize)> {
        use Builtin::*;
        Some(match name {
            "sin" => (Sin, 1),
            "cos" => (Cos, 1),
            "tan" => (Tan, 1),
            "abs" => (Abs, 1),
            "sqrt" => (Sqrt, 1),
            "exp" => (Exp, 1),
            "ln" => (Ln, 1),
            "floor" => (Floor, 1),
            "fract" => (Fract, 1),
            "sign" => (Sign, 1),
            "min" => (Min, 2),
            "max" => (Max, 2),
            "atan2" => (Atan2, 2),
            "step" => (Step, 2),
            "clamp" => (Clamp, 3),
            "mix" => (Mix, 3),
            "smoothstep" => (Smoothstep, 3),
            "distance" => (Distance, 4),
            "noise" => (Noise, 3),
            _ => return None,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Event {
    pub x: f64,
    pub y: f64,
    pub t: f64,
    pub intensity: f64,
    pub size: f64,
    /// A note read from a MIDI file keeps its pitch (a MIDI note number): a
    /// `notes` layer plays it as written, whatever its height, scale or key.
    pub pitch: Option<f64>,
    /// …and its length, in seconds.
    pub length: Option<f64>,
}

/// A resolved field: a function of (x, y, t) whose `~` draws have all been made.
#[derive(Clone, Debug)]
pub enum Field {
    Const(f64),
    X,
    Y,
    T,
    Neg(Box<Field>),
    Bin(BinOp, Box<Field>, Box<Field>),
    Call(Builtin, Vec<Field>),
    /// `~~d`: a different draw at every point, yet reproducible (hashed).
    Grain { dist: Dist, id: u64 },
    Ref(Arc<Field>),
    /// A pattern seen as a field: a "long exposure" of its events.
    Pattern(Arc<Vec<Event>>),
    /// Evaluates `inner` at moved coordinates (x', y'), themselves fields of
    /// the original point. Every transform (move, rotate, tile, warp…) is one.
    Remap { inner: Arc<Field>, x: Box<Field>, y: Box<Field> },
    /// Evaluates `inner` with its own seed: each instance of a work brought in
    /// with `use` keeps its own grain and noise, distinct from its siblings'.
    Reseed { inner: Arc<Field>, seed: u64 },
    /// A bitmap (text or picture) of width `width`, centred on (cx, cy) and
    /// turned by `angle` radians; its height follows the bitmap's proportions.
    Raster { img: Arc<crate::raster::Raster>, cx: Box<Field>, cy: Box<Field>, width: Box<Field>, angle: Box<Field> },
    /// A value along time, sampled evenly from t = 0 to t = 1 (a sound's loudness…).
    Curve(Arc<Vec<f32>>),
    /// `inner`, already computed at every pixel of one frame grid (see
    /// [`Field::cached_for_frames`]). Off that grid, `inner` is evaluated.
    Cache { inner: Arc<Field>, grid: Arc<FrameCache> },
    /// A shared part, remembered at the last point it was evaluated: a name
    /// used three times at the same pixel is computed once. `id` is unique.
    Memo { inner: Arc<Field>, id: u64 },
    /// Inside a `grow` rule: the previous generation of grow field `k`.
    State(usize),
    /// One generation of a grid, read cell by cell (no smoothing).
    Grid { data: Arc<Vec<f64>>, res: usize, di: i64, dj: i64 },
    /// A grown field: its generations, smoothly interpolated in space and time.
    Grow { data: Arc<GrowData>, k: usize },
    /// `at(field, time)`: `inner` seen at another moment, `time` (itself a field).
    Retime { inner: Arc<Field>, time: Box<Field> },
    /// `timeline([…])`: scenes one after another, with transitions.
    Timeline(crate::timeline::Shared<Arc<Field>>),
    /// One transition frozen at `p` of its way: `a` and `b` already seen at
    /// their own moments (a timeline folded for one frame).
    Blend { kind: crate::timeline::Kind, p: f64, clock: f64, seed: u64, a: Arc<Field>, b: Arc<Field> },
}

/// The timeline a field is, through the sharing a `let` adds.
fn timeline_of(f: &Field) -> Option<crate::timeline::Shared<Arc<Field>>> {
    match f {
        Field::Timeline(tl) => Some(tl.clone()),
        Field::Ref(inner) | Field::Memo { inner, .. } => timeline_of(inner),
        _ => None,
    }
}

/// What a transition's taps add up to, reading A and B through `read`.
pub fn blend_taps(kind: crate::timeline::Kind, p: f64, clock: f64, seed: u64, x: f64, y: f64, read: impl Fn(bool, f64, f64) -> f64) -> f64 {
    use crate::timeline::Source;
    crate::timeline::taps(kind, p, x, y, clock, seed)
        .iter()
        .map(|t| {
            t.weight
                * match t.source {
                    Source::A => read(true, t.x, t.y),
                    Source::B => read(false, t.x, t.y),
                    Source::Flat(v) => v,
                }
        })
        .sum()
}

/// The recorded generations of a `grow` block.
#[derive(Debug)]
pub struct GrowData {
    pub res: usize,
    /// How many generations were kept, evenly spaced from the first to the last.
    pub snaps: usize,
    /// For each field: `snaps` grids of res × res values, one after the other.
    pub fields: Vec<Vec<f32>>,
}

impl GrowData {
    /// The `k`-th field at one moment, as a grid: the two kept generations
    /// around `t`, blended, like `sample` in time.
    fn moment(&self, k: usize, t: f64) -> Vec<f64> {
        let s = t.clamp(0.0, 1.0) * (self.snaps - 1) as f64;
        let j0 = (s.floor() as usize).min(self.snaps - 1);
        let j1 = (j0 + 1).min(self.snaps - 1);
        let ft = s - j0 as f64;
        let cells = self.res * self.res;
        let g = &self.fields[k];
        (0..cells)
            .map(|c| {
                let a = g[j0 * cells + c] as f64;
                if ft == 0.0 { a } else { a + (g[j1 * cells + c] as f64 - a) * ft }
            })
            .collect()
    }

    /// Bilinear in space (the grid wraps around, like a torus), linear in time.
    fn sample(&self, k: usize, p: [f64; 3]) -> f64 {
        let n = self.res;
        let s = p[2].clamp(0.0, 1.0) * (self.snaps - 1) as f64;
        let j0 = (s.floor() as usize).min(self.snaps - 1);
        let j1 = (j0 + 1).min(self.snaps - 1);
        let ft = s - j0 as f64;
        let (u, v) = (p[0] * n as f64 - 0.5, p[1] * n as f64 - 0.5);
        if !u.is_finite() || !v.is_finite() {
            return 0.0;
        }
        let (fu, fv) = (u.floor(), v.floor());
        let (ax, ay) = (u - fu, v - fv);
        let wrap = |a: f64| a.rem_euclid(n as f64) as usize;
        let (i0, i1, r0, r1) = (wrap(fu), wrap(fu + 1.0), wrap(fv), wrap(fv + 1.0));
        let g = &self.fields[k];
        let at = |j: usize| {
            let b = j * n * n;
            let c = |r: usize, i: usize| g[b + r * n + i] as f64;
            let top = c(r0, i0) + (c(r0, i1) - c(r0, i0)) * ax;
            let bot = c(r1, i0) + (c(r1, i1) - c(r1, i0)) * ax;
            top + (bot - top) * ay
        };
        let a = at(j0);
        if ft == 0.0 { a } else { a + (at(j1) - a) * ft }
    }
}

const MEMO_SLOTS: usize = 4096;
static MEMO_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

thread_local! {
    static MEMO: std::cell::RefCell<Vec<(u64, [f64; 3], u64, f64)>> =
        std::cell::RefCell::new(vec![(0, [0.0; 3], 0, 0.0); MEMO_SLOTS]);
}

/// The values of a field that doesn't change with time, at every pixel of a
/// `w`×`h` frame laid out as in [`crate::media::sample_frame`].
#[derive(Debug)]
pub struct FrameCache {
    pub w: usize,
    pub h: usize,
    pub vals: Vec<f64>,
}

impl FrameCache {
    fn lookup(&self, p: [f64; 3]) -> Option<f64> {
        let s = self.w.min(self.h) as f64;
        let (ox, oy) = (0.5 - self.w as f64 / (2.0 * s), 0.5 - self.h as f64 / (2.0 * s));
        let (fx, fy) = (((p[0] - ox) * s - 0.5).round(), ((p[1] - oy) * s - 0.5).round());
        if fx < 0.0 || fy < 0.0 || fx >= self.w as f64 || fy >= self.h as f64 {
            return None;
        }
        // Only exactly on the grid: the same arithmetic as sample_frame.
        if ox + (fx + 0.5) / s != p[0] || oy + (fy + 0.5) / s != p[1] {
            return None;
        }
        Some(self.vals[fy as usize * self.w + fx as usize])
    }
}

/// What a field reads: the position (x or y) and the time.
#[derive(Clone, Copy, Default)]
struct Reads {
    xy: bool,
    t: bool,
}

impl std::ops::BitOr for Reads {
    type Output = Reads;
    fn bitor(self, o: Reads) -> Reads {
        Reads { xy: self.xy || o.xy, t: self.t || o.t }
    }
}

type Memo<T> = HashMap<(*const Field, u64), T>;

impl Field {
    fn reads(&self, memo: &mut HashMap<*const Field, Reads>) -> Reads {
        let xy = Reads { xy: true, t: false };
        match self {
            Field::Const(_) => Reads::default(),
            Field::X | Field::Y => xy,
            Field::T => Reads { xy: false, t: true },
            Field::Neg(a) => a.reads(memo),
            Field::Bin(_, a, b) => a.reads(memo) | b.reads(memo),
            Field::Call(_, args) => args.iter().fold(Reads::default(), |r, a| r | a.reads(memo)),
            Field::Grain { .. } => Reads { xy: true, t: true },
            Field::Ref(f) => {
                let key = Arc::as_ptr(f);
                if let Some(r) = memo.get(&key) {
                    return *r;
                }
                let r = f.reads(memo);
                memo.insert(key, r);
                r
            }
            Field::Pattern(_) => xy,
            Field::Remap { inner, x, y } => {
                let (i, c) = (inner.reads(memo), x.reads(memo) | y.reads(memo));
                // `inner` sees moved coordinates: it reads x, y (and their
                // time) only through them.
                if i.xy { Reads { xy: c.xy, t: i.t || c.t } } else { i }
            }
            Field::Reseed { inner, .. } => inner.reads(memo),
            Field::Raster { cx, cy, width, angle, .. } => {
                xy | cx.reads(memo) | cy.reads(memo) | width.reads(memo) | angle.reads(memo)
            }
            Field::Cache { inner, .. } => Reads { xy: true, t: inner.reads(memo).t },
            Field::Memo { inner, .. } => inner.reads(memo),
            Field::State(_) | Field::Grid { .. } => xy,
            Field::Grow { .. } => Reads { xy: true, t: true },
            Field::Curve(_) => Reads { xy: false, t: true },
            Field::Retime { inner, time } => {
                let (i, tm) = (inner.reads(memo), time.reads(memo));
                // the inner field sees the time only through `time`
                if i.t { Reads { xy: i.xy || tm.xy, t: tm.t } } else { i }
            }
            Field::Timeline(_) => Reads { xy: true, t: true },
            Field::Blend { a, b, .. } => Reads { xy: true, t: a.reads(memo).t || b.reads(memo).t },
        }
    }

    /// Wraps a shared part so that it is computed once per point.
    pub fn memo(inner: Field) -> Field {
        let id = MEMO_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Field::Memo { inner: Arc::new(inner), id }
    }

    /// Debugging: a census of the distinct nodes, by kind.
    pub fn census(&self) -> String {
        fn walk(f: &Field, seen: &mut std::collections::HashSet<*const Field>, n: &mut HashMap<&'static str, usize>) {
            let k = match f {
                Field::Const(_) => "const", Field::X | Field::Y | Field::T => "var", Field::Neg(_) => "neg",
                Field::Bin(..) => "bin", Field::Call(..) => "call", Field::Grain { .. } => "grain",
                Field::Ref(_) => "ref", Field::Pattern(_) => "pattern", Field::Remap { .. } => "remap",
                Field::Reseed { .. } => "reseed", Field::Raster { .. } => "raster", Field::Cache { .. } => "cache",
                Field::Memo { .. } => "memo",
                Field::State(_) => "state", Field::Grid { .. } => "grid", Field::Grow { .. } => "grow",
                Field::Retime { .. } => "retime", Field::Curve(_) => "curve",
                Field::Timeline(_) => "timeline", Field::Blend { .. } => "blend",
            };
            *n.entry(k).or_default() += 1;
            match f {
                Field::Neg(a) => walk(a, seen, n),
                Field::Bin(_, a, b) => { walk(a, seen, n); walk(b, seen, n) }
                Field::Call(_, a) => a.iter().for_each(|a| walk(a, seen, n)),
                Field::Ref(r) | Field::Memo { inner: r, .. } | Field::Reseed { inner: r, .. } => {
                    if seen.insert(Arc::as_ptr(r)) { walk(r, seen, n) }
                }
                Field::Remap { inner, x, y } => { walk(inner, seen, n); walk(x, seen, n); walk(y, seen, n) }
                Field::Raster { cx, cy, width, angle, .. } => { walk(cx, seen, n); walk(cy, seen, n); walk(width, seen, n); walk(angle, seen, n) }
                _ => {}
            }
        }
        let mut n = HashMap::new();
        walk(self, &mut std::collections::HashSet::new(), &mut n);
        let mut v: Vec<_> = n.into_iter().collect();
        v.sort();
        format!("{v:?} cost={}", self.cost(&mut HashMap::new()))
    }

    /// Roughly how much work one evaluation takes (capped).
    fn cost(&self, memo: &mut HashMap<*const Field, usize>) -> usize {
        const CAP: usize = 4096;
        let c = match self {
            Field::Neg(a) => 1 + a.cost(memo),
            Field::Bin(_, a, b) => 1 + a.cost(memo) + b.cost(memo),
            Field::Call(_, args) => 1 + args.iter().map(|a| a.cost(memo)).sum::<usize>(),
            Field::Ref(f) | Field::Memo { inner: f, .. } => {
                let key = Arc::as_ptr(f);
                if let Some(c) = memo.get(&key) {
                    return *c;
                }
                let c = f.cost(memo);
                memo.insert(key, c);
                c
            }
            Field::Remap { inner, x, y } => 1 + inner.cost(memo) + x.cost(memo) + y.cost(memo),
            Field::Reseed { inner, .. } => inner.cost(memo),
            Field::Pattern(e) => 4 * e.len(),
            Field::Raster { .. } => 24,
            Field::Retime { inner, time } => 1 + inner.cost(memo) + time.cost(memo),
            Field::Timeline(tl) => 8 + tl.scenes.iter().map(|s| s.source.cost(memo)).max().unwrap_or(0),
            Field::Blend { a, b, .. } => 8 + a.cost(memo) + b.cost(memo),
            _ => 1,
        };
        c.min(CAP)
    }

    /// The same field at a fixed moment `t`: every part that doesn't depend
    /// on the position (a moving circle's centre, a fade) becomes a number,
    /// computed once instead of at every pixel. Shared parts stay shared.
    pub fn at_time(&self, t: f64, seed: u64) -> Field {
        let mut reads = HashMap::new();
        let mut done = Memo::new();
        self.fold_t(t, seed, &mut reads, &mut done)
    }

    fn fold_t(&self, t: f64, seed: u64, reads: &mut HashMap<*const Field, Reads>, done: &mut Memo<Arc<Field>>) -> Field {
        if !self.reads(reads).xy {
            return Field::Const(self.eval([0.5, 0.5, t], seed));
        }
        let mut f = |a: &Field| Box::new(a.fold_t(t, seed, reads, done));
        match self {
            Field::Neg(a) => Field::Neg(f(a)),
            Field::Bin(op, a, b) => Field::Bin(*op, f(a), f(b)),
            Field::Call(b, args) => Field::Call(*b, args.iter().map(|a| *f(a)).collect()),
            Field::Ref(r) => {
                let key = (Arc::as_ptr(r), seed);
                if let Some(d) = done.get(&key) {
                    return Field::Ref(d.clone());
                }
                let folded = r.fold_t(t, seed, reads, done);
                let d = if folded.cost(&mut HashMap::new()) >= 24 {
                    Arc::new(Field::memo(folded))
                } else {
                    Arc::new(folded)
                };
                done.insert(key, d.clone());
                Field::Ref(d)
            }
            Field::Remap { inner, x, y } => {
                Field::Remap { inner: Arc::new(*f(inner)), x: f(x), y: f(y) }
            }
            Field::Reseed { inner, seed: s } => {
                Field::Reseed { inner: Arc::new(inner.fold_t(t, *s, reads, done)), seed: *s }
            }
            Field::Raster { img, cx, cy, width, angle } => {
                Field::Raster { img: img.clone(), cx: f(cx), cy: f(cy), width: f(width), angle: f(angle) }
            }
            Field::Retime { inner, time } => {
                let time = f(time);
                match time.constant() {
                    // one moment for the whole frame: the inner field at that moment
                    Some(c) => inner.at_time(c, seed),
                    None => Field::Retime { inner: inner.clone(), time },
                }
            }
            Field::Timeline(tl) => match tl.at(t) {
                crate::timeline::Moment::Scene { index, t: lt } => tl.scenes[index].source.fold_t(lt, seed, reads, done),
                crate::timeline::Moment::Cross { a, ta, b, tb, p, kind } => Field::Blend {
                    kind,
                    p,
                    clock: t * tl.length(),
                    seed: tl.seed,
                    a: Arc::new(tl.scenes[a].source.fold_t(ta, seed, reads, done)),
                    b: Arc::new(tl.scenes[b].source.fold_t(tb, seed, reads, done)),
                },
            },
            // A grown field held at one moment: that generation, as a grid.
            // Left as it is, it would go on reading the frame's own time.
            Field::Grow { data, k } => Field::Grid { data: Arc::new(data.moment(*k, t)), res: data.res, di: 0, dj: 0 },
            other => other.clone(),
        }
    }

    /// Prepares a field for many frames of the same `w`×`h` size: the largest
    /// parts that don't change with time, and that are read at the pixel
    /// itself (not through a transform), are computed once for the whole
    /// animation. At most `budget` such parts are kept.
    pub fn cached_for_frames(&self, w: usize, h: usize, seed: u64, budget: usize) -> Field {
        let mut reads = HashMap::new();
        let mut done = Memo::new();
        let mut left = budget;
        self.cache_static(w, h, seed, &mut reads, &mut done, &mut left)
    }

    fn cache_static(
        &self,
        w: usize,
        h: usize,
        seed: u64,
        reads: &mut HashMap<*const Field, Reads>,
        done: &mut Memo<Arc<Field>>,
        left: &mut usize,
    ) -> Field {
        let r = self.reads(reads);
        let trivial = matches!(self, Field::Const(_) | Field::X | Field::Y | Field::T | Field::Cache { .. });
        // Only parts worth a whole frame of memory: a few nodes are cheaper to recompute.
        if r.xy && !r.t && !trivial && *left > 0 && self.cost(&mut HashMap::new()) >= 64 {
            *left -= 1;
            let vals = crate::media::sample_frame(self, w, h, 0.0, seed);
            return Field::Cache { inner: Arc::new(self.clone()), grid: Arc::new(FrameCache { w, h, vals }) };
        }
        if !r.xy || !r.t {
            return self.clone();
        }
        let mut f = |a: &Field| Box::new(a.cache_static(w, h, seed, reads, done, left));
        match self {
            Field::Neg(a) => Field::Neg(f(a)),
            Field::Bin(op, a, b) => Field::Bin(*op, f(a), f(b)),
            Field::Call(b, args) => Field::Call(*b, args.iter().map(|a| *f(a)).collect()),
            Field::Ref(rf) => {
                let key = (Arc::as_ptr(rf), seed);
                if let Some(d) = done.get(&key) {
                    return Field::Ref(d.clone());
                }
                let d = Arc::new(rf.cache_static(w, h, seed, reads, done, left));
                done.insert(key, d.clone());
                Field::Ref(d)
            }
            // A transform's coordinates are read at the pixel; what it moves is not.
            Field::Remap { inner, x, y } => Field::Remap { inner: inner.clone(), x: f(x), y: f(y) },
            Field::Reseed { inner, seed: s } => {
                Field::Reseed { inner: Arc::new(inner.cache_static(w, h, *s, reads, done, left)), seed: *s }
            }
            other => other.clone(),
        }
    }
}

impl Field {
    pub fn eval(&self, p: [f64; 3], seed: u64) -> f64 {
        match self {
            Field::Const(c) => *c,
            Field::X => p[0],
            Field::Y => p[1],
            Field::T => p[2],
            Field::Neg(a) => -a.eval(p, seed),
            Field::Bin(op, a, b) => apply_bin(*op, a.eval(p, seed), b.eval(p, seed)),
            Field::Call(f, args) => {
                let mut v = [0.0; 4];
                for (k, a) in args.iter().enumerate() {
                    v[k] = a.eval(p, seed);
                }
                apply_builtin(*f, &v[..args.len()], seed)
            }
            Field::Grain { dist, id } => {
                let h = hash(&[seed, *id, p[0].to_bits(), p[1].to_bits(), p[2].to_bits()]);
                dist.draw(&mut SplitMix(h))
            }
            Field::Ref(f) => f.eval(p, seed),
            Field::Remap { inner, x, y } => inner.eval([x.eval(p, seed), y.eval(p, seed), p[2]], seed),
            Field::Reseed { inner, seed } => inner.eval(p, *seed),
            Field::Raster { img, cx, cy, width, angle } => {
                let w = width.eval(p, seed);
                let h = w * img.aspect();
                let (dx, dy) = (p[0] - cx.eval(p, seed), p[1] - cy.eval(p, seed));
                let a = angle.eval(p, seed);
                let (s, c) = (libm::sin(a), libm::cos(a));
                let (u, v) = (dx * c + dy * s, -dx * s + dy * c);
                img.sample(u / w + 0.5, v / h + 0.5)
            }
            Field::Cache { inner, grid } => grid.lookup(p).unwrap_or_else(|| inner.eval(p, seed)),
            Field::State(_) => 0.0,
            Field::Grid { data, res, di, dj } => {
                let n = *res as i64;
                let cell = |v: f64| {
                    let t = v as i64; // a floor without the library call
                    if (t as f64) > v { t - 1 } else { t }
                };
                let i = (cell(p[0] * n as f64) + di).rem_euclid(n) as usize;
                let j = (cell(p[1] * n as f64) + dj).rem_euclid(n) as usize;
                data[j * *res + i]
            }
            Field::Grow { data, k } => data.sample(*k, p),
            Field::Curve(c) => curve_at(c, p[2]),
            Field::Retime { inner, time } => inner.eval([p[0], p[1], time.eval(p, seed)], seed),
            Field::Timeline(tl) => match tl.at(p[2]) {
                crate::timeline::Moment::Scene { index, t } => tl.scenes[index].source.eval([p[0], p[1], t], seed),
                crate::timeline::Moment::Cross { a, ta, b, tb, p: q, kind } => {
                    blend_taps(kind, q, p[2] * tl.length(), tl.seed, p[0], p[1], |first, x, y| {
                        if first { tl.scenes[a].source.eval([x, y, ta], seed) } else { tl.scenes[b].source.eval([x, y, tb], seed) }
                    })
                }
            },
            Field::Blend { kind, p: q, clock, seed: s, a, b } => {
                blend_taps(*kind, *q, *clock, *s, p[0], p[1], |first, x, y| if first { a.eval([x, y, p[2]], seed) } else { b.eval([x, y, p[2]], seed) })
            }
            Field::Memo { inner, id } => {
                let k = (*id as usize) % MEMO_SLOTS;
                let hit = MEMO.with(|m| {
                    let e = m.borrow()[k];
                    (e.0 == *id && e.1 == p && e.2 == seed).then_some(e.3)
                });
                hit.unwrap_or_else(|| {
                    let v = inner.eval(p, seed);
                    MEMO.with(|m| m.borrow_mut()[k] = (*id, p, seed, v));
                    v
                })
            }
            Field::Pattern(evs) => evs
                .iter()
                .map(|e| {
                    let (dx, dy) = (p[0] - e.x, p[1] - e.y);
                    let (d2, s2) = (dx * dx + dy * dy, e.size * e.size);
                    // beyond 4σ the contribution is < 0.04 %: skip it
                    if d2 > 16.0 * s2 { 0.0 } else { e.intensity * libm::exp(-d2 / (2.0 * s2)) }
                })
                .sum(),
        }
    }

    pub fn constant(&self) -> Option<f64> {
        match self {
            Field::Const(c) => Some(*c),
            Field::Ref(f) => f.constant(),
            Field::Memo { inner, .. } => inner.constant(),
            Field::Remap { inner, .. } => inner.constant(),
            Field::Reseed { inner, .. } => inner.constant(),
            _ => None,
        }
    }

    pub fn pattern(&self) -> Option<&Arc<Vec<Event>>> {
        match self {
            Field::Pattern(p) => Some(p),
            Field::Ref(f) => f.pattern(),
            Field::Reseed { inner, .. } => inner.pattern(),
            _ => None,
        }
    }
}

pub fn apply_bin_pub(op: BinOp, a: f64, b: f64) -> f64 {
    apply_bin(op, a, b)
}

pub fn apply_builtin_pub(f: Builtin, v: &[f64], seed: u64) -> f64 {
    apply_builtin(f, v, seed)
}

fn apply_bin(op: BinOp, a: f64, b: f64) -> f64 {
    let truth = |c: bool| if c { 1.0 } else { 0.0 };
    match op {
        BinOp::Add => a + b,
        BinOp::Sub => a - b,
        BinOp::Mul => a * b,
        BinOp::Div => a / b,
        BinOp::Mod => a.rem_euclid(b),
        BinOp::Pow => libm::pow(a, b),
        BinOp::Lt => truth(a < b),
        BinOp::Gt => truth(a > b),
        BinOp::Le => truth(a <= b),
        BinOp::Ge => truth(a >= b),
        BinOp::Eq => truth(a == b),
        BinOp::Ne => truth(a != b),
        BinOp::And => truth(a != 0.0 && b != 0.0),
        BinOp::Or => truth(a != 0.0 || b != 0.0),
    }
}

fn apply_builtin(f: Builtin, v: &[f64], seed: u64) -> f64 {
    use Builtin::*;
    match f {
        Sin => libm::sin(v[0]),
        Cos => libm::cos(v[0]),
        Tan => libm::tan(v[0]),
        Abs => v[0].abs(),
        Sqrt => v[0].sqrt(),
        Exp => libm::exp(v[0]),
        Ln => libm::log(v[0]),
        Floor => v[0].floor(),
        Fract => v[0] - v[0].floor(),
        Sign => v[0].signum(),
        Min => v[0].min(v[1]),
        Max => v[0].max(v[1]),
        Atan2 => libm::atan2(v[0], v[1]),
        Step => if v[1] >= v[0] { 1.0 } else { 0.0 },
        Clamp => v[0].clamp(v[1].min(v[2]), v[1].max(v[2])),
        Mix => v[0] + (v[1] - v[0]) * v[2],
        Smoothstep => {
            let t = ((v[2] - v[0]) / (v[1] - v[0])).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        }
        Distance => ((v[0] - v[2]).powi(2) + (v[1] - v[3]).powi(2)).sqrt(),
        Noise => value_noise(v[0], v[1], v[2], seed),
    }
}

/// A tiny generator for grains, identical on every platform (unlike `SmallRng`,
/// which is a different algorithm on 32-bit targets such as WebAssembly).
struct SplitMix(u64);

impl RngCore for SplitMix {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        splitmix(self.0)
    }
    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }
    fn fill_bytes(&mut self, dst: &mut [u8]) {
        for chunk in dst.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

fn splitmix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The value of a `~~` grain at a point: the same draw as `Field::eval` makes.
pub fn grain_value(dist: &Dist, id: u64, p: [f64; 3], seed: u64) -> f64 {
    let h = hash(&[seed, id, p[0].to_bits(), p[1].to_bits(), p[2].to_bits()]);
    dist.draw(&mut SplitMix(h))
}

/// A curve's value at time t (clamped to 0–1), between its samples.
pub fn curve_at(c: &[f32], t: f64) -> f64 {
    let n = c.len();
    if n == 0 {
        return 0.0;
    }
    let x = t.clamp(0.0, 1.0) * (n - 1) as f64;
    let i = x as usize;
    if i + 1 >= n {
        return c[n - 1] as f64;
    }
    let f = x - i as f64;
    c[i] as f64 * (1.0 - f) + c[i + 1] as f64 * f
}

pub fn hash(vals: &[u64]) -> u64 {
    vals.iter().fold(0xA1EA, |h, v| splitmix(h ^ v))
}

/// Smooth 3D value noise in [-1, 1], unique to each edition.
pub fn noise_at(x: f64, y: f64, z: f64, seed: u64) -> f64 {
    value_noise(x, y, z, seed)
}

fn value_noise(x: f64, y: f64, z: f64, seed: u64) -> f64 {
    let (xi, yi, zi) = (x.floor(), y.floor(), z.floor());
    let smooth = |t: f64| t * t * (3.0 - 2.0 * t);
    let (sx, sy, sz) = (smooth(x - xi), smooth(y - yi), smooth(z - zi));
    let corner = |dx: f64, dy: f64, dz: f64| {
        let h = hash(&[
            seed ^ 0xB0B,
            (xi + dx) as i64 as u64,
            (yi + dy) as i64 as u64,
            (zi + dz) as i64 as u64,
        ]);
        (h >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    };
    let lerp = |a: f64, b: f64, t: f64| a + (b - a) * t;
    let plane = |dz: f64| {
        lerp(
            lerp(corner(0., 0., dz), corner(1., 0., dz), sx),
            lerp(corner(0., 1., dz), corner(1., 1., dz), sx),
            sy,
        )
    };
    lerp(plane(0.0), plane(1.0), sz)
}

/// Runs a `grow` block: generation 0 from `starts`, then each generation from
/// the one before through `nexts`, keeping evenly spaced generations.
fn simulate(starts: &[Field], nexts: &[Field], res: usize, steps: usize, seed: u64) -> GrowData {
    let n = res;
    let cells = n * n;
    let count = starts.len();
    // At most ~64 million values kept (f32), and never more than 600 moments.
    let snaps = (steps + 1).min((64_000_000 / (cells * count)).clamp(2, 600));
    let target = |j: usize| ((j as f64) * steps as f64 / (snaps - 1) as f64).round() as usize;
    let grid = |f: &Field, t: f64| -> Vec<f64> {
        // compiled once per generation, then run at every cell
        let prog = crate::compile::Program::new(&f.at_time(t, seed), seed);
        crate::media::par_map(n, |j| {
            let y = (j as f64 + 0.5) / n as f64;
            let mut slots = prog.slots(t);
            (0..n)
                .map(|i| {
                    let v = prog.run(&mut slots, (i as f64 + 0.5) / n as f64, y);
                    if v.is_finite() { v } else { 0.0 }
                })
                .collect::<Vec<f64>>()
        })
        .concat()
    };
    // What a rule reads that never changes (a map of the chemistry, a mask)
    // is computed once for the whole run, not at every generation.
    let nexts: Vec<Field> = {
        let mut memo = HashMap::new();
        nexts.iter().map(|f| precompute_static(f, n, seed, &grid, &mut memo)).collect()
    };
    let mut fields: Vec<Vec<f32>> = vec![Vec::with_capacity(snaps * cells); count];
    let mut cur: Vec<Arc<Vec<f64>>> = starts.iter().map(|f| Arc::new(grid(f, 0.0))).collect();
    let keep = |fields: &mut Vec<Vec<f32>>, cur: &[Arc<Vec<f64>>]| {
        for (k, g) in cur.iter().enumerate() {
            fields[k].extend(g.iter().map(|v| *v as f32));
        }
    };
    keep(&mut fields, &cur);
    let mut j = 1;
    for g in 0..steps {
        let t = g as f64 / steps as f64;
        let next: Vec<Arc<Vec<f64>>> = nexts
            .iter()
            .map(|f| Arc::new(grid(&bind_state(f, &cur, n, &mut HashMap::new()), t)))
            .collect();
        cur = next;
        while j < snaps && target(j) == g + 1 {
            keep(&mut fields, &cur);
            j += 1;
        }
    }
    GrowData { res: n, snaps, fields }
}

/// Does a field read the previous generation (`State`)?
fn has_state(f: &Field, memo: &mut HashMap<*const Field, bool>) -> bool {
    match f {
        Field::State(_) => true,
        Field::Neg(a) => has_state(a, memo),
        Field::Bin(_, a, b) => has_state(a, memo) || has_state(b, memo),
        Field::Call(_, args) => args.iter().any(|a| has_state(a, memo)),
        Field::Ref(r) | Field::Memo { inner: r, .. } | Field::Reseed { inner: r, .. } => {
            let key = Arc::as_ptr(r);
            if let Some(v) = memo.get(&key) {
                return *v;
            }
            let v = has_state(r, memo);
            memo.insert(key, v);
            v
        }
        Field::Remap { inner, x, y } => has_state(inner, memo) || has_state(x, memo) || has_state(y, memo),
        Field::Raster { cx, cy, width, angle, .. } => [cx, cy, width, angle].iter().any(|a| has_state(a, memo)),
        Field::Retime { inner, time } => has_state(inner, memo) || has_state(time, memo),
        _ => false,
    }
}

/// Replaces the parts of a grow rule that depend neither on the previous
/// generation nor on time by their values on the grid, computed once.
fn precompute_static(
    f: &Field,
    n: usize,
    seed: u64,
    grid: &dyn Fn(&Field, f64) -> Vec<f64>,
    memo: &mut HashMap<*const Field, Arc<Field>>,
) -> Field {
    let r = f.reads(&mut HashMap::new());
    let trivial = matches!(f, Field::Const(_) | Field::X | Field::Y | Field::T | Field::Grid { .. } | Field::State(_));
    if r.xy && !r.t && !trivial && !has_state(f, &mut HashMap::new()) && f.cost(&mut HashMap::new()) >= 6 && std::env::var("ALEA_NOPRE").is_err() {
        return Field::Grid { data: Arc::new(grid(f, 0.0)), res: n, di: 0, dj: 0 };
    }
    let mut p = |a: &Field| Box::new(precompute_static(a, n, seed, grid, memo));
    match f {
        Field::Neg(a) => Field::Neg(p(a)),
        Field::Bin(op, a, b) => Field::Bin(*op, p(a), p(b)),
        Field::Call(c, args) => Field::Call(*c, args.iter().map(|a| *p(a)).collect()),
        Field::Ref(rf) => {
            let key = Arc::as_ptr(rf);
            if let Some(d) = memo.get(&key) {
                return Field::Ref(d.clone());
            }
            let d = Arc::new(precompute_static(rf, n, seed, grid, memo));
            memo.insert(key, d.clone());
            Field::Ref(d)
        }
        // Inside a transform the points are moved: leave it as it is.
        other => other.clone(),
    }
}

/// The previous generation put in place of `State(k)`.
fn bind_state(f: &Field, cur: &[Arc<Vec<f64>>], res: usize, memo: &mut HashMap<*const Field, Arc<Field>>) -> Field {
    let mut b = |a: &Field| Box::new(bind_state(a, cur, res, memo));
    match f {
        Field::State(k) => Field::Grid { data: cur[*k].clone(), res, di: 0, dj: 0 },
        Field::Neg(a) => Field::Neg(b(a)),
        Field::Bin(op, x, y) => Field::Bin(*op, b(x), b(y)),
        Field::Call(c, args) => Field::Call(*c, args.iter().map(|a| *b(a)).collect()),
        Field::Ref(r) => {
            let key = Arc::as_ptr(r);
            if let Some(d) = memo.get(&key) {
                return Field::Ref(d.clone());
            }
            let d = Arc::new(bind_state(r, cur, res, memo));
            memo.insert(key, d.clone());
            Field::Ref(d)
        }
        Field::Remap { inner, x, y } => {
            // A neighbour of the previous generation: read its cell directly.
            let offset = |e: &Field, axis: &Field| match e {
                Field::Bin(BinOp::Add, a, c) if std::mem::discriminant(a.as_ref()) == std::mem::discriminant(axis) => {
                    c.constant().map(|c| c * res as f64).filter(|v| (v - v.round()).abs() < 1e-9).map(|v| v.round() as i64)
                }
                _ => None,
            };
            if let Field::State(k) = inner.as_ref() {
                if let (Some(di), Some(dj)) = (offset(x, &Field::X), offset(y, &Field::Y)) {
                    return Field::Grid { data: cur[*k].clone(), res, di, dj };
                }
            }
            let key = Arc::as_ptr(inner);
            let inner = match memo.get(&key) {
                Some(d) => d.clone(),
                None => {
                    let d = Arc::new(bind_state(inner, cur, res, memo));
                    memo.insert(key, d.clone());
                    d
                }
            };
            let (x, y) = (bind_state(x, cur, res, memo), bind_state(y, cur, res, memo));
            Field::Remap { inner, x: Box::new(x), y: Box::new(y) }
        }
        Field::Reseed { inner, seed } => Field::Reseed { inner: Arc::new(bind_state(inner, cur, res, memo)), seed: *seed },
        Field::Raster { img, cx, cy, width, angle } => {
            Field::Raster { img: img.clone(), cx: b(cx), cy: b(cy), width: b(width), angle: b(angle) }
        }
        other => other.clone(),
    }
}

pub const MOTION: &[&str] = &["at", "ease", "keys", "progress", "sequence", "lfo", "orbit"];
pub const LFO_SHAPES: &[&str] = &["sine", "triangle", "saw", "square", "pulse"];
pub const FILTERS: &[&str] = &["blur", "pixelate", "edges", "relief", "posterize", "film", "vignette", "bloom", "chroma"];
pub const EASINGS: &[&str] = &["linear", "in", "out", "in-out", "sine", "back", "elastic", "bounce"];

fn add(a: Field, b: Field) -> Field {
    fold(Field::Bin(BinOp::Add, Box::new(a), Box::new(b)))
}
fn sub(a: Field, b: Field) -> Field {
    fold(Field::Bin(BinOp::Sub, Box::new(a), Box::new(b)))
}
fn mul(a: Field, b: Field) -> Field {
    fold(Field::Bin(BinOp::Mul, Box::new(a), Box::new(b)))
}
fn call(b: Builtin, args: Vec<Field>) -> Field {
    fold(Field::Call(b, args))
}

/// From 0 (before `start`) to 1 (after `end`), in a straight line between.
fn progress_field(start: Field, end: Field, time: Field) -> Field {
    let span = share_field(sub(end, start.clone()));
    let safe = call(Builtin::Max, vec![span, Field::Const(1e-9)]);
    call(Builtin::Clamp, vec![fold(Field::Bin(BinOp::Div, Box::new(sub(time, start)), Box::new(safe))), Field::Const(0.0), Field::Const(1.0)])
}

/// An easing curve, from 0 to 1 as `u` goes from 0 to 1.
fn ease_field(u: Field, kind: &str) -> Field {
    let c = Field::Const;
    let u = share_field(call(Builtin::Clamp, vec![u, c(0.0), c(1.0)]));
    let cube = |v: Field| { let v = share_field(v); mul(mul(v.clone(), v.clone()), v) };
    let square = |v: Field| { let v = share_field(v); mul(v.clone(), v) };
    match kind {
        "linear" => u,
        "in" => cube(u),
        "out" => sub(c(1.0), cube(sub(c(1.0), u))),
        "in-out" => call(Builtin::Smoothstep, vec![c(0.0), c(1.0), u]),
        "sine" => sub(c(0.5), mul(c(0.5), call(Builtin::Cos, vec![mul(c(PI), u)]))),
        "back" => {
            // overshoots a little, then settles
            let (c1, c3) = (1.70158, 2.70158);
            let v = share_field(sub(u, c(1.0)));
            add(c(1.0), add(mul(c(c3), cube(v.clone())), mul(c(c1), square(v))))
        }
        "elastic" => {
            // 2^(-10u) · sin((10u − 0.75) · 2π/3) + 1, exactly 0 at the start
            let decay = call(Builtin::Exp, vec![mul(c(-10.0 * std::f64::consts::LN_2), u.clone())]);
            let wave = call(Builtin::Sin, vec![mul(sub(mul(c(10.0), u.clone()), c(0.75)), c(TAU / 3.0))]);
            let e = add(mul(decay, wave), c(1.0));
            // the formula is not exactly 0 at u = 0 in floating point: hold it
            mul(e, call(Builtin::Step, vec![c(1e-12), u]))
        }
        _ => {
            // bounce: four parabolas touching 1; the lowest one is the ball
            let n1 = 7.5625;
            let d1 = 2.75;
            let arc = |shift: f64, top: f64| add(mul(c(n1), square(sub(u.clone(), c(shift / d1)))), c(top));
            let a = mul(c(n1), square(u.clone()));
            call(Builtin::Min, vec![call(Builtin::Min, vec![a, arc(1.5, 0.75)]), call(Builtin::Min, vec![arc(2.25, 0.9375), arc(2.625, 0.984375)])])
        }
    }
}

/// Applies `f` to a value, or to every value of a list.
fn map_fields(v: Val, span: Span, f: &dyn Fn(Field) -> Field) -> Res<Val> {
    match v {
        Val::Field(x) => Ok(share(Val::Field(f(x)))),
        Val::List(items) => Ok(Val::List(Arc::new(items.iter().map(|i| map_fields(i.clone(), span, f)).collect::<Res<Vec<_>>>()?))),
        other => Err(Error::new(format!("expected a value or a list, found {}", kind_of(&other)), span)),
    }
}

/// Matches arguments to parameter names: unnamed ones first, in order, then named ones.
fn bind_slots<'a>(name: &str, names: &[&str], args: &'a [Arg]) -> Res<Vec<Option<&'a Expr>>> {
    let mut slots: Vec<Option<&Expr>> = vec![None; names.len()];
    let mut named_seen = false;
    for (k, a) in args.iter().enumerate() {
        let slot = match &a.name {
            None if named_seen => return Err(Error::new("unnamed arguments must come before named ones", a.val.span)),
            None => k,
            Some(n) => {
                named_seen = true;
                names.iter().position(|p| p == n).ok_or_else(|| {
                    Error::new(format!("`{name}` has no parameter `{n}` — it has: {}", names.join(", ")), a.val.span)
                })?
            }
        };
        if slot >= names.len() {
            return Err(Error::new(format!("`{name}` takes at most {} arguments: {}", names.len(), names.join(", ")), a.val.span));
        }
        if slots[slot].is_some() {
            return Err(Error::new(format!("`{}` given twice", names[slot]), a.val.span));
        }
        slots[slot] = Some(&a.val);
    }
    Ok(slots)
}

fn share_field(f: Field) -> Field {
    match share(Val::Field(f)) {
        Val::Field(f) => f,
        _ => unreachable!(),
    }
}

fn point_of(v: &Val, span: Span) -> Res<(Field, Field)> {
    match v {
        Val::List(p) if p.len() == 2 => match (&p[0], &p[1]) {
            (Val::Field(x), Val::Field(y)) => Ok((x.clone(), y.clone())),
            _ => Err(Error::new("a point is two values, [x, y]", span)),
        },
        other => Err(Error::new(format!("expected a point [x, y], found {}", kind_of(other)), span)),
    }
}

/// The length of each segment of a path, the whole length, and where each
/// segment starts (the sum of the ones before).
fn path_lengths_full(pts: &[(Field, Field)]) -> (Vec<Field>, Field, Vec<Field>) {
    let mut lengths = Vec::new();
    let mut starts = Vec::new();
    let mut c = Field::Const(0.0);
    for w in pts.windows(2) {
        let l = share_field(fold(Field::Call(Builtin::Distance, vec![w[0].0.clone(), w[0].1.clone(), w[1].0.clone(), w[1].1.clone()])));
        starts.push(c.clone());
        c = share_field(fold(Field::Bin(BinOp::Add, Box::new(c), Box::new(l.clone()))));
        lengths.push(l);
    }
    (lengths, c, starts)
}

fn path_lengths(pts: &[(Field, Field)]) -> (Vec<Field>, Field) {
    let (l, total, _) = path_lengths_full(pts);
    (l, total)
}

/// Arithmetic on lists works element by element; a single value applies to
/// every element.
fn bin_val(op: BinOp, a: Val, b: Val, span: Span) -> Res<Val> {
    if matches!(a, Val::Signal(_)) || matches!(b, Val::Signal(_)) {
        return signal_bin(op, a, b, span);
    }
    match (a, b) {
        (Val::Field(x), Val::Field(y)) => Ok(Val::Field(fold(Field::Bin(op, Box::new(x), Box::new(y))))),
        (Val::List(x), Val::List(y)) => {
            if x.len() != y.len() {
                return Err(Error::new(format!("these lists have different lengths ({} and {})", x.len(), y.len()), span));
            }
            let v = x.iter().zip(y.iter()).map(|(p, q)| bin_val(op, p.clone(), q.clone(), span)).collect::<Res<Vec<_>>>()?;
            Ok(Val::List(Arc::new(v)))
        }
        (Val::List(x), y @ Val::Field(_)) => {
            Ok(Val::List(Arc::new(x.iter().map(|p| bin_val(op, p.clone(), y.clone(), span)).collect::<Res<Vec<_>>>()?)))
        }
        (x @ Val::Field(_), Val::List(y)) => {
            Ok(Val::List(Arc::new(y.iter().map(|q| bin_val(op, x.clone(), q.clone(), span)).collect::<Res<Vec<_>>>()?)))
        }
        (x, y) => {
            let bad = if matches!(x, Val::Field(_) | Val::List(_)) { y } else { x };
            if matches!(bad, Val::Synth(_)) {
                return Err(Error::new("a synth is an instrument: give it to `instrument:` in `notes`, `drone` or `arp`", span));
            }
            Err(Error::new(format!("{} can't be used in a computation", kind_of(&bad)), span))
        }
    }
}

/// A signal of a synth, from a signal or a fixed number.
fn as_signal(v: Val, span: Span) -> Res<Arc<crate::synth::Sig>> {
    match v {
        Val::Signal(s) => Ok(s),
        Val::Field(f) => match f.constant() {
            Some(c) => Ok(Arc::new(crate::synth::Sig::Const(c))),
            None => Err(Error::new(
                "a synth plays sound, not pictures: this value depends on x, y, t or a `~~` grain. \
                 Use a number, a `~` draw, or a value of the note (`note.freq`, `note.velocity`, `note.time`)",
                span,
            )),
        },
        Val::Dist(_) => Err(Error::new("this is a distribution, not a value: put `~` in front of it to draw one", span)),
        other => Err(Error::new(format!("{} can't go into a synth", kind_of(&other)), span)),
    }
}

fn signal_bin(op: BinOp, a: Val, b: Val, span: Span) -> Res<Val> {
    use crate::synth::{Op2, Sig};
    let op = match op {
        BinOp::Add => Op2::Add,
        BinOp::Sub => Op2::Sub,
        BinOp::Mul => Op2::Mul,
        BinOp::Div => Op2::Div,
        _ => return Err(Error::new("in a synth, signals are combined with + - * / (comparisons and powers apply to fixed numbers)", span)),
    };
    let (a, b) = (as_signal(a, span)?, as_signal(b, span)?);
    if let (Some(x), Some(y)) = (a.constant(), b.constant()) {
        let v = match op {
            Op2::Add => x + y,
            Op2::Sub => x - y,
            Op2::Mul => x * y,
            Op2::Div => x / y,
        };
        return Ok(Val::Signal(Arc::new(Sig::Const(v))));
    }
    Ok(Val::Signal(Arc::new(Sig::Bin(op, a, b))))
}

fn neg_val(v: Val, span: Span) -> Res<Val> {
    if let Val::Signal(s) = v {
        return Ok(Val::Signal(Arc::new(crate::synth::Sig::Neg(s))));
    }
    match v {
        Val::Field(f) => Ok(Val::Field(fold(Field::Neg(Box::new(f))))),
        Val::List(items) => Ok(Val::List(Arc::new(items.iter().map(|i| neg_val(i.clone(), span)).collect::<Res<Vec<_>>>()?))),
        other => Err(Error::new(format!("{} can't be used in a computation", kind_of(&other)), span)),
    }
}

/// A function on values; given lists, it applies element by element.
fn call_val(b: Builtin, vs: &[Val], span: Span) -> Res<Val> {
    let len = vs.iter().find_map(|v| if let Val::List(l) = v { Some(l.len()) } else { None });
    match len {
        None => {
            let mut fs = Vec::with_capacity(vs.len());
            for v in vs {
                match v {
                    Val::Field(f) => fs.push(f.clone()),
                    Val::Dist(_) => return Err(Error::new("this is a distribution, not a value: put `~` in front of it to draw one", span)),
                    other => return Err(Error::new(format!("{} can't be used in a computation", kind_of(other)), span)),
                }
            }
            Ok(Val::Field(fold(Field::Call(b, fs))))
        }
        Some(n) => {
            let mut out = Vec::with_capacity(n);
            for k in 0..n {
                let mut row = Vec::with_capacity(vs.len());
                for v in vs {
                    row.push(match v {
                        Val::List(l) if l.len() == n => l[k].clone(),
                        Val::List(l) => {
                            return Err(Error::new(format!("these lists have different lengths ({n} and {})", l.len()), span));
                        }
                        other => other.clone(),
                    });
                }
                out.push(call_val(b, &row, span)?);
            }
            Ok(Val::List(Arc::new(out)))
        }
    }
}

/// sum, mean, minimum, maximum of a list (of numbers or fields); stddev of numbers.
fn reduce_list(name: &str, items: &[Val], span: Span) -> Res<Val> {
    if items.is_empty() {
        return match name {
            "sum" => Ok(Val::Field(Field::Const(0.0))),
            _ => Err(Error::new(format!("`{name}` of an empty list"), span)),
        };
    }
    let mut acc: Option<Val> = None;
    for v in items {
        acc = Some(match acc {
            None => v.clone(),
            Some(a) => match name {
                "sum" | "mean" | "stddev" => bin_val(BinOp::Add, a, v.clone(), span)?,
                "minimum" => call_val(Builtin::Min, &[a, v.clone()], span)?,
                _ => call_val(Builtin::Max, &[a, v.clone()], span)?,
            },
        });
    }
    let acc = acc.unwrap();
    let n = Val::Field(Field::Const(items.len() as f64));
    match name {
        "mean" => bin_val(BinOp::Div, acc, n, span),
        "stddev" => {
            let mean = bin_val(BinOp::Div, acc, n.clone(), span)?;
            let mut sq: Option<Val> = None;
            for v in items {
                let d = bin_val(BinOp::Sub, v.clone(), mean.clone(), span)?;
                let d2 = bin_val(BinOp::Mul, d.clone(), d, span)?;
                sq = Some(match sq {
                    None => d2,
                    Some(s) => bin_val(BinOp::Add, s, d2, span)?,
                });
            }
            let var = bin_val(BinOp::Div, sq.unwrap(), n, span)?;
            call_val(Builtin::Sqrt, &[var], span)
        }
        _ => Ok(acc),
    }
}

/// Constant folding: `2 * 3` becomes `6`, `sin(~uniform(…))` becomes a number.
pub(crate) fn fold(f: Field) -> Field {
    let all_const = match &f {
        Field::Neg(a) => a.constant().is_some(),
        Field::Bin(_, a, b) => a.constant().is_some() && b.constant().is_some(),
        Field::Call(b, args) => *b != Builtin::Noise && args.iter().all(|a| a.constant().is_some()),
        _ => false,
    };
    if all_const { Field::Const(f.eval([0.0; 3], 0)) } else { f }
}

/// Samples a field on a grid, for the aggregates used in constraints.
fn samples(f: &Field, seed: u64) -> Vec<f64> {
    const N: usize = 24;
    let mut v = Vec::with_capacity(N * N * 4);
    for k in 0..4 {
        for j in 0..N {
            for i in 0..N {
                let p = [(i as f64 + 0.5) / N as f64, (j as f64 + 0.5) / N as f64, k as f64 / 3.0];
                let x = f.eval(p, seed);
                if x.is_finite() {
                    v.push(x);
                }
            }
        }
    }
    v
}

// ───────────────────────────── values & editions ─────────────────────────────

#[derive(Clone, Debug)]
pub enum Val {
    Field(Field),
    Str(String),
    Dist(Dist),
    /// `[a, b, c]`; a point is a list of two numbers.
    List(Arc<Vec<Val>>),
    /// `let f(a, b) = …`
    Func(Arc<FuncDef>),
    /// A layer of sound: `drone(…)`, `notes(…)`, `texture(…)`.
    Sound(Arc<crate::sound::Layer>),
    /// A field in colour, or paintings laid out: `paint`, `mosaic`, `place`, `overlay`.
    Paint(Arc<crate::paint::Paint>),
    /// What came in: an image, a sound or a text (`input()`).
    Input(Arc<crate::input::Input>),
    /// `meter(tempo, bars)`: how long a piece is, in bars.
    Meter(crate::harmony::Meter),
    /// `chords(…)`: a progression of chords over the work.
    Harmony(Arc<crate::harmony::Harmony>),
    /// Inside `synth { … }`: a signal, one unit of the patch (`saw(note.freq)`).
    Signal(Arc<crate::synth::Sig>),
    /// `synth { … }`: an instrument, for `notes`, `drone` and `arp`.
    Synth(Arc<crate::synth::Synth>),
    /// `scene(work, seconds)`: a scene of a timeline.
    Scene(Arc<SceneSpec>),
    /// `fade(seconds)`, `glitch(seconds)`…: a transition of a timeline.
    Transition(crate::timeline::Transition),
}

/// A scene before it is placed on a timeline.
#[derive(Debug)]
pub struct SceneSpec {
    pub source: Val,
    pub seconds: f64,
    pub from: f64,
    pub to: f64,
}

/// A function written in alea: its parameters, its body, and the names it
/// could see where it was written.
#[derive(Debug)]
pub struct FuncDef {
    pub name: String,
    pub params: Vec<Param>,
    pub body: Expr,
    pub env: HashMap<String, Val>,
}

const MAX_LIST: usize = 100_000;

fn kind_of(v: &Val) -> &'static str {
    match v {
        Val::Field(_) => "a value",
        Val::Str(_) => "a text",
        Val::Dist(_) => "a distribution",
        Val::List(_) => "a list",
        Val::Func(_) => "a function",
        Val::Sound(_) => "a sound",
        Val::Paint(_) => "a painting",
        Val::Input(i) => i.kind_name(),
        Val::Meter(_) => "a meter",
        Val::Harmony(_) => "a progression",
        Val::Signal(_) => "a signal of a synth",
        Val::Synth(_) => "a synth",
        Val::Scene(_) => "a scene",
        Val::Transition(_) => "a transition",
    }
}

/// Formats a number for a text: whole numbers without decimals, padded with
/// zeros to `pad` digits; others with up to six decimals.
fn format_number(v: f64, pad: usize) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        let n = v as i64;
        let digits = format!("{}", n.abs());
        let digits = if digits.len() < pad { format!("{}{digits}", "0".repeat(pad - digits.len())) } else { digits };
        if n < 0 { format!("-{digits}") } else { digits }
    } else {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

#[derive(Debug)]
pub struct Render {
    pub kind: String,
    pub span: Span,
    pub positional: Vec<(Val, Span)>,
    pub named: HashMap<String, (Val, Span)>,
    /// The size of the image input the work read, if any: the canvas's default.
    pub canvas: Option<(usize, usize)>,
    /// The duration of the sound input the work read, if any: a video's default.
    pub length: Option<f64>,
}

/// An edition: the work once drawn. Nothing random remains in it except
/// what is derived deterministically from `seed`.
#[derive(Debug)]
pub struct Edition {
    pub name: String,
    pub seed: u64,
    pub attempts: u32,
    pub renders: Vec<Render>,
    /// The inputs the work read (an edition is its seed and these).
    pub inputs: Vec<Arc<crate::input::Input>>,
}

/// Draws an edition with values given to the work's parameters (by name),
/// as another work calling it would; the others keep their defaults.
pub fn resolve_with(module: &Module, seed: u64, given: &HashMap<String, Val>) -> Res<Edition> {
    crate::input::reset_used();
    crate::timeline::reset_hint();
    let o = draw_work(module, seed, given, false, 0)?;
    Ok(Edition { name: module.work.name.clone(), seed, attempts: o.attempts, renders: o.renders, inputs: crate::input::used() })
}

pub fn resolve(module: &Module, seed: u64) -> Res<Edition> {
    crate::input::reset_used();
    crate::timeline::reset_hint();
    let o = draw_work(module, seed, &HashMap::new(), false, 0)?;
    Ok(Edition { name: module.work.name.clone(), seed, attempts: o.attempts, renders: o.renders, inputs: crate::input::used() })
}

/// The synth a work gives as its `output`, drawn as edition `seed` (for the
/// FM-1: `alea bass.alea --fm1 bass.syx`).
pub fn resolve_synth(module: &Module, seed: u64) -> Res<Arc<crate::synth::Synth>> {
    crate::input::reset_used();
    crate::timeline::reset_hint();
    let o = draw_work(module, seed, &HashMap::new(), true, 0)?;
    match o.output {
        Some(Val::Synth(s)) => Ok(s),
        Some(other) => Err(Error::bare(format!(
            "the work's `output` is {}, not a synth: a patch for the FM-1 is a work whose output is a `synth {{ … }}`",
            kind_of(&other)
        ))),
        None => Err(Error::bare("the work has no `output`: a patch for the FM-1 is a work whose output is a `synth { … }`")),
    }
}

struct Outcome {
    renders: Vec<Render>,
    output: Option<Val>,
    attempts: u32,
}

/// Draws one edition of a work. When the work is a component (called from
/// another work), its renders are skipped and its constraints are retried
/// locally: only this component is redrawn, not the piece around it.
fn draw_work(m: &Module, seed: u64, given: &HashMap<String, Val>, component: bool, depth: usize) -> Res<Outcome> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut failures: Vec<(Span, u32)> = Vec::new();
    for attempt in 1..=MAX_ATTEMPTS {
        let mut r = Resolver { rng: &mut rng, env: HashMap::new(), next_id: 0, seed, module: m, depth, grid: None, in_synth: 0 };
        match r.run(&m.work, given, component)? {
            Ok((renders, output)) => return Ok(Outcome { renders, output, attempts: attempt }),
            Err(span) => match failures.iter_mut().find(|(s, _)| *s == span) {
                Some((_, n)) => *n += 1,
                None => failures.push((span, 1)),
            },
        }
    }
    let (span, _) = failures.into_iter().max_by_key(|(_, n)| *n).unwrap();
    Err(Error::new(
        format!("constraint never satisfied in {MAX_ATTEMPTS} attempts — the space of possibilities may be empty"),
        span,
    ))
}

pub(crate) struct Resolver<'a> {
    pub(crate) rng: &'a mut ChaCha8Rng,
    env: HashMap<String, Val>,
    pub(crate) next_id: u64,
    seed: u64,
    pub(crate) module: &'a Module,
    depth: usize,
    /// Inside a `grow` rule: the grid's cells per side (for `neighbours` & co).
    grid: Option<usize>,
    /// Inside `synth { … }`: oscillators, envelopes and filters are named.
    in_synth: usize,
}

fn reseed(v: Val, seed: u64) -> Val {
    match v {
        Val::Field(f) if f.constant().is_none() => Val::Field(Field::Reseed { inner: Arc::new(f), seed }),
        Val::List(items) => Val::List(Arc::new(items.iter().map(|i| reseed(i.clone(), seed)).collect())),
        other => other,
    }
}

/// Shares a non-constant field behind an `Arc` so references stay cheap.
fn share(v: Val) -> Val {
    match v {
        Val::Field(f) if f.constant().is_none() && !matches!(f, Field::Ref(_) | Field::Pattern(_)) => {
            Val::Field(Field::Ref(Arc::new(f)))
        }
        Val::Field(f) => match f.constant() {
            Some(k) => Val::Field(Field::Const(k)),
            None => Val::Field(f),
        },
        Val::List(items) => Val::List(Arc::new(items.iter().map(|i| share(i.clone())).collect())),
        other => other,
    }
}

impl Resolver<'_> {
    /// `Ok(Err(span))` means the constraint at `span` failed: draw again.
    #[allow(clippy::type_complexity)]
    fn run(
        &mut self,
        w: &Work,
        given: &HashMap<String, Val>,
        component: bool,
    ) -> Res<Result<(Vec<Render>, Option<Val>), Span>> {
        for p in &w.params {
            let v = match (given.get(&p.name), &p.default) {
                (Some(v), _) => v.clone(),
                (None, Some(d)) => share(self.lower(d)?),
                (None, None) => {
                    return Err(Error::new(
                        format!(
                            "parameter `{}` has no default value, so this work can't run on its own — \
                             give it one (`{} = …`) or use this work from another one",
                            p.name, p.name
                        ),
                        p.span,
                    ));
                }
            };
            self.env.insert(p.name.clone(), v);
        }
        let mut renders = Vec::new();
        let mut output: Option<Val> = None;
        for s in &w.stmts {
            match s {
                Stmt::Output { val, span } => {
                    if output.is_some() {
                        return Err(Error::new("a work has only one `output`", *span));
                    }
                    let v = match share(self.lower(val)?) {
                        // an instrument: named after the work (`Marimba()` plays as "marimba")
                        Val::Synth(sy) if sy.name == "synth" => Val::Synth(Arc::new(sy.named(&self.module.work.name.to_lowercase()))),
                        v => v,
                    };
                    if !matches!(v, Val::Field(_) | Val::Paint(_) | Val::Synth(_)) {
                        return Err(Error::new("`output` must be a shape, texture, field, pattern, painting or synth", val.span));
                    }
                    self.env.insert("output".into(), v.clone());
                    output = Some(v);
                }
                Stmt::Render { .. } if component => {}
                Stmt::Let { name, val, .. } => {
                    let v = match self.lower(val)? {
                        // `let pad = synth { … }`: the synth is called `pad` (in MIDI files, in the plugin)
                        Val::Synth(sy) => Val::Synth(Arc::new(sy.named(name))),
                        v => v,
                    };
                    self.env.insert(name.clone(), share(v));
                }
                Stmt::Func { name, params, body, .. } => {
                    // It sees the names given so far, not itself: no endless calls.
                    let def = FuncDef { name: name.clone(), params: params.clone(), body: body.clone(), env: self.env.clone() };
                    self.env.insert(name.clone(), Val::Func(Arc::new(def)));
                }
                Stmt::Field { name, val, .. } => {
                    let f = self.field(val)?;
                    self.env.insert(name.clone(), share(Val::Field(f)));
                }
                Stmt::Pattern { name, count, attrs, .. } => {
                    let evs = self.pattern(count, attrs)?;
                    self.env.insert(name.clone(), Val::Field(Field::Pattern(Arc::new(evs))));
                }
                Stmt::Grow { size, steps, rules, span } => self.grow(size.as_ref(), steps.as_ref(), rules, *span)?,
                Stmt::Constraint { val, span } => {
                    let v = self.scalar(val, "a constraint")?;
                    if v == 0.0 || v.is_nan() {
                        return Ok(Err(*span));
                    }
                }
                Stmt::Render { kind, args, span } => {
                    if !RENDER_KINDS.contains(&kind.as_str()) {
                        return Err(Error::new(
                            format!("unknown render kind `{kind}` — available: {}", RENDER_KINDS.join(", ")),
                            *span,
                        ));
                    }
                    let mut positional = Vec::new();
                    let mut named = HashMap::new();
                    for a in args {
                        let v = self.lower(&a.val)?;
                        match &a.name {
                            None => positional.push((v, a.val.span)),
                            Some(n) => {
                                if named.insert(n.clone(), (v, a.val.span)).is_some() {
                                    return Err(Error::new(format!("argument `{n}` given twice"), a.val.span));
                                }
                            }
                        }
                    }
                    let (canvas, length) = crate::input::hints();
                    let length = length.or_else(crate::timeline::hint);
                    renders.push(Render { kind: kind.clone(), span: *span, positional, named, canvas, length });
                }
            }
        }
        if renders.is_empty() && !component {
            return Err(Error::bare(if output.is_some() {
                "this work has an `output` but no `render`: it is meant to be used by another work — \
                 to run it on its own, add `render image(output)`"
            } else {
                "the work contains no `render`: nothing to produce"
            }));
        }
        Ok(Ok((renders, output)))
    }

    /// `Moon(size: 0.3)`: draws a fresh edition of another work and returns its output.
    fn call_work(&mut self, m: &Arc<Module>, args: &[Arg], span: Span) -> Res<Val> {
        let w = &m.work;
        if self.depth >= MAX_DEPTH {
            return Err(Error::new(format!("works are nested more than {MAX_DEPTH} levels deep"), span));
        }
        if !w.stmts.iter().any(|s| matches!(s, Stmt::Output { .. })) {
            return Err(Error::new(
                format!("`{}` has no `output`, so it can't be used inside another work — add `output …` to it", w.name),
                span,
            ));
        }
        let names: Vec<&str> = w.params.iter().map(|p| p.name.as_str()).collect();
        let mut given: HashMap<String, Val> = HashMap::new();
        let mut named_seen = false;
        for (k, a) in args.iter().enumerate() {
            let name = match &a.name {
                None if named_seen => {
                    return Err(Error::new("unnamed arguments must come before named ones", a.val.span));
                }
                None => match names.get(k) {
                    Some(n) => n.to_string(),
                    None => {
                        let list = if names.is_empty() { "none".to_string() } else { names.join(", ") };
                        return Err(Error::new(
                            format!("`{}` takes {} parameter(s): {list}", w.name, names.len()),
                            a.val.span,
                        ));
                    }
                },
                Some(n) => {
                    named_seen = true;
                    if !names.contains(&n.as_str()) {
                        let list = if names.is_empty() { "none".to_string() } else { names.join(", ") };
                        return Err(Error::new(
                            format!("`{}` has no parameter `{n}` — it has: {list}", w.name),
                            a.val.span,
                        ));
                    }
                    n.clone()
                }
            };
            // A field handed over keeps the caller's seed, so it looks the same inside.
            let v = reseed(share(self.lower(&a.val)?), self.seed);
            if given.insert(name.clone(), v).is_some() {
                return Err(Error::new(format!("parameter `{name}` given twice"), a.val.span));
            }
        }
        if let Some(p) = w.params.iter().find(|p| p.default.is_none() && !given.contains_key(&p.name)) {
            return Err(Error::new(format!("`{}` needs a value for `{}`", w.name, p.name), span));
        }
        // A new draw on every call, yet fully determined by the caller's seed.
        let child_seed = self.rng.random::<u64>();
        let o = draw_work(m, child_seed, &given, true, self.depth + 1).map_err(|e| e.in_file(&m.file, &m.src))?;
        Ok(reseed(o.output.expect("checked above"), child_seed))
    }

    /// `grow over N for S { name = start then next … }`
    fn grow(&mut self, size: Option<&Expr>, steps: Option<&Expr>, rules: &[GrowRule], span: Span) -> Res<()> {
        let whole = |v: f64, lo: f64, hi: f64| v.fract() == 0.0 && v >= lo && v <= hi;
        let res = match size {
            Some(e) => {
                let v = self.scalar(e, "the size of a grow grid")?;
                if !whole(v, 4.0, 1024.0) {
                    return Err(Error::new("`over`: the grid has a whole number of cells per side, from 4 to 1024", e.span));
                }
                v as usize
            }
            None => 128,
        };
        let steps = match steps {
            Some(e) => {
                let v = self.scalar(e, "the number of generations")?;
                if !whole(v, 1.0, 100_000.0) {
                    return Err(Error::new("`for`: a whole number of generations, from 1 to 100 000", e.span));
                }
                v as usize
            }
            None => 200,
        };
        for (k, r) in rules.iter().enumerate() {
            if rules[..k].iter().any(|o| o.name == r.name) {
                return Err(Error::new(format!("`{}` is grown twice in this block", r.name), r.span));
            }
        }
        // Where each field starts: computed before any of them exists.
        let mut starts = Vec::new();
        for r in rules {
            starts.push(self.field(&r.start)?);
        }
        // How each becomes the next: its own name, and its siblings', are the
        // previous generation.
        let saved: Vec<Option<Val>> =
            rules.iter().enumerate().map(|(k, r)| self.env.insert(r.name.clone(), Val::Field(Field::State(k)))).collect();
        let outer = self.grid.replace(res);
        let mut nexts = Vec::new();
        let mut failed = None;
        for r in rules {
            match self.field(&r.next) {
                Ok(f) => nexts.push(f),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        self.grid = outer;
        for (r, old) in rules.iter().zip(saved) {
            match old {
                Some(v) => self.env.insert(r.name.clone(), v),
                None => self.env.remove(&r.name),
            };
        }
        if let Some(e) = failed {
            return Err(e);
        }
        let _ = span;
        let data = Arc::new(simulate(&starts, &nexts, res, steps, self.seed));
        for (k, r) in rules.iter().enumerate() {
            self.env.insert(r.name.clone(), Val::Field(Field::Grow { data: data.clone(), k }));
        }
        Ok(())
    }

    /// `neighbours(f)`, `spread(f)`, `nearby(f, r)`: what is around each cell of a grow grid.
    /// An `instrument:`: one of the built-in names (Ok), or a synth (Err).
    #[allow(clippy::type_complexity)]
    fn instrument(&mut self, e: Option<&Expr>, default: &str, names: &[&str]) -> Res<Result<String, Arc<crate::synth::Synth>>> {
        let Some(e) = e else { return Ok(Ok(default.to_string())) };
        match self.lower(e)? {
            Val::Str(s) if names.contains(&s.as_str()) => Ok(Ok(s)),
            Val::Synth(sy) => Ok(Err(sy)),
            _ => Err(Error::new(format!("`instrument` is one of: {}, or a synth (`synth {{ … }}`)", names.join(", ")), e.span)),
        }
    }

    /// `synth { let … ; sound }`: the `let`s and the sound, with `note` and
    /// the units of a synth in scope; then the patch, compiled.
    fn synth_block(&mut self, lets: &[Stmt], body: &Expr, span: Span) -> Res<Val> {
        use crate::synth::{Sig, Synth};
        let mut saved: Vec<(String, Option<Val>)> = Vec::new();
        saved.push(("note".into(), self.env.insert("note".into(), Val::Signal(Arc::new(Sig::NoteRecord)))));
        self.in_synth += 1;
        let mut result = Ok(None);
        for stmt in lets {
            let (name, v) = match stmt {
                Stmt::Let { name, val, .. } => (name, self.lower(val)),
                Stmt::Func { name, params, body, .. } => {
                    // it sees `note` and the lets before it, as a work's functions do
                    let def = FuncDef { name: name.clone(), params: params.clone(), body: body.clone(), env: self.env.clone() };
                    (name, Ok(Val::Func(Arc::new(def))))
                }
                other => {
                    let at = match other {
                        Stmt::Field { span, .. } | Stmt::Pattern { span, .. } | Stmt::Render { span, .. } | Stmt::Output { span, .. } => *span,
                        _ => span,
                    };
                    (&String::new(), Err(Error::new("a synth holds `let`s and its sound, nothing else", at)))
                }
            };
            match v {
                Ok(v) => saved.push((name.clone(), self.env.insert(name.clone(), v))),
                Err(err) => {
                    result = Err(err);
                    break;
                }
            }
        }
        if result.is_ok() {
            result = self.lower(body).and_then(|v| as_signal(v, body.span)).map(Some);
        }
        self.in_synth -= 1;
        for (name, old) in saved.into_iter().rev() {
            match old {
                Some(v) => self.env.insert(name, v),
                None => self.env.remove(&name),
            };
        }
        let sig = result?.expect("set on success");
        let synth = Synth::new(&sig).map_err(|m| Error::new(m, span))?;
        Ok(Val::Synth(Arc::new(synth)))
    }

    /// The units of a synth: oscillators, envelopes, filters, effects.
    fn synth_unit(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        use crate::synth::{NoteValue, Pass, Sig, Wave};
        let names: &[&str] = match name {
            "sine" | "saw" | "square" | "triangle" => &["freq"],
            "pulse" => &["freq", "width"],
            "noise" => &[],
            "adsr" => &["attack", "decay", "sustain", "release"],
            "perc" => &["attack", "release"],
            "lowpass" | "highpass" | "bandpass" => &["input", "cutoff", "resonance"],
            "delay" => &["input", "time", "feedback", "mix"],
            "drive" => &["input", "amount"],
            _ => &["input", "depth", "rate", "mix"], // chorus
        };
        let slots = bind_slots(name, names, args)?;
        // a signal (or a number), with its default
        let sig = |r: &mut Self, k: usize, default: Option<Sig>| -> Res<Arc<Sig>> {
            match (slots[k], default) {
                (Some(e), _) => as_signal(r.lower(e)?, e.span),
                (None, Some(d)) => Ok(Arc::new(d)),
                (None, None) => Err(Error::new(format!("`{name}` needs its `{}`: `{name}({}, …)`", names[k], names[k]), span)),
            }
        };
        // a fixed number, within its range
        let fixed = |r: &mut Self, k: usize, default: f64, lo: f64, hi: f64| -> Res<f64> {
            match slots[k] {
                None => Ok(default),
                Some(e) => {
                    let fixed_only = || {
                        Error::new(
                            format!(
                                "the `{}` of `{name}` is set once for the whole synth: a number or a `~` draw, \
                                 not a value that moves (a note's value, an oscillator…)",
                                names[k]
                            ),
                            e.span,
                        )
                    };
                    let v = match r.lower(e)? {
                        Val::Signal(sg) => sg.constant().ok_or_else(fixed_only)?,
                        Val::Field(f) => f.constant().ok_or_else(fixed_only)?,
                        other => return Err(Error::new(format!("the `{}` of `{name}` is a number, not {}", names[k], kind_of(&other)), e.span)),
                    };
                    if !(lo..=hi).contains(&v) {
                        return Err(Error::new(format!("the `{}` of `{name}` goes from {lo} to {hi}", names[k]), e.span));
                    }
                    Ok(v)
                }
            }
        };
        let freq = || Some(Sig::Note(NoteValue::Freq));
        let s = match name {
            "sine" | "saw" | "square" | "triangle" | "pulse" => {
                let wave = match name {
                    "sine" => Wave::Sine,
                    "saw" => Wave::Saw,
                    "square" => Wave::Square,
                    "triangle" => Wave::Triangle,
                    _ => Wave::Pulse,
                };
                let f = sig(self, 0, freq())?;
                let width = if name == "pulse" { sig(self, 1, Some(Sig::Const(0.25)))? } else { Arc::new(Sig::Const(0.5)) };
                Sig::Osc { wave, freq: f, width }
            }
            "noise" => Sig::Noise,
            "adsr" => Sig::Adsr {
                attack: fixed(self, 0, 0.01, 0.0, 30.0)?,
                decay: fixed(self, 1, 0.2, 0.0, 30.0)?,
                sustain: fixed(self, 2, 0.7, 0.0, 1.0)?,
                release: fixed(self, 3, 0.3, 0.0, 30.0)?,
            },
            "perc" => Sig::Perc { attack: fixed(self, 0, 0.005, 0.0, 10.0)?, release: fixed(self, 1, 1.0, 0.001, 30.0)? },
            "lowpass" | "highpass" | "bandpass" => Sig::Filter {
                pass: match name {
                    "lowpass" => Pass::Low,
                    "highpass" => Pass::High,
                    _ => Pass::Band,
                },
                input: sig(self, 0, None)?,
                cutoff: sig(self, 1, Some(Sig::Const(1000.0)))?,
                resonance: sig(self, 2, Some(Sig::Const(0.2)))?,
            },
            "delay" => Sig::Delay {
                input: sig(self, 0, None)?,
                time: fixed(self, 1, 0.3, 0.001, 4.0)?,
                feedback: fixed(self, 2, 0.4, 0.0, 0.95)?,
                mix: fixed(self, 3, 0.35, 0.0, 1.0)?,
            },
            "drive" => Sig::Drive { input: sig(self, 0, None)?, amount: sig(self, 1, Some(Sig::Const(0.5)))? },
            _ => Sig::Chorus {
                input: sig(self, 0, None)?,
                depth: fixed(self, 1, 0.5, 0.0, 1.0)?,
                rate: fixed(self, 2, 0.8, 0.01, 20.0)?,
                mix: fixed(self, 3, 0.5, 0.0, 1.0)?,
            },
        };
        Ok(Val::Signal(Arc::new(s)))
    }

    fn grid_helper(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        let Some(res) = self.grid else {
            return Err(Error::new(
                format!("`{name}` looks at the neighbouring cells of a grid: it only exists in a `grow` rule, after `then`"),
                span,
            ));
        };
        if let Some(a) = args.iter().find(|a| a.name.is_some()) {
            return Err(Error::new(format!("`{name}` takes no named argument"), a.val.span));
        }
        let want = if name == "nearby" { 2 } else { 1 };
        if args.len() != want {
            return Err(Error::new(format!("`{name}` expects {want} argument(s), got {}", args.len()), span));
        }
        let f = self.field(&args[0].val)?;
        // A grown name stays bare, so its neighbours can be read cell by cell.
        let f = Arc::new(match f {
            Field::Ref(r) if matches!(r.as_ref(), Field::State(_)) => r.as_ref().clone(),
            other => other,
        });
        let d = 1.0 / res as f64;
        let at = |dx: i32, dy: i32| -> Field {
            if dx == 0 && dy == 0 {
                return Field::Ref(f.clone());
            }
            Field::Remap {
                inner: f.clone(),
                x: Box::new(Field::Bin(BinOp::Add, Box::new(Field::X), Box::new(Field::Const(dx as f64 * d)))),
                y: Box::new(Field::Bin(BinOp::Add, Box::new(Field::Y), Box::new(Field::Const(dy as f64 * d)))),
            }
        };
        let mut terms: Vec<(f64, Field)> = Vec::new();
        match name {
            "neighbours" | "neighbors" => {
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        if dx != 0 || dy != 0 {
                            terms.push((1.0, at(dx, dy)));
                        }
                    }
                }
            }
            "spread" => {
                // The discrete Laplacian: how much the surroundings exceed the cell.
                terms.push((-1.0, at(0, 0)));
                for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                    terms.push((0.2, at(dx, dy)));
                }
                for (dx, dy) in [(1, 1), (1, -1), (-1, 1), (-1, -1)] {
                    terms.push((0.05, at(dx, dy)));
                }
            }
            _ => {
                let r = self.scalar(&args[1].val, "the radius of `nearby`")?;
                if !(r.fract() == 0.0 && (1.0..=12.0).contains(&r)) {
                    return Err(Error::new("`nearby`: the radius is a whole number of cells, from 1 to 12", args[1].val.span));
                }
                let r = r as i32;
                let mut cells = Vec::new();
                for dy in -r..=r {
                    for dx in -r..=r {
                        if dx * dx + dy * dy <= r * r {
                            cells.push((dx, dy));
                        }
                    }
                }
                let w = 1.0 / cells.len() as f64;
                for (dx, dy) in cells {
                    terms.push((w, at(dx, dy)));
                }
            }
        }
        let mut sum: Option<Field> = None;
        for (w, t) in terms {
            let term = if w == 1.0 { t } else { Field::Bin(BinOp::Mul, Box::new(Field::Const(w)), Box::new(t)) };
            sum = Some(match sum {
                None => term,
                Some(acc) => Field::Bin(BinOp::Add, Box::new(acc), Box::new(term)),
            });
        }
        Ok(Val::Field(sum.expect("at least one cell")))
    }

    pub(crate) fn lower(&mut self, e: &Expr) -> Res<Val> {
        Ok(match &e.kind {
            ExprKind::Num(n) => Val::Field(Field::Const(*n)),
            ExprKind::Str(s) => Val::Str(s.clone()),
            ExprKind::Var(v) => match v.as_str() {
                "x" => Val::Field(Field::X),
                "y" => Val::Field(Field::Y),
                "t" => Val::Field(Field::T),
                "pi" => Val::Field(Field::Const(PI)),
                "tau" => Val::Field(Field::Const(TAU)),
                "i" | "n" if !self.env.contains_key(v) => {
                    return Err(Error::new(format!("`{v}` only exists inside a pattern"), e.span));
                }
                _ => self
                    .env
                    .get(v)
                    .cloned()
                    .ok_or_else(|| Error::new(format!("unknown name `{v}`"), e.span))?,
            },
            ExprKind::Neg(a) => {
                let v = self.lower(a)?;
                neg_val(v, a.span)?
            }
            ExprKind::Bin(op, a, b) => {
                let (va, vb) = (self.lower(a)?, self.lower(b)?);
                bin_val(*op, va, vb, e.span)?
            }
            ExprKind::List(items) => {
                let mut v = Vec::with_capacity(items.len());
                for i in items {
                    v.push(share(self.lower(i)?));
                }
                Val::List(Arc::new(v))
            }
            ExprKind::Comprehension { body, loops } => {
                let mut out = Vec::new();
                self.comprehension(body, loops, &mut out, e.span)?;
                Val::List(Arc::new(out))
            }
            ExprKind::Index(base, i) => {
                let items = self.list(base)?;
                let k = self.scalar(i, "an index")?;
                if k.fract() != 0.0 || !k.is_finite() {
                    return Err(Error::new("an index is a whole number: 0 is the first element, -1 the last", i.span));
                }
                let n = items.len() as i64;
                let j = if k < 0.0 { n + k as i64 } else { k as i64 };
                if j < 0 || j >= n {
                    return Err(Error::new(format!("index {k} is outside this list of {n} element(s)"), i.span));
                }
                items[j as usize].clone()
            }
            ExprKind::Member(base, name) => {
                let v = self.lower(base)?;
                match (&v, name.as_str()) {
                    (Val::List(items), "x" | "y") => {
                        if items.len() < 2 {
                            return Err(Error::new(format!("`.{name}` applies to a point, a list of two numbers [x, y]"), base.span));
                        }
                        items[if name == "x" { 0 } else { 1 }].clone()
                    }
                    _ => self.member(v, name, base.span, e.span)?,
                }
            }
            ExprKind::Synth { lets, body } => self.synth_block(lets, body, e.span)?,
            ExprKind::Template(parts) => {
                let mut text = String::new();
                for part in parts {
                    match part {
                        TextPart::Lit(l) => text.push_str(l),
                        TextPart::Value(v, pad) => match self.lower(v)? {
                            Val::Str(s) => text.push_str(&s),
                            Val::Field(f) => match f.constant() {
                                Some(c) => text.push_str(&format_number(c, *pad)),
                                None => return Err(Error::new("a value inside a text must be a fixed number, not a field", v.span)),
                            },
                            other => return Err(Error::new(format!("{} can't go inside a text", kind_of(&other)), v.span)),
                        },
                    }
                }
                Val::Str(text)
            }
            ExprKind::Draw { dist, per_point } => {
                let Val::Dist(d) = self.lower(dist)? else {
                    return Err(Error::new(
                        "`~` applies to a distribution (uniform, normal, beta, poisson, exponential)",
                        dist.span,
                    ));
                };
                if *per_point {
                    self.next_id += 1;
                    Val::Field(Field::Grain { dist: d, id: self.next_id })
                } else {
                    Val::Field(Field::Const(d.draw(&mut *self.rng)))
                }
            }
            ExprKind::Choose(branches) => {
                let mut weights = Vec::with_capacity(branches.len());
                for (w, _) in branches {
                    let x = self.scalar(w, "a weight")?;
                    if !(x >= 0.0 && x.is_finite()) {
                        return Err(Error::new("a weight must be zero or positive", w.span));
                    }
                    weights.push(x);
                }
                let total: f64 = weights.iter().sum();
                if total <= 0.0 {
                    return Err(Error::new("the weights must sum to a positive number", e.span));
                }
                let mut u = self.rng.random::<f64>() * total;
                let mut k = branches.len() - 1;
                for (j, w) in weights.iter().enumerate() {
                    if u < *w {
                        k = j;
                        break;
                    }
                    u -= w;
                }
                self.lower(&branches[k].1)?
            }
            ExprKind::Call(name, args) => self.call(name, args, e.span)?,
        })
    }

    pub(crate) fn field(&mut self, e: &Expr) -> Res<Field> {
        match self.lower(e)? {
            Val::Field(f) => Ok(f),
            Val::List(_) => Err(Error::new(
                "a list can't be used here: take one element (`list[0]`, `point.x`) or combine them (`merge(list)`, `sum(list)`)",
                e.span,
            )),
            Val::Func(f) => Err(Error::new(format!("`{}` is a function: call it, `{}(…)`", f.name, f.name), e.span)),
            Val::Sound(_) => Err(Error::new("a sound can't be used in a computation: give it to `render sound(…)` or a video's `sound:`", e.span)),
            Val::Meter(_) => Err(Error::new("a meter is not a value: take `.length`, `.tempo`, `.bars`, `.bar` or `.beat`", e.span)),
            Val::Harmony(_) => Err(Error::new("a progression is not a value: give it to `harmony:` or `arp(…)`, or take `.index`", e.span)),
            Val::Input(i) => Err(Error::new(
                match i.kind {
                    crate::input::Kind::Image(_) => "an image can't be used in a computation as it is: take one of its channels, `photo.luma`, `photo.red`, `photo.hue`…",
                    crate::input::Kind::Sound(_) => "a sound can't be used in a computation as it is: take a curve, `song.level`, `song.bass`, `band(song, 200, 800)`…",
                    crate::input::Kind::Text(_) => "a text input can't be used in a computation: take `.words`, `.lines` or `.rows`",
                    crate::input::Kind::Midi(_) => "a MIDI file can't be used in a computation as it is: take its notes, `song.notes`, `song.tracks[0]`, or a curve, `song.level`",
                },
                e.span,
            )),
            Val::Paint(_) => Err(Error::new(
                "a painting is already in colour, so it can't be used in a computation: lay it out with `mosaic`, `place` or `overlay`, or render it",
                e.span,
            )),
            Val::Str(_) => Err(Error::new("a string cannot be used in a computation", e.span)),
            Val::Dist(_) => Err(Error::new(
                "this is a distribution, not a value: put `~` in front of it to draw one",
                e.span,
            )),
            Val::Signal(_) => Err(Error::new(
                "this is a signal of a synth: it goes through + - * / and the synth's own units \
                 (sine, saw, square, triangle, pulse, noise, adsr, perc, lowpass, highpass, bandpass, delay, drive, chorus)",
                e.span,
            )),
            Val::Synth(_) => Err(Error::new("a synth is an instrument: give it to `instrument:` in `notes`, `drone` or `arp`", e.span)),
            Val::Scene(_) => Err(Error::new("a scene goes in a timeline: `timeline([scene(a, 4), fade(1), scene(b, 6)])`", e.span)),
            Val::Transition(_) => Err(Error::new("a transition goes between two scenes of a timeline: `timeline([scene(a, 4), fade(1), scene(b, 6)])`", e.span)),
        }
    }

    /// `timeline(scenes, loop:)`, `scene(work, seconds, from:, to:)`, and the
    /// transitions: `jump()`, `fade(seconds, through:)`, `wipe(seconds, angle:,
    /// softness:)`, `slide(seconds, angle:)`, `glitch(seconds, amount:)`,
    /// `morph(seconds, amount:)`, `pixels(seconds, size:)`.
    fn timeline_fn(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        use crate::timeline::{Kind, Scene, Timeline, Transition};
        let names: &[&str] = match name {
            "timeline" => &["scenes", "loop"],
            "scene" => &["work", "seconds", "from", "to"],
            "jump" => &[],
            "fade" => &["seconds", "through"],
            "wipe" => &["seconds", "angle", "softness"],
            "slide" => &["seconds", "angle"],
            "glitch" | "morph" => &["seconds", "amount"],
            _ => &["seconds", "size"], // pixels
        };
        let slots = bind_slots(name, names, args)?;
        let num = |r: &mut Self, k: usize, default: f64| -> Res<f64> {
            match slots.get(k).copied().flatten() {
                None => Ok(default),
                Some(e) => r.scalar(e, &format!("`{}`", names[k])),
            }
        };
        let seconds = |r: &mut Self| -> Res<f64> {
            let Some(e) = slots.get(if name == "scene" { 1 } else { 0 }).copied().flatten() else {
                return Err(Error::new(format!("`{name}` needs its length in seconds: `{name}({}0.8)`", if name == "scene" { "work, " } else { "" }), span));
            };
            let s = r.scalar(e, "a length in seconds")?;
            if !(s.is_finite() && s >= 0.0 && s <= 600.0) {
                return Err(Error::new("a length is a number of seconds, from 0 to 600", e.span));
            }
            Ok(s)
        };
        match name {
            "jump" => Ok(Val::Transition(Transition { kind: Kind::Cut, seconds: 0.0 })),
            "fade" => {
                let s = seconds(self)?;
                let through = match slots[1] {
                    None => None,
                    Some(e) => Some(self.scalar(e, "`through`")?),
                };
                Ok(Val::Transition(Transition { kind: Kind::Fade { through }, seconds: s }))
            }
            "wipe" => {
                let s = seconds(self)?;
                let angle = num(self, 1, 0.0)?.to_radians();
                let softness = num(self, 2, 0.05)?.clamp(0.0, 0.5);
                Ok(Val::Transition(Transition { kind: Kind::Wipe { angle, softness }, seconds: s }))
            }
            "slide" => {
                let s = seconds(self)?;
                Ok(Val::Transition(Transition { kind: Kind::Slide { angle: num(self, 1, 0.0)?.to_radians() }, seconds: s }))
            }
            "glitch" => {
                let s = seconds(self)?;
                Ok(Val::Transition(Transition { kind: Kind::Glitch { amount: num(self, 1, 0.6)?.clamp(0.0, 1.0) }, seconds: s }))
            }
            "morph" => {
                let s = seconds(self)?;
                Ok(Val::Transition(Transition { kind: Kind::Morph { amount: num(self, 1, 0.15)?.clamp(0.0, 1.0) }, seconds: s }))
            }
            "pixels" => {
                let s = seconds(self)?;
                Ok(Val::Transition(Transition { kind: Kind::Pixels { size: num(self, 1, 0.08)?.clamp(0.002, 0.5) }, seconds: s }))
            }
            "scene" => {
                let Some(e) = slots[0] else { return Err(Error::new("`scene` needs a work (a field or a painting) and its seconds: `scene(Rosace(), 5)`", span)) };
                let source = match self.lower(e)? {
                    v @ (Val::Field(_) | Val::Paint(_)) => v,
                    other => return Err(Error::new(format!("a scene shows a field or a painting, not {}", kind_of(&other)), e.span)),
                };
                let s = seconds(self)?;
                let from = num(self, 2, 0.0)?;
                let to = num(self, 3, 1.0)?;
                Ok(Val::Scene(Arc::new(SceneSpec { source, seconds: s, from, to })))
            }
            _ => {
                // timeline
                let Some(e) = slots[0] else { return Err(Error::new("`timeline` needs a list of scenes and transitions", span)) };
                let items = self.list(e)?;
                let looping = match slots[1] {
                    None => false,
                    Some(l) => self.scalar(l, "`loop`")? != 0.0,
                };
                let mut scenes: Vec<Arc<SceneSpec>> = Vec::new();
                let mut transitions: Vec<Transition> = Vec::new();
                let mut pending: Option<Transition> = None;
                for v in items.iter() {
                    match v {
                        Val::Scene(s) => {
                            if !scenes.is_empty() {
                                transitions.push(pending.take().unwrap_or(Transition { kind: Kind::Cut, seconds: 0.0 }));
                            } else if pending.is_some() {
                                return Err(Error::new("a timeline starts with a scene, not a transition", e.span));
                            }
                            scenes.push(s.clone());
                        }
                        Val::Transition(t) => {
                            if pending.is_some() {
                                return Err(Error::new("two transitions in a row: put a scene between them", e.span));
                            }
                            pending = Some(*t);
                        }
                        other => {
                            return Err(Error::new(
                                format!("a timeline is made of scenes and transitions, not {}: wrap a work in `scene(work, seconds)`", kind_of(other)),
                                e.span,
                            ));
                        }
                    }
                }
                if scenes.is_empty() {
                    return Err(Error::new("a timeline needs at least one scene", e.span));
                }
                match pending {
                    Some(t) if looping => transitions.push(t),
                    Some(_) => return Err(Error::new("a timeline ends with a scene (or add `loop: 1`, and the last transition leads back to the first scene)", e.span)),
                    // looping without a last transition: a jump back to the start
                    None if looping => transitions.push(Transition { kind: Kind::Cut, seconds: 0.0 }),
                    None => {}
                }
                // a transition can't be longer than the scenes it joins
                for (k, t) in transitions.iter().enumerate() {
                    let a = &scenes[k];
                    let b = &scenes[(k + 1) % scenes.len()];
                    if t.seconds > a.seconds.min(b.seconds) {
                        return Err(Error::new(
                            format!("the {} of {} s is longer than a scene it joins ({} s)", t.kind.name(), t.seconds, a.seconds.min(b.seconds)),
                            e.span,
                        ));
                    }
                }
                let total: f64 = scenes.iter().map(|s| s.seconds).sum();
                if total <= 0.0 {
                    return Err(Error::new("a timeline of no length", e.span));
                }
                crate::timeline::set_hint(total);
                let painted = scenes.iter().any(|s| matches!(s.source, Val::Paint(_)));
                let seed = self.seed;
                if painted {
                    let mut srcs = Vec::new();
                    for s in &scenes {
                        let p = self.as_paint(s.source.clone(), e.span)?;
                        srcs.push(Scene { source: p, seconds: s.seconds, from: s.from, to: s.to });
                    }
                    let tl = Timeline { scenes: srcs, transitions, looping, seed };
                    Ok(Val::Paint(Arc::new(crate::paint::Paint::Timeline(Arc::new(tl)))))
                } else {
                    let srcs = scenes
                        .iter()
                        .map(|s| {
                            let Val::Field(f) = &s.source else { unreachable!() };
                            Scene { source: Arc::new(f.clone()), seconds: s.seconds, from: s.from, to: s.to }
                        })
                        .collect();
                    let tl = Timeline { scenes: srcs, transitions, looping, seed };
                    Ok(Val::Field(Field::Timeline(Arc::new(tl))))
                }
            }
        }
    }

    /// `.length`, `.cues` and `.index` of a timeline (a field or a painting).
    fn timeline_member<S>(&self, tl: &crate::timeline::Timeline<S>, name: &str, span: Span) -> Res<Val> {
        Ok(match name {
            "length" => Val::Field(Field::Const(tl.length())),
            "index" => Val::Field(Field::Curve(Arc::new(tl.index_curve()))),
            "cues" => {
                // one event per transition, at its cut, as long as it is
                let total = tl.length().max(1e-9);
                let events = tl
                    .cuts()
                    .into_iter()
                    .enumerate()
                    .map(|(k, (at, _, _, tr))| Event {
                        x: 0.1 + 0.8 * ((k as f64 * 0.618).fract()),
                        y: 0.5,
                        t: (at / total).min(1.0),
                        intensity: if tr.kind == crate::timeline::Kind::Cut { 0.5 } else { 1.0 },
                        size: (tr.seconds / total).max(0.002),
                        pitch: None,
                        length: Some(tr.seconds.max(0.05)),
                    })
                    .collect();
                Val::Field(Field::Pattern(Arc::new(events)))
            }
            _ => return Err(Error::new(format!("a timeline has no `.{name}` — it has: length, cues, index"), span)),
        })
    }

    pub(crate) fn scalar(&mut self, e: &Expr, what: &str) -> Res<f64> {
        self.field(e)?.constant().ok_or_else(|| {
            Error::new(
                format!("{what} must be a fixed value, but this expression depends on x, y, t or a `~~` grain"),
                e.span,
            )
        })
    }

    fn call(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        if let Some(Val::Func(f)) = self.env.get(name).cloned() {
            return self.call_func(&f, args, span);
        }
        if self.in_synth > 0 && crate::synth::UNITS.contains(&name) {
            return self.synth_unit(name, args, span);
        }
        if let Some(m) = self.module.deps.get(name).cloned() {
            return self.call_work(&m, args, span);
        }
        if let Some(r) = self.list_builtin(name, args, span) {
            return r;
        }
        if matches!(name, "drone" | "notes" | "texture" | "cc") {
            return self.sound_layer(name, args, span);
        }
        if name == "say" {
            return self.say(args, span);
        }
        if name == "imagine" {
            return self.imagine(args, span);
        }
        if matches!(name, "paint" | "mosaic" | "place" | "overlay") {
            return self.painting(name, args, span);
        }
        if matches!(name, "neighbours" | "neighbors" | "spread" | "nearby") {
            return self.grid_helper(name, args, span);
        }
        if MOTION.contains(&name) || FILTERS.contains(&name) {
            return self.motion(name, args, span);
        }
        if matches!(name, "meter" | "euclid" | "steps" | "chords" | "arp") {
            return self.music(name, args, span);
        }
        if matches!(name, "input" | "colours" | "colors" | "band") {
            return self.input_fn(name, args, span);
        }
        if matches!(name, "open" | "files" | "choose") {
            return self.files_fn(name, args, span);
        }
        if matches!(name, "timeline" | "scene" | "jump" | "fade" | "wipe" | "slide" | "glitch" | "morph" | "pixels") {
            return self.timeline_fn(name, args, span);
        }
        if let Some(r) = self.primitive(name, args, span) {
            return r;
        }
        if let Some(a) = args.iter().find(|a| a.name.is_some()) {
            return Err(Error::new(format!("`{name}` takes no named argument"), a.val.span));
        }
        let arity = |n: usize| -> Res<()> {
            if args.len() != n {
                Err(Error::new(format!("`{name}` expects {n} argument(s), got {}", args.len()), span))
            } else {
                Ok(())
            }
        };
        match name {
            "uniform" | "normal" | "beta" | "poisson" | "exponential" | "between" | "around" => {
                let name = match name {
                    "between" => "uniform",
                    "around" => "normal",
                    n => n,
                };
                arity(if matches!(name, "poisson" | "exponential") { 1 } else { 2 })?;
                let mut v = Vec::new();
                for a in args {
                    v.push(self.scalar(&a.val, "a distribution parameter")?);
                }
                let invalid = |msg: &str| Err(Error::new(format!("{name}: {msg}"), span));
                let d = match name {
                    "uniform" => Dist::Uniform(v[0], v[1]),
                    "normal" if !(v[1] > 0.0) => return invalid("the standard deviation must be > 0"),
                    "normal" => Dist::Normal(v[0], v[1]),
                    "beta" if !(v[0] > 0.0 && v[1] > 0.0) => return invalid("both parameters must be > 0"),
                    "beta" => Dist::Beta(v[0], v[1]),
                    "poisson" if !(v[0] > 0.0) => return invalid("λ must be > 0"),
                    "poisson" => Dist::Poisson(v[0]),
                    "exponential" if !(v[0] > 0.0) => return invalid("λ must be > 0"),
                    _ => Dist::Exponential(v[0]),
                };
                Ok(Val::Dist(d))
            }
            "mean" | "stddev" | "minimum" | "maximum" => {
                arity(1)?;
                let v = self.lower(&args[0].val)?;
                if let Val::List(items) = v {
                    return reduce_list(name, &items, args[0].val.span);
                }
                let Val::Field(f) = v else { return Err(Error::new(format!("`{name}` applies to a field or a list"), args[0].val.span)) };
                let v = samples(&f, self.seed);
                let n = v.len().max(1) as f64;
                let mean = v.iter().sum::<f64>() / n;
                let r = match name {
                    "mean" => mean,
                    "stddev" => (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt(),
                    "minimum" => v.iter().copied().fold(f64::INFINITY, f64::min),
                    _ => v.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                };
                Ok(Val::Field(Field::Const(r)))
            }
            "count" => {
                arity(1)?;
                let v = self.lower(&args[0].val)?;
                if let Val::List(items) = &v {
                    return Ok(Val::Field(Field::Const(items.len() as f64)));
                }
                match &v {
                    Val::Field(f) if f.pattern().is_some() => Ok(Val::Field(Field::Const(f.pattern().unwrap().len() as f64))),
                    _ => Err(Error::new("`count` applies to a pattern or a list", args[0].val.span)),
                }
            }
            _ => match Builtin::lookup(name) {
                Some((Builtin::Distance, _)) if args.len() == 2 => {
                    // distance(p, q) between two points
                    let (p, q) = (self.point(&args[0].val)?, self.point(&args[1].val)?);
                    Ok(Val::Field(fold(Field::Call(Builtin::Distance, vec![p.0, p.1, q.0, q.1]))))
                }
                Some((b, n)) => {
                    arity(n)?;
                    let vs = args.iter().map(|a| self.lower(&a.val)).collect::<Res<Vec<_>>>()?;
                    call_val(b, &vs, span)
                }
                None => Err(Error::new(format!("unknown function `{name}`"), span)),
            },
        }
    }

    fn list(&mut self, e: &Expr) -> Res<Arc<Vec<Val>>> {
        match self.lower(e)? {
            Val::List(items) => Ok(items),
            other => Err(Error::new(format!("expected a list, found {}", kind_of(&other)), e.span)),
        }
    }

    /// A point: a list of two values, [x, y].
    fn point(&mut self, e: &Expr) -> Res<(Field, Field)> {
        let items = self.list(e)?;
        point_of(&Val::List(items), e.span)
    }

    fn points(&mut self, e: &Expr, at_least: usize) -> Res<Vec<(Field, Field)>> {
        let items = self.list(e)?;
        if items.len() < at_least {
            return Err(Error::new(format!("this needs at least {at_least} points, got {}", items.len()), e.span));
        }
        items.iter().map(|p| point_of(p, e.span)).collect()
    }

    fn comprehension(&mut self, body: &Expr, loops: &[(String, Expr)], out: &mut Vec<Val>, span: Span) -> Res<()> {
        let Some(((name, iter), rest)) = loops.split_first() else {
            if out.len() >= MAX_LIST {
                return Err(Error::new(format!("a list has at most {MAX_LIST} elements"), span));
            }
            out.push(share(self.lower(body)?));
            return Ok(());
        };
        let items = self.list(iter)?;
        let saved = self.env.get(name).cloned();
        let mut result = Ok(());
        for item in items.iter() {
            self.env.insert(name.clone(), item.clone());
            result = self.comprehension(body, rest, out, span);
            if result.is_err() {
                break;
            }
        }
        match saved {
            Some(v) => self.env.insert(name.clone(), v),
            None => self.env.remove(name),
        };
        result
    }

    /// Calls a function written in alea: the arguments are computed where the
    /// call is, the body where the function was written.
    fn call_func(&mut self, f: &Arc<FuncDef>, args: &[Arg], span: Span) -> Res<Val> {
        let names: Vec<&str> = f.params.iter().map(|p| p.name.as_str()).collect();
        let mut given: Vec<Option<Val>> = vec![None; names.len()];
        let mut named_seen = false;
        for (k, a) in args.iter().enumerate() {
            let slot = match &a.name {
                None if named_seen => return Err(Error::new("unnamed arguments must come before named ones", a.val.span)),
                None => k,
                Some(n) => {
                    named_seen = true;
                    names.iter().position(|p| p == n).ok_or_else(|| {
                        Error::new(format!("`{}` has no parameter `{n}` — it has: {}", f.name, names.join(", ")), a.val.span)
                    })?
                }
            };
            if slot >= names.len() {
                return Err(Error::new(format!("`{}` takes {} argument(s): {}", f.name, names.len(), names.join(", ")), a.val.span));
            }
            if given[slot].is_some() {
                return Err(Error::new(format!("`{}` given twice", names[slot]), a.val.span));
            }
            given[slot] = Some(share(self.lower(&a.val)?));
        }
        let outer = std::mem::replace(&mut self.env, f.env.clone());
        let result = (|| {
            for (p, v) in f.params.iter().zip(given) {
                let v = match (v, &p.default) {
                    (Some(v), _) => v,
                    (None, Some(d)) => share(self.lower(d)?),
                    (None, None) => return Err(Error::new(format!("`{}` needs a value for `{}`", f.name, p.name), span)),
                };
                self.env.insert(p.name.clone(), v);
            }
            self.lower(&f.body)
        })();
        self.env = outer;
        result.map(share)
    }

    /// A painting from a value: a painting as it is, a field in "ink".
    fn as_paint(&mut self, v: Val, span: Span) -> Res<Arc<crate::paint::Paint>> {
        match v {
            Val::Paint(p) => Ok(p),
            Val::Field(f) => Ok(Arc::new(crate::paint::Paint::Field {
                field: f,
                seed: self.seed,
                stops: crate::media::Palette::named("ink").expect("built in"),
                range: None,
                alpha: None,
                bounds: std::sync::OnceLock::new(),
            })),
            other => Err(Error::new(format!("expected a painting or a field, found {}", kind_of(&other)), span)),
        }
    }

    /// `paint(field, …)`, `mosaic(list, …)`, `place(painting, …)`, `overlay(…)`.
    fn painting(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        use crate::paint::*;
        let names: &[&str] = match name {
            "paint" => &["field", "palette", "range", "alpha", "bands"],
            "mosaic" => &["paintings", "columns", "gap", "background"],
            "place" => &["painting", "x", "y", "width", "height"],
            _ => &["paintings", "blend", "opacity", "mask"],
        };
        // overlay(a, b, c, …): every unnamed argument is a layer
        let mut layers: Vec<&Expr> = Vec::new();
        let mut slots: Vec<Option<&Expr>> = vec![None; names.len()];
        let mut named_seen = false;
        for (k, a) in args.iter().enumerate() {
            match &a.name {
                None if named_seen => return Err(Error::new("unnamed arguments must come before named ones", a.val.span)),
                None if name == "overlay" => layers.push(&a.val),
                None if k < names.len() => slots[k] = Some(&a.val),
                None => return Err(Error::new(format!("`{name}` takes at most {} arguments: {}", names.len(), names.join(", ")), a.val.span)),
                Some(n) => {
                    named_seen = true;
                    let k = names.iter().position(|p| p == n).ok_or_else(|| {
                        Error::new(format!("`{name}` has no parameter `{n}` — it has: {}", names.join(", ")), a.val.span)
                    })?;
                    slots[k] = Some(&a.val);
                }
            }
        }
        let num = |r: &mut Self, k: usize, default: f64| -> Res<f64> {
            match slots[k] {
                None => Ok(default),
                Some(e) => r.scalar(e, names[k]),
            }
        };
        let paint = match name {
            "paint" => {
                let Some(e) = slots[0] else { return Err(Error::new("`paint` needs a field", span)) };
                let v = self.lower(e)?;
                if let Val::Paint(p) = v {
                    return Ok(Val::Paint(p));
                }
                let field = match v {
                    Val::Field(f) => f,
                    other => return Err(Error::new(format!("`paint` colours a field, not {}", kind_of(&other)), e.span)),
                };
                let bands = match slots[4] {
                    None => 0,
                    Some(e) => {
                        let b = self.scalar(e, "bands")?;
                        if !(b >= 2.0 && b <= 256.0 && b.fract() == 0.0) {
                            return Err(Error::new("`bands` is a whole number of flat levels, from 2 to 256", e.span));
                        }
                        b as usize
                    }
                };
                let stops = match slots[1] {
                    None => crate::media::Palette { bands, ..crate::media::Palette::named("ink").expect("built in") },
                    Some(e) => {
                        let v = self.lower(e)?;
                        crate::media::palette_from(&v, e.span, bands)?
                    }
                };
                let range = match slots[2] {
                    None => None,
                    Some(e) => {
                        let items = self.list(e)?;
                        let fixed: Vec<Option<f64>> = items.iter().map(|v| if let Val::Field(f) = v { f.constant() } else { None }).collect();
                        match fixed.as_slice() {
                            [Some(lo), Some(hi)] => Some((*lo, *hi)),
                            _ => return Err(Error::new("`range` is two fixed numbers, [low, high]", e.span)),
                        }
                    }
                };
                let alpha = match slots[3] {
                    None => None,
                    Some(e) => Some(self.field(e)?),
                };
                Paint::Field { field, seed: self.seed, stops, range, alpha, bounds: std::sync::OnceLock::new() }
            }
            "mosaic" => {
                let Some(e) = slots[0] else { return Err(Error::new("`mosaic` needs a list of paintings", span)) };
                let items = self.list(e)?;
                if items.is_empty() {
                    return Err(Error::new("`mosaic` of an empty list", e.span));
                }
                let cells = items.iter().map(|v| self.as_paint(v.clone(), e.span)).collect::<Res<Vec<_>>>()?;
                let default_cols = (cells.len() as f64).sqrt().ceil();
                let columns = num(self, 1, default_cols)?;
                if !(columns >= 1.0 && columns.fract() == 0.0) {
                    return Err(Error::new("`columns` is a whole number, 1 or more", slots[1].map_or(span, |e| e.span)));
                }
                let gap = num(self, 2, 0.01)?.clamp(0.0, 0.25);
                let background = match slots[3] {
                    None => Arc::new(Paint::Flat([0.0; 3])),
                    Some(e) => match self.lower(e)? {
                        Val::Field(f) if f.constant().is_some() => {
                            let g = f.constant().unwrap().clamp(0.0, 1.0) as f32;
                            Arc::new(Paint::Flat([g; 3]))
                        }
                        other => self.as_paint(other, e.span)?,
                    },
                };
                Paint::Mosaic { cells, columns: columns as usize, gap, background }
            }
            "place" => {
                let Some(e) = slots[0] else { return Err(Error::new("`place` needs a painting", span)) };
                let v = self.lower(e)?;
                let inner = self.as_paint(v, e.span)?;
                let (x, y) = (num(self, 1, 0.5)?, num(self, 2, 0.5)?);
                let width = num(self, 3, 0.5)?;
                let height = num(self, 4, width)?;
                if !(width > 0.0 && height > 0.0) {
                    return Err(Error::new("`place`: the width and height must be more than 0", span));
                }
                Paint::Place { inner, x, y, width, height }
            }
            _ => {
                let mut ps = Vec::new();
                for e in layers {
                    match self.lower(e)? {
                        Val::List(items) => {
                            for v in items.iter() {
                                ps.push(self.as_paint(v.clone(), e.span)?);
                            }
                        }
                        v => ps.push(self.as_paint(v, e.span)?),
                    }
                }
                if ps.is_empty() {
                    return Err(Error::new("`overlay` needs paintings: `overlay(below, above, …)`", span));
                }
                let blend = match slots[1] {
                    None => Blend::Normal,
                    Some(e) => match self.lower(e)? {
                        Val::Str(s) if Blend::parse(&s).is_some() => Blend::parse(&s).unwrap(),
                        _ => return Err(Error::new(format!("`blend` is one of: {}", BLENDS.join(", ")), e.span)),
                    },
                };
                let opacity = num(self, 2, 1.0)?.clamp(0.0, 1.0);
                let mask = match slots[3] {
                    None => None,
                    Some(e) => Some((self.field(e)?, self.seed)),
                };
                Paint::Overlay { layers: ps, blend, opacity, mask }
            }
        };
        Ok(Val::Paint(Arc::new(paint)))
    }

    /// Time (`at`, `ease`, `keys`, `progress`, `sequence`) and filters
    /// (`blur`, `pixelate`, `edges`, `relief`, `posterize`, `film`,
    /// `vignette`, `bloom`, `chroma`).
    fn motion(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        use crate::paint::{FilterKind, Paint};
        if matches!(name, "lfo" | "orbit") {
            return self.cycle(name, args, span);
        }
        let names: &[&str] = match name {
            "at" => &["of", "time"],
            "ease" => &["value", "kind"],
            "keys" => &["frames", "ease", "time"],
            "progress" => &["start", "end", "time"],
            "sequence" => &["items", "fade", "time"],
            "blur" => &["of", "radius"],
            "pixelate" => &["of", "size"],
            "edges" => &["of", "step"],
            "relief" => &["of", "angle", "depth", "step"],
            "posterize" => &["of", "levels"],
            _ => &["of", "amount"],
        };
        let slots = bind_slots(name, names, args)?;
        let Some(first) = slots[0] else {
            return Err(Error::new(format!("`{name}` needs {}", names[0]), span));
        };
        let num = |r: &mut Self, k: usize, default: f64| -> Res<f64> {
            match slots[k] {
                None => Ok(default),
                Some(e) => r.scalar(e, &format!("`{}`", names[k])),
            }
        };
        let time = |r: &mut Self, k: usize| -> Res<Field> {
            match slots[k] {
                None => Ok(Field::T),
                Some(e) => r.field(e),
            }
        };
        let kind = |r: &mut Self, k: usize, default: &str| -> Res<String> {
            match slots[k] {
                None => Ok(default.to_string()),
                Some(e) => match r.lower(e)? {
                    Val::Str(s) if EASINGS.contains(&s.as_str()) => Ok(s),
                    _ => Err(Error::new(format!("an easing is one of: {}", EASINGS.join(", ")), e.span)),
                },
            }
        };
        let field_only = |what: &str| {
            Error::new(
                format!("`{name}` works on a field, not on a painting: apply it before `paint` ({what})"),
                first.span,
            )
        };
        let shared = |f: Field| -> Arc<Field> {
            match f {
                Field::Ref(r) => r,
                other => Arc::new(other),
            }
        };
        match name {
            "at" => {
                let when = time(self, 1)?;
                if slots[1].is_none() {
                    return Err(Error::new("`at(work, time)` needs the time to show", span));
                }
                match self.lower(first)? {
                    Val::Field(f) => Ok(Val::Field(Field::Retime { inner: shared(f), time: Box::new(when) })),
                    Val::Paint(p) => Ok(Val::Paint(Arc::new(Paint::Retime { inner: p, time: when, seed: self.seed }))),
                    other => Err(Error::new(format!("`at` shows a field or a painting at another time, not {}", kind_of(&other)), first.span)),
                }
            }
            "ease" => {
                let k = kind(self, 1, "in-out")?;
                map_fields(self.lower(first)?, first.span, &|f| ease_field(f, &k))
            }
            "progress" => {
                let (a, b) = (self.field(first)?, match slots[1] {
                    Some(e) => self.field(e)?,
                    None => return Err(Error::new("`progress(start, end)` needs an end", span)),
                });
                Ok(Val::Field(progress_field(a, b, time(self, 2)?)))
            }
            "keys" => {
                let frames = self.list(first)?;
                if frames.len() < 2 {
                    return Err(Error::new("`keys` needs at least two frames, [[time, value], [time, value], …]", first.span));
                }
                let mut keyed: Vec<(f64, Val)> = Vec::new();
                for fr in frames.iter() {
                    let bad = || Error::new("each frame is [time, value], with a fixed time from 0 to 1", first.span);
                    let Val::List(pair) = fr else { return Err(bad()) };
                    if pair.len() != 2 {
                        return Err(bad());
                    }
                    let Val::Field(tf) = &pair[0] else { return Err(bad()) };
                    let tk = tf.constant().ok_or_else(bad)?;
                    if let Some((prev, _)) = keyed.last() {
                        if tk < *prev {
                            return Err(Error::new("the frames of `keys` go in order of time", first.span));
                        }
                    }
                    keyed.push((tk, pair[1].clone()));
                }
                let k = kind(self, 1, "linear")?;
                let when = share_field(time(self, 2)?);
                let mut acc = keyed[0].1.clone();
                for w in keyed.windows(2) {
                    let ((t0, v0), (t1, v1)) = (&w[0], &w[1]);
                    let u = ease_field(progress_field(Field::Const(*t0), Field::Const(*t1), when.clone()), &k);
                    let step = bin_val(BinOp::Sub, v1.clone(), v0.clone(), first.span)?;
                    let step = bin_val(BinOp::Mul, step, Val::Field(u), first.span)?;
                    acc = bin_val(BinOp::Add, acc, step, first.span)?;
                }
                Ok(share(acc))
            }
            "sequence" => {
                let items = self.list(first)?;
                if items.is_empty() {
                    return Err(Error::new("`sequence` of an empty list", first.span));
                }
                let fade = num(self, 1, 0.1)?.clamp(0.0, 1.0 / items.len() as f64);
                let when = share_field(time(self, 2)?);
                if items.iter().any(|v| matches!(v, Val::Paint(_))) {
                    let ps = items.iter().map(|v| self.as_paint(v.clone(), first.span)).collect::<Res<Vec<_>>>()?;
                    return Ok(Val::Paint(Arc::new(Paint::Sequence { items: ps, fade, time: when, seed: self.seed })));
                }
                let n = items.len() as f64;
                let mut acc: Option<Field> = None;
                for (i, v) in items.iter().enumerate() {
                    let Val::Field(f) = v else {
                        return Err(Error::new(format!("`sequence` shows fields or paintings, not {}", kind_of(v)), first.span));
                    };
                    let (start, end) = (i as f64 / n, (i + 1) as f64 / n);
                    let h = (fade / 2.0).max(1e-9);
                    let rise = progress_field(Field::Const(start - h), Field::Const(start + h), when.clone());
                    let fall = progress_field(Field::Const(end - h), Field::Const(end + h), when.clone());
                    let mut wt = Field::Const(1.0);
                    if i > 0 {
                        wt = rise;
                    }
                    if i + 1 < items.len() {
                        let down = sub(Field::Const(1.0), fall);
                        wt = if i > 0 { call(Builtin::Min, vec![wt, down]) } else { down };
                    }
                    let term = mul(wt, f.clone());
                    acc = Some(match acc {
                        None => term,
                        Some(a) => add(a, term),
                    });
                }
                Ok(Val::Field(acc.expect("not empty")))
            }
            _ => {
                let v = self.lower(first)?;
                let filter = |kind: FilterKind, r: &Self, p: Arc<Paint>| Val::Paint(Arc::new(Paint::Filter { inner: p, kind, seed: r.seed }));
                match (name, v) {
                    ("blur", Val::Paint(p)) => Ok(filter(FilterKind::Blur(num(self, 1, 0.01)?.clamp(0.0, 0.3)), self, p)),
                    ("pixelate", Val::Paint(p)) => Ok(filter(FilterKind::Pixelate(num(self, 1, 0.02)?.clamp(0.0, 0.5)), self, p)),
                    ("film", Val::Paint(p)) => Ok(filter(FilterKind::Film(num(self, 1, 0.08)?.clamp(0.0, 1.0)), self, p)),
                    ("vignette", Val::Paint(p)) => Ok(filter(FilterKind::Vignette(num(self, 1, 0.5)?.clamp(0.0, 1.0)), self, p)),
                    ("bloom", v) => {
                        let p = self.as_paint(v, first.span)?;
                        Ok(filter(FilterKind::Bloom(num(self, 1, 0.8)?.clamp(0.0, 4.0)), self, p))
                    }
                    ("chroma", v) => {
                        let p = self.as_paint(v, first.span)?;
                        Ok(filter(FilterKind::Chroma(num(self, 1, 0.5)?.clamp(0.0, 4.0)), self, p))
                    }
                    ("edges" | "relief" | "posterize", Val::Paint(_)) => Err(field_only("it reads the values of the field")),
                    (_, Val::Field(f)) => {
                        let f = shared(f);
                        let at = |dx: Field, dy: Field| Field::Remap { inner: f.clone(), x: Box::new(add(Field::X, dx)), y: Box::new(add(Field::Y, dy)) };
                        let c = Field::Const;
                        Ok(Val::Field(match name {
                            "blur" => {
                                let r = num(self, 1, 0.01)?.max(0.0);
                                if r == 0.0 {
                                    return Ok(Val::Field(Field::Ref(f)));
                                }
                                // A picture held still: blur its pixels once, instead of
                                // sampling it 40 times at every point and every frame.
                                if let Field::Raster { img, cx, cy, width, angle } = f.as_ref() {
                                    if let (Some(_), Some(_), Some(w), Some(_)) = (cx.constant(), cy.constant(), width.constant(), angle.constant()) {
                                        if w > 0.0 {
                                            let blurred = img.blurred(r / w * img.w as f64);
                                            return Ok(share(Val::Field(Field::Raster {
                                                img: blurred,
                                                cx: cx.clone(),
                                                cy: cy.clone(),
                                                width: width.clone(),
                                                angle: angle.clone(),
                                            })));
                                        }
                                    }
                                }
                                // 40 taps on a sunflower spiral, out to twice the radius,
                                // weighted like a Gaussian bell (the spiral leaves no rings)
                                let n = 40;
                                let taps: Vec<(f64, f64, f64)> = (0..n)
                                    .map(|k| {
                                        let d = 2.0 * r * ((k as f64 + 0.5) / n as f64).sqrt();
                                        let a = k as f64 * 2.399_963_229_728_653;
                                        (d * a.cos(), d * a.sin(), (-(d / r).powi(2) / 2.0).exp())
                                    })
                                    .collect();
                                let total: f64 = taps.iter().map(|t| t.2).sum();
                                let mut acc: Option<Field> = None;
                                for (dx, dy, w) in taps {
                                    let term = mul(c(w / total), if dx == 0.0 && dy == 0.0 { Field::Ref(f.clone()) } else { at(c(dx), c(dy)) });
                                    acc = Some(match acc {
                                        None => term,
                                        Some(a) => add(a, term),
                                    });
                                }
                                acc.unwrap()
                            }
                            "pixelate" => {
                                let s = num(self, 1, 0.02)?;
                                if !(s > 0.0) {
                                    return Err(Error::new("`pixelate`: the size must be more than 0", span));
                                }
                                let cell = |v: Field| mul(add(call(Builtin::Floor, vec![mul(v, c(1.0 / s))]), c(0.5)), c(s));
                                Field::Remap { inner: f.clone(), x: Box::new(cell(Field::X)), y: Box::new(cell(Field::Y)) }
                            }
                            "edges" => {
                                let h = num(self, 1, 0.002)?.max(1e-6);
                                let gx = sub(at(c(h), c(0.0)), at(c(-h), c(0.0)));
                                let gy = sub(at(c(0.0), c(h)), at(c(0.0), c(-h)));
                                let (gx, gy) = (share_field(gx), share_field(gy));
                                call(Builtin::Sqrt, vec![add(mul(gx.clone(), gx), mul(gy.clone(), gy))])
                            }
                            "relief" => {
                                let a = num(self, 1, 135.0)?.to_radians();
                                let depth = num(self, 2, 10.0)?;
                                let h = num(self, 3, 0.003)?.max(1e-6);
                                let (dx, dy) = (a.cos() * h, -a.sin() * h);
                                add(c(0.5), mul(c(depth), sub(at(c(dx), c(dy)), at(c(-dx), c(-dy)))))
                            }
                            "posterize" => {
                                let n = num(self, 1, 6.0)?;
                                if !(n >= 2.0 && n.fract() == 0.0) {
                                    return Err(Error::new("`posterize`: the levels are a whole number, 2 or more", span));
                                }
                                let v = call(Builtin::Clamp, vec![Field::Ref(f.clone()), c(0.0), c(0.99999)]);
                                mul(call(Builtin::Floor, vec![mul(v, c(n))]), c(1.0 / (n - 1.0)))
                            }
                            "film" => {
                                let amount = num(self, 1, 0.08)?;
                                self.next_id += 1;
                                add(Field::Ref(f.clone()), mul(c(amount), Field::Grain { dist: Dist::Uniform(-1.0, 1.0), id: self.next_id }))
                            }
                            "vignette" => {
                                let amount = num(self, 1, 0.5)?;
                                let r = call(Builtin::Distance, vec![Field::X, Field::Y, c(0.5), c(0.5)]);
                                let e = call(Builtin::Smoothstep, vec![c(0.25), c(0.75), r]);
                                mul(Field::Ref(f.clone()), sub(c(1.0), mul(c(amount), e)))
                            }
                            _ => unreachable!(),
                        }))
                    }
                    (_, other) => Err(Error::new(format!("`{name}` filters a field or a painting, not {}", kind_of(&other)), first.span)),
                }
            }
        }
    }

    /// `lfo(times, shape, phase, from, to)`: a value going round, a whole
    /// number of times over the work; `orbit(radius, times, phase, x, y)`: a
    /// point going round. Phases are in turns (0.25: a quarter later).
    fn cycle(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        let names: &[&str] = if name == "lfo" {
            &["times", "shape", "phase", "from", "to", "time"]
        } else {
            &["radius", "times", "phase", "x", "y", "time"]
        };
        let slots = bind_slots(name, names, args)?;
        let c = Field::Const;
        let field = |r: &mut Self, k: usize, default: f64| -> Res<Field> {
            match slots[k] {
                None => Ok(c(default)),
                Some(e) => r.field(e),
            }
        };
        // a number, or a pair [for x, for y] (orbit only)
        let pair = |r: &mut Self, k: usize, default: f64| -> Res<(Field, Field)> {
            match slots[k] {
                None => Ok((c(default), c(default))),
                Some(e) => match r.lower(e)? {
                    Val::Field(f) => Ok((f.clone(), f)),
                    Val::List(l) if l.len() == 2 => match (&l[0], &l[1]) {
                        (Val::Field(a), Val::Field(b)) => Ok((a.clone(), b.clone())),
                        _ => Err(Error::new(format!("`{}` is a number or a pair of numbers [x, y]", names[k]), e.span)),
                    },
                    _ => Err(Error::new(format!("`{}` is a number or a pair of numbers [x, y]", names[k]), e.span)),
                },
            }
        };
        let time = share_field(field(self, 5, 0.0).map(|f| if slots[5].is_none() { Field::T } else { f })?);
        // how far round: time × times + phase, in turns
        let turns = |times: Field, phase: Field| add(mul(time.clone(), times), phase);
        if name == "lfo" {
            let times = field(self, 0, 1.0)?;
            let shape = match slots[1] {
                None => "sine".to_string(),
                Some(e) => match self.lower(e)? {
                    Val::Str(s) if LFO_SHAPES.contains(&s.as_str()) => s,
                    _ => return Err(Error::new(format!("`shape` is one of: {}", LFO_SHAPES.join(", ")), e.span)),
                },
            };
            let phase = field(self, 2, 0.0)?;
            let (from, to) = (field(self, 3, 0.0)?, field(self, 4, 1.0)?);
            let a = share_field(turns(times, phase));
            let u = share_field(call(Builtin::Fract, vec![a.clone()]));
            let tri = |u: Field| sub(c(1.0), call(Builtin::Abs, vec![sub(mul(c(2.0), u), c(1.0))]));
            // sine and triangle start at `from`, reach `to` half way round and
            // come back; saw climbs and falls back; square holds `from` then
            // `to`; pulse hits `to` at the start of each turn, then fades
            let v = match shape.as_str() {
                "sine" => sub(c(0.5), mul(c(0.5), call(Builtin::Cos, vec![mul(c(TAU), a)]))),
                "triangle" => tri(u),
                "saw" => u,
                "square" => call(Builtin::Step, vec![c(0.5), u]),
                _ => {
                    let d = share_field(sub(c(1.0), u));
                    let d2 = share_field(mul(d.clone(), d));
                    mul(d2.clone(), d2)
                }
            };
            let from = share_field(from);
            return Ok(share(Val::Field(add(from.clone(), mul(sub(to, from), v)))));
        }
        let (rx, ry) = pair(self, 0, 0.25)?;
        let (tx, ty) = pair(self, 1, 1.0)?;
        let phase = share_field(field(self, 2, 0.0)?);
        let (cx, cy) = (field(self, 3, 0.5)?, field(self, 4, 0.5)?);
        let ax = mul(c(TAU), turns(tx, phase.clone()));
        let ay = mul(c(TAU), turns(ty, phase));
        let px = add(cx, mul(rx, call(Builtin::Cos, vec![ax])));
        let py = add(cy, mul(ry, call(Builtin::Sin, vec![ay])));
        let _ = span;
        Ok(share(Val::List(Arc::new(vec![Val::Field(px), Val::Field(py)]))))
    }

    /// A key: a frequency in Hz, or a note name ("A3", "C#4").
    fn key_of(&mut self, e: Option<&Expr>, default: f64, lo: f64, hi: f64) -> Res<f64> {
        let Some(e) = e else { return Ok(default) };
        let hz = match self.lower(e)? {
            Val::Str(s) => crate::harmony::note_hz(&s)
                .ok_or_else(|| Error::new(format!("`{s}` is not a note name: a letter, maybe # or b, and an octave, like \"A3\" or \"C#4\""), e.span))?,
            Val::Field(f) => f.constant().ok_or_else(|| Error::new("`key` must be a fixed value", e.span))?,
            other => return Err(Error::new(format!("`key` is a note name or a frequency, not {}", kind_of(&other)), e.span)),
        };
        if !(lo..=hi).contains(&hz) {
            return Err(Error::new(format!("`key` goes from {lo} to {hi} Hz"), e.span));
        }
        Ok(hz)
    }

    /// `meter`, `euclid`, `steps`, `chords`, `arp`: time in bars, rhythms,
    /// progressions and arpeggios.
    fn music(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        use crate::harmony::{Arp, ArpMode, Harmony, Meter, ARP_MODES};
        let names: &[&str] = match name {
            "meter" => &["tempo", "bars", "beats"],
            "euclid" => &["hits", "steps", "rotate", "bars", "y"],
            "steps" => &["pattern", "bars", "y", "density"],
            "chords" => &["progression", "key", "scale", "bars", "tension", "repeat"],
            _ => &["harmony", "rhythm", "mode", "octaves", "gate", "instrument", "key", "gain", "tempo", "swing", "humanize"],
        };
        let slots = bind_slots(name, names, args)?;
        let at = |k: usize| slots[k].map_or(span, |e| e.span);
        let num = |r: &mut Self, k: usize, default: f64| -> Res<f64> {
            match slots[k] {
                None => Ok(default),
                Some(e) => r.scalar(e, &format!("`{}`", names[k])),
            }
        };
        let whole = |v: f64, k: usize, lo: f64, hi: f64| -> Res<usize> {
            if v.fract() != 0.0 || !(lo..=hi).contains(&v) {
                return Err(Error::new(format!("`{}` is a whole number from {lo} to {hi}", names[k]), at(k)));
            }
            Ok(v as usize)
        };
        // `bars:` a number, or a meter (which also gives a tempo)
        let bars_of = |r: &mut Self, k: usize, default: f64| -> Res<(usize, Option<f64>)> {
            match slots[k] {
                None => Ok((default as usize, None)),
                Some(e) => match r.lower(e)? {
                    Val::Meter(m) => Ok((whole(m.bars, k, 1.0, 1024.0)?, Some(m.tempo))),
                    Val::Field(f) => {
                        let v = f.constant().ok_or_else(|| Error::new("`bars` must be a fixed number", e.span))?;
                        Ok((whole(v, k, 1.0, 1024.0)?, None))
                    }
                    other => Err(Error::new(format!("`bars` is a number or a meter, not {}", kind_of(&other)), e.span)),
                },
            }
        };
        let event = |t: f64, y: f64, intensity: f64| Event { x: t, y, t, intensity, size: 0.012, pitch: None, length: None };
        match name {
            "meter" => {
                let tempo = num(self, 0, 120.0)?;
                if !(20.0..=400.0).contains(&tempo) {
                    return Err(Error::new("`tempo` goes from 20 to 400 beats per minute", at(0)));
                }
                let bars = whole(num(self, 1, 8.0)?, 1, 1.0, 1024.0)? as f64;
                let beats = whole(num(self, 2, 4.0)?, 2, 1.0, 16.0)? as f64;
                if bars * beats * 60.0 / tempo > 600.0 {
                    return Err(Error::new("this meter lasts more than ten minutes, the longest a work can be", span));
                }
                Ok(Val::Meter(Meter { tempo, bars, beats }))
            }
            "euclid" => {
                let (Some(_), Some(_)) = (slots[0], slots[1]) else {
                    return Err(Error::new("`euclid(hits, steps)`: how many hits, spread over how many steps", span));
                };
                let steps = whole(num(self, 1, 16.0)?, 1, 1.0, 64.0)?;
                let hits = whole(num(self, 0, 4.0)?.round(), 0, 0.0, steps as f64)?;
                let rotate = num(self, 2, 0.0)?.round() as i64;
                let (bars, _) = bars_of(self, 3, 1.0)?;
                let y = num(self, 4, 0.5)?;
                let mut events = Vec::new();
                for b in 0..bars {
                    for k in 0..steps {
                        let kk = (k as i64 - rotate).rem_euclid(steps as i64) as usize;
                        if (kk * hits) % steps < hits {
                            let t = (b * steps + k) as f64 / (bars * steps) as f64;
                            events.push(event(t, y, if kk == 0 { 1.0 } else { 0.8 }));
                        }
                    }
                }
                Ok(Val::Field(Field::Pattern(Arc::new(events))))
            }
            "steps" => {
                let Some(first) = slots[0] else {
                    return Err(Error::new("`steps(\"x..x..x.\")`, or `steps(16, density: field)`", span));
                };
                let (bars, _) = bars_of(self, 1, 1.0)?;
                let y = num(self, 2, 0.5)?;
                let mut events = Vec::new();
                match self.lower(first)? {
                    Val::Str(text) => {
                        if slots[3].is_some() {
                            return Err(Error::new("`density` goes with a number of steps, `steps(16, density: …)`, not with a written pattern", at(3)));
                        }
                        // one bar per group (split by `|`), the groups cycling over the bars
                        let mut groups: Vec<Vec<f64>> = Vec::new();
                        for g in text.split('|') {
                            let mut cells = Vec::new();
                            for ch in g.chars() {
                                match ch {
                                    'X' => cells.push(1.0),
                                    'x' => cells.push(0.65),
                                    'o' => cells.push(0.35),
                                    '.' | '-' | '_' => cells.push(0.0),
                                    c if c.is_whitespace() => {}
                                    c => return Err(Error::new(format!("`{c}` is not a step: X (accent), x (hit), o (soft), . or - (rest), | (next bar)"), first.span)),
                                }
                            }
                            if !cells.is_empty() {
                                groups.push(cells);
                            }
                        }
                        if groups.is_empty() {
                            return Err(Error::new("this pattern has no steps", first.span));
                        }
                        for b in 0..bars {
                            let g = &groups[b % groups.len()];
                            for (k, v) in g.iter().enumerate() {
                                if *v > 0.0 {
                                    events.push(event((b as f64 + k as f64 / g.len() as f64) / bars as f64, y, *v));
                                }
                            }
                        }
                    }
                    Val::Field(f) => {
                        let n = whole(f.constant().ok_or_else(|| Error::new("the number of steps is a fixed number", first.span))?, 0, 1.0, 64.0)?;
                        let density = match slots[3] {
                            None => Field::Const(0.5),
                            Some(e) => self.field(e)?,
                        };
                        self.next_id += 1;
                        let id = self.next_id;
                        for b in 0..bars {
                            for k in 0..n {
                                let t = (b * n + k) as f64 / (bars * n) as f64;
                                // the field read along the middle row, left to right, as time runs
                                let p = density.eval([t, 0.5, t], self.seed).clamp(0.0, 1.0);
                                let u = (hash(&[self.seed, id, (b * n + k) as u64]) >> 11) as f64 / (1u64 << 53) as f64;
                                if u < p {
                                    events.push(event(t, y, 0.5 + 0.5 * p));
                                }
                            }
                        }
                    }
                    other => return Err(Error::new(format!("`steps` takes a written pattern or a number of steps, not {}", kind_of(&other)), first.span)),
                }
                Ok(Val::Field(Field::Pattern(Arc::new(events))))
            }
            "chords" => {
                let Some(first) = slots[0] else {
                    return Err(Error::new("`chords(\"i iv V i\")`, `chords(\"Am F C G\")` or `chords(\"functional\")`", span));
                };
                let text = match self.lower(first)? {
                    Val::Str(s) => s,
                    other => return Err(Error::new(format!("a progression is written as a text, not {}", kind_of(&other)), first.span)),
                };
                let key = self.key_of(slots[1], 220.0, 20.0, 4000.0)?;
                let scale_name = match slots[2] {
                    None => "major".to_string(),
                    Some(e) => match self.lower(e)? {
                        Val::Str(s) if crate::sound::SCALES.contains(&s.as_str()) && s != "harmonics" => s,
                        _ => return Err(Error::new("`scale` is one of the scales of semitones (major, minor, dorian, …)", e.span)),
                    },
                };
                let crate::sound::Scale::Steps(steps) = crate::sound::Scale::parse(&scale_name).expect("checked") else { unreachable!() };
                let (bars, tempo) = bars_of(self, 3, 4.0)?;
                let tension = num(self, 4, 0.4)?.clamp(0.0, 1.0);
                let chords = if text.trim() == "functional" {
                    crate::harmony::functional(&mut *self.rng, &steps, bars, tension)
                } else {
                    let times = whole(num(self, 5, 1.0)?, 5, 1.0, 256.0)?;
                    crate::harmony::written(&text, &steps, key, times).map_err(|e| Error::new(e, first.span))?
                };
                Ok(Val::Harmony(Arc::new(Harmony { key, chords, tempo })))
            }
            _ => {
                let (Some(he), Some(re)) = (slots[0], slots[1]) else {
                    return Err(Error::new("`arp(progression, rhythm)`: chords to play, and a pattern to play them on", span));
                };
                let harmony = match self.lower(he)? {
                    Val::Harmony(h) => h,
                    other => return Err(Error::new(format!("`arp` plays a progression, `chords(…)`, not {}", kind_of(&other)), he.span)),
                };
                let Some(events) = self.field(re)?.pattern().cloned() else {
                    return Err(Error::new("the rhythm of `arp` is a pattern: `euclid(…)`, `steps(…)` or `pattern p = repeat …`", re.span));
                };
                let mode = match slots[2] {
                    None => ArpMode::Up,
                    Some(e) => match self.lower(e)? {
                        Val::Str(s) if ArpMode::parse(&s).is_some() => ArpMode::parse(&s).unwrap(),
                        _ => return Err(Error::new(format!("`mode` is one of: {}", ARP_MODES.join(", ")), e.span)),
                    },
                };
                let octaves = whole(num(self, 3, 2.0)?, 3, 1.0, 5.0)?;
                let gate = num(self, 4, 0.8)?.clamp(0.05, 1.0);
                let (strike, synth) = match self.instrument(slots[5], "pluck", crate::sound::NOTE_INSTRUMENTS)? {
                    Ok(name) => (crate::sound::Strike::parse(&name).expect("checked"), None),
                    Err(sy) => (crate::sound::Strike::Marimba, Some(sy)),
                };
                let key = self.key_of(slots[6], harmony.key, 20.0, 4000.0)?;
                let gain = num(self, 7, 1.0)?.clamp(0.0, 10.0);
                let tempo = num(self, 8, harmony.tempo.unwrap_or(0.0))?.clamp(0.0, 400.0);
                let swing = num(self, 9, 0.5)?.clamp(0.5, 0.75);
                let humanize = num(self, 10, 0.0)?.clamp(0.0, 1.0);
                let feel = crate::sound::Feel { swing, humanize, harmony: Some(harmony), arp: Some(Arp { mode, octaves, gate }) };
                let scale = crate::sound::Scale::parse("chromatic").expect("built in");
                Ok(Val::Sound(Arc::new(crate::sound::Layer::Notes { events, strike, scale, key, gain, tempo, seed: self.seed, feel, synth })))
            }
        }
    }

    /// `open(file)`, `files("photos/*.jpg")`, `choose(list)`.
    fn files_fn(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        if let Some(a) = args.iter().find(|a| a.name.is_some()) {
            return Err(Error::new(format!("`{name}` takes no named argument"), a.val.span));
        }
        if args.len() != 1 {
            let what = match name {
                "open" => "a file: `open(\"poem.txt\")`",
                "files" => "a pattern: `files(\"photos/*.jpg\")`",
                _ => "a list: `choose(names)` (or the choices themselves: `choose { a | b }`)",
            };
            return Err(Error::new(format!("`{name}` takes {what}"), span));
        }
        let e = &args[0].val;
        if name == "choose" {
            return match self.lower(e)? {
                Val::List(l) if l.is_empty() => Err(Error::new("`choose` can't choose from an empty list", e.span)),
                Val::List(l) => {
                    // one draw, as `choose { … }` makes
                    let k = ((self.rng.random::<f64>() * l.len() as f64) as usize).min(l.len() - 1);
                    Ok(l[k].clone())
                }
                other => Err(Error::new(format!("`choose(…)` takes a list, not {}", kind_of(&other)), e.span)),
            };
        }
        let path = match self.lower(e)? {
            Val::Str(s) => s,
            other => return Err(Error::new(format!("`{name}` takes a file name, as a text, not {}", kind_of(&other)), e.span)),
        };
        // only inside the work's folder: works stay shareable, and the web page and the plugin stay sandboxed
        let p = std::path::Path::new(&path);
        if path.is_empty() || p.is_absolute() || path.starts_with(['/', '\\']) || path.contains(':')
            || p.components().any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(Error::new(
                format!("`{name}` reads files in the work's folder and the folders inside it: `\"{path}\"` is outside (no absolute path, no `..`)"),
                e.span,
            ));
        }
        if name == "open" {
            let full = self.module.dir.join(p);
            let i = crate::input::from_file(&full, &path).map_err(|err| {
                Error::new(format!("cannot open `{path}` (next to {}): {err}", self.module.dir.display()), e.span)
            })?;
            crate::input::mark_used(&i);
            return Ok(Val::Input(i));
        }
        // files: wildcards in the last part of the path
        let (dir, pattern) = match path.rfind('/') {
            Some(k) => (&path[..k], &path[k + 1..]),
            None => ("", path.as_str()),
        };
        if dir.contains(['*', '?']) {
            return Err(Error::new("`files` takes wildcards (`*`, `?`) in the file name only: `files(\"photos/*.jpg\")`", e.span));
        }
        let folder = self.module.dir.join(dir);
        let mut names: Vec<String> = crate::vfs::list(&folder)
            .map_err(|err| Error::new(format!("cannot list `{}` (next to {}): {err}", if dir.is_empty() { "." } else { dir }, self.module.dir.display()), e.span))?
            .into_iter()
            .filter(|n| !n.starts_with('.') && wildcard(pattern.as_bytes(), n.as_bytes()))
            .collect();
        // in order of name, so the list (and the editions drawn from it) are the same everywhere
        names.sort();
        if names.is_empty() {
            return Err(Error::new(format!("no file matches `{path}`"), e.span));
        }
        Ok(Val::List(Arc::new(
            names
                .into_iter()
                .map(|n| {
                    crate::vfs::touch(&folder.join(&n));
                    Val::Str(if dir.is_empty() { n } else { format!("{dir}/{n}") })
                })
                .collect(),
        )))
    }

    /// `input(name, or:)`, `colours(image, n)`, `band(sound, low, high)`.
    fn input_fn(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        use crate::input::Kind;
        match name {
            "input" => {
                let slots = bind_slots("input", &["name", "or"], args)?;
                let key = match slots[0] {
                    None => String::new(),
                    Some(e) => match self.lower(e)? {
                        Val::Str(s) => s,
                        _ => return Err(Error::new("the name of an input is a text: `input(\"face\")`", e.span)),
                    },
                };
                // the default is always computed, so the work draws the same
                // way with or without an input
                let fallback = match slots[1] {
                    None => None,
                    Some(e) => Some((self.lower(e)?, e.span)),
                };
                if let Some(i) = crate::input::get(&key).map_err(|e| Error::new(e, span))? {
                    crate::input::mark_used(&i);
                    return Ok(Val::Input(i));
                }
                match fallback {
                    Some((Val::Str(path), sp)) => {
                        let full = self.module.dir.join(&path);
                        let i = crate::input::from_file(&full, &path)
                            .map_err(|e| Error::new(format!("cannot open `{path}`: {e}"), sp))?;
                        crate::input::mark_used(&i);
                        Ok(Val::Input(i))
                    }
                    Some((v, _)) => Ok(v),
                    None if key.is_empty() => Err(Error::new(
                        "this work reads an input, and none was given: pipe one in (`cat photo.png | alea work.alea`), \
                         pass `--in photo.png`, or give a default, `input(or: \"photo.png\")`",
                        span,
                    )),
                    None => Err(Error::new(
                        format!("no input called `{key}`: pass it with `--in {key}=file`, or give a default, `input(\"{key}\", or: \"file\")`"),
                        span,
                    )),
                }
            }
            "colours" | "colors" => {
                let slots = bind_slots(name, &["image", "count"], args)?;
                let Some(e) = slots[0] else { return Err(Error::new(format!("`{name}` needs an image"), span)) };
                let n = match slots[1] {
                    None => 5.0,
                    Some(c) => self.scalar(c, "the number of colours")?,
                };
                if !(n >= 1.0 && n <= 32.0 && n.fract() == 0.0) {
                    return Err(Error::new("the number of colours is a whole number from 1 to 32", slots[1].map_or(span, |c| c.span)));
                }
                match self.lower(e)? {
                    Val::Input(i) => match &i.kind {
                        Kind::Image(img) => Ok(Val::List(Arc::new(
                            img.palette(n as usize)
                                .iter()
                                .map(|c| Val::Str(format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])))
                                .collect(),
                        ))),
                        _ => Err(Error::new(format!("`{name}` takes the colours of an image, not of {}", i.kind_name()), e.span)),
                    },
                    // a default given to `input(or: …)`: the colours of "ink"
                    Val::Field(_) | Val::Paint(_) => {
                        let ink = crate::media::Palette::named("ink").expect("built in");
                        let n = n as usize;
                        Ok(Val::List(Arc::new(
                            (0..n)
                                .map(|k| {
                                    let c = ink.color(if n == 1 { 0.5 } else { k as f64 / (n - 1) as f64 });
                                    Val::Str(format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]))
                                })
                                .collect(),
                        )))
                    }
                    other => Err(Error::new(format!("`{name}` takes the colours of an image input, not of {}", kind_of(&other)), e.span)),
                }
            }
            _ => {
                let slots = bind_slots("band", &["sound", "low", "high"], args)?;
                let (Some(e), Some(lo), Some(hi)) = (slots[0], slots[1], slots[2]) else {
                    return Err(Error::new("`band(sound, low, high)`: a sound and two frequencies in Hz", span));
                };
                let (lo, hi) = (self.scalar(lo, "the low frequency")?, self.scalar(hi, "the high frequency")?);
                if !(lo >= 0.0 && hi > lo && hi <= 24000.0) {
                    return Err(Error::new("`band`: the frequencies go from 0 to 24000 Hz, the low one first", span));
                }
                match self.lower(e)? {
                    Val::Input(i) => match &i.kind {
                        Kind::Sound(c) => Ok(Val::Field(Field::Curve(c.curve("band", lo, hi)))),
                        _ => Err(Error::new(format!("`band` listens to a sound, not to {}", i.kind_name()), e.span)),
                    },
                    // a field given as a default stands for the sound
                    Val::Field(f) => Ok(Val::Field(f)),
                    other => Err(Error::new(format!("`band` listens to a sound input, not to {}", kind_of(&other)), e.span)),
                }
            }
        }
    }

    /// `photo.luma`, `song.level`, `poem.words`, `point.x`…
    fn member(&mut self, v: Val, name: &str, base: Span, span: Span) -> Res<Val> {
        use crate::input::{Kind, CHANNELS};
        if let Val::Signal(s) = &v {
            if matches!(s.as_ref(), crate::synth::Sig::NoteRecord) {
                return match crate::synth::NoteValue::parse(name) {
                    Some(n) => Ok(Val::Signal(Arc::new(crate::synth::Sig::Note(n)))),
                    None => Err(Error::new(format!("a note has no `.{name}` — it has: {}", crate::synth::NOTE_VALUES.join(", ")), span)),
                };
            }
        }
        const SOUND: &[&str] = &["level", "bass", "mid", "treble", "pulse", "beats", "duration"];
        let name = if name == "luminance" { "luma" } else { name };
        if let Val::Sound(l) = &v {
            if let crate::sound::Layer::Speech { speech, .. } = l.as_ref() {
                let u = &speech.utterance;
                let at = speech.at;
                let times = |v: Vec<f64>| Val::List(Arc::new(v.into_iter().map(|x| Val::Field(Field::Const(x))).collect()));
                return Ok(match name {
                    "duration" => Val::Field(Field::Const(u.duration)),
                    "start" => Val::Field(Field::Const(at)),
                    "end" => Val::Field(Field::Const(at + u.duration)),
                    "words" => times(u.words.iter().map(|w| at + w.0).collect()),
                    "ends" => times(u.words.iter().map(|w| at + w.1).collect()),
                    "syllables" => times(u.syllables.iter().map(|s| at + s).collect()),
                    _ => return Err(Error::new(format!("a voice has no `.{name}` — it has: duration, start, end, words, ends, syllables"), span)),
                });
            }
        }
        let input = match v {
            Val::Input(i) => i,
            // a timeline, possibly behind the sharing a `let` adds
            Val::Field(ref f) if timeline_of(f).is_some() => {
                return self.timeline_member(&timeline_of(f).expect("checked"), name, span);
            }
            Val::Paint(p) if matches!(&*p, crate::paint::Paint::Timeline(_)) => {
                let crate::paint::Paint::Timeline(tl) = &*p else { unreachable!() };
                return self.timeline_member(tl, name, span);
            }
            Val::Meter(m) => {
                return Ok(Val::Field(Field::Const(match name {
                    "length" => m.length(),
                    "tempo" => m.tempo,
                    "bars" => m.bars,
                    "beats" => m.beats,
                    "bar" => m.bar(),
                    "beat" => m.beat(),
                    _ => return Err(Error::new(format!("a meter has no `.{name}` — it has: length, tempo, bars, beats, bar, beat"), span)),
                })));
            }
            Val::Harmony(h) => {
                return Ok(match name {
                    "names" => Val::List(Arc::new(h.chords.iter().map(|c| Val::Str(c.name.clone())).collect())),
                    "count" => Val::Field(Field::Const(h.chords.len() as f64)),
                    "key" => Val::Field(Field::Const(h.key)),
                    "index" => {
                        // which chord is playing, along the work: 0, 1, 2…
                        let n = 2000;
                        let v: Vec<f32> = (0..n)
                            .map(|k| {
                                let t = k as f64 / (n - 1) as f64;
                                h.chords.iter().position(|c| t < c.end).unwrap_or(h.chords.len() - 1) as f32
                            })
                            .collect();
                        Val::Field(Field::Curve(Arc::new(v)))
                    }
                    _ => return Err(Error::new(format!("a progression has no `.{name}` — it has: names, count, key, index"), span)),
                });
            }
            Val::List(_) => return Err(Error::new(format!("`.{name}`: a point has `.x` and `.y` (for anything else, use [index])"), span)),
            // A default given to `input(or: …)` stands for the input: its
            // channels and curves are itself.
            Val::Field(f) if CHANNELS.contains(&name) || SOUND.contains(&name) => {
                return Ok(Val::Field(if name == "alpha" { Field::Const(1.0) } else { f }));
            }
            Val::Field(f) if name == "painting" => return Ok(Val::Paint(self.as_paint(Val::Field(f), base)?)),
            Val::Paint(p) if name == "painting" => return Ok(Val::Paint(p)),
            other => return Err(Error::new(format!("{} has no `.{name}`", kind_of(&other)), span)),
        };
        let unknown = |list: &[&str]| Error::new(format!("{} has no `.{name}` — it has: {}", input.kind_name(), list.join(", ")), span);
        Ok(match &input.kind {
            Kind::Image(img) => match name {
                "width" => Val::Field(Field::Const(img.w as f64)),
                "height" => Val::Field(Field::Const(img.h as f64)),
                "aspect" => Val::Field(Field::Const(img.aspect())),
                "painting" => Val::Paint(Arc::new(crate::paint::Paint::Picture { input: input.clone(), width: img.cover_width() })),
                c if CHANNELS.contains(&c) => share(Val::Field(Field::Raster {
                    img: img.channel(c),
                    cx: Box::new(Field::Const(0.5)),
                    cy: Box::new(Field::Const(0.5)),
                    width: Box::new(Field::Const(img.cover_width())),
                    angle: Box::new(Field::Const(0.0)),
                })),
                _ => return Err(unknown(&[CHANNELS, &["painting", "width", "height", "aspect"]].concat())),
            },
            Kind::Sound(clip) => match name {
                "duration" => Val::Field(Field::Const(clip.duration())),
                "level" | "pulse" => Val::Field(Field::Curve(clip.curve(name, 0.0, 0.0))),
                "bass" => Val::Field(Field::Curve(clip.curve("band", 20.0, 200.0))),
                "mid" => Val::Field(Field::Curve(clip.curve("band", 200.0, 2000.0))),
                "treble" => Val::Field(Field::Curve(clip.curve("band", 2000.0, 16000.0))),
                "beats" => {
                    let d = clip.duration().max(1e-9);
                    let events = clip
                        .beats()
                        .iter()
                        .enumerate()
                        .map(|(k, &(time, strength))| {
                            let u = |salt: u64| (hash(&[self.seed, 0xbea7, k as u64, salt]) >> 11) as f64 / (1u64 << 53) as f64;
                            Event { x: 0.1 + 0.8 * u(0), y: 0.1 + 0.8 * u(1), t: time / d, intensity: strength, size: 0.006 + 0.012 * strength, pitch: None, length: None }
                        })
                        .collect();
                    Val::Field(Field::Pattern(Arc::new(events)))
                }
                _ => return Err(unknown(SOUND)),
            },
            Kind::Text(text) => match name {
                "text" => Val::Str(text.clone()),
                "words" => Val::List(Arc::new(text.split_whitespace().map(|w| Val::Str(w.to_string())).collect())),
                "lines" => Val::List(Arc::new(text.lines().filter(|l| !l.trim().is_empty()).map(|l| Val::Str(l.trim().to_string())).collect())),
                "rows" => Val::List(Arc::new(
                    crate::input::rows(text)
                        .into_iter()
                        .map(|row| {
                            Val::List(Arc::new(
                                row.into_iter()
                                    .map(|c| match c {
                                        Ok(n) => Val::Field(Field::Const(n)),
                                        Err(s) => Val::Str(s),
                                    })
                                    .collect(),
                            ))
                        })
                        .collect(),
                )),
                _ => return Err(unknown(&["text", "words", "lines", "rows"])),
            },
            Kind::Midi(song) => {
                // notes as events: along the work in time, up the canvas in
                // pitch (the file's range spans it), keeping pitch and length
                let (lo, hi) = song.range();
                let d = song.duration.max(1e-9);
                let events = |notes: &[crate::input::Note]| {
                    let evs: Vec<Event> = notes
                        .iter()
                        .map(|n| Event {
                            x: n.start / d,
                            y: 1.0 - (n.pitch as f64 - lo as f64 + 0.5) / (hi as f64 - lo as f64 + 1.0),
                            t: n.start / d,
                            intensity: n.velocity as f64 / 127.0,
                            size: 0.006 + 0.004 * n.length.min(2.0),
                            pitch: Some(n.pitch as f64),
                            length: Some(n.length),
                        })
                        .collect();
                    Val::Field(Field::Pattern(Arc::new(evs)))
                };
                match name {
                    "notes" => events(&song.notes()),
                    "tracks" => Val::List(Arc::new(song.tracks.iter().map(|(_, n)| events(n)).collect())),
                    "names" => Val::List(Arc::new(song.tracks.iter().map(|(name, _)| Val::Str(name.clone())).collect())),
                    "tempo" => Val::Field(Field::Const(song.tempo)),
                    "duration" => Val::Field(Field::Const(song.duration)),
                    "level" => {
                        // how much is sounding: the velocities of the notes held,
                        // each fading over 0.15 s after it ends; the loudest 1 % reach 1
                        let rate = crate::input::CURVE_RATE;
                        let n = (song.duration * rate).ceil() as usize + 1;
                        let mut v = vec![0.0f64; n];
                        for note in song.notes() {
                            let a = (note.start * rate) as usize;
                            let b = ((note.start + note.length) * rate) as usize;
                            let w = note.velocity as f64 / 127.0;
                            for (k, x) in v.iter_mut().enumerate().skip(a) {
                                let tail = if k <= b { 1.0 } else { (-((k - b) as f64 / rate) / 0.05).exp() };
                                if tail < 1e-3 {
                                    break;
                                }
                                *x += w * tail;
                            }
                        }
                        let mut sorted = v.clone();
                        sorted.sort_by(f64::total_cmp);
                        let top = sorted[((n - 1) as f64 * 0.99) as usize].max(1e-9);
                        Val::Field(Field::Curve(Arc::new(v.iter().map(|x| (x / top).min(1.0) as f32).collect())))
                    }
                    _ => return Err(unknown(&["notes", "tracks", "names", "tempo", "duration", "level"])),
                }
            }
        })
    }

    /// `imagine(prompt, …)`: a picture drawn by a program outside (an image
    /// model), then kept next to the work.
    fn imagine(&mut self, args: &[Arg], span: Span) -> Res<Val> {
        const NAMES: &[&str] = &["prompt", "engine", "seed", "width", "height", "model"];
        let slots = bind_slots("imagine", NAMES, args)?;
        let Some(pe) = slots[0] else {
            return Err(Error::new("`imagine` takes what to draw, in words: `imagine(\"a rainy street at night\")`", span));
        };
        let prompt = match self.lower(pe)? {
            Val::Str(s) if !s.trim().is_empty() => s,
            Val::Str(_) => return Err(Error::new("there is nothing to imagine: the prompt is empty", pe.span)),
            other => return Err(Error::new(format!("what to imagine is a text, not {}", kind_of(&other)), pe.span)),
        };
        let text = |r: &mut Self, k: usize| -> Res<Option<String>> {
            match slots[k] {
                None => Ok(None),
                Some(e) => match r.lower(e)? {
                    Val::Str(s) => Ok(Some(s)),
                    other => Err(Error::new(format!("`{}` is a text, not {}", NAMES[k], kind_of(&other)), e.span)),
                },
            }
        };
        let engine = text(self, 1)?.or_else(|| std::env::var("ALEA_IMAGINE").ok().filter(|s| !s.is_empty()));
        let model = text(self, 5)?.unwrap_or_default();
        let whole = |r: &mut Self, k: usize, lo: f64, hi: f64| -> Res<Option<f64>> {
            match slots[k] {
                None => Ok(None),
                Some(e) => match r.lower(e)? {
                    Val::Field(f) => match f.constant() {
                        Some(v) if v >= lo && v <= hi && v.fract() == 0.0 => Ok(Some(v)),
                        _ => Err(Error::new(format!("`{}` is a whole number from {lo} to {hi}", NAMES[k]), e.span)),
                    },
                    other => Err(Error::new(format!("`{}` is a number, not {}", NAMES[k], kind_of(&other)), e.span)),
                },
            }
        };
        // each edition imagines its own picture, unless `seed:` fixes one for all
        let seed = match whole(self, 2, 0.0, 4294967295.0)? {
            Some(v) => v as u32,
            None => {
                let words = prompt.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
                (hash(&[self.seed, 0x1a61, words]) >> 32) as u32
            }
        };
        let width = whole(self, 3, 64.0, 4096.0)?.unwrap_or(1024.0) as u32;
        let height = whole(self, 4, 64.0, 4096.0)?.unwrap_or(1024.0) as u32;
        let ask = crate::imagine::Ask { dir: &self.module.dir, prompt: &prompt, engine: engine.as_deref(), seed, width, height, model: &model };
        let (full, shown) = crate::imagine::picture(&ask).map_err(|e| Error::new(e, span))?;
        let i = crate::input::from_file(&full, &shown).map_err(|e| Error::new(format!("cannot read `{shown}`: {e}"), span))?;
        if !matches!(i.kind, crate::input::Kind::Image(_)) {
            return Err(Error::new(format!("`{shown}` is not a picture"), span));
        }
        crate::input::mark_used(&i);
        Ok(Val::Input(i))
    }

    /// `say(text, …)`: a voice reading a text.
    fn say(&mut self, args: &[Arg], span: Span) -> Res<Val> {
        use crate::speech::{Lang, Speech, Timbre};
        const NAMES: &[&str] = &["text", "at", "lang", "pitch", "speed", "size", "rough", "breath", "pan", "gain", "melody", "engine", "voice"];
        let mut slots: Vec<Option<&Expr>> = vec![None; NAMES.len()];
        let mut named_seen = false;
        for (k, a) in args.iter().enumerate() {
            let slot = match &a.name {
                None if named_seen => return Err(Error::new("unnamed arguments must come before named ones", a.val.span)),
                None => k,
                Some(n) => {
                    named_seen = true;
                    NAMES.iter().position(|p| p == n).ok_or_else(|| {
                        Error::new(format!("`say` has no parameter `{n}` — it has: {}", NAMES.join(", ")), a.val.span)
                    })?
                }
            };
            if slot >= NAMES.len() {
                return Err(Error::new(format!("`say` takes at most {} arguments: {}", NAMES.len(), NAMES.join(", ")), a.val.span));
            }
            slots[slot] = Some(&a.val);
        }
        let Some(first) = slots[0] else {
            return Err(Error::new("`say` needs a text: `say(\"hello\")`", span));
        };
        let text = match self.lower(first)? {
            Val::Str(s) => s,
            other => return Err(Error::new(format!("`say` reads a text, not {}", kind_of(&other)), first.span)),
        };
        let number = |r: &mut Self, k: usize, default: f64, lo: f64, hi: f64| -> Res<f64> {
            match slots[k] {
                None => Ok(default),
                Some(e) => {
                    let v = r.scalar(e, NAMES[k])?;
                    if !(lo..=hi).contains(&v) {
                        return Err(Error::new(format!("`{}` goes from {lo} to {hi}", NAMES[k]), e.span));
                    }
                    Ok(v)
                }
            }
        };
        let at = number(self, 1, 0.0, 0.0, 3600.0)?;
        let lang = match slots[2] {
            None => Lang::En,
            Some(e) => match self.lower(e)? {
                Val::Str(s) => Lang::parse(&s).ok_or_else(|| Error::new("`lang` is \"en\" or \"fr\"", e.span))?,
                _ => return Err(Error::new("`lang` is \"en\" or \"fr\"", e.span)),
            },
        };
        let pitch = match slots[3] {
            None => 110.0,
            Some(e) => self.key_of(Some(e), 110.0, 40.0, 600.0)?,
        };
        let speed = number(self, 4, 1.0, 0.25, 4.0)?;
        let size = number(self, 5, 1.0, 0.5, 1.6)?;
        let rough = number(self, 6, 0.0, 0.0, 1.0)?;
        let breath = number(self, 7, 0.1, 0.0, 1.0)?;
        let pan = number(self, 8, 0.5, 0.0, 1.0)?;
        let gain = number(self, 9, 1.0, 0.0, 10.0)?;
        let melody = match slots[10] {
            None => vec![],
            Some(e) => match self.lower(e)? {
                Val::List(l) => {
                    let mut m = Vec::with_capacity(l.len());
                    for v in l.iter() {
                        match v {
                            Val::Field(Field::Const(x)) => m.push(*x),
                            _ => return Err(Error::new("`melody` is a list of semitones, one per syllable: [0, 3, 7]", e.span)),
                        }
                    }
                    m
                }
                _ => return Err(Error::new("`melody` is a list of semitones, one per syllable: [0, 3, 7]", e.span)),
            },
        };
        let string = |r: &mut Self, k: usize| -> Res<Option<(String, Span)>> {
            match slots[k] {
                None => Ok(None),
                Some(e) => match r.lower(e)? {
                    Val::Str(s) => Ok(Some((s, e.span))),
                    other => Err(Error::new(format!("`{}` is a text, not {}", NAMES[k], kind_of(&other)), e.span)),
                },
            }
        };
        let engine = string(self, 11)?;
        let voice = string(self, 12)?.map(|(v, _)| v).unwrap_or_default();
        let utterance = crate::speech::plan(&text, lang, speed, &melody);
        let seed = hash(&[self.seed, 0x5a7, text.len() as u64, (at * 1000.0) as u64]);
        // a voice from outside: a program next to the work (or on the path),
        // the text on its standard input, a WAV on its standard output
        let (utterance, external) = match engine {
            None => (utterance, None),
            Some((name, _)) if name == "alea" => (utterance, None),
            Some((name, espan)) => {
                if !melody.is_empty() {
                    return Err(Error::new("`melody` is sung by alea's own voice: it cannot be given with `engine`", espan));
                }
                let program = self.module.dir.join(&name);
                let program = if program.exists() { program } else { std::path::PathBuf::from(&name) };
                let ask = crate::speech::Ask { program: &program, text: &text, lang, voice: &voice, speed, pitch, size };
                let sound = crate::speech::ask(&ask).map_err(|e| Error::new(e, espan))?;
                (utterance.fitted_to(&sound), Some(Arc::new(sound)))
            }
        };
        let utterance = Arc::new(utterance);
        let speech = Arc::new(Speech { utterance, at, timbre: Timbre { pitch, size, rough, breath }, pan, seed, external });
        Ok(Val::Sound(Arc::new(crate::sound::Layer::Speech { speech, gain })))
    }

    /// `drone(field, …)`, `notes(pattern, …)`, `texture(field, …)`: layers of sound.
    fn sound_layer(&mut self, name: &str, args: &[Arg], span: Span) -> Res<Val> {
        use crate::sound::*;
        let names: &[&str] = match name {
            "drone" => &["field", "voices", "instrument", "scale", "key", "gain", "harmony"],
            "notes" => &["pattern", "instrument", "scale", "key", "gain", "tempo", "harmony", "swing", "humanize"],
            "cc" => &["field", "number", "channel"],
            _ => &["field", "kind", "gain"],
        };
        let mut slots: Vec<Option<&Expr>> = vec![None; names.len()];
        let mut named_seen = false;
        for (k, a) in args.iter().enumerate() {
            let slot = match &a.name {
                None if named_seen => return Err(Error::new("unnamed arguments must come before named ones", a.val.span)),
                None => k,
                Some(n) => {
                    named_seen = true;
                    names.iter().position(|p| p == n).ok_or_else(|| {
                        Error::new(format!("`{name}` has no parameter `{n}` — it has: {}", names.join(", ")), a.val.span)
                    })?
                }
            };
            if slot >= names.len() {
                return Err(Error::new(format!("`{name}` takes at most {} arguments: {}", names.len(), names.join(", ")), a.val.span));
            }
            slots[slot] = Some(&a.val);
        }
        let Some(first) = slots[0] else {
            return Err(Error::new(format!("`{name}` needs {}", if name == "notes" { "a pattern" } else { "a field" }), span));
        };
        let text = |r: &mut Self, k: usize, default: &str, allowed: &[&str]| -> Res<String> {
            match slots[k] {
                None => Ok(default.to_string()),
                Some(e) => match r.lower(e)? {
                    Val::Str(s) if allowed.contains(&s.as_str()) => Ok(s),
                    _ => Err(Error::new(format!("`{}` is one of: {}", names[k], allowed.join(", ")), e.span)),
                },
            }
        };
        let number = |r: &mut Self, k: usize, default: f64, lo: f64, hi: f64| -> Res<f64> {
            match slots[k] {
                None => Ok(default),
                Some(e) => {
                    let v = r.scalar(e, names[k])?;
                    if !(lo..=hi).contains(&v) {
                        return Err(Error::new(format!("`{}` goes from {lo} to {hi}", names[k]), e.span));
                    }
                    Ok(v)
                }
            }
        };
        let scale_of = |s: String| Scale::parse(&s).expect("checked");
        let harmony_of = |r: &mut Self, k: usize| -> Res<Option<Arc<crate::harmony::Harmony>>> {
            match slots.get(k).copied().flatten() {
                None => Ok(None),
                Some(e) => match r.lower(e)? {
                    Val::Harmony(h) => Ok(Some(h)),
                    other => Err(Error::new(format!("`harmony` is a progression, `chords(…)`, not {}", kind_of(&other)), e.span)),
                },
            }
        };
        let layer = match name {
            "drone" => {
                let field = self.field(first)?;
                let voices = number(self, 1, 6.0, 1.0, 24.0)?.round() as usize;
                let (voice, synth) = match self.instrument(slots[2], "sine", DRONE_INSTRUMENTS)? {
                    Ok(name) => (Voice::parse(&name).expect("checked"), None),
                    Err(sy) => (Voice::Sine, Some(sy)),
                };
                let scale = scale_of(text(self, 3, "pentatonic", SCALES)?);
                let harmony = harmony_of(self, 6)?;
                let default_key = harmony.as_ref().map_or(110.0, |h| h.key / 2.0);
                let key = self.key_of(slots[4], default_key, 20.0, 2000.0)?;
                let gain = number(self, 5, 1.0, 0.0, 10.0)?;
                Layer::Drone { field, seed: self.seed, voices, voice, scale, key, gain, harmony, synth }
            }
            "notes" => {
                let f = self.field(first)?;
                let Some(events) = f.pattern().cloned() else {
                    return Err(Error::new("`notes` plays a pattern (`pattern p = repeat …`)", first.span));
                };
                let (strike, synth) = match self.instrument(slots[1], "bell", NOTE_INSTRUMENTS)? {
                    Ok(name) => (Strike::parse(&name).expect("checked"), None),
                    // placed as a melodic instrument (not a drum, which plays two octaves down)
                    Err(sy) => (Strike::Marimba, Some(sy)),
                };
                let scale = scale_of(text(self, 2, "pentatonic", SCALES)?);
                let harmony = harmony_of(self, 6)?;
                let key = self.key_of(slots[3], harmony.as_ref().map_or(220.0, |h| h.key), 20.0, 4000.0)?;
                let gain = number(self, 4, 1.0, 0.0, 10.0)?;
                let tempo = number(self, 5, harmony.as_ref().and_then(|h| h.tempo).unwrap_or(0.0), 0.0, 400.0)?;
                let swing = number(self, 7, 0.5, 0.5, 0.75)?;
                let humanize = number(self, 8, 0.0, 0.0, 1.0)?;
                let feel = crate::sound::Feel { swing, humanize, harmony, arp: None };
                Layer::Notes { events, strike, scale, key, gain, tempo, seed: self.seed, feel, synth }
            }
            "cc" => {
                let field = self.field(first)?;
                let controller = number(self, 1, 74.0, 0.0, 127.0)?;
                let channel = number(self, 2, 1.0, 1.0, 16.0)?;
                if controller.fract() != 0.0 || channel.fract() != 0.0 {
                    return Err(Error::new("`cc`: the controller number (0–127) and the channel (1–16) are whole numbers", span));
                }
                Layer::Control { field, seed: self.seed, number: controller as u8, channel: channel as u8 - 1 }
            }
            _ => {
                let field = self.field(first)?;
                let kind = Ambience::parse(&text(self, 1, "wind", TEXTURES)?).expect("checked");
                let gain = number(self, 2, 1.0, 0.0, 10.0)?;
                Layer::Texture { field, seed: self.seed, kind, gain }
            }
        };
        Ok(Val::Sound(Arc::new(layer)))
    }

    /// Functions on lists: range, join, slice, reverse, sum, and paths of points.
    fn list_builtin(&mut self, name: &str, args: &[Arg], span: Span) -> Option<Res<Val>> {
        if !matches!(name, "range" | "join" | "slice" | "reverse" | "sum" | "path" | "along" | "length") {
            return None;
        }
        Some((|| {
            let positional = |n: usize| -> Res<()> {
                if let Some(a) = args.iter().find(|a| a.name.is_some()) {
                    return Err(Error::new(format!("`{name}` takes no named argument"), a.val.span));
                }
                if args.len() != n {
                    return Err(Error::new(format!("`{name}` expects {n} argument(s), got {}", args.len()), span));
                }
                Ok(())
            };
            let whole = |v: f64, e: &Expr| -> Res<i64> {
                if v.fract() != 0.0 || !v.is_finite() {
                    return Err(Error::new(format!("`{name}` expects whole numbers"), e.span));
                }
                Ok(v as i64)
            };
            match name {
                "range" => {
                    let (a, b) = match args.len() {
                        1 => (0, whole(self.scalar(&args[0].val, "a count")?, &args[0].val)?),
                        2 => (
                            whole(self.scalar(&args[0].val, "a start")?, &args[0].val)?,
                            whole(self.scalar(&args[1].val, "an end")?, &args[1].val)?,
                        ),
                        _ => return Err(Error::new("`range(n)` gives 0 to n − 1; `range(a, b)` gives a to b − 1", span)),
                    };
                    if b - a > MAX_LIST as i64 {
                        return Err(Error::new(format!("a list has at most {MAX_LIST} elements"), span));
                    }
                    Ok(Val::List(Arc::new((a..b.max(a)).map(|k| Val::Field(Field::Const(k as f64))).collect())))
                }
                "join" => {
                    let mut out = Vec::new();
                    for a in args {
                        match self.lower(&a.val)? {
                            Val::List(items) => out.extend(items.iter().cloned()),
                            other => out.push(share(other)),
                        }
                    }
                    Ok(Val::List(Arc::new(out)))
                }
                "slice" => {
                    positional(3)?;
                    let items = self.list(&args[0].val)?;
                    let n = items.len() as i64;
                    let mut ends = [0i64; 2];
                    for (k, a) in args[1..].iter().enumerate() {
                        let v = whole(self.scalar(&a.val, "a position")?, &a.val)?;
                        ends[k] = (if v < 0 { n + v } else { v }).clamp(0, n);
                    }
                    let (from, to) = (ends[0], ends[1].max(ends[0]));
                    Ok(Val::List(Arc::new(items[from as usize..to as usize].to_vec())))
                }
                "reverse" => {
                    positional(1)?;
                    let items = self.list(&args[0].val)?;
                    Ok(Val::List(Arc::new(items.iter().rev().cloned().collect())))
                }
                "sum" => {
                    positional(1)?;
                    let items = self.list(&args[0].val)?;
                    reduce_list("sum", &items, args[0].val.span)
                }
                "length" => {
                    positional(1)?;
                    let pts = self.points(&args[0].val, 2)?;
                    Ok(Val::Field(path_lengths(&pts).1))
                }
                "along" => {
                    positional(2)?;
                    let pts = self.points(&args[0].val, 2)?;
                    let d = self.field(&args[1].val)?;
                    let (lengths, _, starts) = path_lengths_full(&pts);
                    // how far along each segment d has gone, from 0 (not yet) to 1 (past it)
                    let (mut px, mut py) = (pts[0].0.clone(), pts[0].1.clone());
                    for k in 0..lengths.len() {
                        let u = fold(Field::Call(
                            Builtin::Clamp,
                            vec![
                                fold(Field::Bin(
                                    BinOp::Div,
                                    Box::new(fold(Field::Bin(BinOp::Sub, Box::new(d.clone()), Box::new(starts[k].clone())))),
                                    Box::new(fold(Field::Call(Builtin::Max, vec![lengths[k].clone(), Field::Const(0.000001)]))),
                                )),
                                Field::Const(0.0),
                                Field::Const(1.0),
                            ],
                        ));
                        let u = share_field(u);
                        let step = |a: &Field, b: &Field| fold(Field::Bin(BinOp::Sub, Box::new(b.clone()), Box::new(a.clone())));
                        px = fold(Field::Bin(BinOp::Add, Box::new(px), Box::new(fold(Field::Bin(BinOp::Mul, Box::new(step(&pts[k].0, &pts[k + 1].0)), Box::new(u.clone()))))));
                        py = fold(Field::Bin(BinOp::Add, Box::new(py), Box::new(fold(Field::Bin(BinOp::Mul, Box::new(step(&pts[k].1, &pts[k + 1].1)), Box::new(u))))));
                    }
                    Ok(Val::List(Arc::new(vec![share(Val::Field(px)), share(Val::Field(py))])))
                }
                _ => {
                    // path(points, width, softness): segments with round joints
                    let mut pos: Vec<&Expr> = Vec::new();
                    let (mut width, mut soft) = (None, None);
                    for a in args {
                        match a.name.as_deref() {
                            None => pos.push(&a.val),
                            Some("points") => pos.insert(0, &a.val),
                            Some("width") => width = Some(&a.val),
                            Some("softness") => soft = Some(&a.val),
                            Some(n) => return Err(Error::new(format!("`path` has no parameter `{n}` — it has: points, width, softness"), a.val.span)),
                        }
                    }
                    if pos.len() > 3 || pos.is_empty() {
                        return Err(Error::new("`path(points, width, softness)`: give it a list of points", span));
                    }
                    let width = width.or(pos.get(1).copied());
                    let soft = soft.or(pos.get(2).copied());
                    let pts = self.points(pos[0], 2)?;
                    let width = match width { Some(e) => self.field(e)?, None => Field::Const(0.01) };
                    let soft = match soft { Some(e) => self.field(e)?, None => Field::Const(0.002) };
                    let mut acc: Option<Field> = None;
                    for w in pts.windows(2) {
                        let seg = crate::prims::line_field(w[0].0.clone(), w[0].1.clone(), w[1].0.clone(), w[1].1.clone(), width.clone(), soft.clone());
                        acc = Some(match acc {
                            None => seg,
                            Some(a) => crate::prims::max2(a, seg),
                        });
                    }
                    Ok(Val::Field(acc.expect("two points at least")))
                }
            }
        })())
    }

    /// `repeat N event(...)`: attributes are re-evaluated on every repetition,
    /// so each `~` in them is drawn again. `i` and `n` are defined there.
    fn pattern(&mut self, count: &Expr, attrs: &[Arg]) -> Res<Vec<Event>> {
        let n = self.scalar(count, "the repeat count")?;
        if !(0.0..=100_000.0).contains(&n) {
            return Err(Error::new(format!("repeat count out of range ({n:.0}, max 100,000)"), count.span));
        }
        let n = n.round() as usize;
        for a in attrs {
            match &a.name {
                None => {
                    return Err(Error::new(
                        "event attributes are named: x:, y:, t:, intensity:, size:",
                        a.val.span,
                    ));
                }
                Some(k) if !EVENT_ATTRS.contains(&k.as_str()) => {
                    return Err(Error::new(
                        format!("unknown attribute `{k}` — expected: {}", EVENT_ATTRS.join(", ")),
                        a.val.span,
                    ));
                }
                _ => {}
            }
        }
        let mut evs = Vec::with_capacity(n);
        for k in 0..n {
            self.env.insert("i".into(), Val::Field(Field::Const(k as f64)));
            self.env.insert("n".into(), Val::Field(Field::Const(n as f64)));
            let mut e = Event {
                x: self.rng.random(),
                y: self.rng.random(),
                t: self.rng.random(),
                intensity: 1.0,
                size: 0.02,
                pitch: None,
                length: None,
            };
            for a in attrs {
                let v = self.scalar(&a.val, "an event attribute")?;
                match a.name.as_deref().unwrap() {
                    "x" => e.x = v,
                    "y" => e.y = v,
                    "t" => e.t = v,
                    "intensity" => e.intensity = v,
                    _ => e.size = v.abs().max(1e-4),
                }
            }
            evs.push(e);
        }
        self.env.remove("i");
        self.env.remove("n");
        Ok(evs)
    }
}

/// `*` any run of characters, `?` any one character, anything else itself.
fn wildcard(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => wildcard(&p[1..], s) || (!s.is_empty() && wildcard(p, &s[1..])),
        (Some(b'?'), Some(_)) => wildcard(&p[1..], &s[1..]),
        (Some(a), Some(b)) if a == b => wildcard(&p[1..], &s[1..]),
        _ => false,
    }
}

#[cfg(test)]
mod files_tests {
    use super::*;

    /// A folder with a work in it, and some files beside it.
    fn folder(name: &str, files: &[(&str, &[u8])]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("alea-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (f, bytes) in files {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        dir
    }

    fn run(dir: &std::path::Path, body: &str, seed: u64) -> Result<Edition, String> {
        let path = dir.join("w.alea");
        std::fs::write(&path, format!("work W {{\n{body}\n  render image(x, width: 16)\n}}\n")).unwrap();
        let m = crate::library::load(path.to_str().unwrap()).map_err(|e| format!("{e:?}"))?;
        resolve(&m, seed).map_err(|e| e.msg.clone())
    }

    /// The number a work's `let v` came to, read back from its first render.
    fn picked(dir: &std::path::Path, body: &str, seed: u64) -> f64 {
        let ed = run(dir, &format!("{body}\n  render image(v + x * 0, width: 16)"), seed).unwrap();
        ed.renders[0].required_field(0, "f").unwrap().eval([0.5, 0.5, 0.0], seed)
    }

    #[test]
    fn files_lists_in_order_and_choose_picks_one() {
        let dir = folder("list", &[("notes/b.txt", b"two"), ("notes/a.txt", b"one"), ("notes/c.txt", b"three"), ("notes/.hidden.txt", b"x"), ("notes/d.md", b"no")]);
        // three files, in order of name; dotfiles and other extensions left out
        assert!(run(&dir, "  let v = files(\"notes/*.txt\")\n  constraint count(v) == 3", 1).is_ok());
        let mut seen = std::collections::BTreeSet::new();
        for seed in 0..24 {
            // the file chosen, by the length of its one word (one, two, three)
            let w = picked(&dir, "  let v = count(open(choose(files(\"notes/*.txt\"))).words)", seed);
            assert_eq!(w, 1.0, "a file of one word");
            let k = picked(&dir, "  let l = files(\"notes/*.txt\")\n  let v = choose(range(count(l)))", seed);
            // the same draw as `choose { … }` over the same choices
            let c = picked(&dir, "  let v = choose { 0 | 1 | 2 }", seed);
            assert_eq!(k, c, "seed {seed}");
            seen.insert(k as i64);
        }
        assert_eq!(seen.len(), 3, "every file gets chosen: {seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_grown_field_held_at_a_moment_gives_that_generation() {
        let dir = folder("grow-at", &[("keep", b"")]);
        // a counter grown over ten generations, read at a fixed moment: the
        // generation there, not the frame's own
        let body = "  grow over 4 for 10 {\n    c = 0\n      then c + 1 + x * 0\n  }";
        let ed = run(&dir, &format!("{body}\n  render image(at(c, time: 0.5), width: 16)"), 1).unwrap();
        let f = ed.renders[0].required_field(0, "f").unwrap();
        for frame_t in [0.0, 0.3, 1.0] {
            assert_eq!(f.at_time(frame_t, 1).eval([0.5, 0.5, frame_t], 1), 5.0, "at frame {frame_t}");
        }
        // and through a move, as the works read a cell of a register
        let ed = run(&dir, &format!("{body}\n  render image(at(move(c, x: x - 0.3, y: y - 0.3), time: 1), width: 16)"), 1).unwrap();
        let f = ed.renders[0].required_field(0, "f").unwrap();
        assert_eq!(f.at_time(0.0, 1).eval([0.5, 0.5, 0.0], 1), 10.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_stays_in_the_works_folder() {
        let dir = folder("inside", &[("poem.txt", b"a b c")]);
        assert!(run(&dir, "  let v = open(\"poem.txt\")\n  constraint count(v.words) == 3", 1).is_ok());
        for bad in ["/etc/hosts", "../poem.txt", "a/../../poem.txt"] {
            let e = run(&dir, &format!("  let v = open(\"{bad}\")"), 1).unwrap_err();
            assert!(e.contains("outside"), "{bad}: {e}");
        }
        assert!(run(&dir, "  let v = files(\"*.png\")", 1).unwrap_err().contains("no file matches"));
        assert!(run(&dir, "  let v = choose([])", 1).unwrap_err().contains("empty"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_midi_file_gives_notes_that_keep_their_pitch() {
        let dir = folder("midi", &[("song.mid", &crate::input::midi_tests::sample())]);
        let body = "  let song = open(\"song.mid\")\n  constraint count(song.notes) == 3 and count(song.tracks) == 1\n  constraint count(song.names) == 1 and abs(song.tempo - 90) < 0.01";
        assert!(run(&dir, body, 1).is_ok(), "{:?}", run(&dir, body, 1).err());
        // played as written, whatever the layer's scale and key
        let e = Event { x: 0.5, y: 0.9, t: 0.0, intensity: 1.0, size: 0.02, pitch: Some(69.0), length: Some(1.5) };
        let minor = crate::sound::Scale::parse("minor").unwrap();
        let p = crate::sound::place_note(&e, crate::sound::Strike::Pluck, &minor, 123.0, 0.0, 10.0);
        assert!((p.freq - 440.0).abs() < 1e-9);
        assert_eq!(p.hold, Some(1.5), "and held as long as written");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The engine is asked once per picture; after that the kept file is the
    /// picture, with or without the engine.
    #[cfg(unix)]
    #[test]
    fn imagine_asks_once_then_keeps_the_picture() {
        use std::os::unix::fs::PermissionsExt;
        let png = include_bytes!("../examples/assets/astronaut.png");
        // an engine that counts its calls, and checks what it is given
        let dir = folder("imagine", &[("pic.png", png.as_slice())]);
        let d = dir.display();
        let engine = format!(
            "#!/bin/sh\nread -r prompt\n[ \"$prompt\" = \"a cat\" ] || exit 3\n[ -n \"$ALEA_SEED\" ] && [ \"$ALEA_WIDTH\" = 256 ] || exit 4\n\
             echo \"$ALEA_SEED\" >> '{d}/calls.txt'\ncat '{d}/pic.png'\n"
        );
        std::fs::write(dir.join("engine.sh"), engine).unwrap();
        std::fs::set_permissions(dir.join("engine.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let body = "  let p = imagine(\"a cat\", engine: \"engine.sh\", width: 256)\n  constraint count(colours(p, 3)) == 3";
        let calls = || std::fs::read_to_string(dir.join("calls.txt")).map(|s| s.lines().count()).unwrap_or(0);
        let before = calls();
        run(&dir, body, 1).unwrap();
        run(&dir, body, 1).unwrap();
        assert_eq!(calls() - before, 1, "the same edition asks once");
        run(&dir, body, 2).unwrap();
        assert_eq!(calls() - before, 2, "another edition imagines another picture");
        // `seed:` fixes one picture for every edition
        let fixed = "  let p = imagine(\"a cat\", engine: \"engine.sh\", width: 256, seed: 7)";
        run(&dir, fixed, 1).unwrap();
        run(&dir, fixed, 2).unwrap();
        assert_eq!(calls() - before, 3);
        assert_eq!(std::fs::read_dir(dir.join("imagined")).unwrap().count(), 3);
        // without the engine: what was kept still renders, the rest says what is missing
        std::fs::remove_file(dir.join("engine.sh")).unwrap();
        run(&dir, body, 1).unwrap();
        let e = run(&dir, "  let p = imagine(\"a cat\", width: 256)", 9).unwrap_err();
        assert!(e.contains("hasn't been imagined yet"), "{e}");
        let e = run(&dir, "  let p = imagine(\"a dog\", engine: \"engine.sh\")", 1).unwrap_err();
        assert!(e.contains("cannot run the engine `engine.sh`"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wildcards() {
        assert!(wildcard(b"*.jpg", b"a.jpg") && wildcard(b"a?c", b"abc") && wildcard(b"*", b"x"));
        assert!(!wildcard(b"*.jpg", b"a.png") && !wildcard(b"a?c", b"ac"));
    }
}

#[cfg(test)]
mod region_tests {
    use super::*;
    use crate::media;

    /// Two tiles cut side by side from one field share their edge exactly:
    /// the same heights, and the same slope one step either side of it.
    #[test]
    fn neighbouring_tiles_meet() {
        let dir = std::env::temp_dir().join(format!("alea-region-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("w.alea");
        let tile = |r: &str| format!("  render sculpture(land, format: \"glb\", mode: \"surface\", resolution: 17, region: {r})\n");
        let body = format!("  let land = 0.5 + 0.3 * sin(x * 7 + ~between(0, 6)) * cos(y * 5)\n{}{}{}", tile("[0, 0, 1, 1]"), tile("[1, 0, 2, 1]"), tile("[0, 1, 1, 2]"));
        std::fs::write(&path, format!("work W {{\n{body}}}\n")).unwrap();
        let ed = resolve(&crate::library::load(path.to_str().unwrap()).unwrap(), 3).unwrap();
        let made: Vec<_> = ed
            .renders
            .iter()
            .map(|r| {
                let s = media::sculpture_spec(r).unwrap();
                let f = r.required_field(0, "f").unwrap();
                (media::heights(f, &s, ed.seed), media::halo(f, &s, ed.seed).unwrap(), s)
            })
            .collect();
        let (n, m) = (17, 19);
        let (a, right, below) = (&made[0], &made[1], &made[2]);
        for k in 0..n {
            assert_eq!(a.0[k * n + n - 1], right.0[k * n], "the right edge, row {k}");
            assert_eq!(a.0[(n - 1) * n + k], below.0[k], "the bottom edge, column {k}");
            // one step past the shared edge, each sees what the other has
            assert!((a.1[(k + 1) * m + m - 1] - right.0[k * n + 1]).abs() < 1e-12);
            assert!((right.1[(k + 1) * m] - a.0[k * n + n - 2]).abs() < 1e-12);
        }
        // and they sit side by side: one tile's width apart
        assert_eq!((a.2.origin, right.2.origin, below.2.origin), ([0.0, 0.0], [100.0, 0.0], [0.0, -100.0]));
        // heights are not stretched to each tile's own extremes
        assert_eq!(a.2.range, Some((0.0, 1.0)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod timeline_tests {
    use super::*;

    fn run(body: &str, seed: u64) -> Result<Edition, String> {
        let dir = std::env::temp_dir().join(format!("alea-timeline-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("w{}.alea", hash(&[body.len() as u64, seed])));
        std::fs::write(&path, format!("work W {{\n{body}\n}}\n")).unwrap();
        let m = crate::library::load(path.to_str().unwrap()).map_err(|e| format!("{e:?}"))?;
        resolve(&m, seed).map_err(|e| e.msg.clone())
    }

    const FILM: &str = "  let a = circle(0.5, 0.5, 0.4, 0.002)\n  let b = square(0.5, 0.5, 0.4, 0, 0.002) * 0\n  \
                        let film = timeline([scene(a, 2), fade(1), scene(b, 2), glitch(0.5), scene(a, 1)], loop: 1)";

    #[test]
    fn a_timeline_knows_its_length_and_sets_the_videos() {
        let ed = run(&format!("{FILM}\n  constraint film.length == 5\n  render video(film, width: 16, audio: \"off\")"), 1).unwrap();
        assert_eq!(ed.renders[0].length, Some(5.0), "the video takes the timeline's seconds");
        let ed = run(&format!("{FILM}\n  render video(film, width: 16, duration: 3, audio: \"off\")"), 1).unwrap();
        assert_eq!(ed.renders[0].length, Some(5.0), "the hint stays; `duration:` is read later and wins");
    }

    #[test]
    fn scenes_play_and_cross() {
        let ed = run(&format!("{FILM}\n  render image(film, width: 16)"), 1).unwrap();
        let f = ed.renders[0].required_field(0, "f").unwrap();
        let centre = |t: f64| f.eval([0.5, 0.5, t], 1);
        assert!((centre(0.1) - 1.0).abs() < 1e-9, "the circle, at its centre");
        assert!(centre(0.6).abs() < 1e-9, "the black square");
        assert!((centre(0.4) - 0.5).abs() < 1e-9, "half way through the fade, at the cut");
        // the frame folded for one moment gives the same values
        let folded = f.at_time(0.4, 1);
        assert!((folded.eval([0.5, 0.5, 0.4], 1) - 0.5).abs() < 1e-9);
        assert!(matches!(crate::eval::timeline_of(&f).map(|tl| tl.looping), Some(true)));
    }

    #[test]
    fn cues_and_index() {
        let ed = run(&format!("{FILM}\n  render image(film.index, width: 16)\n  render image(film.cues, width: 16)"), 1).unwrap();
        let idx = ed.renders[0].required_field(0, "f").unwrap();
        assert_eq!(idx.eval([0.5, 0.5, 0.1], 1), 0.0);
        assert_eq!(idx.eval([0.5, 0.5, 0.6], 1), 1.0);
        assert_eq!(idx.eval([0.5, 0.5, 0.9], 1), 2.0);
        let Field::Pattern(evs) = ed.renders[1].required_field(0, "f").unwrap() else { panic!("cues are a pattern") };
        assert_eq!(evs.len(), 3, "two cuts, and the loop's");
        assert!((evs[0].t - 0.4).abs() < 1e-9 && (evs[1].t - 0.8).abs() < 1e-9 && (evs[2].t - 1.0).abs() < 1e-9);
    }

    #[test]
    fn mistakes_are_explained() {
        let bad = |body: &str| run(body, 1).unwrap_err();
        assert!(bad("  let f = timeline([fade(1), scene(x, 2)])").contains("starts with a scene"));
        assert!(bad("  let f = timeline([scene(x, 2), fade(1)])").contains("ends with a scene"));
        assert!(bad("  let f = timeline([scene(x, 2), fade(1), fade(1), scene(y, 2)])").contains("two transitions"));
        assert!(bad("  let f = timeline([x, scene(y, 2)])").contains("wrap a work in"));
        assert!(bad("  let f = timeline([scene(x, 1), fade(3), scene(y, 2)])").contains("longer than a scene"));
        assert!(bad("  let f = scene(x, 2) + 1").contains("a scene can't be used"));
        assert!(bad("  let f = timeline([scene(x, 2), fade(1), scene(y, 2)])\n  render image(f.cuts, width: 16)").contains("length, cues, index"));
    }

    /// Tiles inside tiles change nothing: every pixel is what the whole field
    /// gives there, on a frame larger than the largest tile and not a multiple of it.
    #[test]
    fn nested_tiles_give_the_same_pixels() {
        let body = "  let far = merge([circle(0.1 + 0.2 * k, 0.3 + 0.1 * sin(t * 6 + k), 0.12, 0.003) for k in range(5)])\n  \
                    let f = far * (1 - text(\"alea\", 0.5, 0.3, 0.1)) + move(ring(0.5, 0.5, 0.3), x: 0.1, y: t) * (x > 0.4) + stripes(9) * (y > 0.9)\n  \
                    render image(f, width: 16)";
        let ed = run(body, 1).unwrap();
        let f = ed.renders[0].required_field(0, "f").unwrap();
        let (w, h, t) = (300usize, 530usize, 0.37);
        let px = crate::media::sample_frame(&f, w, h, t, 1);
        let s = w.min(h) as f64;
        let (ox, oy) = (0.5 - w as f64 / (2.0 * s), 0.5 - h as f64 / (2.0 * s));
        for j in (0..h).step_by(3) {
            for i in (0..w).step_by(3) {
                let p = [ox + (i as f64 + 0.5) / s, oy + (j as f64 + 0.5) / s, t];
                assert_eq!(px[j * w + i].to_bits(), f.eval(p, 1).to_bits(), "pixel {i}, {j}");
            }
        }
    }

    /// A shape painted through itself is sampled once, and looks as if it were twice.
    #[test]
    fn a_shape_can_be_its_own_alpha() {
        let draw = |alpha: &str| {
            let body = format!("  let a = circle(0.4 + 0.2 * t, 0.5, 0.4, 0.1)\n  render image(paint(a, palette: [\"#000000\", \"#c23b22\"], range: [0, 1], alpha: {alpha}), width: 16)");
            let ed = run(&body, 1).unwrap();
            ed.renders[0].visual("a painting").unwrap().rgb(60, 60, 0.5, 1, &crate::media::Palette::named("ink").unwrap(), None)
        };
        // written another way, the second can't be recognised as the same field
        assert_eq!(draw("circle(0.4 + 0.2 * t, 0.5, 0.4, 0.1)"), draw("circle(0.4 + 0.2 * t, 0.5, 0.4, 0.1) + 0 * x"));
    }
}
