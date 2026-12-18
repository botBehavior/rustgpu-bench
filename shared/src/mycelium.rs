//! Mycelium — adaptive fungal ecosystem (T1: organism foundation).
//!
//! Hyphal TIPS grow a PERMANENT branching network. Each tip senses the nutrient
//! field ahead (chemotropism), steers up-gradient, advances, lays down permanent
//! `biomass`, forages (depletes nutrient), occasionally branches, and fuses
//! (anastomoses) when it runs into an established cord — bounding the population
//! and closing loops. T2 (this file) adds the resource-transport solver: a
//! biomass-weighted relaxation that ships sugar through the network, making tip
//! growth resource-limited. T3 adds the flux feedback that thickens cords. See
//! MYCELIA.md.
//!
//! Pure, CPU-testable, SPIR-V-subset clean (u32/f32, bounded, no recursion). Field
//! writes (biomass deposit, nutrient forage, tip append) are owned by the caller
//! so the math stays a pure function.

#[cfg(target_arch = "spirv")]
use spirv_std::num_traits::Float;

use crate::rng;

const TAU: f32 = 2.0 * core::f32::consts::PI;

/// A hyphal tip. 6×f32 = 24 bytes, `repr(C)`. `alive`/`colony`/`age` are f32 to
/// keep the struct all-f32 (one layout everywhere); cast on use.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Tip {
    pub x: f32,
    pub y: f32,
    pub heading: f32,
    pub colony: f32,
    pub alive: f32,
    pub age: f32,
}

impl Tip {
    pub const DEAD: Tip = Tip { x: 0.0, y: 0.0, heading: 0.0, colony: 0.0, alive: 0.0, age: 0.0 };
}

