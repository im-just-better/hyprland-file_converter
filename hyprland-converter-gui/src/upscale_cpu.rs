//! The upscaling network on the processor, written for it: ncnn is only used for
//! graphics cards.
//!
//! Feature maps are rows of pixels with 64 floats each. The picture is cut into
//! rectangles, one thread each. A rectangle goes through all 18 layers in bands of
//! four rows: every layer keeps only six rows, so the working set stays small, and
//! no row is calculated twice. The convolutions are Winograd F(4x4, 3x3), which
//! needs about a quarter of the multiplications, with the multiplications in
//! AVX-512, AVX2 or plain Rust, chosen at run time. That is about six times as
//! fast as ncnn on the processor, with half of the memory.
//!
//! All pointer arithmetic stays inside a row of `columns` pixels: see `rect`.
// Everything in the kernel is pointer arithmetic inside the rows, which `rect`
// proves once; an `unsafe` block around every line would only hide the few
// places that need a look.
#![allow(unsafe_op_in_unsafe_fn)]

use crate::model;
use crate::upscale::Scale;
use anyhow::{Result, bail};
use rayon::prelude::*;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const CH: usize = 64;
const LAYERS: usize = 18;
/// Tiles of 4x4 output pixels that are transformed before they are multiplied.
const BATCH: usize = 12;

/// A vector of floats.
trait V: Copy {
    const N: usize;
    /// Output vectors and tiles of the multiplication.
    const NR: usize;
    const MR: usize;
    unsafe fn splat(x: f32) -> Self;
    unsafe fn load(p: *const f32) -> Self;
    unsafe fn store(self, p: *mut f32);
    unsafe fn add(self, o: Self) -> Self;
    unsafe fn sub(self, o: Self) -> Self;
    unsafe fn mul(self, o: Self) -> Self;
    /// self * b + c
    unsafe fn fma(self, b: Self, c: Self) -> Self;
    /// max(x, 0) + slope * min(x, 0)
    unsafe fn prelu(self, slope: Self) -> Self;
}

#[cfg(target_arch = "x86_64")]
macro_rules! simd {
    ($name:ident, $t:ty, $n:expr, $nr:expr, $mr:expr, $splat:ident, $load:ident, $store:ident,
     $add:ident, $sub:ident, $mul:ident, $fma:ident, $max:ident, $min:ident, $zero:ident) => {
        #[derive(Clone, Copy)]
        struct $name($t);
        impl V for $name {
            const N: usize = $n;
            const NR: usize = $nr;
            const MR: usize = $mr;
            #[inline(always)]
            unsafe fn splat(x: f32) -> Self {
                Self($splat(x))
            }
            #[inline(always)]
            unsafe fn load(p: *const f32) -> Self {
                Self($load(p))
            }
            #[inline(always)]
            unsafe fn store(self, p: *mut f32) {
                $store(p, self.0)
            }
            #[inline(always)]
            unsafe fn add(self, o: Self) -> Self {
                Self($add(self.0, o.0))
            }
            #[inline(always)]
            unsafe fn sub(self, o: Self) -> Self {
                Self($sub(self.0, o.0))
            }
            #[inline(always)]
            unsafe fn mul(self, o: Self) -> Self {
                Self($mul(self.0, o.0))
            }
            #[inline(always)]
            unsafe fn fma(self, b: Self, c: Self) -> Self {
                Self($fma(self.0, b.0, c.0))
            }
            #[inline(always)]
            unsafe fn prelu(self, slope: Self) -> Self {
                Self($fma(slope.0, $min(self.0, $zero()), $max(self.0, $zero())))
            }
        }
    };
}
#[cfg(target_arch = "x86_64")]
simd!(
    Avx512,
    __m512,
    16,
    4,
    6,
    _mm512_set1_ps,
    _mm512_loadu_ps,
    _mm512_storeu_ps,
    _mm512_add_ps,
    _mm512_sub_ps,
    _mm512_mul_ps,
    _mm512_fmadd_ps,
    _mm512_max_ps,
    _mm512_min_ps,
    _mm512_setzero_ps
);
#[cfg(target_arch = "x86_64")]
simd!(
    Avx2,
    __m256,
    8,
    2,
    6,
    _mm256_set1_ps,
    _mm256_loadu_ps,
    _mm256_storeu_ps,
    _mm256_add_ps,
    _mm256_sub_ps,
    _mm256_mul_ps,
    _mm256_fmadd_ps,
    _mm256_max_ps,
    _mm256_min_ps,
    _mm256_setzero_ps
);

/// Four floats in an array, which the compiler turns into SSE2 or NEON.
#[derive(Clone, Copy)]
struct Plain([f32; 4]);

