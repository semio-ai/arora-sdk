//! The `levels-core` host module: what every chain's tree uses whatever its
//! kind. It works out the blend between a chain's two levels from the animation's
//! lead track, builds a chain's joints level from per-joint keys, takes a
//! joint another chain owns from that chain's resolved joints, and resolves
//! the chain's joints from its two levels.

use crate::kinematics;

/// The blend between a chain's two levels inside a span of its lead track:
/// `before` and `after` are the leads of the keys either side (1 the target,
/// 0 the joints; before the first key and after the last, both are the
/// nearest key's), and `phase` is how far through the span the moment is, 0
/// to 1. A span between two keys led by one level blends wholly at it; a span
/// from one level to the other eases across, with no speed at either key, so
/// the motion leaving a key is the motion its own level gives there. A
/// missing value is 0.
pub fn span_blend(before: f64, after: f64, phase: f64) -> f64 {
    let unit = |v: f64| {
        if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    let (b, a, u) = (unit(before), unit(after), unit(phase));
    b + (a - b) * u * u * (3.0 - 2.0 * u)
}

/// The scalars up to the last one given, a missing one before it as NaN.
fn scalars(all: [Option<f64>; 8]) -> Vec<f64> {
    let len = all.iter().rposition(Option::is_some).map_or(0, |i| i + 1);
    all[..len].iter().map(|v| v.unwrap_or(f64::NAN)).collect()
}

#[arora_module::module(
    id = "26aac667-b64f-4857-abd1-a08b7d6b0000",
    name = "levels-core",
    version = "0.1.0",
    author = "Semio",
    license = "Apache-2.0",
    description = "Joint vectors from keys, a joint taken from its owning chain, and the chain resolver"
)]
#[allow(clippy::too_many_arguments)]
pub mod levels_core {
    use super::*;

    /// The blend between a chain's levels at this moment, from its lead
    /// track's keys either side and the span's phase: see [`span_blend`].
    #[export(id = "26aac667-b64f-4857-abd1-a08b7d6b0070")]
    pub fn lead_blend(
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0071")] before: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0072")] after: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0073")] phase: Option<f64>,
    ) -> f64 {
        span_blend(
            before.unwrap_or(0.0),
            after.unwrap_or(0.0),
            phase.unwrap_or(0.0),
        )
    }

    /// The chain's joints: the directly keyed `joints` where `blend` is 0,
    /// and otherwise `ik`, the solve to the blended goal. A missing blend is
    /// 0.
    #[export(id = "26aac667-b64f-4857-abd1-a08b7d6b0010")]
    pub fn resolve_chain(
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0011")] blend: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0012")] ik: Vec<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0013")] joints: Vec<f64>,
    ) -> Vec<f64> {
        kinematics::resolve(blend.unwrap_or(0.0), &ik, &joints)
    }

    /// Scalars into a vector, `v0` first: how a tree turns per-joint keys
    /// into the joint vector a chain function takes (an array literal holds
    /// literals only). The vector runs to the last scalar given; one left out
    /// before it, or a key not yet written, is NaN, which the chain functions
    /// read as "use the default" and the resolver as "use the other level".
    /// A call takes eight scalars; [`gather_after`] continues a longer
    /// vector.
    #[export(id = "26aac667-b64f-4857-abd1-a08b7d6b0020")]
    pub fn gather(
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0030")] v0: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0031")] v1: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0032")] v2: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0033")] v3: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0034")] v4: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0035")] v5: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0036")] v6: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0037")] v7: Option<f64>,
    ) -> Vec<f64> {
        scalars([v0, v1, v2, v3, v4, v5, v6, v7])
    }

    /// `head` followed by scalars, as [`gather`] takes them: how a tree
    /// builds a joint vector of any length, a `gather` and then as many of
    /// these as it needs, each taking the last's vector as its `head`.
    #[export(id = "26aac667-b64f-4857-abd1-a08b7d6b0050")]
    pub fn gather_after(
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0051")] head: Vec<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0060")] v0: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0061")] v1: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0062")] v2: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0063")] v3: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0064")] v4: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0065")] v5: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0066")] v6: Option<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0067")] v7: Option<f64>,
    ) -> Vec<f64> {
        let mut out = head;
        out.extend(scalars([v0, v1, v2, v3, v4, v5, v6, v7]));
        out
    }

    /// `into` with some of its entries taken from `from`: `at` holds pairs
    /// `[i, j, …]`, each putting `from[j]` at `into[i]`. How a chain's joint
    /// vector takes a joint another chain owns from that chain's resolved
    /// joints, in the same tick. A pair out of either vector's range is left
    /// out.
    #[export(id = "26aac667-b64f-4857-abd1-a08b7d6b0040")]
    pub fn splice(
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0041")] into: Vec<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0042")] from: Vec<f64>,
        #[param(id = "26aac667-b64f-4857-abd1-a08b7d6b0043")] at: Vec<f64>,
    ) -> Vec<f64> {
        let mut out = into;
        for pair in at.chunks_exact(2) {
            let (i, j) = (pair[0] as usize, pair[1] as usize);
            if let (true, Some(v)) = (i < out.len(), from.get(j)) {
                out[i] = *v;
            }
        }
        out
    }
}
