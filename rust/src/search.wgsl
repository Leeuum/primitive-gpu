// The whole search for one shape on the GPU (Model::step_gpu, gpu.rs
// Gpu::search). The scoring itself is raster_score.wgsl, unchanged; this file
// only makes the candidates and picks the winners, so the CPU never sees a
// candidate. One step is a list of dispatches in one GPU job:
//
//   gen_random   one thread per random candidate: make it (Shape::random)
//   (score)      raster_score.wgsl on all random candidates
//   pick_random  one thread per chain: its best random candidate starts it
//   then a few rounds of:
//   mutate       one thread per chain x k: a changed copy (State::do_move),
//                or an empty candidate if the chain has stopped
//   (score)      raster_score.wgsl
//   select       one thread per chain: keep the best change if it helps
//
// The CPU reads the chains back after each job and sends more rounds until
// every chain has stopped. The random numbers come from a counter-based
// generator (seed, chain, round, candidate), so the same seed gives the same
// shapes whatever the timing. They are not the CPU's numbers (rng.rs), so a
// seed gives a different picture here than on the CPU search path.
//
// Only shape kinds listed in Shape::gpu_search_supported are made here.
// Shape layout in a State (Shape::from_gpu_search reads it back); s1.z is
// always the alpha, s1.w is 1 if the alpha changes while climbing, and s2.w
// is the shape kind (1 to 8; mode 0 picks one per random candidate):
//   1 triangle         s0 = (x1, y1, x2, y2), s1.xy = (x3, y3)
//   2 rectangle        s0 = (x1, y1, x2, y2)
//   3 ellipse          s0 = (x, y, rx, ry)
//   4 circle           s0 = (x, y, r, r)
//   5 rotated rect     s0 = (x, y, sx, sy), s1.x = angle in degrees
//   6 curve            s0 = (x1, y1, x2, y2), s1.xy = (x3, y3)        (f32 bits)
//   7 rotated ellipse  s0 = (x, y, rx, ry), s1.x = angle in degrees   (f32 bits)
//   8 polygon          s0 = (x0, y0, x1, y1), s1.xy = (x2, y2), s2.xy = (x3, y3) (f32 bits)
// Kinds 6 to 8 hold f32 numbers stored as their bits (bitcast). The CPU
// keeps them as f64, so they are exact there. The one-time setup of the
// score record is done in f32 here and in f64 on the CPU, and the GPU drawing
// of these kinds is already not exact (see check_baseline.tsv), so the
// expected error change of these kinds is close to the exact one, not equal.
//
// The code that includes this file puts SIN_TABLE and SIN_BITS in front of
// it (shapes.rs sin_table).

struct SearchParams {
    seed_lo: u32,
    seed_hi: u32,
    mode: u32,
    alpha: u32, // 0 = start at 128 and change it while climbing
    chains: u32,
    random: u32,
    k: u32,
    max_age: u32,
    width: i32,
    height: i32,
    row: u32, // threads per dispatch row (for dispatches wider than 65535 groups)
    _pad: u32,
}

struct State {
    s0: vec4<i32>,
    s1: vec4<i32>,
    s2: vec4<i32>,
}

// Energy is the error change, hi * 65536 + lo with 0 <= lo < 65536.
struct Chain {
    st: State,
    e_hi: i32,
    e_lo: u32,
    age: u32,
    rounds: u32,
}

// Same as raster_score.wgsl and gpu.rs GpuCand.
struct Cand {
    kind: u32,
    alpha: u32,
    y0: i32,
    y1: i32,
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
}

// Same as common.wgsl Result.
struct Result {
    r: u32,
    g: u32,
    b: u32,
    hi: i32,
    lo: i32,
    p0: u32,
    p1: u32,
    p2: u32,
}

@group(0) @binding(0) var<uniform> sp: SearchParams;
@group(0) @binding(1) var<storage, read_write> chains: array<Chain>;
@group(0) @binding(2) var<storage, read_write> states: array<State>;
@group(0) @binding(3) var<storage, read_write> cands: array<Cand>;
@group(0) @binding(4) var<storage, read> results: array<Result>;

// ---- random numbers ----

var<private> rs: u32;

// lowbias32 by Chris Wellons: a good 32-bit mixing function.
fn hash(x: u32) -> u32 {
    var v = x;
    v ^= v >> 16u;
    v *= 0x7feb352du;
    v ^= v >> 15u;
    v *= 0x846ca68bu;
    v ^= v >> 16u;
    return v;
}

fn seed_rng(tag: u32, a: u32, b: u32, c: u32) {
    rs = hash(sp.seed_lo ^ hash(sp.seed_hi ^ hash(tag ^ hash(a ^ hash(b ^ hash(c))))));
}

// PCG-RXS-M-XS 32-bit step.
fn next_u32() -> u32 {
    rs = rs * 747796405u + 2891336453u;
    let w = ((rs >> ((rs >> 28u) + 4u)) ^ rs) * 277803737u;
    return (w >> 22u) ^ w;
}

// Uniform whole number in [0, n), for 0 < n < 65536.
fn intn(n: i32) -> i32 {
    return i32(((next_u32() >> 16u) * u32(n)) >> 16u);
}

// Standard normal number (Box-Muller).
fn norm() -> f32 {
    let u1 = (f32(next_u32() >> 8u) + 1.0) * (1.0 / 16777216.0); // (0, 1]
    let u2 = f32(next_u32() >> 8u) * (1.0 / 16777216.0);
    return sqrt(-2.0 * log(u1)) * cos(6.2831853 * u2);
}

// Uniform number in [0, 1) (rng.rs f64).
fn unif() -> f32 {
    return f32(next_u32() >> 8u) * (1.0 / 16777216.0);
}

// int(norm() * s), cut toward zero (shapes.rs: ni).
fn ni(s: f32) -> i32 {
    return i32(norm() * s);
}

// ---- energies ----

fn energy_of(r: Result) -> vec2<i32> {
    // hi * 65536 + lo with lo moved into 0..65535.
    return vec2<i32>(r.hi + (r.lo >> 16u), r.lo & 0xffff);
}

fn less(a: vec2<i32>, b: vec2<i32>) -> bool {
    return a.x < b.x || (a.x == b.x && a.y < b.y);
}

// ---- triangles ----

// shapes.rs triangle_valid: every corner wider than 15 degrees. A repeated
// point fails. Only decides which candidates exist, so f32 is fine here.
fn corner_ok(a: vec2<i32>, b: vec2<i32>, c: vec2<i32>) -> bool {
    let u = vec2<f32>(b - a);
    let v = vec2<f32>(c - a);
    let l = length(u) * length(v);
    return l > 0.0 && dot(u, v) < 0.9659258 * l;
}