impl Plain {
    #[inline(always)]
    fn zip(self, o: Self, f: impl Fn(f32, f32) -> f32) -> Self {
        Self(std::array::from_fn(|i| f(self.0[i], o.0[i])))
    }
}

impl V for Plain {
    const N: usize = 4;
    const NR: usize = 2;
    const MR: usize = 4;
    #[inline(always)]
    unsafe fn splat(x: f32) -> Self {
        Self([x; 4])
    }
    #[inline(always)]
    unsafe fn load(p: *const f32) -> Self {
        Self(p.cast::<[f32; 4]>().read_unaligned())
    }
    #[inline(always)]
    unsafe fn store(self, p: *mut f32) {
        p.cast::<[f32; 4]>().write_unaligned(self.0)
    }
    #[inline(always)]
    unsafe fn add(self, o: Self) -> Self {
        self.zip(o, |a, b| a + b)
    }
    #[inline(always)]
    unsafe fn sub(self, o: Self) -> Self {
        self.zip(o, |a, b| a - b)
    }
    #[inline(always)]
    unsafe fn mul(self, o: Self) -> Self {
        self.zip(o, |a, b| a * b)
    }
    #[inline(always)]
    unsafe fn fma(self, b: Self, c: Self) -> Self {
        self.mul(b).add(c)
    }
    #[inline(always)]
    unsafe fn prelu(self, s: Self) -> Self {
        self.zip(s, |x, s| if x > 0.0 { x } else { x * s })
    }
}

/// Winograd F(4, 3), points 0, 1, -1, 2, -2 and infinity: the kernel's transform,
const KERNEL: [[f32; 3]; 6] = [
    [1.0, 0.0, 0.0],
    [1.0, 1.0, 1.0],
    [1.0, -1.0, 1.0],
    [1.0, 2.0, 4.0],
    [1.0, -2.0, 4.0],
    [0.0, 0.0, 1.0],
];

/// the input's,
#[inline(always)]
unsafe fn forward<T: V>([d0, d1, d2, d3, d4, d5]: [T; 6]) -> [T; 6] {
    let k = |x: f32| T::splat(x);
    let e1 = k(-1.0 / 6.0).fma(d4, k(2.0 / 3.0).mul(d2));
    let o1 = k(-1.0 / 6.0).fma(d3, k(2.0 / 3.0).mul(d1));
    let e2 = k(-1.0 / 24.0).fma(d2, k(1.0 / 24.0).mul(d4));
    let o2 = k(-1.0 / 12.0).fma(d1, k(1.0 / 12.0).mul(d3));
    [
        k(-1.25).fma(d2, k(0.25).fma(d4, d0)),
        e1.add(o1),
        e1.sub(o1),
        e2.add(o2),
        e2.sub(o2),
        k(-5.0).fma(d3, k(4.0).mul(d1).add(d5)),
    ]
}

/// and the output's.
#[inline(always)]
unsafe fn inverse<T: V>([v0, v1, v2, v3, v4, v5]: [T; 6]) -> [T; 4] {
    let (s1, t1, s3, t3) = (v1.add(v2), v1.sub(v2), v3.add(v4), v3.sub(v4));
    [
        v0.add(s1).add(s3),
        T::splat(2.0).fma(t3, t1),
        T::splat(4.0).fma(s3, s1),
        T::splat(8.0).fma(t3, v5.add(t1)),
    ]
}

/// Floats that start at a multiple of 64 bytes.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Line([f32; 16]);

struct Buffer(Vec<Line>);

impl Buffer {
    fn new(floats: usize) -> Self {
        Self(vec![Line([0.0; 16]); floats.div_ceil(16)])
    }
    fn read(&self) -> *const f32 {
        self.0.as_ptr().cast()
    }
    fn write(&mut self) -> *mut f32 {
        self.0.as_mut_ptr().cast()
    }
}

struct Layer {
    inputs: usize,
    /// Rounded up to 16.
    outputs: usize,
    /// `[frequency][block of outputs][input][output of the block]`.
    weights: Buffer,
    bias: Buffer,
    /// PReLU, not after the last layer.
    slopes: Option<Buffer>,
}