/// What one growth step produces; the caller applies the field writes (so the
/// math stays pure). Resource economy is applied at `home`; new biomass at `cell`.
pub struct Step {
    pub tip: Tip,            // the advanced (or stalled) tip; alive=0 if it anastomosed
    pub cell: u32,           // new cell — deposit biomass here when `advanced == 1`
    pub home: u32,           // current cell — subtract `forage`, add `resource_delta` here
    pub advanced: u32,       // 1 = grew/moved; 0 = resource-starved stall (held position)
    pub branched: u32,       // 1 if a child tip was spawned
    pub child: Tip,          // the child (only meaningful when branched == 1)
    pub forage: f32,         // nutrient absorbed at `home` (subtract from nutrient)
    pub resource_delta: f32, // resource change at `home` (income − cost); keeps R ≥ 0
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Params {
    pub width: u32,
    pub height: u32,
    pub n_tips: u32, // length of the tip array (max population)
    pub frame: u32,
    pub move_len: f32,
    pub sensor_angle: f32,
    pub sensor_dist: f32,
    pub turn: f32,
    pub deposit: f32,            // biomass laid per step
    pub forage_rate: f32,        // nutrient consumed per step at a cell
    pub branch_prob: f32,        // per-step branch probability
    pub branch_angle: f32,       // child heading offset
    pub min_branch_age: f32,     // steps before a tip may branch
    pub anastomosis_thresh: f32, // biomass-ahead that triggers fusion
    pub alpha: f32,              // transport relaxation rate (stable for alpha <= 0.25)
    pub k_half: f32,             // biomass at half conductivity (saturating k)
    pub growth_cost: f32,        // resource consumed to extend one step
    pub forage_income: f32,      // resource produced per unit nutrient foraged
    pub adapt_rate: f32,         // biomass gained per unit flux (cord reinforcement)
    pub atrophy: f32,            // biomass decayed per step (prunes unused hyphae)
    pub rival_avoid: f32,        // T5: repulsion from rival-colony biomass when steering
    pub clash_thresh: f32,       // T5: rival biomass ahead that stops a tip (forms a zone line)
    pub mouse_x: f32,            // interactive nutrient drop (GPU layer): disk centre x
    pub mouse_y: f32,            // disk centre y
    pub mouse_r: f32,            // disk radius (<= 0 => no drop this frame)
    pub mouse_food: f32,         // nutrient added at the disk centre
    pub exposure: f32,           // render gain
    pub seed_tips: u32,          // initial live tips (germinating spore)
}

impl Params {
    pub fn default_for(width: u32, height: u32, n_tips: u32) -> Self {
        Params {
            width,
            height,
            n_tips,
            frame: 0,
            move_len: 1.0,
            sensor_angle: 0.5,
            sensor_dist: 6.0,
            turn: 0.35,
            deposit: 1.0,
            forage_rate: 0.2,
            branch_prob: 0.03,
            branch_angle: 0.6,
            min_branch_age: 6.0,
            anastomosis_thresh: 6.0,
            alpha: 0.2,
            k_half: 2.0,
            growth_cost: 0.5,
            forage_income: 1.0,
            adapt_rate: 0.08,
            atrophy: 0.03,
            rival_avoid: 1.0,
            clash_thresh: 2.0,
            mouse_x: -1.0,
            mouse_y: -1.0,
            mouse_r: 0.0,
            mouse_food: 0.0,
            exposure: 1.0,
            seed_tips: 12,
        }
    }
    #[inline]
    pub fn cells(&self) -> u32 {
        self.width * self.height
    }
}

fn wrap(v: f32, max: f32) -> f32 {
    if v < 0.0 {
        v + max
    } else if v >= max {
        v - max
    } else {
        v
    }
}

/// Cell index for a (wrapped) position.
pub fn index(x: f32, y: f32, p: &Params) -> u32 {
    let xi = (wrap(x, p.width as f32)) as u32 % p.width;
    let yi = (wrap(y, p.height as f32)) as u32 % p.height;
    yi * p.width + xi
}

/// Inoculate tip `i`: a germinating spore at center sends hyphae out radially.
/// First `seed` tips alive; the rest start dead and are filled by branching.
pub fn spawn_tip(i: u32, seed: u32, p: &Params) -> Tip {
    if i >= seed {
        return Tip::DEAD;
    }
    let h = (i as f32 / seed as f32) * TAU;
    Tip {
        x: p.width as f32 * 0.5,
        y: p.height as f32 * 0.5,
        heading: h,
        colony: 0.0,
        alive: 1.0,
        age: 0.0,
    }
}

/// Inoculate tip `i` at a random position with a random heading — a colonised
/// substrate, vs `spawn_tip`'s single central spore. First `seed_tips` alive.
/// Deterministic from `i` so CPU and GPU agree. Used by the interactive page,
/// where dense scatter gives a living network without dynamic branching (which
/// MYCELIA.md assigns to T6's atomic spawn).
pub fn spawn_scatter(i: u32, p: &Params) -> Tip {
    if i >= p.seed_tips {
        return Tip::DEAD;
    }
    let mut s = rng::seed(i, 0xA1, 0x5EED);
    let x = rng::next_f32(&mut s) * p.width as f32;
    let y = rng::next_f32(&mut s) * p.height as f32;
    let heading = rng::next_f32(&mut s) * TAU;
    Tip {
        x,
        y,
        heading,
        colony: 0.0,
        alive: 1.0,
        age: 0.0,
    }
}

/// Combined steering signal at one sensor (`off` radians from the heading):
/// nutrient, minus a penalty for rival-colony biomass.
///
/// This was a closure inside `grow_tip`. It is a free function because rust-gpu
/// lowers a capturing closure to a struct of Function-storage pointers, which
/// logical-addressing SPIR-V forbids (rust-gpu#110): the by-reference form fails to
/// build, and the `move` form builds but is rejected by SPIRV-Tools 2026.4 `spirv-val`.
#[inline]
fn sense(tip: &Tip, off: f32, my_sign: f32, nutrient: &[f32], biomass: &[f32], p: &Params) -> f32 {
    let a = tip.heading + off;
    let i = index(tip.x + a.cos() * p.sensor_dist, tip.y + a.sin() * p.sensor_dist, p) as usize;
    let b = biomass[i];
    let rival = if b * my_sign < 0.0 { -b * my_sign } else { 0.0 };
    nutrient[i] - p.rival_avoid * rival
}

/// One growth step for one (live) tip. Chemotropic steer toward nutrient, forage,
/// then — if the network can supply the build cost — advance, deposit, and decide
/// branch/anastomosis. Growth is **resource-limited**: a tip extends only when its
/// home cell holds enough transported resource (or it forages enough fresh sugar)
/// to pay `growth_cost`; otherwise it stalls and waits for the network to feed it.
/// Pure — caller applies the field writes named in `Step`.
pub fn grow_tip(
    tip: &Tip,
    nutrient: &[f32],
    biomass: &[f32],
    resource: &[f32],
    p: &Params,
    tip_id: u32,
) -> Step {
    let home = index(tip.x, tip.y, p);

    // T5: biomass sign encodes colony (+ = colony 0, − = colony 1). A tip is
    // attracted to nutrient and repelled by rival (opposite-sign) biomass — one
    // combined signal. Single-colony fields have no rivals, so this reduces to
    // plain nutrient chemotropism.
    let my_sign = if tip.colony < 0.5 { 1.0 } else { -1.0 };
    // steer toward the strongest combined signal ahead (Jones rule)
    let l = sense(tip, p.sensor_angle, my_sign, nutrient, biomass, p);
    let c = sense(tip, 0.0, my_sign, nutrient, biomass, p);
    let r = sense(tip, -p.sensor_angle, my_sign, nutrient, biomass, p);
    let mut h = tip.heading;
    if c > l && c > r {
        // strongest ahead: hold
    } else if c < l && c < r {
        let mut s = rng::seed(tip_id, p.frame, 0x4F19);
        if rng::next_u32(&mut s) & 1 == 0 {
            h += p.turn;
        } else {
            h -= p.turn;
        }
    } else if l > r {
        h += p.turn;
    } else if r > l {
        h -= p.turn;
    }

    // forage at home: absorb nutrient -> resource (the network's income this step)
    let forage = nutrient[home as usize].min(p.forage_rate).max(0.0);
    let gain = forage * p.forage_income;

    // resource-limited growth gate: transported resource here plus fresh foraging
    // must cover the build cost. Tips sitting on food grow freely; tips at the
    // barren frontier grow only as fast as the network ships sugar to them.
    let supply = resource[home as usize] + gain;
    if tip.alive <= 0.0 || supply < p.growth_cost {
        // stall: still turn to face the gradient and forage, but hold position.
        let waited = Tip { heading: h, age: tip.age + 1.0, ..*tip };
        return Step {
            tip: waited,
            cell: home,
            home,
            advanced: 0,
            branched: 0,
            child: Tip::DEAD,
            forage,
            resource_delta: gain, // income only; no build cost paid
        };
    }

    // advance
    let nx = wrap(tip.x + h.cos() * p.move_len, p.width as f32);
    let ny = wrap(tip.y + h.sin() * p.move_len, p.height as f32);
    let cell = index(nx, ny, p);

    // T5 clash: growing head-on into a rival colony — stop at the boundary and
    // deposit nothing. The gap left between the two colonies is the zone line.
    let cb = biomass[cell as usize];
    let cell_rival = if cb * my_sign < 0.0 { -cb * my_sign } else { 0.0 };
    if cell_rival > p.clash_thresh {
        let dead = Tip { heading: h, alive: 0.0, age: tip.age + 1.0, ..*tip };
        return Step {
            tip: dead,
            cell: home,
            home,
            advanced: 0,
            branched: 0,
            child: Tip::DEAD,
            forage,
            resource_delta: gain,
        };
    }

    // anastomosis: grew into our OWN established cord — fuse (deposit, then die)
    let cell_own = if cb * my_sign > 0.0 { cb * my_sign } else { 0.0 };
    let mut alive = 1.0;
    if tip.age > p.min_branch_age && cell_own > p.anastomosis_thresh {
        alive = 0.0;
    }

    let advanced = Tip {
        x: nx,
        y: ny,
        heading: h,
        colony: tip.colony,
        alive,
        age: tip.age + 1.0,
    };

    // branch: deterministic from (tip_id, frame); a child peels off at an angle
    let mut branched = 0u32;
    let mut child = Tip::DEAD;
    if alive > 0.0 && tip.age > p.min_branch_age {
        let mut s = rng::seed(tip_id, p.frame, 0xB3A7);
        if rng::next_f32(&mut s) < p.branch_prob {
            branched = 1;
            let side = if rng::next_u32(&mut s) & 1 == 0 { 1.0 } else { -1.0 };
            child = Tip {
                x: nx,
                y: ny,
                heading: h + side * p.branch_angle,
                colony: tip.colony,
                alive: 1.0,
                age: 0.0,
            };
        }
    }

    Step {
        tip: advanced,
        cell,
        home,
        advanced: 1,
        branched,
        child,
        forage,
        resource_delta: gain - p.growth_cost, // income minus build cost; R stays ≥ 0
    }
}

/// Resource flow through one cell after a transport iteration.
pub struct Flow {
    pub resource: f32, // R'[i] after one Jacobi relaxation
    pub flux: f32,     // |throughput| through this cell this iter (drives T3 adaptation)
}

/// Saturating conductivity between two biomass densities: ~0 in open space,
/// →1 along thick cords. Saturating (rather than raw `min(B_i,B_j)`) keeps the
/// solver stable (α ≤ ¼) no matter how thick cords grow in T3, and is itself
/// biological (saturating uptake). Symmetric in `|B|`, the property that makes
/// the relaxation mass-conserving.
///
/// T5: biomass **sign encodes colony** (+ = colony 0, − = colony 1). Resource
/// conducts only between same-sign hyphae, so rival cells never exchange and the
/// two colonies stay metabolically separate — a boundary forms for free. Empty
/// cells (0) conduct nothing. A single-colony field is all one sign, so this
/// reduces exactly to the plain saturating min.
#[inline]
pub fn conductivity(bi: f32, bj: f32, k_half: f32) -> f32 {
    if bi == 0.0 || bj == 0.0 || (bi > 0.0) != (bj > 0.0) {
        return 0.0;
    }
    let m = bi.abs().min(bj.abs());
    m / (m + k_half)
}

/// One Jacobi relaxation of the transport solver at cell (x, y): resource diffuses
/// along biomass and we accumulate throughput magnitude. Toroidal 4-neighbour, to
/// match `index()`'s wrap. Because conductivity is symmetric the sweep is
/// **mass-conserving** (no source/sink), and for α ≤ ¼ it obeys the maximum
/// principle, so resource stays in `[0, max]` with no clamp. Run K of these per
/// frame (caller ping-pongs the resource buffer) so sugar propagates several cells.
pub fn transport_at(x: u32, y: u32, resource: &[f32], biomass: &[f32], p: &Params) -> Flow {
    let w = p.width;
    let h = p.height;
    let i = (y * w + x) as usize;
    let ri = resource[i];
    let bi = biomass[i];

    let xm = if x == 0 { w - 1 } else { x - 1 };
    let xp = if x + 1 == w { 0 } else { x + 1 };
    let ym = if y == 0 { h - 1 } else { y - 1 };
    let yp = if y + 1 == h { 0 } else { y + 1 };
    let nbr = [
        (ym * w + x) as usize,
        (yp * w + x) as usize,
        (y * w + xm) as usize,
        (y * w + xp) as usize,
    ];

    let mut dr = 0.0f32;
    let mut flux = 0.0f32;
    let mut n = 0;
    while n < 4 {
        let j = nbr[n];
        let k = conductivity(bi, biomass[j], p.k_half);
        let diff = resource[j] - ri;
        dr += k * diff;
        flux += k * diff.abs();
        n += 1;
    }
    Flow { resource: ri + p.alpha * dr, flux }
}

/// T3 adaptation — the feedback that makes the network *intelligent*. Biomass
/// thickens where resource throughput (accumulated `flux`) is high and atrophies
/// everywhere slowly: `B' = max(0, B + adapt_rate·F − atrophy·B)`. High-traffic
/// routes reinforce into cords; unused exploratory hyphae fade and prune. This is
/// the Tero et al. (*Science* 2010) rule, in field form — it is what lets the
/// network discover efficient supply routes (see the shortest-path proof test).
#[inline]
pub fn adapt_at(biomass: f32, flux: f32, p: &Params) -> f32 {
    let b = biomass + p.adapt_rate * flux - p.atrophy * biomass;
    if b > 0.0 {
        b
    } else {
        0.0
    }
}

/// Render math (tested Rust): biomass -> bioluminescent foxfire glow, sugar
/// flowing through the cords (`resource`) -> a brighter, cooler shimmer gated by
/// biomass, remaining nutrient -> faint warm substrate. Dark where nothing lives.
pub fn shade(biomass: f32, nutrient: f32, resource: f32, exposure: f32) -> glam::Vec3 {
    use glam::vec3;
    // substrate stays nearly black so the living network reads on darkness — only
    // rich food hints a faint warmth, ambient barely registers
    let sub = vec3(0.018, 0.012, 0.006) * (1.0 - (-(nutrient * 0.6).max(0.0)).exp());
    let g = 1.0 - (-(biomass * exposure).max(0.0)).exp();
    // cyan-green glow with a brighter, whiter core where biomass is thick
    let glow = vec3(0.20, 1.0, 0.70) * g + vec3(0.5, 0.95, 1.0) * (g * g) * 0.6;
    // resource shimmer: translocating sugar pulses cooler/brighter, but only along
    // lit hyphae (gated by g), so open space never shimmers
    let flow = 1.0 - (-(resource * 0.5).max(0.0)).exp();
    let shimmer = vec3(0.4, 0.9, 1.0) * (flow * g) * 0.8;
    let lin = sub + glow + shimmer;
    let tm = |v: f32| {
        let m = v / (1.0 + v);
        m.max(0.0).powf(0.4545)
    };
    vec3(tm(lin.x), tm(lin.y), tm(lin.z))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> Params {
        Params::default_for(64, 48, 256)
    }

    #[test]
    fn spawn_radial_then_dead() {
        let p = params();
        let seed = 8;
        let cx = p.width as f32 * 0.5;
        let cy = p.height as f32 * 0.5;
        for i in 0..seed {
            let t = spawn_tip(i, seed, &p);
            assert_eq!(t, spawn_tip(i, seed, &p));
            assert!(t.alive > 0.0);
            assert_eq!((t.x, t.y), (cx, cy));
        }
        // distinct headings, and the rest of the array is dead
        assert_ne!(spawn_tip(0, seed, &p).heading, spawn_tip(1, seed, &p).heading);
        assert_eq!(spawn_tip(seed, seed, &p).alive, 0.0);
    }

    /// Resource everywhere so growth isn't gated — for testing the T1 behaviours.
    fn flush(p: &Params) -> Vec<f32> {
        vec![10.0f32; p.cells() as usize]
    }

    #[test]
    fn steers_toward_nutrient() {
        let p = params();
        let resource = flush(&p);
        let nutrient_zero = vec![0.0f32; p.cells() as usize];
        let mut nutrient = vec![0.0f32; p.cells() as usize];
        let biomass = vec![0.0f32; p.cells() as usize];
        let tip = Tip { x: 32.0, y: 24.0, heading: 0.0, colony: 0.0, alive: 1.0, age: 0.0 };
        // pile nutrient at the LEFT sensor location
        let sx = tip.x + (tip.heading + p.sensor_angle).cos() * p.sensor_dist;
        let sy = tip.y + (tip.heading + p.sensor_angle).sin() * p.sensor_dist;
        nutrient[index(sx, sy, &p) as usize] = 5.0;
        let step = grow_tip(&tip, &nutrient, &biomass, &resource, &p, 0);
        assert!(step.tip.heading > tip.heading, "should turn toward food");
        // with no nutrient anywhere, it holds course
        let flat = grow_tip(&tip, &nutrient_zero, &biomass, &resource, &p, 0);
        assert_eq!(flat.tip.heading, tip.heading);
    }

    #[test]
    fn advances_and_deposits_at_new_cell() {
        let p = params();
        let resource = flush(&p);
        let nutrient = vec![0.0f32; p.cells() as usize];
        let biomass = vec![0.0f32; p.cells() as usize];
        let tip = Tip { x: 10.0, y: 10.0, heading: 0.0, colony: 0.0, alive: 1.0, age: 1.0 };
        let step = grow_tip(&tip, &nutrient, &biomass, &resource, &p, 0);
        assert_eq!(step.advanced, 1);
        assert!((step.tip.x - 11.0).abs() < 1e-4, "moved +x by move_len");
        assert_eq!(step.cell, index(step.tip.x, step.tip.y, &p));
        assert_eq!(step.home, index(10.0, 10.0, &p));
        assert_eq!(step.tip.age, 2.0);
    }

    #[test]
    fn branches_when_forced() {
        let mut p = params();
        p.branch_prob = 1.0; // force a branch
        let resource = flush(&p);
        let nutrient = vec![0.0f32; p.cells() as usize];
        let biomass = vec![0.0f32; p.cells() as usize];
        let tip = Tip { x: 20.0, y: 20.0, heading: 0.7, colony: 0.0, alive: 1.0, age: 10.0 };
        let step = grow_tip(&tip, &nutrient, &biomass, &resource, &p, 7);
        assert_eq!(step.branched, 1);
        assert!(step.child.alive > 0.0 && step.child.age == 0.0);
        assert!((step.child.heading - step.tip.heading).abs() > 1e-3, "child peels off at an angle");
        // a freshly-spawned tip (age 0) below min_branch_age does NOT branch
        let young = Tip { age: 0.0, ..tip };
        assert_eq!(grow_tip(&young, &nutrient, &biomass, &resource, &p, 7).branched, 0);
    }

    #[test]
    fn anastomoses_into_established_cord() {
        let p = params();
        let resource = flush(&p);
        let nutrient = vec![0.0f32; p.cells() as usize];
        let mut biomass = vec![0.0f32; p.cells() as usize];
        let tip = Tip { x: 30.0, y: 30.0, heading: 0.0, colony: 0.0, alive: 1.0, age: 20.0 };
        // lay a thick cord at the cell the tip will step into
        let nx = wrap(tip.x + p.move_len, p.width as f32);
        biomass[index(nx, tip.y, &p) as usize] = p.anastomosis_thresh + 1.0;
        let step = grow_tip(&tip, &nutrient, &biomass, &resource, &p, 0);
        assert_eq!(step.tip.alive, 0.0, "tip fuses into the network and stops");
    }

    // ---- T2: the transport solver ------------------------------------------

    #[test]
    fn transport_conserves_resource_with_no_source_or_sink() {
        let p = Params::default_for(8, 8, 0);
        let n = p.cells() as usize;
        let mut biomass = vec![0.0f32; n];
        let mut resource = vec![0.0f32; n];
        for y in 2..6 {
            for x in 2..6 {
                biomass[(y * 8 + x) as usize] = 3.0;
            }
        }
        resource[3 * 8 + 3] = 10.0;
        resource[4 * 8 + 4] = 4.0;
        let before: f32 = resource.iter().sum();
        let max_before = resource.iter().cloned().fold(0.0f32, f32::max);

        // one Jacobi sweep (read old, write new)
        let mut next = resource.clone();
        for y in 0..8 {
            for x in 0..8 {
                next[(y * 8 + x) as usize] = transport_at(x, y, &resource, &biomass, &p).resource;
            }
        }
        let after: f32 = next.iter().sum();
        assert!((after - before).abs() < 1e-3, "resource conserved: {before} -> {after}");
        // maximum principle (α ≤ ¼): nothing goes negative or above the prior max
        for &v in &next {
            assert!(v >= -1e-6 && v <= max_before + 1e-6, "out of bounds: {v}");
        }
    }

    #[test]
    fn resource_flows_along_biomass_not_through_gaps() {
        let p = Params::default_for(16, 3, 0);
        let mut biomass = vec![0.0f32; p.cells() as usize];
        let mut resource = vec![0.0f32; p.cells() as usize];
        // a horizontal cord on row 1, x = 1..=8; source pumped in at the near end
        let row = 1u32;
        for x in 1..=8 {
            biomass[(row * 16 + x) as usize] = 5.0;
        }
        let src = (row * 16 + 1) as usize;
        let sink = (row * 16 + 8) as usize;
        resource[src] = 20.0;
        // an isolated high-R cell with NO biomass must not bleed out
        let island = (row * 16 + 13) as usize;
        resource[island] = 20.0;

        for _ in 0..200 {
            let mut next = resource.clone();
            for y in 0..p.height {
                for x in 0..p.width {
                    next[(y * p.width + x) as usize] =
                        transport_at(x, y, &resource, &biomass, &p).resource;
                }
            }
            resource = next;
        }
        assert!(resource[sink] > 0.5, "resource reached the far end of the cord: {}", resource[sink]);
        assert!(resource[src] < 20.0, "source drained as it fed the cord: {}", resource[src]);
        assert!(
            (resource[island] - 20.0).abs() < 1e-3,
            "an isolated cell with no biomass cannot transport: {}",
            resource[island]
        );
    }

    #[test]
    fn no_biomass_means_frozen_resource() {
        let p = Params::default_for(8, 8, 0);
        let biomass = vec![0.0f32; p.cells() as usize];
        let mut resource = vec![0.0f32; p.cells() as usize];
        resource[2 * 8 + 4] = 7.0;
        let f = transport_at(4, 2, &resource, &biomass, &p);
        assert_eq!(f.resource, 7.0, "no conductivity => resource cannot move");
        assert_eq!(f.flux, 0.0);
    }

    #[test]
    fn flux_tracks_gradient_along_cord() {
        let p = Params::default_for(8, 8, 0);
        let mut biomass = vec![0.0f32; p.cells() as usize];
        for x in 0..8 {
            biomass[(3 * 8 + x) as usize] = 5.0; // a cord across row 3
        }
        // uniform resource on the cord => no gradient => zero flux
        let mut uni = vec![0.0f32; p.cells() as usize];
        for x in 0..8 {
            uni[(3 * 8 + x) as usize] = 4.0;
        }
        assert_eq!(transport_at(4, 3, &uni, &biomass, &p).flux, 0.0);
        // a gradient along the cord => positive flux
        let mut grad = vec![0.0f32; p.cells() as usize];
        for x in 0..8 {
            grad[(3 * 8 + x) as usize] = x as f32;
        }
        assert!(transport_at(4, 3, &grad, &biomass, &p).flux > 0.0);
    }

    #[test]
    fn growth_is_resource_limited() {
        let p = params();
        let n = p.cells() as usize;
        let nutrient = vec![0.0f32; n];
        let biomass = vec![0.0f32; n];
        let tip = Tip { x: 20.0, y: 20.0, heading: 0.0, colony: 0.0, alive: 1.0, age: 3.0 };

        // barren + no resource => stall: no advance, position held, no branch
        let dry = vec![0.0f32; n];
        let s = grow_tip(&tip, &nutrient, &biomass, &dry, &p, 0);
        assert_eq!(s.advanced, 0, "a starved tip stalls");
        assert_eq!((s.tip.x, s.tip.y), (tip.x, tip.y), "stalled tip holds position");
        assert_eq!(s.branched, 0);
        assert_eq!(s.resource_delta, 0.0, "nothing to forage, nothing spent");

        // transported resource at home => advances and pays exactly growth_cost
        let mut rich = vec![0.0f32; n];
        rich[index(tip.x, tip.y, &p) as usize] = 10.0;
        let g = grow_tip(&tip, &nutrient, &biomass, &rich, &p, 0);
        assert_eq!(g.advanced, 1, "transported resource lets it grow");
        assert!((g.resource_delta + p.growth_cost).abs() < 1e-6, "paid growth_cost, no forage income");
    }

    #[test]
    fn foraging_on_food_funds_growth_and_depletes_nutrient() {
        let mut p = params();
        p.forage_income = 5.0; // rich food
        p.growth_cost = 0.5;
        let n = p.cells() as usize;
        let dry = vec![0.0f32; n];
        let biomass = vec![0.0f32; n];
        let mut nutrient = vec![0.0f32; n];
        let tip = Tip { x: 20.0, y: 20.0, heading: 0.0, colony: 0.0, alive: 1.0, age: 3.0 };
        let home = index(tip.x, tip.y, &p) as usize;
        nutrient[home] = 1.0; // food right here, zero transported resource

        let s = grow_tip(&tip, &nutrient, &biomass, &dry, &p, 0);
        assert_eq!(s.advanced, 1, "a tip on food makes its own sugar and grows");
        assert_eq!(s.home, home as u32);
        assert!(s.forage > 0.0 && s.forage <= p.forage_rate, "consumed nutrient at home");
        // resource_delta == forage*income − growth_cost, and a rich find leaves surplus
        let expected = s.forage * p.forage_income - p.growth_cost;
        assert!((s.resource_delta - expected).abs() < 1e-5);
        assert!(s.resource_delta > 0.0, "rich food leaves surplus resource to transport");
    }

    // ---- T3: adaptive feedback + the shortest-path proof -------------------

    #[test]
    fn adaptation_thickens_on_flux_and_atrophies_without() {
        let mut p = params();
        p.adapt_rate = 0.1;
        p.atrophy = 0.05;
        // flux present: biomass grows
        assert!(adapt_at(1.0, 4.0, &p) > 1.0, "throughput thickens the cord");
        // no flux: biomass decays toward zero, but never below it
        let mut b = 1.0;
        for _ in 0..1000 {
            b = adapt_at(b, 0.0, &p);
        }
        assert!(b >= 0.0 && b < 1e-3, "an unused hypha prunes away: {b}");
        assert_eq!(adapt_at(0.0, 0.0, &p), 0.0);
    }

    #[test]
    fn adaptive_network_chooses_the_shorter_route() {
        // THE citable result (Tero et al., Science 2010, in field form): given two
        // routes between a source and a sink, transport + adaptation reinforces the
        // SHORT route and prunes the long one — the network "computes" the efficient
        // path. Pure transport + adaptation, no tips (grow-free).
        let mut p = Params::default_for(28, 28, 0);
        p.alpha = 0.2;
        p.k_half = 2.0;
        p.adapt_rate = 0.08;
        p.atrophy = 0.03;
        let w = p.width as usize;
        let n = p.cells() as usize;
        let at = |x: usize, y: usize| y * w + x;

        let mut biomass = vec![0.0f32; n];
        let b0 = 1.0f32; // EQUAL seed on both routes — a fair race

        let sx = 4usize;
        let tx = 22usize;
        let my = 14usize; // source/sink mid-line
        let uy = 4usize; // the long route's detour height

        // route A (short): straight line y = my, x = sx..=tx        (length 18)
        let mut route_a = vec![];
        for x in sx..=tx {
            route_a.push(at(x, my));
        }
        // route B (long): up the left side, across the top, down the right (length ~38)
        let mut route_b = vec![];
        for y in (uy..=my).rev() {
            route_b.push(at(sx, y));
        }
        for x in sx..=tx {
            route_b.push(at(x, uy));
        }
        for y in uy..=my {
            route_b.push(at(tx, y));
        }
        for &c in route_a.iter().chain(route_b.iter()) {
            biomass[c] = b0;
        }

        let s = at(sx, my);
        let t = at(tx, my);

        // co-evolve the persistent resource field with the network
        let mut resource = vec![0.0f32; n];
        let k_iters = 8;
        for _ in 0..120 {
            let mut flux = vec![0.0f32; n];
            for _ in 0..k_iters {
                resource[s] = 10.0; // pinned source (Dirichlet high)
                resource[t] = 0.0; // pinned sink  (Dirichlet low)
                let mut next = resource.clone();
                for y in 0..p.height {
                    for x in 0..p.width {
                        let f = transport_at(x, y, &resource, &biomass, &p);
                        let i = (y * p.width + x) as usize;
                        next[i] = f.resource;
                        flux[i] += f.flux;
                    }
                }
                resource = next;
            }
            for i in 0..n {
                biomass[i] = adapt_at(biomass[i], flux[i], &p);
            }
        }

        // compare interior biomass (exclude the shared S/T junctions)
        let mean = |route: &[usize]| {
            let mut sum = 0.0;
            let mut cnt = 0.0;
            for &c in route {
                if c != s && c != t {
                    sum += biomass[c];
                    cnt += 1.0;
                }
            }
            sum / cnt
        };
        let a = mean(&route_a);
        let b = mean(&route_b);
        // Measured: short ≈ 20.3, long ≈ 8.1 (ratio ≈ 0.40) — a decisive, not marginal, win.
        assert!(a > b, "short route wins: short={a:.3} long={b:.3}");
        assert!(a > b0, "the chosen route reinforced above its seed: {a:.3} vs {b0}");
        assert!(b < a * 0.6, "the long route atrophied relative to the short: short={a:.3} long={b:.3}");
    }

    #[test]
    fn equal_length_routes_do_not_separate() {
        // CONTROL for the shortest-path proof: with two routes of EQUAL length the
        // network must NOT pick a winner. If it did, the "it chooses the short path"
        // result would be an iteration-order artifact, not real path optimization.
        // Identical solver to the proof test; only the geometry (symmetric detours)
        // differs. Same lesson that caught the NVIDIA false-positive: prove the
        // mechanism, don't trust a single green assertion.
        let mut p = Params::default_for(28, 28, 0);
        p.alpha = 0.2;
        p.k_half = 2.0;
        p.adapt_rate = 0.08;
        p.atrophy = 0.03;
        let w = p.width as usize;
        let n = p.cells() as usize;
        let at = |x: usize, y: usize| y * w + x;

        let mut biomass = vec![0.0f32; n];
        let b0 = 1.0f32;
        let sx = 4usize;
        let tx = 22usize;
        let my = 14usize;
        let uy = 4usize; // top detour
        let dy = 24usize; // bottom detour — mirror image, EQUAL length

        // route U: up over the top and down
        let mut route_u = vec![];
        for y in (uy..=my).rev() {
            route_u.push(at(sx, y));
        }
        for x in sx..=tx {
            route_u.push(at(x, uy));
        }
        for y in uy..=my {
            route_u.push(at(tx, y));
        }
        // route D: down under the bottom and up
        let mut route_d = vec![];
        for y in my..=dy {
            route_d.push(at(sx, y));
        }
        for x in sx..=tx {
            route_d.push(at(x, dy));
        }
        for y in (my..=dy).rev() {
            route_d.push(at(tx, y));
        }
        for &c in route_u.iter().chain(route_d.iter()) {
            biomass[c] = b0;
        }

        let s = at(sx, my);
        let t = at(tx, my);
        let mut resource = vec![0.0f32; n];
        for _ in 0..120 {
            let mut flux = vec![0.0f32; n];
            for _ in 0..8 {
                resource[s] = 10.0;
                resource[t] = 0.0;
                let mut next = resource.clone();
                for y in 0..p.height {
                    for x in 0..p.width {
                        let f = transport_at(x, y, &resource, &biomass, &p);
                        let i = (y * p.width + x) as usize;
                        next[i] = f.resource;
                        flux[i] += f.flux;
                    }
                }
                resource = next;
            }
            for i in 0..n {
                biomass[i] = adapt_at(biomass[i], flux[i], &p);
            }
        }

        let mean = |route: &[usize]| {
            let mut sum = 0.0;
            let mut cnt = 0.0;
            for &c in route {
                if c != s && c != t {
                    sum += biomass[c];
                    cnt += 1.0;
                }
            }
            sum / cnt
        };
        let u = mean(&route_u);
        let d = mean(&route_d);
        let spread = (u - d).abs() / u.max(d);
        // Measured: u = d = 8.068, spread = 0.0000 — a perfect tie (pinned S/T make the
        // parallel routes equilibrate independently by length; the row-major sweep adds
        // no bias). Contrast the 2.5× gap when one route is genuinely shorter. The bound
        // is generous on purpose; the real signal is unmistakable.
        assert!(spread < 0.15, "equal routes should tie, got u={u:.3} d={d:.3} spread={spread:.3}");
    }

    // ---- T5: competition & zone lines (colony = sign of biomass) ------------

    #[test]
    fn conductivity_blocks_rival_colonies() {
        let kh = 2.0;
        // same colony (same sign) conducts; magnitude depends only on |B|
        assert!(conductivity(3.0, 5.0, kh) > 0.0);
        assert!(conductivity(-3.0, -5.0, kh) > 0.0);
        assert!((conductivity(3.0, 5.0, kh) - conductivity(-3.0, -5.0, kh)).abs() < 1e-6);
        // rival (opposite sign) never conducts — the metabolic boundary
        assert_eq!(conductivity(3.0, -5.0, kh), 0.0);
        assert_eq!(conductivity(-3.0, 5.0, kh), 0.0);
        // empty cells conduct nothing
        assert_eq!(conductivity(0.0, 5.0, kh), 0.0);
    }

    #[test]
    fn tip_clashes_into_rival_and_stops() {
        let mut p = params();
        p.clash_thresh = 2.0;
        let n = p.cells() as usize;
        let nutrient = vec![0.0f32; n];
        let resource = vec![10.0f32; n]; // growth not the limiter
        let mut biomass = vec![0.0f32; n];
        // colony-1 tip (sign −) heading +x into colony-0 (sign +) biomass ahead
        let tip = Tip { x: 20.0, y: 20.0, heading: 0.0, colony: 1.0, alive: 1.0, age: 5.0 };
        let nx = wrap(tip.x + p.move_len, p.width as f32);
        biomass[index(nx, tip.y, &p) as usize] = p.clash_thresh + 1.0; // colony 0, rival
        let step = grow_tip(&tip, &nutrient, &biomass, &resource, &p, 0);
        assert_eq!(step.tip.alive, 0.0, "tip stops dead at the rival boundary");
        assert_eq!(step.advanced, 0, "and does not advance into rival territory");
        // a colony-0 tip sees the same biomass as its OWN — it advances (no clash)
        let own = Tip { colony: 0.0, ..tip };
        assert_eq!(grow_tip(&own, &nutrient, &biomass, &resource, &p, 0).advanced, 1);
    }

    #[test]
    fn tip_steers_away_from_rival_biomass() {
        let mut p = params();
        p.rival_avoid = 5.0;
        let n = p.cells() as usize;
        let nutrient = vec![0.0f32; n]; // no food: only rival repulsion can steer
        let resource = vec![10.0f32; n];
        let mut biomass = vec![0.0f32; n];
        let tip = Tip { x: 30.5, y: 24.5, heading: 0.0, colony: 1.0, alive: 1.0, age: 2.0 };
        // colony-0 (rival) biomass at the LEFT sensor only
        let lx = tip.x + (tip.heading + p.sensor_angle).cos() * p.sensor_dist;
        let ly = tip.y + (tip.heading + p.sensor_angle).sin() * p.sensor_dist;
        biomass[index(lx, ly, &p) as usize] = 3.0;
        let step = grow_tip(&tip, &nutrient, &biomass, &resource, &p, 0);
        assert!(step.tip.heading < tip.heading, "steers away from the rival on its left");
        assert_eq!(step.advanced, 1, "and keeps growing (it veered, didn't clash)");
    }

    #[test]
    fn two_colonies_meet_and_form_a_zone_line() {
        // THE competition result (spalted-wood zone line): two colonies grow toward
        // each other and form a permanent boundary neither crosses. Rival-avoidance
        // off here to isolate the clash mechanism (steering is tested above).
        let mut p = Params::default_for(40, 5, 4);
        p.rival_avoid = 0.0;
        p.growth_cost = 0.1;
        p.forage_rate = 0.3;
        p.forage_income = 1.0;
        p.deposit = 1.0;
        p.clash_thresh = 0.5; // a single rival deposit blocks
        p.min_branch_age = 1e6; // no branching/anastomosis in this corridor
        p.branch_prob = 0.0;
        let w = p.width as usize;
        let n = p.cells() as usize;
        let row = 2usize;
        let mut nutrient = vec![1.0f32; n];
        let mut biomass = vec![0.0f32; n];
        let mut resource = vec![0.0f32; n];

        // mid-cell positions so the index never floors across a row boundary
        let mut t0 = Tip { x: 4.5, y: 2.5, heading: 0.0, colony: 0.0, alive: 1.0, age: 0.0 };
        let mut t1 = Tip { x: 35.5, y: 2.5, heading: core::f32::consts::PI, colony: 1.0, alive: 1.0, age: 0.0 };

        for _ in 0..60 {
            for (tip, sign) in [(&mut t0, 1.0f32), (&mut t1, -1.0f32)] {
                if tip.alive <= 0.0 {
                    continue;
                }
                let step = grow_tip(tip, &nutrient, &biomass, &resource, &p, 0);
                let nu = nutrient[step.home as usize] - step.forage;
                nutrient[step.home as usize] = if nu > 0.0 { nu } else { 0.0 };
                resource[step.home as usize] += step.resource_delta;
                if step.advanced == 1 {
                    biomass[step.cell as usize] += p.deposit * sign; // colony sign on deposit
                }
                *tip = step.tip;
            }
        }

        assert_eq!(t0.alive, 0.0, "colony 0 stopped at the boundary");
        assert_eq!(t1.alive, 0.0, "colony 1 stopped at the boundary");

        // colony-0 biomass (positive) is strictly left of colony-1 biomass (negative):
        // they met but never interleaved — a clean zone line.
        let (mut rightmost_pos, mut leftmost_neg) = (0usize, w);
        let (mut pos, mut neg) = (0u32, 0u32);
        for x in 0..w {
            let b = biomass[row * w + x];
            if b > 0.0 {
                rightmost_pos = rightmost_pos.max(x);
                pos += 1;
            }
            if b < 0.0 {
                leftmost_neg = leftmost_neg.min(x);
                neg += 1;
            }
        }
        assert!(pos > 3 && neg > 3, "both colonies grew a cord ({pos} vs {neg} cells)");
        assert!(
            rightmost_pos < leftmost_neg,
            "colonies never interleave: colony-0 ends at x{rightmost_pos}, colony-1 starts at x{leftmost_neg}"
        );
    }

    #[test]
    fn shade_bounded_and_dark_when_empty() {
        for &(b, n, r) in &[(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (10.0, 3.0, 5.0), (0.0, 5.0, 0.0), (4.0, 0.0, 9.0)] {
            let col = shade(b, n, r, 1.0);
            for v in [col.x, col.y, col.z] {
                assert!(v.is_finite() && (0.0..=1.0).contains(&v), "channel {v} out of range");
            }
        }
        assert_eq!(shade(0.0, 0.0, 0.0, 1.0), glam::Vec3::ZERO, "empty space is black");
        assert!(shade(4.0, 0.0, 0.0, 1.0).y > shade(0.4, 0.0, 0.0, 1.0).y, "denser mycelium glows brighter");
        // sugar flowing through a cord brightens it; sugar with no hypha does nothing
        assert!(
            shade(2.0, 0.0, 8.0, 1.0).length() > shade(2.0, 0.0, 0.0, 1.0).length(),
            "resource shimmer brightens a lit cord"
        );
        assert_eq!(shade(0.0, 0.0, 8.0, 1.0), glam::Vec3::ZERO, "resource in open space never glows");
    }

    #[test]
    fn spawn_scatter_in_bounds_distinct_deterministic() {
        let mut p = params();
        p.seed_tips = 64;
        for i in 0..p.seed_tips {
            let t = spawn_scatter(i, &p);
            assert_eq!(t, spawn_scatter(i, &p), "deterministic from i");
            assert!(t.alive > 0.0);
            assert!(
                t.x >= 0.0 && t.x < p.width as f32 && t.y >= 0.0 && t.y < p.height as f32,
                "tip in bounds: ({}, {})",
                t.x,
                t.y
            );
        }
        assert_ne!(spawn_scatter(0, &p), spawn_scatter(1, &p), "distinct tips");
        assert_eq!(spawn_scatter(p.seed_tips, &p).alive, 0.0, "beyond seed_tips = dead");
    }
}