fn triangle_valid(s: State) -> bool {
    let p1 = s.s0.xy;
    let p2 = s.s0.zw;
    let p3 = s.s1.xy;
    return corner_ok(p1, p2, p3) && corner_ok(p2, p1, p3) && corner_ok(p3, p1, p2);
}

// Shape::mutate for a triangle: move one corner until the triangle is valid.
// The CPU tries without end; here it gives up after 64 tries and keeps the
// last try.
fn mutate_triangle(s_in: State) -> State {
    var s = s_in;
    let m = 16;
    let xm = sp.width - 1 + m;
    let ym = sp.height - 1 + m;
    for (var t = 0; t < 64; t++) {
        switch intn(3) {
            case 0: {
                s.s0.x = clamp(s.s0.x + ni(16.0), -m, xm);
                s.s0.y = clamp(s.s0.y + ni(16.0), -m, ym);
            }
            case 1: {
                s.s0.z = clamp(s.s0.z + ni(16.0), -m, xm);
                s.s0.w = clamp(s.s0.w + ni(16.0), -m, ym);
            }
            default: {
                s.s1.x = clamp(s.s1.x + ni(16.0), -m, xm);
                s.s1.y = clamp(s.s1.y + ni(16.0), -m, ym);
            }
        }
        if (triangle_valid(s)) {
            break;
        }
    }
    return s;
}

// Shape::random for a triangle.
fn random_triangle() -> State {
    var s: State;
    let x1 = intn(sp.width);
    let y1 = intn(sp.height);
    s.s0 = vec4<i32>(x1, y1, x1 + intn(31) - 15, y1 + intn(31) - 15);
    s.s1 = vec4<i32>(x1 + intn(31) - 15, y1 + intn(31) - 15, 0, 0);
    return mutate_triangle(s);
}

// Shape::gpu_record for a triangle: same sorting and split.
fn record_triangle(s: State) -> Cand {
    var c: Cand;
    c.kind = 1u;
    c.alpha = u32(s.s1.z);
    var v0 = s.s0.xy;
    var v1 = s.s0.zw;
    var v2 = s.s1.xy;
    if (v0.y > v2.y) {
        let t = v0;
        v0 = v2;
        v2 = t;
    }
    if (v0.y > v1.y) {
        let t = v0;
        v0 = v1;
        v1 = t;
    }
    if (v1.y > v2.y) {
        let t = v1;
        v1 = v2;
        v2 = t;
    }
    let x1 = v0.x;
    let y1 = v0.y;
    let x2 = v1.x;
    let y2 = v1.y;
    let x3 = v2.x;
    let y3 = v2.y;
    // All corners on one row: not drawn, as in shapes.rs.
    if (y1 == y3) {
        c.y0 = 0;
        c.y1 = -1;
        return c;
    }
    var has_bottom = true;
    var has_top = true;
    var bp = array<i32, 5>(0, 0, 0, 0, 0);
    var tp = array<i32, 5>(0, 0, 0, 0, 0);
    if (y2 == y3) {
        bp = array<i32, 5>(x1, y1, x2, x3, y2);
        has_top = false;
    } else if (y1 == y2) {
        tp = array<i32, 5>(x1, x2, x3, y3, y1);
        has_bottom = false;
    } else {
        let x4 = x1 + (y2 - y1) * (x3 - x1) / (y3 - y1);
        bp = array<i32, 5>(x1, y1, x2, x4, y2);
        tp = array<i32, 5>(x2, x4, x3, y3, y2);
    }
    c.p0 = vec4<f32>(0.0);
    c.p1 = vec4<f32>(0.0);
    c.p2 = vec4<f32>(0.0);
    if (has_bottom) {
        c.p0 = vec4<f32>(f32(bp[0]), f32(bp[1]), f32(bp[2]), f32(bp[3]));
        c.p1.x = f32(bp[4]);
        c.p1.y = 1.0;
    }
    if (has_top) {
        c.p2.x = f32(tp[0]);
        c.p2.y = f32(tp[1]);
        c.p1.z = f32(tp[2]);
        c.p1.w = f32(tp[3]);
        c.p2.z = f32(tp[4]);
    }
    if (has_bottom) {
        c.y0 = max(y1, 0);
    } else {
        c.y0 = max(y1 + 1, 0);
    }
    c.y1 = min(y3, sp.height - 1);
    return c;
}

// ---- rectangles, ellipses, circles ----

// shapes.rs clampi: lo wins if lo > hi.
fn clampi(x: i32, lo: i32, hi: i32) -> i32 {
    return max(lo, min(x, hi));
}

fn random_rect() -> State {
    var s: State;
    let x1 = intn(sp.width);
    let y1 = intn(sp.height);
    let x2 = clampi(x1 + intn(32) + 1, 0, sp.width - 1);
    let y2 = clampi(y1 + intn(32) + 1, 0, sp.height - 1);
    s.s0 = vec4<i32>(x1, y1, x2, y2);
    s.s1 = vec4<i32>(0);
    return s;
}

fn mutate_rect(s_in: State) -> State {
    var s = s_in;
    if (intn(2) == 0) {
        s.s0.x = clampi(s.s0.x + ni(16.0), 0, sp.width - 1);
        s.s0.y = clampi(s.s0.y + ni(16.0), 0, sp.height - 1);
    } else {
        s.s0.z = clampi(s.s0.z + ni(16.0), 0, sp.width - 1);
        s.s0.w = clampi(s.s0.w + ni(16.0), 0, sp.height - 1);
    }
    return s;
}

fn record_rect(s: State) -> Cand {
    var c = empty_cand();
    c.kind = 2u;
    c.p0.x = f32(min(s.s0.x, s.s0.z));
    c.p0.y = f32(max(s.s0.x, s.s0.z));
    c.y0 = max(min(s.s0.y, s.s0.w), 0);
    c.y1 = min(max(s.s0.y, s.s0.w), sp.height - 1);
    return c;
}

// Ellipse and circle (Shape::Ellipse; a circle keeps rx == ry).
fn random_ellipse(circle: bool) -> State {
    var s: State;
    let x = intn(sp.width);
    let y = intn(sp.height);
    let rx = intn(32) + 1;
    var ry = rx;
    if (!circle) {
        ry = intn(32) + 1;
    }
    s.s0 = vec4<i32>(x, y, rx, ry);
    s.s1 = vec4<i32>(0);
    return s;
}