impl Layer {
    /// The Winograd weights of layer `number`, in blocks of `block` outputs.
    fn new(layer: &model::Layer, number: usize, scale: usize, block: usize) -> Result<Self> {
        let last = number == LAYERS - 1;
        let inputs = if number == 0 { 3 } else { CH };
        let count = if last { 3 * scale * scale } else { CH };
        let fits = layer.inputs == inputs
            && layer.outputs == count
            && layer.kernels.len() == inputs * count * 9
            && layer.bias.len() == count
            && layer.slopes.len() == if last { 0 } else { CH };
        if !fits {
            bail!("Layer {number} of the network has the wrong shape.");
        }
        let outputs = count.next_multiple_of(16);
        let mut weights = Buffer::new(36 * inputs * outputs);
        for o in 0..count {
            let first = o / block * block;
            let width = block.min(outputs - first);
            for i in 0..inputs {
                let kernel = &layer.kernels[(o * inputs + i) * 9..][..9];
                for f in 0..36 {
                    let mut sum = 0.0;
                    for (k, &value) in kernel.iter().enumerate() {
                        sum += KERNEL[f / 6][k / 3] * KERNEL[f % 6][k % 3] * value;
                    }
                    let at = f * inputs * outputs + first * inputs + i * width + (o - first);
                    weights.0[at / 16].0[at % 16] = sum;
                }
            }
        }
        let spread = |values: &[f32]| {
            let mut buffer = Buffer::new(outputs);
            for (i, v) in values.iter().enumerate() {
                buffer.0[i / 16].0[i % 16] = *v;
            }
            buffer
        };
        Ok(Self {
            inputs,
            outputs,
            weights,
            bias: spread(&layer.bias),
            slopes: (!last).then(|| spread(&layer.slopes)),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Isa {
    #[cfg(target_arch = "x86_64")]
    Avx512,
    #[cfg(target_arch = "x86_64")]
    Avx2,
    Plain,
}

impl Isa {
    /// The fastest first.
    const ALL: &[Self] = &[
        #[cfg(target_arch = "x86_64")]
        Self::Avx512,
        #[cfg(target_arch = "x86_64")]
        Self::Avx2,
        Self::Plain,
    ];

    /// Whether the processor has what `self` needs.
    pub fn available(self) -> bool {
        match self {
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => is_x86_feature_detected!("avx512f"),
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma"),
            Self::Plain => true,
        }
    }

    pub fn best() -> Self {
        let mut all = Self::ALL.iter().copied();
        all.find(|isa| isa.available()).unwrap_or(Self::Plain)
    }
}

pub struct Network {
    layers: Vec<Layer>,
    scale: usize,
    isa: Isa,
}

impl Network {
    /// From the layers of the network (`model::layers`). An error when their
    /// shapes are not those of the network that the constants are made for, or
    /// when the processor lacks `isa`.
    pub fn new(layers: &[model::Layer], scale: usize, isa: Isa) -> Result<Self> {
        if !isa.available() {
            bail!("The processor cannot do {isa:?}.");
        }
        if layers.len() != LAYERS {
            bail!("The network has {} layers, not {LAYERS}.", layers.len());
        }
        let block = match isa {
            #[cfg(target_arch = "x86_64")]
            Isa::Avx512 => Avx512::NR * Avx512::N,
            #[cfg(target_arch = "x86_64")]
            Isa::Avx2 => Avx2::NR * Avx2::N,
            Isa::Plain => Plain::NR * Plain::N,
        };
        let layers = layers
            .par_iter()
            .enumerate()
            .map(|(number, layer)| Layer::new(layer, number, scale, block))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { layers, scale, isa })
    }

    /// Three planes of `width * height` numbers in 0..1 to three planes that are
    /// `scale` times as wide and high. Runs on the threads of rayon. After every
    /// rectangle `part` is told how much of the picture is done (0 to 1, by
    /// pixels, from several threads) and answers whether to go on. When it says
    /// no, the rectangles that are left are skipped and the result is `None`.
    pub fn run(
        &self,
        input: &[f32],
        (width, height): (usize, usize),
        part: &(dyn Fn(f32) -> bool + Sync),
    ) -> Option<Vec<f32>> {
        assert!(width > 0 && height > 0 && input.len() == 3 * width * height);
        let scale = self.scale;
        let mut output = vec![0f32; 3 * width * scale * height * scale];
        let (columns, rows) = split(width, height);
        let target = Target(output.as_mut_ptr());
        let (done, stopped) = (AtomicUsize::new(0), AtomicBool::new(false));
        (0..columns * rows)
            .into_par_iter()
            .with_max_len(1)
            .for_each_init(Scratch::default, |scratch, index| {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let (c, r) = (index % columns, index / columns);
                let area = Area {
                    left: c * width / columns,
                    right: (c + 1) * width / columns,
                    top: r * height / rows,
                    bottom: (r + 1) * height / rows,
                };
                let picture = Picture {
                    input,
                    width,
                    height,
                    scale,
                };
                // SAFETY: `isa` is what the processor has, and each rectangle writes its
                // own pixels of the output.
                unsafe {
                    match self.isa {
                        #[cfg(target_arch = "x86_64")]
                        Isa::Avx512 => rect_avx512(self, picture, area, target, scratch),
                        #[cfg(target_arch = "x86_64")]
                        Isa::Avx2 => rect_avx2(self, picture, area, target, scratch),
                        Isa::Plain => rect::<Plain>(self, picture, area, target, scratch),
                    }
                }
                let pixels = (area.right - area.left) * (area.bottom - area.top);
                let finished = done.fetch_add(pixels, Ordering::SeqCst) + pixels;
                let share = (finished as f32 / (width * height) as f32).min(1.0);
                if !part(share) {
                    stopped.store(true, Ordering::SeqCst);
                }
            });
        if stopped.load(Ordering::SeqCst) {
            return None;
        }
        correct(&mut output, input, width, height, scale);
        Some(output)
    }
}

/// How many rectangles across and down: about 480x270, and several for every
/// thread, but not tiny ones.
fn split(width: usize, height: usize) -> (usize, usize) {
    let (mut columns, mut rows) = (width.div_ceil(480), height.div_ceil(270));
    while columns * rows < 2 * rayon::current_num_threads() {
        let (w, h) = (width / columns, height / rows);
        if w.max(h) < 192 {
            break;
        }
        if w >= h {
            columns += 1;
        } else {
            rows += 1;
        }
    }
    (columns, rows)
}

/// The network of the program, for the best that the processor has.
pub fn load(scale: Scale) -> Result<Network> {
    Network::new(&model::layers(scale)?, scale.factor(), Isa::best())
}

#[derive(Clone, Copy)]
struct Target(*mut f32);
// SAFETY: the threads write different parts.
unsafe impl Send for Target {}
unsafe impl Sync for Target {}

#[derive(Clone, Copy)]
struct Picture<'a> {
    input: &'a [f32],
    width: usize,
    height: usize,
    scale: usize,
}

#[derive(Clone, Copy)]
struct Area {
    left: usize,
    right: usize,
    top: usize,
    bottom: usize,
}

/// Kept by a thread from one rectangle to the next.
#[derive(Default)]
struct Scratch {
    /// The rows of the input and of every layer's output.
    levels: Vec<Buffer>,
    zero: Option<Buffer>,
    transformed: Option<Buffer>,
    product: Option<Buffer>,
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn rect_avx512(n: &Network, p: Picture, a: Area, t: Target, s: &mut Scratch) {
    rect::<Avx512>(n, p, a, t, s)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn rect_avx2(n: &Network, p: Picture, a: Area, t: Target, s: &mut Scratch) {
    rect::<Avx2>(n, p, a, t, s)
}

/// The last rows of the input or of a layer's output.
#[derive(Clone, Copy)]
struct Level {
    base: *mut f32,
    zero: *mut f32,
    stride: usize,
    height: isize,
}

impl Level {
    /// Row `y` of the picture; a row of zeros outside of it. Six rows are kept.
    #[inline(always)]
    unsafe fn row(self, y: isize) -> *mut f32 {
        if y < 0 || y >= self.height {
            self.zero
        } else {
            self.base.add(y as usize % 6 * self.stride)
        }
    }
}

/// One rectangle of the picture through all the layers.
///
/// Why no load or store leaves its row (`columns` pixels of `CH` floats): the first
/// column of the rows is `origin = x0 - 19`. The input is written from column
/// `x0 - 18 - origin = 1` on, and the smallest column that a convolution reads is
/// `start - 1` for `start = x0 - 17 - origin = 2`, so 1 as well. The convolutions
/// start at `x0 - e` (`e` below 18, `region`) and go on in tiles of four columns
/// while the start is below `x1 + e`, so the last tile starts at column
/// `x1 + 17 - 1 - origin = (x1 - x0) + 35` at the highest, reads up to 4 more
/// (`width of the rectangle + 39`), and stores up to 3 more, cut to `inside`. The
/// rows have `(x1 - x0) + 46` columns: all of that lies inside. The same goes for
/// the zero row, which has the length of a row. Rows are `y % 6` of six, or the
/// zero row, and `shuffle` reads the columns `19 .. 19 + (x1 - x0)`.
#[inline(always)]
unsafe fn rect<T: V>(
    net: &Network,
    picture: Picture,
    area: Area,
    target: Target,
    scratch: &mut Scratch,
) {
    let (w, h) = (picture.width as isize, picture.height as isize);
    let edge = LAYERS as isize;
    let [x0, x1] = [area.left as isize, area.right as isize];
    let [y0, y1] = [area.top as isize, area.bottom as isize];
    // Column `origin` of the picture is column 0 of the rows. A layer needs at most
    // 18 columns more on each side, and whole tiles may stick out by 3 more.
    let origin = x0 - edge - 1;
    let columns = (x1 - x0) as usize + 2 * LAYERS + 10;
    let stride = columns * CH;
    scratch.levels.resize_with(LAYERS + 1, || Buffer::new(0));
    for level in &mut scratch.levels {
        // Zeros, because columns outside the picture are read and never written.
        level.0.clear();
        level.0.resize((6 * stride).div_ceil(16), Line([0.0; 16]));
    }
    let zero = scratch.zero.insert(Buffer::new(stride)).write();
    let levels: [Level; LAYERS + 1] = std::array::from_fn(|l| Level {
        base: scratch.levels[l].write(),
        zero,
        stride,
        height: h,
    });
    let x = scratch
        .transformed
        .get_or_insert_with(|| Buffer::new(36 * BATCH * CH))
        .write();
    let y = scratch
        .product
        .get_or_insert_with(|| Buffer::new(36 * BATCH * CH))
        .write();

    // What is needed of level `l` (0 is the input) for the rectangle.
    let region = |l: usize| {
        let e = edge - l as isize;
        [
            (x0 - e).max(0),
            (x1 + e).min(w),
            (y0 - e).max(0),
            (y1 + e).min(h),
        ]
    };
    let mut loaded = region(0)[2];
    let mut shown = y0;
    // In step `t` layer `l` makes the rows t - l .. t - l + 4 of its output.
    let mut t = y0 - edge;
    while t - (edge - 1) < y1 {
        let [cx0, cx1, _, cy1] = region(0);
        while loaded < (t + 5).min(cy1) {
            let row = levels[0].row(loaded);
            for c in 0..3 {
                let from = (c * picture.height + loaded as usize) * picture.width;
                let source = &picture.input[from..from + picture.width];
                for px in cx0..cx1 {
                    *row.add((px - origin) as usize * CH + c) = source[px as usize];
                }
            }
            loaded += 1;
        }
        for (l, layer) in net.layers.iter().enumerate() {
            let a = t - l as isize;
            let [cx0, cx1, cy0, cy1] = region(l + 1);
            if a + 4 <= cy0 || a >= cy1 {
                continue;
            }
            let from: [*mut f32; 6] = std::array::from_fn(|r| levels[l].row(a - 1 + r as isize));
            let to: [Option<*mut f32>; 4] = std::array::from_fn(|r| {
                let row = a + r as isize;
                (row >= cy0 && row < cy1).then(|| levels[l + 1].row(row))
            });
            let mut start = cx0;
            while start < cx1 {
                let tiles = BATCH.min((cx1 - start).unsigned_abs().div_ceil(4));
                let column = (start - origin) as usize;
                let inside = (cx1 - start) as usize;
                convolve::<T>(layer, from, to, column, inside, tiles, x, y);
                start += 4 * tiles as isize;
            }
        }
        while shown < (t - (edge - 1) + 4).min(y1) {
            let row = levels[LAYERS].row(shown);
            shuffle(
                row,
                (x0 - origin) as usize,
                picture,
                area,
                shown as usize,
                target,
            );
            shown += 1;
        }
        t += 4;
    }
}

/// One layer for `tiles` tiles of 4x4 pixels, from six rows to four. `column` is
/// the first output column, and `inside` how many columns from there are wanted.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn convolve<T: V>(
    layer: &Layer,
    from: [*mut f32; 6],
    to: [Option<*mut f32>; 4],
    column: usize,
    inside: usize,
    tiles: usize,
    x: *mut f32,
    y: *mut f32,
) {
    let zero = T::splat(0.0);
    let frequency = BATCH * CH;
    let vectors_in = layer.inputs.div_ceil(T::N);
    for t in 0..tiles {
        let left = column - 1 + 4 * t;
        for c in 0..vectors_in {
            let mut d = [[zero; 6]; 6];
            for (d, row) in d.iter_mut().zip(from) {
                *d = forward(std::array::from_fn(|k| {
                    T::load(row.add((left + k) * CH + c * T::N))
                }));
            }
            let columns: [[T; 6]; 6] =
                std::array::from_fn(|k| forward(std::array::from_fn(|r| d[r][k])));
            for (k, v) in columns.into_iter().enumerate() {
                for (r, v) in v.into_iter().enumerate() {
                    v.store(x.add((r * 6 + k) * frequency + t * CH + c * T::N));
                }
            }
        }
    }
    let used = tiles.next_multiple_of(T::MR);
    for f in 0..36 {
        let x = x.add(f * frequency);
        std::ptr::write_bytes(x.add(tiles * CH), 0, (used - tiles) * CH);
        let weights = layer.weights.read().add(f * layer.inputs * layer.outputs);
        multiply::<T>(
            weights,
            x,
            y.add(f * frequency),
            used,
            layer.inputs,
            layer.outputs,
        );
    }
    let vectors_out = layer.outputs / T::N;
    for t in 0..tiles {
        let left = column + 4 * t;
        let wide = (inside - 4 * t).min(4);
        for c in 0..vectors_out {
            let at = c * T::N;
            let bias = T::load(layer.bias.read().add(at));
            let slope = layer.slopes.as_ref().map(|s| T::load(s.read().add(at)));
            let columns: [[T; 4]; 6] = std::array::from_fn(|k| {
                inverse(std::array::from_fn(|r| {
                    T::load(y.add((r * 6 + k) * frequency + t * CH + at))
                }))
            });
            let d: [[T; 6]; 4] = std::array::from_fn(|r| std::array::from_fn(|k| columns[k][r]));
            for (d, row) in d.into_iter().zip(to) {
                let Some(row) = row else { continue };
                for (k, v) in inverse(d).into_iter().enumerate().take(wide) {
                    let mut v = v.add(bias);
                    if let Some(slope) = slope {
                        v = v.prelu(slope);
                    }
                    v.store(row.add((left + k) * CH + at));
                }
            }
        }
    }
}

/// `y[t] = x[t] * weights` for `count` rows of 64 floats, a multiple of `MR`.
#[inline(always)]
unsafe fn multiply<T: V>(
    w: *const f32,
    x: *const f32,
    y: *mut f32,
    count: usize,
    inputs: usize,
    outputs: usize,
) {
    let mut first = 0;
    while first < outputs {
        let vectors = T::NR.min((outputs - first) / T::N);
        let (w, y) = (w.add(first * inputs), y.add(first));
        match vectors {
            1 => blocks::<T, 1>(w, x, y, count, inputs),
            2 => blocks::<T, 2>(w, x, y, count, inputs),
            3 => blocks::<T, 3>(w, x, y, count, inputs),
            _ => blocks::<T, 4>(w, x, y, count, inputs),
        }
        first += vectors * T::N;
    }
}

#[inline(always)]
unsafe fn blocks<T: V, const R: usize>(
    w: *const f32,
    x: *const f32,
    y: *mut f32,
    count: usize,
    inputs: usize,
) {
    for t in (0..count).step_by(T::MR) {
        let (x, y) = (x.add(t * CH), y.add(t * CH));
        if T::MR == 6 {
            kernel::<T, 6, R>(w, x, y, inputs);
        } else {
            kernel::<T, 4, R>(w, x, y, inputs);
        }
    }
}

/// `M` rows times `R` vectors of outputs, the sums kept in registers.
#[inline(always)]
unsafe fn kernel<T: V, const M: usize, const R: usize>(
    w: *const f32,
    x: *const f32,
    y: *mut f32,
    inputs: usize,
) {
    let mut sum = [[T::splat(0.0); R]; M];
    for i in 0..inputs {
        let weights: [T; R] = std::array::from_fn(|j| T::load(w.add((i * R + j) * T::N)));
        for (m, sum) in sum.iter_mut().enumerate() {
            let value = T::splat(*x.add(m * CH + i));
            for j in 0..R {
                sum[j] = value.fma(weights[j], sum[j]);
            }
        }
    }
    for (m, sum) in sum.into_iter().enumerate() {
        for (j, v) in sum.into_iter().enumerate() {
            v.store(y.add(m * CH + j * T::N));
        }
    }
}

/// PixelShuffle of one row of the last layer, plus the source enlarged with the
/// nearest neighbour.
#[inline(always)]
unsafe fn shuffle(
    row: *const f32,
    column: usize,
    picture: Picture,
    area: Area,
    y: usize,
    target: Target,
) {
    let s = picture.scale;
    let (wide, high) = (picture.width * s, picture.height * s);
    for c in 0..3 {
        let from = (c * picture.height + y) * picture.width;
        let base = &picture.input[from..from + picture.width];
        for sy in 0..s {
            let to = target.0.add((c * high + y * s + sy) * wide);
            for (x, source) in base.iter().enumerate().take(area.right).skip(area.left) {
                let values = row.add((column + x - area.left) * CH + (c * s + sy) * s);
                for sx in 0..s {
                    *to.add(x * s + sx) = *values.add(sx) + source;
                }
            }
        }
    }
}

/// The layers after the pixel shuffle: what the mean of every `scale` x `scale`
/// pixels is off from the source, averaged over 9x9 source pixels, enlarged
/// bilinearly and added.
fn correct(output: &mut [f32], input: &[f32], width: usize, height: usize, s: usize) {
    let (wide, high) = (width * s, height * s);
    let mut error = vec![0f32; width * height];
    let mut across = vec![0f32; width * height];
    let mut soft = vec![0f32; width * height];
    for (plane, source) in output
        .chunks_exact_mut(wide * high)
        .zip(input.chunks_exact(width * height))
    {
        error
            .par_chunks_mut(width)
            .enumerate()
            .for_each(|(y, row)| {
                row.fill(0.0);
                for line in plane[y * s * wide..][..s * wide].chunks_exact(wide) {
                    for (v, block) in row.iter_mut().zip(line.chunks_exact(s)) {
                        *v += block.iter().sum::<f32>();
                    }
                }
                for (v, source) in row.iter_mut().zip(&source[y * width..]) {
                    *v = source - *v / (s * s) as f32;
                }
            });
        // The mean without padding, first along the rows and then down.
        across
            .par_chunks_mut(width)
            .zip(error.par_chunks(width))
            .for_each(|(row, error)| {
                for (x, v) in row.iter_mut().enumerate() {
                    let part = &error[x.saturating_sub(4)..(x + 5).min(width)];
                    *v = part.iter().sum::<f32>() / part.len() as f32;
                }
            });
        soft.par_chunks_mut(width).enumerate().for_each(|(y, row)| {
            let (top, bottom) = (y.saturating_sub(4), (y + 5).min(height));
            row.fill(0.0);
            for line in across[top * width..bottom * width].chunks_exact(width) {
                row.iter_mut().zip(line).for_each(|(v, x)| *v += x);
            }
            row.iter_mut().for_each(|v| *v /= (bottom - top) as f32);
        });
        // The two pixels and the share of the second, for bilinear enlarging.
        let between = |i: usize, n: usize| {
            let at = ((i as f32 + 0.5) / s as f32 - 0.5).clamp(0.0, (n - 1) as f32);
            (at as usize, (at as usize + 1).min(n - 1), at.fract())
        };
        let columns: Vec<_> = (0..wide).map(|x| between(x, width)).collect();
        plane.par_chunks_mut(wide).enumerate().for_each(|(y, row)| {
            let (top, bottom, share) = between(y, height);
            let line: Vec<f32> = (0..width)
                .map(|x| soft[top * width + x] * (1.0 - share) + soft[bottom * width + x] * share)
                .collect();
            for (v, &(a, b, share)) in row.iter_mut().zip(&columns) {
                *v += line[a] * (1.0 - share) + line[b] * share;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// One convolution of 3x3 with zeros outside, and its PReLU, written plainly.
    fn convolve(layer: &model::Layer, input: &[f32], (w, h): (usize, usize)) -> Vec<f32> {
        let mut output = vec![0f32; layer.outputs * w * h];
        output
            .par_chunks_mut(w * h)
            .enumerate()
            .for_each(|(o, plane)| {
                for y in 0..h {
                    for x in 0..w {
                        let mut sum = layer.bias[o];
                        for i in 0..layer.inputs {
                            let kernel = &layer.kernels[(o * layer.inputs + i) * 9..][..9];
                            for (k, weight) in kernel.iter().enumerate() {
                                let (sy, sx) =
                                    ((y + k / 3).wrapping_sub(1), (x + k % 3).wrapping_sub(1));
                                if sy < h && sx < w {
                                    sum += weight * input[(i * h + sy) * w + sx];
                                }
                            }
                        }
                        if let Some(slope) = layer.slopes.get(o) {
                            sum = sum.max(0.0) + slope * sum.min(0.0);
                        }
                        plane[y * w + x] = sum;
                    }
                }
            });
        output
    }

    /// The whole network in plain 32-bit floats: the layers, the pixel shuffle with
    /// the nearest neighbour, and the correction by the mean of every block, the
    /// 9x9 mean without padding and bilinear enlarging with half-pixel centres.
    fn reference(
        layers: &[model::Layer],
        input: &[f32],
        (w, h): (usize, usize),
        s: usize,
    ) -> Vec<f32> {
        let mut maps = input.to_vec();
        for layer in layers {
            maps = convolve(layer, &maps, (w, h));
        }
        let (ow, oh) = (w * s, h * s);
        let mut out = vec![0f32; 3 * ow * oh];
        for c in 0..3 {
            for y in 0..oh {
                for x in 0..ow {
                    let from = ((c * s * s + (y % s) * s + x % s) * h + y / s) * w + x / s;
                    out[(c * oh + y) * ow + x] = maps[from] + input[(c * h + y / s) * w + x / s];
                }
            }
        }
        for c in 0..3 {
            let mut error = vec![0f32; w * h];
            for y in 0..h {
                for x in 0..w {
                    let mut sum = 0.0;
                    for a in 0..s {
                        for b in 0..s {
                            sum += out[(c * oh + y * s + a) * ow + x * s + b];
                        }
                    }
                    error[y * w + x] = input[(c * h + y) * w + x] - sum / (s * s) as f32;
                }
            }
            let mut soft = vec![0f32; w * h];
            for y in 0..h {
                for x in 0..w {
                    let (mut sum, mut count) = (0.0, 0);
                    for a in y.saturating_sub(4)..(y + 5).min(h) {
                        for b in x.saturating_sub(4)..(x + 5).min(w) {
                            sum += error[a * w + b];
                            count += 1;
                        }
                    }
                    soft[y * w + x] = sum / count as f32;
                }
            }
            for y in 0..oh {
                for x in 0..ow {
                    let fy = ((y as f32 + 0.5) / s as f32 - 0.5).clamp(0.0, (h - 1) as f32);
                    let fx = ((x as f32 + 0.5) / s as f32 - 0.5).clamp(0.0, (w - 1) as f32);
                    let (y0, x0) = (fy as usize, fx as usize);
                    let (y1, x1) = ((y0 + 1).min(h - 1), (x0 + 1).min(w - 1));
                    let (ty, tx) = (fy - y0 as f32, fx - x0 as f32);
                    let top = soft[y0 * w + x0] * (1.0 - tx) + soft[y0 * w + x1] * tx;
                    let bottom = soft[y1 * w + x0] * (1.0 - tx) + soft[y1 * w + x1] * tx;
                    out[(c * oh + y) * ow + x] += top * (1.0 - ty) + bottom * ty;
                }
            }
        }
        out
    }

    /// Numbers in 0..1 that are the same on every run.
    fn random(count: usize, mut state: u64) -> Vec<f32> {
        (0..count)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((state >> 33) % 256) as f32 / 255.0
            })
            .collect()
    }

    fn isas() -> Vec<Isa> {
        let all = Isa::ALL.iter().copied();
        all.filter(|isa| isa.available()).collect()
    }

    fn never_stop(_: f32) -> bool {
        true
    }

    #[test]
    fn every_kernel_agrees_with_the_plain_network() {
        let sizes = [(1, 1), (1, 40), (40, 1), (19, 17), (200, 3)];
        for (scale, factor) in [(Scale::Two, 2), (Scale::Four, 4)] {
            let layers = model::layers(scale).unwrap();
            for (n, size) in sizes.into_iter().enumerate() {
                let input = random(3 * size.0 * size.1, 1 + n as u64);
                let want = reference(&layers, &input, size, factor);
                for isa in isas() {
                    let net = Network::new(&layers, factor, isa).unwrap();
                    let got = net.run(&input, size, &never_stop).unwrap();
                    assert_eq!(got.len(), want.len());
                    let worst = got
                        .iter()
                        .zip(&want)
                        .map(|(a, b)| {
                            assert!(a.is_finite());
                            (a - b).abs() * 255.0
                        })
                        .fold(0.0, f32::max);
                    assert!(worst < 0.02, "{isa:?} {factor}x {size:?}: {worst}/255");
                }
            }
        }
    }

    #[test]
    fn a_wide_picture_is_cut_into_several_rectangles() {
        let (columns, rows) = split(200, 3);
        assert!(columns * rows > 1);
        assert_eq!(split(1, 1), (1, 1));
        assert_eq!(split(40, 1), (1, 1));
    }

    #[test]
    fn a_part_that_says_no_stops_the_work_and_gives_nothing() {
        let layers = model::layers(Scale::Two).unwrap();
        let net = Network::new(&layers, 2, Isa::best()).unwrap();
        let size = (200, 3);
        let input = random(3 * size.0 * size.1, 9);
        // One thread: the second rectangle is only skipped if the first one is
        // heard, so the number of calls shows it.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let heard = Mutex::new(Vec::new());
        let result = pool.install(|| {
            net.run(&input, size, &|share| {
                heard.lock().unwrap().push(share);
                false
            })
        });
        assert!(result.is_none());
        let heard = heard.into_inner().unwrap();
        assert_eq!(heard.len(), 1);
        assert!(heard[0] > 0.0 && heard[0] < 1.0);
    }

    #[test]
    fn the_parts_end_at_one_and_never_go_above() {
        let layers = model::layers(Scale::Two).unwrap();
        let net = Network::new(&layers, 2, Isa::best()).unwrap();
        let size = (200, 3);
        let input = random(3 * size.0 * size.1, 10);
        let heard = Mutex::new(Vec::new());
        let result = net.run(&input, size, &|share| {
            heard.lock().unwrap().push(share);
            true
        });
        assert!(result.is_some());
        let heard = heard.into_inner().unwrap();
        assert_eq!(
            heard.len(),
            split(size.0, size.1).0 * split(size.0, size.1).1
        );
        assert!(heard.iter().all(|share| (0.0..=1.0).contains(share)));
        assert!(heard.contains(&1.0));
    }

    #[test]
    fn a_network_of_the_wrong_shape_is_refused() {
        let mut layers = model::layers(Scale::Two).unwrap();
        // The layers of 2x are not those of 4x.
        assert!(Network::new(&layers, 4, Isa::Plain).is_err());
        assert!(Network::new(&layers[..17], 2, Isa::Plain).is_err());
        layers[3].bias.pop();
        assert!(Network::new(&layers, 2, Isa::Plain).is_err());
    }
}