fn mutate_ellipse(s_in: State, circle: bool) -> State {
    var s = s_in;
    switch intn(3) {
        case 0: {
            s.s0.x = clampi(s.s0.x + ni(16.0), 0, sp.width - 1);
            s.s0.y = clampi(s.s0.y + ni(16.0), 0, sp.height - 1);
        }
        case 1: {
            s.s0.z = clampi(s.s0.z + ni(16.0), 1, sp.width - 1);
            if (circle) {
                s.s0.w = s.s0.z;
            }
        }
        default: {
            s.s0.w = clampi(s.s0.w + ni(16.0), 1, sp.height - 1);
            if (circle) {
                s.s0.z = s.s0.w;
            }
        }
    }
    return s;
}

fn record_ellipse(s: State) -> Cand {
    var c = empty_cand();
    c.kind = 3u;
    c.p0 = vec4<f32>(s.s0);
    c.y0 = max(s.s0.y - s.s0.w + 1, 0);
    c.y1 = min(s.s0.y + s.s0.w - 1, sp.height - 1);
    return c;
}

// ---- rotated rectangles ----

fn mutate_rrect(s_in: State) -> State {
    var s = s_in;
    switch intn(3) {
        case 0: {
            s.s0.x = clampi(s.s0.x + ni(16.0), 0, sp.width - 1);
            s.s0.y = clampi(s.s0.y + ni(16.0), 0, sp.height - 1);
        }
        case 1: {
            s.s0.z = clampi(s.s0.z + ni(16.0), 1, sp.width - 1);
            s.s0.w = clampi(s.s0.w + ni(16.0), 1, sp.height - 1);
        }
        default: {
            s.s1.x += ni(32.0);
        }
    }
    return s;
}

// Shape::random for a rotated rectangle: random numbers, then one change.
fn random_rrect() -> State {
    var s: State;
    let x = intn(sp.width);
    let y = intn(sp.height);
    let sx = intn(32) + 1;
    let sy = intn(32) + 1;
    s.s0 = vec4<i32>(x, y, sx, sy);
    s.s1 = vec4<i32>(intn(360), 0, 0, 0);
    return mutate_rrect(s);
}

// Whole-number square root, cut down (the CPU uses f64 sqrt, which is exact
// for these sizes).
fn isqrt(n: i32) -> i32 {
    var r = i32(sqrt(f32(n)));
    while (r > 0 && r * r > n) {
        r -= 1;
    }
    while ((r + 1) * (r + 1) <= n) {
        r += 1;
    }
    return r;
}

// shapes.rs rotated_rect_corners.
fn rr_corner(x: i32, y: i32, px: i32, py: i32, sn: i32, cs: i32) -> vec2<i32> {
    let d = 2 << u32(SIN_BITS);
    return vec2<i32>((px * cs - py * sn) / d + x, (px * sn + py * cs) / d + y);
}

// shapes.rs rotated_rect_corners.
fn rr_corners(s: State) -> array<vec2<i32>, 4> {
    let x = s.s0.x;
    let y = s.s0.y;
    let sx = s.s0.z;
    let sy = s.s0.w;
    let a = ((s.s1.x % 360) + 360) % 360;
    let sn = SIN_TABLE[a];
    let cs = SIN_TABLE[(a + 90) % 360];
    return array<vec2<i32>, 4>(
        rr_corner(x, y, -sx, -sy, sn, cs),
        rr_corner(x, y, sx, -sy, sn, cs),
        rr_corner(x, y, sx, sy, sn, cs),
        rr_corner(x, y, -sx, sy, sn, cs),
    );
}

// Shape::gpu_record for a rotated rectangle.
fn record_rrect(s: State) -> Cand {
    var c = empty_cand();
    c.kind = 5u;
    let p = rr_corners(s);
    var n = vec4<f32>(0.0);
    for (var i = 0; i < 4; i++) {
        let d = p[(i + 1) % 4] - p[i];
        n[i] = f32(isqrt(d.x * d.x + d.y * d.y) * 2);
    }
    c.p0 = vec4<f32>(vec2<f32>(p[0]), vec2<f32>(p[1]));
    c.p1 = vec4<f32>(vec2<f32>(p[2]), vec2<f32>(p[3]));
    c.p2 = n;
    c.y0 = max(min(min(p[0].y, p[1].y), min(p[2].y, p[3].y)), 0);
    c.y1 = min(max(max(p[0].y, p[1].y), max(p[2].y, p[3].y)), sp.height - 1);
    return c;
}

// ---- curves, rotated ellipses, polygons (f32 numbers kept as bits) ----

fn fb(i: i32) -> f32 {
    return bitcast<f32>(i);
}

fn bf(f: f32) -> i32 {
    return bitcast<i32>(f);
}

// shapes.rs clampf (lo is always below hi here).
fn clampf(x: f32, lo: f32, hi: f32) -> f32 {
    return max(lo, min(x, hi));
}

fn pts_of(s: State) -> array<vec2<f32>, 4> {
    return array<vec2<f32>, 4>(
        vec2<f32>(fb(s.s0.x), fb(s.s0.y)),
        vec2<f32>(fb(s.s0.z), fb(s.s0.w)),
        vec2<f32>(fb(s.s1.x), fb(s.s1.y)),
        vec2<f32>(fb(s.s2.x), fb(s.s2.y)),
    );
}

fn set_pts(s_in: State, p: array<vec2<f32>, 4>) -> State {
    var s = s_in;
    s.s0 = vec4<i32>(bf(p[0].x), bf(p[0].y), bf(p[1].x), bf(p[1].y));
    s.s1.x = bf(p[2].x);
    s.s1.y = bf(p[2].y);
    s.s2.x = bf(p[3].x);
    s.s2.y = bf(p[3].y);
    return s;
}

// shapes.rs quadratic_valid: the end points are further apart than either
// end is from the middle point (differences cut toward zero first).
fn quadratic_valid(p: array<vec2<f32>, 4>) -> bool {
    let d12 = vec2<i32>(p[0] - p[1]);
    let d23 = vec2<i32>(p[1] - p[2]);
    let d13 = vec2<i32>(p[0] - p[2]);
    let l12 = d12.x * d12.x + d12.y * d12.y;
    let l23 = d23.x * d23.x + d23.y * d23.y;
    let l13 = d13.x * d13.x + d13.y * d13.y;
    return l13 > l12 && l13 > l23;
}

// Shape::mutate for a curve: move one point until the curve is valid; gives
// up after 64 tries like mutate_triangle.
fn mutate_curve(s_in: State) -> State {
    var p = pts_of(s_in);
    let lo = vec2<f32>(-16.0);
    let hi = vec2<f32>(f32(sp.width - 1) + 16.0, f32(sp.height - 1) + 16.0);
    for (var t = 0; t < 64; t++) {
        let i = intn(3);
        let nx = norm() * 16.0;
        let ny = norm() * 16.0;
        p[i] = vec2<f32>(clampf(p[i].x + nx, lo.x, hi.x), clampf(p[i].y + ny, lo.y, hi.y));
        if (quadratic_valid(p)) {
            break;
        }
    }
    return set_pts(s_in, p);
}

fn random_curve() -> State {
    var s: State;
    var p: array<vec2<f32>, 4>;
    p[0] = vec2<f32>(unif() * f32(sp.width), unif() * f32(sp.height));
    p[1].x = p[0].x + unif() * 40.0 - 20.0;
    p[1].y = p[0].y + unif() * 40.0 - 20.0;
    p[2].x = p[1].x + unif() * 40.0 - 20.0;
    p[2].y = p[1].y + unif() * 40.0 - 20.0;
    p[3] = vec2<f32>(0.0);
    return mutate_curve(set_pts(s, p));
}

// Shape::gpu_record for a curve (width 0.5): same setup in f32.
fn record_curve(s: State) -> Cand {
    var c = empty_cand();
    c.kind = 6u;
    let p = pts_of(s);
    let dd2 = p[0] - 2.0 * p[1] + p[2];
    let dd = length(dd2);
    let n = clamp(i32(ceil(sqrt(dd * 2.5))), 1, 128);
    var mn = vec2<f32>(3.0e38);
    var mx = vec2<f32>(-3.0e38);
    for (var i = 0; i <= n; i++) {
        let t = f32(i) / f32(n);
        let u = 1.0 - t;
        let q = u * u * p[0] + 2.0 * u * t * p[1] + t * t * p[2];
        mn = min(mn, q);
        mx = max(mx, q);
    }
    let hw = 0.25;
    let reach = hw + 0.5;
    let bx0 = max(i32(floor(mn.x - reach)), 0);
    let bx1 = min(i32(ceil(mx.x + reach)), sp.width - 1);
    let by0 = max(i32(floor(mn.y - reach)), 0);
    let by1 = min(i32(ceil(mx.y + reach)), sp.height - 1);
    if (bx1 < bx0 || by1 < by0) {
        return c;
    }
    let den = p[0].y - 2.0 * p[1].y + p[2].y;
    var te = -1.0;
    if (den != 0.0) {
        te = (p[0].y - p[1].y) / den;
    }
    var j = n;
    if (te > 0.0 && te < 1.0) {
        j = i32(round(te * f32(n)));
    }
    let o = vec2<f32>(f32(bx0), f32(by0));
    c.p0 = vec4<f32>(p[0] - o, p[1] - o);
    c.p1 = vec4<f32>(p[2] - o, f32(n), f32(j));
    c.p2 = vec4<f32>(f32(bx0), hw, reach, 0.0);
    c.y0 = by0;
    c.y1 = by1;
    return c;
}

// Shape::random for a rotated ellipse (no change after).
fn random_rellipse() -> State {
    var s: State;
    let x = unif() * f32(sp.width);
    let y = unif() * f32(sp.height);
    let rx = unif() * 32.0 + 1.0;
    let ry = unif() * 32.0 + 1.0;
    let a = unif() * 360.0;
    s.s0 = vec4<i32>(bf(x), bf(y), bf(rx), bf(ry));
    s.s1.x = bf(a);
    return s;
}

fn mutate_rellipse(s_in: State) -> State {
    var s = s_in;
    let w1 = f32(sp.width - 1);
    let h1 = f32(sp.height - 1);
    switch intn(3) {
        case 0: {
            let nx = norm() * 16.0;
            let ny = norm() * 16.0;
            s.s0.x = bf(clampf(fb(s.s0.x) + nx, 0.0, w1));
            s.s0.y = bf(clampf(fb(s.s0.y) + ny, 0.0, h1));
        }
        case 1: {
            let nx = norm() * 16.0;
            let ny = norm() * 16.0;
            s.s0.z = bf(clampf(fb(s.s0.z) + nx, 1.0, w1));
            s.s0.w = bf(clampf(fb(s.s0.w) + ny, 1.0, h1));
        }
        default: {
            s.s1.x = bf(fb(s.s1.x) + norm() * 32.0);
        }
    }
    return s;
}

// Shape::gpu_record for a rotated ellipse: same setup in f32.
fn record_rellipse(s: State) -> Cand {
    var c = empty_cand();
    c.kind = 7u;
    let x = fb(s.s0.x);
    let y = fb(s.s0.y);
    let rx = fb(s.s0.z);
    let ry = fb(s.s0.w);
    let tau = 6.2831853;
    let perim = 3.14159265 * (rx + ry);
    let n = f32(clamp(i32(perim / 2.0), 16, 512));
    let k = sqrt(n * sin(tau / n) / tau);
    let a = rx * k;
    let b = ry * k;
    // Turn the angle into 0..360 first so sin and cos stay accurate in f32.
    let deg = fb(s.s1.x) - 360.0 * floor(fb(s.s1.x) / 360.0);
    let ang = radians(deg);
    let sa = sin(ang);
    let ca = cos(ang);
    let qa = ca * ca / (a * a) + sa * sa / (b * b);
    let qb = 2.0 * ca * sa * (1.0 / (a * a) - 1.0 / (b * b));
    let m = -qb / (2.0 * qa);
    let wd = 1.0 / sqrt(qa);
    let hh = sqrt(a * a * sa * sa + b * b * ca * ca);
    let xe = sqrt(a * a * ca * ca + b * b * sa * sa);
    let ry0 = max(i32(floor(y - hh)), 0);
    let ry1 = min(i32(ceil(y + hh)), sp.height);
    if (ry1 <= ry0 || x + xe < 0.0 || x - xe >= f32(sp.width)) {
        return c;
    }
    let ox = floor(x - xe);
    c.p0 = vec4<f32>(x - ox, y - f32(ry0), m, wd);
    c.p1 = vec4<f32>(hh, ox, 0.0, 0.0);
    c.y0 = ry0;
    c.y1 = ry1 - 1;
    return c;
}

fn mutate_polygon(s_in: State) -> State {
    var p = pts_of(s_in);
    if (unif() < 0.25) {
        let i = intn(4);
        let j = intn(4);
        let t = p[i];
        p[i] = p[j];
        p[j] = t;
    } else {
        let i = intn(4);
        let nx = norm() * 16.0;
        let ny = norm() * 16.0;
        p[i] = vec2<f32>(
            clampf(p[i].x + nx, -16.0, f32(sp.width - 1) + 16.0),
            clampf(p[i].y + ny, -16.0, f32(sp.height - 1) + 16.0),
        );
    }
    return set_pts(s_in, p);
}

fn random_polygon() -> State {
    var s: State;
    var p: array<vec2<f32>, 4>;
    p[0] = vec2<f32>(unif() * f32(sp.width), unif() * f32(sp.height));
    for (var i = 1; i < 4; i++) {
        p[i].x = p[0].x + unif() * 40.0 - 20.0;
        p[i].y = p[0].y + unif() * 40.0 - 20.0;
    }
    return mutate_polygon(set_pts(s, p));
}

// Shape::gpu_record for a polygon. The points are f32 on both sides, so
// this setup is exact.
fn record_polygon(s: State) -> Cand {
    var c = empty_cand();
    c.kind = 8u;
    let p = pts_of(s);
    var mn = p[0];
    var mx = p[0];
    for (var i = 1; i < 4; i++) {
        mn = min(mn, p[i]);
        mx = max(mx, p[i]);
    }
    let ry0 = max(i32(floor(mn.y)), 0);
    let ry1 = min(i32(ceil(mx.y)), sp.height);
    if (ry1 <= ry0 || mx.x < 0.0 || mn.x >= f32(sp.width)) {
        return c;
    }
    let o = vec2<f32>(floor(mn.x), f32(ry0));
    c.p0 = vec4<f32>(p[0] - o, p[1] - o);
    c.p1 = vec4<f32>(p[2] - o, p[3] - o);
    c.p2 = vec4<f32>(o.x, 0.0, 0.0, 0.0);
    c.y0 = ry0;
    c.y1 = ry1 - 1;
    return c;
}

// ---- per kind ----

// Shape::random: mode 0 picks a kind 1 to 8 for each random candidate.
fn random_shape() -> State {
    var s: State;
    var kind = i32(sp.mode);
    if (kind == 0) {
        kind = intn(8) + 1;
    }
    switch kind {
        case 2: { s = random_rect(); }
        case 3: { s = random_ellipse(false); }
        case 4: { s = random_ellipse(true); }
        case 5: { s = random_rrect(); }
        case 6: { s = random_curve(); }
        case 7: { s = random_rellipse(); }
        case 8: { s = random_polygon(); }
        default: { s = random_triangle(); }
    }
    s.s2.w = kind;
    if (sp.alpha == 0u) {
        s.s1.z = 128;
        s.s1.w = 1;
    } else {
        s.s1.z = i32(sp.alpha);
        s.s1.w = 0;
    }
    return s;
}

// Shape::mutate (the shape only, not the alpha).
fn mutate_shape(s_in: State) -> State {
    var s: State;
    switch s_in.s2.w {
        case 2: { s = mutate_rect(s_in); }
        case 3: { s = mutate_ellipse(s_in, false); }
        case 4: { s = mutate_ellipse(s_in, true); }
        case 5: { s = mutate_rrect(s_in); }
        case 6: { s = mutate_curve(s_in); }
        case 7: { s = mutate_rellipse(s_in); }
        case 8: { s = mutate_polygon(s_in); }
        default: { s = mutate_triangle(s_in); }
    }
    return s;
}

// State::do_move: Shape::mutate_with, then the alpha.
fn do_move(s_in: State) -> State {
    var s: State;
    if (rp.on != 0u) {
        s = mutate_with(s_in);
    } else {
        s = mutate_shape(s_in);
    }
    if (s.s1.w != 0) {
        s.s1.z = clamp(s.s1.z + intn(21) - 10, 1, 255);
    }
    return s;
}

fn record(s: State) -> Cand {
    var c: Cand;
    switch s.s2.w {
        case 2: { c = record_rect(s); }
        case 3, 4: { c = record_ellipse(s); }
        case 5: { c = record_rrect(s); }
        case 6: { c = record_curve(s); }
        case 7: { c = record_rellipse(s); }
        case 8: { c = record_polygon(s); }
        default: { c = record_triangle(s); }
    }
    c.alpha = u32(s.s1.z);
    return c;
}

fn empty_cand() -> Cand {
    var c: Cand;
    c.kind = 0u;
    c.alpha = 1u;
    c.y0 = 0;
    c.y1 = -1;
    c.p0 = vec4<f32>(0.0);
    c.p1 = vec4<f32>(0.0);
    c.p2 = vec4<f32>(0.0);
    return c;
}


// ---- creative rules (constraints.rs) ----
//
// The same steps as Shape::random_with and Shape::mutate_with, in f32. They
// only decide which candidates are tried, so they do not have to match the
// CPU to the bit; the CPU still commits the winner exactly.

// Same as gpu.rs GpuRules (made by Rules::gpu_params).
struct RuleParams {
    on: u32,
    angle: u32, // 0 free, 1 fixed, 2 toward, 3 around
    grid: i32,
    mask: u32, // 1 = there is an allowed area
    angle_img: f32,
    angle_step: f32,
    px: f32,
    py: f32,
    min_px: f32,
    max_px: f32,
    min_ratio: f32,
    max_ratio: f32,
    detail: u32, // 1 = there is a detail area
    small: f32,
    big: f32,
    allowed: u32, // number of allowed pixels
    allowed_off: u32,
    detail_off: u32,
    _pad0: u32,
    _pad1: u32,
}

// rule_data: the mask (1 u32 per pixel, 1 = allowed) from 0, the allowed
// pixel numbers from allowed_off, the detail level (f32 bits per pixel)
// from detail_off.
@group(0) @binding(5) var<uniform> rp: RuleParams;
@group(0) @binding(6) var<storage, read> rule_data: array<u32>;

const PM: f32 = 16.0;

// f64::round: halves away from zero.
fn rnd(x: f32) -> f32 {
    return sign(x) * floor(abs(x) + 0.5);
}

fn rndi(x: f32) -> i32 {
    return i32(rnd(x));
}

fn remf(x: f32, m: f32) -> f32 {
    return x - m * floor(x / m);
}

fn div_floor(a: i32, b: i32) -> i32 {
    let q = a / b;
    if (a % b != 0 && a < 0) {
        return q - 1;
    }
    return q;
}

fn pixel_of(p: vec2<f32>) -> u32 {
    let xi = clamp(rndi(p.x), 0, sp.width - 1);
    let yi = clamp(rndi(p.y), 0, sp.height - 1);
    return u32(yi * sp.width + xi);
}

fn mask_has(p: vec2<f32>) -> bool {
    return rule_data[pixel_of(p)] != 0u;
}

// Rules::limits: smallest and largest long side at c (0 = no limit).
fn limits(c: vec2<f32>) -> vec2<f32> {
    if (rp.detail != 0u) {
        let v = bitcast<f32>(rule_data[rp.detail_off + pixel_of(c)]);
        let mx = rp.big * pow(rp.small / rp.big, v);
        return vec2<f32>(0.5 * mx * (1.0 - v), mx);
    }
    return vec2<f32>(rp.min_px, rp.max_px);
}

fn size_factor(long: f32, lim: vec2<f32>) -> f32 {
    if (lim.y > 0.0 && long > lim.y) {
        return lim.y / long;
    }
    if (lim.x > 0.0 && long < lim.x && long > 1e-6) {
        return lim.x / long;
    }
    return 1.0;
}

// Rules::fit.
fn fit(ab: vec2<f32>, circle: bool, lim: vec2<f32>) -> vec2<f32> {
    var r = ab * size_factor(max(ab.x, ab.y), lim);
    if (!circle) {
        let long = max(r.x, r.y);
        let short = max(min(r.x, r.y), 1e-6);
        let ratio = long / short;
        var ns = short;
        if (rp.max_ratio > 0.0 && ratio > rp.max_ratio) {
            ns = long / rp.max_ratio;
        } else if (rp.min_ratio > 0.0 && ratio < rp.min_ratio) {
            ns = long / rp.min_ratio;
        }
        if (r.x >= r.y) {
            r.y = ns;
        } else {
            r.x = ns;
        }
    }
    return r;
}

// The corner points of triangles, curves and polygons.
fn n_points(k: i32) -> i32 {
    if (k == 8) {
        return 4;
    }
    return 3;
}

fn points(s: State) -> array<vec2<f32>, 4> {
    if (s.s2.w == 1) {
        return array<vec2<f32>, 4>(vec2<f32>(s.s0.xy), vec2<f32>(s.s0.zw), vec2<f32>(s.s1.xy), vec2<f32>(0.0));
    }
    return pts_of(s);
}

fn set_points(s: State, p: array<vec2<f32>, 4>) -> State {
    if (s.s2.w == 1) {
        var r = s;
        r.s0 = vec4<i32>(rndi(p[0].x), rndi(p[0].y), rndi(p[1].x), rndi(p[1].y));
        r.s1.x = rndi(p[2].x);
        r.s1.y = rndi(p[2].y);
        return r;
    }
    return set_pts(s, p);
}

// Smallest box around the points: (lo.x, lo.y, hi.x, hi.y).
fn bbox(s: State) -> vec4<f32> {
    let p = points(s);
    var lo = p[0];
    var hi = p[0];
    for (var i = 1; i < n_points(s.s2.w); i++) {
        lo = min(lo, p[i]);
        hi = max(hi, p[i]);
    }
    return vec4<f32>(lo, hi);
}

fn centre(s: State) -> vec2<f32> {
    switch s.s2.w {
        case 2: { return vec2<f32>(f32(s.s0.x + s.s0.z), f32(s.s0.y + s.s0.w)) / 2.0; }
        case 3, 4, 5: { return vec2<f32>(s.s0.xy); }
        case 7: { return vec2<f32>(fb(s.s0.x), fb(s.s0.y)); }
        default: {
            let b = bbox(s);
            return (b.xy + b.zw) / 2.0;
        }
    }
}

fn has_extents(k: i32) -> bool {
    return k == 2 || k == 3 || k == 4 || k == 5 || k == 7;
}

// Full side lengths along the shape's own axes.
fn extents(s: State) -> vec2<f32> {
    switch s.s2.w {
        case 2: { return vec2<f32>(f32(abs(s.s0.z - s.s0.x) + 1), f32(abs(s.s0.w - s.s0.y) + 1)); }
        case 3, 4: { return 2.0 * vec2<f32>(s.s0.zw); }
        case 5: { return vec2<f32>(s.s0.zw); }
        default: { return 2.0 * vec2<f32>(fb(s.s0.z), fb(s.s0.w)); }
    }
}

fn set_extents(s_in: State, ab: vec2<f32>) -> State {
    var s = s_in;
    switch s.s2.w {
        case 2: {
            let lx = max(rndi(ab.x), 1);
            let ly = max(rndi(ab.y), 1);
            let x = rndi(f32(s.s0.x + s.s0.z) / 2.0 - f32(lx - 1) / 2.0);
            let y = rndi(f32(s.s0.y + s.s0.w) / 2.0 - f32(ly - 1) / 2.0);
            s.s0 = vec4<i32>(x, y, x + lx - 1, y + ly - 1);
        }
        case 3, 4: {
            s.s0.z = max(rndi(ab.x / 2.0), 1);
            if (s.s2.w == 4) {
                s.s0.w = s.s0.z;
            } else {
                s.s0.w = max(rndi(ab.y / 2.0), 1);
            }
        }
        case 5: {
            s.s0.z = max(rndi(ab.x), 1);
            s.s0.w = max(rndi(ab.y), 1);
        }
        default: {
            s.s0.z = bf(max(ab.x / 2.0, 1.0));
            s.s0.w = bf(max(ab.y / 2.0, 1.0));
        }
    }
    return s;
}

// Grow or shrink around the centre.
fn scale(s: State, f: f32) -> State {
    if (has_extents(s.s2.w)) {
        return set_extents(s, extents(s) * f);
    }
    let c = centre(s);
    var p = points(s);
    for (var i = 0; i < n_points(s.s2.w); i++) {
        p[i] = c + (p[i] - c) * f;
    }
    return set_points(s, p);
}

fn move_to(s_in: State, to: vec2<f32>) -> State {
    var s = s_in;
    let d = to - centre(s);
    let id = vec2<i32>(rndi(d.x), rndi(d.y));
    switch s.s2.w {
        case 2: { s.s0 += vec4<i32>(id, id); }
        case 3, 4, 5: { s.s0 = vec4<i32>(s.s0.xy + id, s.s0.zw); }
        case 7: {
            s.s0.x = bf(fb(s.s0.x) + d.x);
            s.s0.y = bf(fb(s.s0.y) + d.y);
        }
        default: {
            var dd = d;
            if (s.s2.w == 1) {
                dd = vec2<f32>(id);
            }
            var p = points(s);
            for (var i = 0; i < n_points(s.s2.w); i++) {
                p[i] += dd;
            }
            s = set_points(s, p);
        }
    }
    return s;
}

// The wanted direction of the long side, given the direction now.
fn rule_dir(cur: f32, c: vec2<f32>) -> f32 {
    let to_point = degrees(atan2(rp.py - c.y, rp.px - c.x));
    switch rp.angle {
        case 1u: { return rp.angle_img; }
        case 2u: { return to_point; }
        case 3u: { return to_point + 90.0; }
        default: { return rp.angle_img + rnd((cur - rp.angle_img) / rp.angle_step) * rp.angle_step; }
    }
}

fn apply_angle(s_in: State) -> State {
    var s = s_in;
    if (rp.angle == 0u && rp.angle_step <= 0.0) {
        return s;
    }
    let c = centre(s);
    let free = rp.angle == 0u;
    switch s.s2.w {
        case 5: {
            var t = rule_dir(0.0, c);
            if (free) {
                t = rule_dir(f32(s.s1.x), c);
            } else if (s.s0.z < s.s0.w) {
                t += 90.0;
            }
            s.s1.x = ((rndi(t) % 360) + 360) % 360;
        }
        case 7: {
            var t = rule_dir(0.0, c);
            if (free) {
                t = rule_dir(fb(s.s1.x), c);
            } else if (fb(s.s0.z) < fb(s.s0.w)) {
                t += 90.0;
            }
            s.s1.x = bf(remf(t, 360.0));
        }
        case 6: {
            // Turn the curve so the line from its start to its end has the
            // wanted direction (either way round).
            var p = pts_of(s);
            let cur = degrees(atan2(p[2].y - p[0].y, p[2].x - p[0].x));
            let d = remf(rule_dir(cur, c) - cur + 90.0, 180.0) - 90.0;
            if (d != 0.0) {
                let m = (p[0] + p[2]) / 2.0;
                let sn = sin(radians(d));
                let cs = cos(radians(d));
                for (var i = 0; i < 3; i++) {
                    let u = p[i] - m;
                    p[i] = m + vec2<f32>(u.x * cs - u.y * sn, u.x * sn + u.y * cs);
                }
                s = set_pts(s, p);
            }
        }
        default: {}
    }
    return s;
}

fn snap_axis(lo_in: i32, hi_in: i32, g: i32, size: i32) -> vec2<i32> {
    let lo = min(lo_in, hi_in);
    let hi = max(lo_in, hi_in);
    let last = (size - 1) / g * g;
    let l = clamp(rndi(f32(lo) / f32(g)) * g, 0, last);
    let e = max(rndi(f32(hi + 1) / f32(g)) * g, l + g);
    return vec2<i32>(l, e - 1);
}

fn snap1(v: f32, gf: f32, hi: f32) -> f32 {
    var s = rnd(v / gf) * gf;
    while (s > hi) {
        s -= gf;
    }
    while (s < -PM) {
        s += gf;
    }
    return s;
}

// Shape::snap: rectangles fill whole cells, round shapes sit in the middle
// of a cell, corner points go to grid crossings.
fn snap(s_in: State, g: i32) -> State {
    var s = s_in;
    let gf = f32(g);
    switch s.s2.w {
        case 2: {
            let x = snap_axis(s.s0.x, s.s0.z, g, sp.width);
            let y = snap_axis(s.s0.y, s.s0.w, g, sp.height);
            s.s0 = vec4<i32>(x.x, y.x, x.y, y.y);
        }
        case 3, 4, 5: {
            s.s0.x = div_floor(s.s0.x, g) * g + g / 2;
            s.s0.y = div_floor(s.s0.y, g) * g + g / 2;
        }
        case 7: {
            s.s0.x = bf(floor(fb(s.s0.x) / gf) * gf + gf / 2.0);
            s.s0.y = bf(floor(fb(s.s0.y) / gf) * gf + gf / 2.0);
        }
        default: {
            let wf = f32(sp.width - 1) + PM;
            let hf = f32(sp.height - 1) + PM;
            var p = points(s);
            for (var i = 0; i < n_points(s.s2.w); i++) {
                p[i] = vec2<f32>(snap1(p[i].x, gf, wf), snap1(p[i].y, gf, hf));
            }
            s = set_points(s, p);
        }
    }
    return s;
}

// Shape::tidy: keep every number inside the limits that mutate keeps.
fn tidy(s_in: State) -> State {
    var s = s_in;
    let w1 = sp.width - 1;
    let h1 = sp.height - 1;
    switch s.s2.w {
        case 2: {
            s.s0 = vec4<i32>(clamp(s.s0.x, 0, w1), clamp(s.s0.y, 0, h1), clamp(s.s0.z, 0, w1), clamp(s.s0.w, 0, h1));
        }
        case 3, 4, 5: {
            s.s0 = vec4<i32>(clamp(s.s0.x, 0, w1), clamp(s.s0.y, 0, h1), clamp(s.s0.z, 1, max(w1, 1)), clamp(s.s0.w, 1, max(h1, 1)));
            if (s.s2.w == 4) {
                s.s0.z = min(s.s0.z, s.s0.w);
                s.s0.w = s.s0.z;
            }
        }
        case 7: {
            let w = f32(w1);
            let h = f32(h1);
            s.s0 = vec4<i32>(
                bf(clamp(fb(s.s0.x), 0.0, w)),
                bf(clamp(fb(s.s0.y), 0.0, h)),
                bf(clamp(fb(s.s0.z), 1.0, max(w, 1.0))),
                bf(clamp(fb(s.s0.w), 1.0, max(h, 1.0))),
            );
        }
        default: {
            let hi = vec2<f32>(f32(w1) + PM, f32(h1) + PM);
            var p = points(s);
            for (var i = 0; i < n_points(s.s2.w); i++) {
                p[i] = clamp(p[i], vec2<f32>(-PM), hi);
            }
            s = set_points(s, p);
        }
    }
    return s;
}

// Mask::has_line: points at most 2 pixels apart (64 steps at most).
fn mask_line(a: vec2<f32>, b: vec2<f32>) -> bool {
    let d = b - a;
    let n = clamp(i32(ceil(max(abs(d.x), abs(d.y)) / 2.0)), 1, 64);
    for (var i = 0; i <= n; i++) {
        if (!mask_has(a + d * (f32(i) / f32(n)))) {
            return false;
        }
    }
    return true;
}

fn mask_ellipse(c: vec2<f32>, rx: f32, ry: f32, sn: f32, cs: f32) -> bool {
    let n = 4 * clamp(i32(ceil(max(rx, ry) * 0.8)), 1, 16);
    for (var i = 0; i < n; i++) {
        let t = f32(i) * 6.28318530718 / f32(n);
        let u = rx * cos(t);
        let v = ry * sin(t);
        if (!mask_has(c + vec2<f32>(u * cs - v * sn, u * sn + v * cs))) {
            return false;
        }
    }
    return true;
}

// Shape::inside: the middle and the whole edge are in the allowed area.
fn inside(s: State) -> bool {
    if (!mask_has(centre(s))) {
        return false;
    }
    var p: array<vec2<f32>, 4>;
    var n = 4;
    switch s.s2.w {
        case 2: {
            let a = vec2<f32>(s.s0.xy);
            let b = vec2<f32>(s.s0.zw);
            p = array<vec2<f32>, 4>(a, vec2<f32>(b.x, a.y), b, vec2<f32>(a.x, b.y));
        }
        case 3, 4: {
            return mask_ellipse(vec2<f32>(s.s0.xy), f32(s.s0.z), f32(s.s0.w), 0.0, 1.0);
        }
        case 5: {
            let r = rr_corners(s);
            p = array<vec2<f32>, 4>(vec2<f32>(r[0]), vec2<f32>(r[1]), vec2<f32>(r[2]), vec2<f32>(r[3]));
        }
        case 7: {
            let ang = radians(remf(fb(s.s1.x), 360.0));
            return mask_ellipse(vec2<f32>(fb(s.s0.x), fb(s.s0.y)), fb(s.s0.z), fb(s.s0.w), sin(ang), cos(ang));
        }
        case 6: {
            let q = pts_of(s);
            var last = q[0];
            for (var i = 1; i <= 8; i++) {
                let t = f32(i) / 8.0;
                let next = (1.0 - t) * (1.0 - t) * q[0] + 2.0 * t * (1.0 - t) * q[1] + t * t * q[2];
                if (!mask_line(last, next)) {
                    return false;
                }
                last = next;
            }
            return true;
        }
        default: {
            p = points(s);
            n = n_points(s.s2.w);
        }
    }
    for (var i = 0; i < n; i++) {
        if (!mask_line(p[i], p[(i + 1) % n])) {
            return false;
        }
    }
    return true;
}

fn rule_ok(s: State) -> bool {
    var valid = true;
    if (s.s2.w == 1) {
        valid = triangle_valid(s);
    } else if (s.s2.w == 6) {
        valid = quadratic_valid(pts_of(s));
    }
    return valid && (rp.mask == 0u || inside(s));
}

// Shape::apply: change the shape as little as possible so it follows the rules.
fn apply_rules(s_in: State) -> State {
    var s = s_in;
    let lim = limits(centre(s));
    if (has_extents(s.s2.w)) {
        let e = extents(s);
        let n = fit(e, s.s2.w == 4, lim);
        if (any(n != e)) {
            s = set_extents(s, n);
        }
    } else if (lim.x > 0.0 || lim.y > 0.0) {
        let b = bbox(s);
        let f = size_factor(max(b.z - b.x, b.w - b.y), lim);
        if (f != 1.0) {
            s = scale(s, f);
        }
    }
    s = apply_angle(s);
    if (rp.grid > 0) {
        s = snap(s, rp.grid);
    }
    return tidy(s);
}

// Shape::random_with.
fn random_with() -> State {
    var s = random_shape();
    for (var attempt = 0; attempt < 16; attempt++) {
        if (attempt > 0) {
            s = random_shape();
        }
        if (rp.mask != 0u) {
            let p = i32(rule_data[rp.allowed_off + next_u32() % rp.allowed]);
            s = move_to(s, vec2<f32>(f32(p % sp.width), f32(p / sp.width)));
        }
        s = apply_rules(s);
        if (rp.mask != 0u) {
            // Too big for the area here: try smaller.
            for (var t = 0; t < 4; t++) {
                if (inside(s)) {
                    break;
                }
                s = apply_rules(scale(s, 0.5));
            }
        }
        if (rule_ok(s)) {
            break;
        }
    }
    return s;
}

// Shape::mutate_with: when no allowed change is found in a few tries the
// shape stays as it is.
fn mutate_with(s_in: State) -> State {
    for (var t = 0; t < 8; t++) {
        let s = apply_rules(mutate_shape(s_in));
        if (rule_ok(s)) {
            return s;
        }
    }
    return s_in;
}

// ---- entry points ----

fn flat_id(gid: vec3<u32>) -> u32 {
    return gid.x + gid.y * sp.row;
}

@compute @workgroup_size(64)
fn gen_random(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = flat_id(gid);
    if (i >= sp.chains * sp.random) {
        return;
    }
    seed_rng(1u, i, 0u, 0u);
    var s: State;
    if (rp.on != 0u) {
        s = random_with();
    } else {
        s = random_shape();
    }
    states[i] = s;
    cands[i] = record(s);
}

@compute @workgroup_size(64)
fn pick_random(@builtin(global_invocation_id) gid: vec3<u32>) {
    let c = flat_id(gid);
    if (c >= sp.chains) {
        return;
    }
    let base = c * sp.random;
    var bi = 0u;
    var be = energy_of(results[base]);
    for (var i = 1u; i < sp.random; i++) {
        let e = energy_of(results[base + i]);
        if (less(e, be)) {
            be = e;
            bi = i;
        }
    }
    chains[c] = Chain(states[base + bi], be.x, u32(be.y), 0u, 0u);
}

@compute @workgroup_size(64)
fn mutate(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = flat_id(gid);
    if (i >= sp.chains * sp.k) {
        return;
    }
    let c = i / sp.k;
    let ch = chains[c];
    if (ch.age >= sp.max_age) {
        cands[i] = empty_cand();
        return;
    }
    seed_rng(2u, c, ch.rounds, i - c * sp.k);
    let s = do_move(ch.st);
    states[i] = s;
    cands[i] = record(s);
}

@compute @workgroup_size(64)
fn select_best(@builtin(global_invocation_id) gid: vec3<u32>) {
    let c = flat_id(gid);
    if (c >= sp.chains) {
        return;
    }
    var ch = chains[c];
    if (ch.age >= sp.max_age) {
        return;
    }
    let base = c * sp.k;
    var bi = 0u;
    var be = energy_of(results[base]);
    for (var i = 1u; i < sp.k; i++) {
        let e = energy_of(results[base + i]);
        if (less(e, be)) {
            be = e;
            bi = i;
        }
    }
    if (less(be, vec2<i32>(ch.e_hi, i32(ch.e_lo)))) {
        ch.st = states[base + bi];
        ch.e_hi = be.x;
        ch.e_lo = u32(be.y);
        ch.age = 0u;
    } else {
        ch.age += sp.k;
    }
    ch.rounds += 1u;
    chains[c] = ch;
}
