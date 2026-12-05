//! A bounded joint-space move through prepared link geometry.

use super::{
    placed_contact, placed_plane, placed_support, pose, Clearance, LinkTransforms, PairClearance,
};
use crate::{
    chain::{fixed_isometry, Chain, Dof, JointKind, Step},
    kinematics::joint_motion,
    tracking::{LimitsMode, TrackStatus, TransitionSample},
};
use anyhow::{ensure, Context, Result};
use nalgebra::{Isometry3, Vector3};
use std::collections::BTreeMap;

const DEFAULT_STANDOFF: f64 = 0.002;
const MAX_SUBSTEPS: usize = 16;

#[derive(Clone, Debug, PartialEq)]
enum Motion {
    Fixed(Isometry3<f64>),
    Joint {
        kind: JointKind,
        axis: Vector3<f64>,
        dof: usize,
        gain: f64,
        offset: f64,
    },
}

#[derive(Clone, Debug)]
struct Node {
    parent: usize,
    motion: Motion,
}

#[derive(Clone, Debug)]
struct Link {
    name: String,
    path: Vec<usize>,
    radius: f64,
}

#[derive(Clone, Debug)]
struct Travel {
    joint: usize,
    weight: f64,
    // Downstream prismatic extensions contribute to a revolute lever arm.
    // Use their actual interval even when a joint has unlimited travel or
    // starts outside its declared box.
    extensions: Vec<(usize, f64, f64)>,
    turn: f64,
}

#[derive(Clone, Debug)]
struct Row {
    links: [usize; 2],
    common: usize,
    travel: Vec<Travel>,
}

impl Row {
    fn travel(&self, from: &[f64], to: &[f64]) -> f64 {
        self.travel
            .iter()
            .map(|term| {
                let change = (to[term.joint] - from[term.joint]).abs();
                if change == 0.0 {
                    return 0.0;
                }
                let extension: f64 = term
                    .extensions
                    .iter()
                    .map(|&(dof, gain, offset)| {
                        (gain * from[dof] + offset)
                            .abs()
                            .max((gain * to[dof] + offset).abs())
                    })
                    .sum();
                change * (term.weight + term.turn * extension)
            })
            .sum()
    }
}

#[derive(Clone, Debug)]
struct At {
    q: Vec<f64>,
    frames: Vec<Isometry3<f64>>,
    transforms: LinkTransforms,
    lower: Vec<f64>,
    witnesses: Vec<Option<PairClearance>>,
}

/// Prepared serial-link clearance geometry and the last configuration's
/// certified margin bounds. Retain this value between calls to [`Self::step`].
#[derive(Clone, Debug)]
pub struct ClearanceStepper {
    clearance: Clearance,
    joints: Vec<Dof>,
    nodes: Vec<Node>,
    links: Vec<Link>,
    rows: Vec<Row>,
    standoff: f64,
    at: Option<At>,
}

impl ClearanceStepper {
    /// Prepare a model in the supplied joint order. Each chain runs from the
    /// same root to one shape link (its `tip`); shared physical transforms
    /// are evaluated once and do not contribute to relative point travel.
    /// `standoff` is the working distance above the declared gap, in metres
    /// (default 0.002). The full gap remains the validity boundary.
    pub fn new(
        clearance: Clearance,
        links: &[Chain],
        joints: &[Dof],
        standoff: Option<f64>,
    ) -> Result<Self> {
        let standoff = standoff.unwrap_or(DEFAULT_STANDOFF);
        ensure!(
            standoff.is_finite() && standoff >= 0.0,
            "invalid clearance standoff"
        );
        let order: BTreeMap<_, _> = joints.iter().enumerate().map(|(i, j)| (&j.id, i)).collect();
        ensure!(
            order.len() == joints.len()
                && joints
                    .iter()
                    .all(|j| j.min <= j.max && j.min < f64::INFINITY && j.max > f64::NEG_INFINITY),
            "invalid clearance joint bounds or duplicate joint"
        );
        let mut nodes = vec![Node {
            parent: 0,
            motion: Motion::Fixed(Isometry3::identity()),
        }];
        let mut by_name = BTreeMap::new();
        let mut prepared = Vec::new();
        for chain in links {
            ensure!(
                chain.root == links[0].root,
                "clearance links need a common root"
            );
            let mut path = Vec::new();
            let mut parent = 0;
            for step in &chain.steps {
                let motion = match step {
                    Step::Fixed {
                        translation,
                        rotation,
                    } => {
                        let fixed = fixed_isometry(translation, rotation);
                        ensure!(
                            fixed.to_homogeneous().iter().all(|x| x.is_finite()),
                            "non-finite fixed transform"
                        );
                        Motion::Fixed(fixed)
                    }
                    Step::Joint {
                        kind,
                        axis,
                        dof,
                        multiplier,
                        offset,
                        ..
                    } => {
                        let axis = Vector3::from(*axis);
                        ensure!(
                            (axis.norm() - 1.0).abs() < 1e-10
                                && multiplier.is_finite()
                                && offset.is_finite(),
                            "invalid clearance joint transform"
                        );
                        let id = &chain.joints.get(*dof).context("missing chain joint")?.id;
                        Motion::Joint {
                            kind: *kind,
                            axis,
                            dof: *order.get(id).context("missing model joint")?,
                            gain: *multiplier,
                            offset: *offset,
                        }
                    }
                };
                let index = nodes
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(_, n)| n.parent == parent && n.motion == motion)
                    .map(|(i, _)| i)
                    .unwrap_or_else(|| {
                        nodes.push(Node { parent, motion });
                        nodes.len() - 1
                    });
                path.push(index);
                parent = index;
            }
            ensure!(
                by_name.insert(&chain.tip, prepared.len()).is_none(),
                "duplicate clearance link"
            );
            prepared.push(Link {
                name: chain.tip.clone(),
                path,
                radius: clearance.link_radius(&chain.tip).unwrap_or(0.0),
            });
        }
        let mut rows = Vec::new();
        for pair in clearance.pairs() {
            let links = [
                *by_name
                    .get(&pair.links[0])
                    .context("missing first clearance chain")?,
                *by_name
                    .get(&pair.links[1])
                    .context("missing second clearance chain")?,
            ];
            let a = &prepared[links[0]];
            let b = &prepared[links[1]];
            let common = a
                .path
                .iter()
                .zip(&b.path)
                .take_while(|(a, b)| a == b)
                .count();
            let mut travel = Vec::new();
            for link in [a, b] {
                let mut radius = link.radius;
                let mut extensions = Vec::new();
                for &index in link.path[common..].iter().rev() {
                    match &nodes[index].motion {
                        Motion::Fixed(t) => radius += t.translation.vector.norm(),
                        Motion::Joint {
                            kind,
                            axis,
                            dof,
                            gain,
                            offset,
                        } => {
                            let speed = gain.abs() * axis.norm();
                            if *kind == JointKind::Revolute {
                                travel.push(Travel {
                                    joint: *dof,
                                    weight: speed * radius,
                                    extensions: extensions.clone(),
                                    turn: speed,
                                });
                            } else {
                                travel.push(Travel {
                                    joint: *dof,
                                    weight: speed,
                                    extensions: Vec::new(),
                                    turn: 0.0,
                                });
                                extensions.push((*dof, gain * axis.norm(), offset * axis.norm()));
                            }
                        }
                    }
                }
            }
            rows.push(Row {
                links,
                common,
                travel,
            });
        }
        Ok(Self {
            clearance,
            joints: joints.to_vec(),
            nodes,
            links: prepared,
            rows,
            standoff,
            at: None,
        })
    }

    fn pose(&self, q: &[f64], lower: Vec<f64>) -> Result<At> {
        let mut frames = vec![Isometry3::identity(); self.nodes.len()];
        for (i, node) in self.nodes.iter().enumerate().skip(1) {
            let local = match &node.motion {
                Motion::Fixed(t) => *t,
                Motion::Joint {
                    kind,
                    axis,
                    dof,
                    gain,
                    offset,
                } => joint_motion(*kind, *axis, gain * q[*dof] + offset),
            };
            frames[i] = frames[node.parent] * local;
        }
        let transforms: LinkTransforms = self
            .links
            .iter()
            .map(|link| {
                let matrix = frames[*link.path.last().unwrap_or(&0)].to_homogeneous();
                (link.name.clone(), matrix)
            })
            .collect();
        ensure!(
            transforms.values().all(|t| t.iter().all(|v| v.is_finite())),
            "non-finite clearance transform"
        );
        Ok(At {
            q: q.to_vec(),
            frames,
            transforms,
            lower,
            witnesses: vec![None; self.rows.len()],
        })
    }

    fn refresh(&self, at: &mut At) -> Result<()> {
        // Far rows keep their transported bound. A bounding-sphere separation
        // can refresh it without a convex query.
        let near = (2.0 * self.standoff).max(1e-5);
        for (i, row) in self.rows.iter().enumerate() {
            if at.lower[i] > near || at.witnesses[i].is_some() {
                continue;
            }
            let [a, b] = row.links.map(|i| &self.links[i]);
            let center = |l: &Link| at.frames[*l.path.last().unwrap_or(&0)].translation.vector;
            let sphere = (center(a) - center(b)).norm()
                - a.radius
                - b.radius
                - self.clearance.pairs()[i].gap;
            at.lower[i] = at.lower[i].max(sphere);
            if at.lower[i] <= near {
                let w = self.signed_witness(i, &at.transforms)?;
                at.lower[i] = w.margin;
                at.witnesses[i] = Some(w);
            }
        }
        Ok(())
    }

    fn signed_witness(&self, row: usize, transforms: &LinkTransforms) -> Result<PairClearance> {
        let pair = &self.clearance.pairs()[row];
        let mut least: Option<PairClearance> = None;
        for (a, fa, b, fb) in self.clearance.placed_pairs(pair, transforms)? {
            let mut w = placed_plane(a, &fa, b, &fb);
            if w.normal == Vector3::zeros() {
                // An unsigned zero cannot distinguish contact and overlap.
                // Use the same signed contact as the clearance reporter.
                let c =
                    placed_contact(a, &fa, b, &fb).context("indeterminate clearance contact")?;
                ensure!(c.dist.is_finite(), "non-finite signed clearance");
                let ta = pose(&fa) * a.shape_from_geometry;
                let tb = pose(&fb) * b.shape_from_geometry;
                let vector = |p: super::ParryVector| Vector3::new(p.x, p.y, p.z);
                w.points = [vector(ta * c.point1), vector(tb * c.point2)];
                w.normal = -vector(ta.rotation * c.normal1);
                w.margin = c.dist.min(0.0);
            }
            ensure!(
                w.margin.is_finite()
                    && w.normal
                        .iter()
                        .chain(w.points.iter().flatten())
                        .all(|v| v.is_finite()),
                "invalid clearance witness"
            );
            if least.is_none_or(|p| w.margin < p.margin) {
                least = Some(w);
            }
        }
        let mut w = least.context("missing clearance geometry")?;
        w.margin -= pair.gap;
        Ok(w)
    }

    fn gradient(&self, row: &Row, at: &At, witness: &PairClearance, movable: &[bool]) -> Vec<f64> {
        let mut gradient = vec![0.0; self.joints.len()];
        for (side, &link) in row.links.iter().enumerate() {
            for &i in &self.links[link].path[row.common..] {
                let node = &self.nodes[i];
                if let Motion::Joint {
                    kind,
                    axis,
                    dof,
                    gain,
                    ..
                } = &node.motion
                {
                    if !movable[*dof] {
                        continue;
                    }
                    let parent = &at.frames[node.parent];
                    let axis = parent.rotation * axis;
                    let v = match kind {
                        JointKind::Revolute => {
                            axis.cross(&(witness.points[side] - parent.translation.vector))
                        }
                        JointKind::Prismatic => axis,
                    };
                    let sign = if side == 0 { 1.0 } else { -1.0 };
                    gradient[*dof] += sign * gain * witness.normal.dot(&v);
                }
            }
        }
        gradient
    }

    /// Certify all material points using a normal fixed in the common frame.
    /// Every link point is a sum of rotated vectors. For a fixed vector of
    /// length L after angular travel W, twice differentiating the product
    /// of joint rotations bounds acceleration by L*W². A prismatic vector
    /// of affine length adds 2*|slide'|*W. The prepared travel sums the
    /// corresponding L*W and |slide'| terms, including all shape offsets.
    /// Thus 2*total_turn*travel bounds any relative point acceleration in
    /// the segment parameter. This also bounds acceleration along the normal.
    fn plane_holds_floor(
        &self,
        i: usize,
        from: &At,
        to: &At,
        floor: f64,
        travel: f64,
    ) -> Result<bool> {
        let row = &self.rows[i];
        let Some(w) = from.witnesses[i] else {
            return Ok(false);
        };
        let total_turn: f64 = row
            .travel
            .iter()
            .map(|term| term.turn * (to.q[term.joint] - from.q[term.joint]).abs())
            .sum();
        let curvature = total_turn * travel; // half the acceleration bound
        if !curvature.is_finite() {
            return Ok(false);
        }
        let pair = &self.clearance.pairs()[i];
        let common = self.links[row.links[0]].path[..row.common]
            .last()
            .copied()
            .unwrap_or(0);
        let normal = from.frames[common].rotation.inverse() * w.normal;
        let projected = |state: &At| -> Result<f64> {
            let n = state.frames[common].rotation * normal;
            let length = n.norm();
            if !length.is_finite() || length == 0.0 {
                return Ok(f64::NEG_INFINITY);
            }
            let mut least = f64::INFINITY;
            for (a, fa, b, fb) in self.clearance.placed_pairs(pair, &state.transforms)? {
                let a = placed_support(&a.shape, &fa, -n);
                let b = placed_support(&b.shape, &fb, n);
                let gap = n.dot(&(a - b)) / length - pair.gap;
                if !gap.is_finite() {
                    return Ok(f64::NEG_INFINITY);
                }
                least = least.min(gap);
            }
            Ok(least)
        };
        let a = projected(from)?;
        let b = projected(to)?;
        if a < floor || b < floor {
            return Ok(false);
        }
        // For every material-point pair, its gap exceeds the secant of
        // its endpoint gaps minus curvature*t*(1-t). The endpoint minima
        // over all convex pieces can only lower that secant. This proves
        // the floor even when the witness changes in the interval.
        if (b - a).abs() >= curvature {
            return Ok(true);
        }
        let t = 0.5 * (1.0 - (b - a) / curvature);
        Ok((1.0 - t) * (a - floor) + t * (b - floor) >= curvature * t * (1.0 - t))
    }

    /// Advance from `start` toward `target`, in full model joint order.
    /// Only movable joints may change. A projected request can slide along
    /// an active clearance. Every accepted subsegment lies on the same line,
    /// so interpolating directly to the returned joints follows the proof.
    /// An exhausted budget returns progress as [`TrackStatus::Lagging`].
    /// An overlapping start also requires a certificate over each whole
    /// subsegment that the signed margin stays above its starting floor.
    pub fn step(
        &mut self,
        start: &[f64],
        target: &[f64],
        movable: &[bool],
        limits: LimitsMode,
    ) -> Result<TransitionSample> {
        let n = self.joints.len();
        ensure!(
            start.len() == n
                && target.len() == n
                && movable.len() == n
                && start.iter().chain(target).all(|v| v.is_finite()),
            "invalid clearance step coordinates"
        );
        let clamped: Vec<_> = self
            .joints
            .iter()
            .enumerate()
            .map(|(i, j)| {
                if movable[i] {
                    target[i].clamp(j.min, j.max)
                } else {
                    start[i]
                }
            })
            .collect();
        let box_limited = clamped
            .iter()
            .zip(target)
            .zip(movable)
            .any(|((a, b), m)| *m && a != b);
        let box_outside = self
            .joints
            .iter()
            .zip(start)
            .any(|(j, q)| *q < j.min || *q > j.max);
        let in_box = |i: usize, q: f64| {
            q.clamp(
                self.joints[i].min.min(start[i]),
                self.joints[i].max.max(start[i]),
            )
        };
        let mut at = match self.at.take() {
            Some(at) if at.q == start => at,
            _ => self.pose(start, vec![f64::NEG_INFINITY; self.rows.len()])?,
        };
        self.refresh(&mut at)?;
        let mut violations: Vec<_> = at
            .lower
            .iter()
            .enumerate()
            .filter_map(|(i, v)| (*v < 0.0).then_some(i))
            .collect();
        let keep = limits == LimitsMode::KeepWithinLimits;
        let outside = box_outside || keep && !violations.is_empty();
        let mut goal = clamped.clone();
        let mut iterations = 0;
        let mut blocked = false;
        let mut uncertified = false;
        if keep {
            // A few cyclic half-space projections select a direction. The
            // geometric certificate below remains authoritative at corners.
            let gradients: Vec<_> = at
                .witnesses
                .iter()
                .enumerate()
                .filter_map(|(i, w)| {
                    let w = w.as_ref()?;
                    Some((w.margin, self.gradient(&self.rows[i], &at, w, movable)))
                })
                .collect();
            // Prefer the requested standoff. When gaining all of that space
            // would move away from the target, allow tangential motion at
            // the current margin; every resulting move is still certified.
            for hold_current in [false, true] {
                goal.clone_from(&clamped);
                for _ in 0..4 {
                    for (margin, g) in &gradients {
                        let predicted = margin
                            + g.iter()
                                .enumerate()
                                .map(|(i, v)| v * (goal[i] - start[i]))
                                .sum::<f64>();
                        let desired = if hold_current {
                            self.standoff.min(*margin)
                        } else {
                            self.standoff
                        };
                        let need = desired - predicted;
                        let norm = g.iter().map(|v| v * v).sum::<f64>();
                        if need > 0.0 && norm > 1e-20 {
                            for i in 0..n {
                                goal[i] = in_box(i, goal[i] + need * g[i] / norm);
                            }
                        }
                    }
                }
                let progress = (0..n)
                    .map(|i| (goal[i] - start[i]) * (clamped[i] - start[i]))
                    .sum::<f64>();
                if goal == clamped || progress > 0.0 {
                    break;
                }
                goal.clone_from_slice(start);
            }
            let mut done: f64 = 0.0;
            let mut retry_cap = 1.0;
            for _ in 0..MAX_SUBSTEPS {
                if at.q == goal {
                    break;
                }
                self.refresh(&mut at)?;
                let mut fraction: f64 = retry_cap;
                let mut safe_fraction: f64 = 1.0;
                for (i, row) in self.rows.iter().enumerate() {
                    let travel = row.travel(&at.q, &goal);
                    ensure!(travel.is_finite(), "clearance travel overflow");
                    if travel == 0.0 {
                        continue;
                    }
                    let room = at.lower[i];
                    if let Some(w) = &at.witnesses[i] {
                        let g = self.gradient(row, &at, w, movable);
                        let slope: f64 = g
                            .iter()
                            .enumerate()
                            .map(|(j, g)| g * (goal[j] - at.q[j]))
                            .sum();
                        if room < 0.0 && slope < -1e-14 {
                            fraction = 0.0;
                            break;
                        }
                        if slope < -1e-14 {
                            fraction = fraction.min((room - self.standoff).max(0.0) / -slope);
                        }
                    }
                    // A near-floor departure can gain more than its initial
                    // slack. Try the standoff-sized interval and fall back
                    // to the scalar travel proof if the fixed plane fails.
                    let scalar = 0.9 * room.max(0.0) / travel;
                    safe_fraction = safe_fraction.min(scalar);
                    fraction = fraction.min(scalar.max(self.standoff.max(0.001) / travel));
                }
                if fraction <= 0.0 {
                    blocked = true;
                    break;
                }
                let next_done = done + (1.0 - done) * fraction;
                let candidate: Vec<_> = if fraction >= 1.0 {
                    goal.clone()
                } else {
                    start
                        .iter()
                        .zip(&goal)
                        .map(|(a, b)| a + next_done * (b - a))
                        .collect()
                };
                if candidate == at.q {
                    blocked = true;
                    break;
                }
                let travel: Vec<_> = self
                    .rows
                    .iter()
                    .map(|r| r.travel(&at.q, &candidate))
                    .collect();
                let lower: Vec<_> = at.lower.iter().zip(&travel).map(|(m, t)| m - t).collect();
                let mut next = self.pose(&candidate, lower)?;
                self.refresh(&mut next)?;
                iterations += 1;
                let mut accepted = true;
                for (i, distance) in travel.iter().copied().enumerate() {
                    if distance == 0.0 {
                        continue;
                    }
                    let valid = if at.lower[i] < 0.0 {
                        // The signed endpoint and directional derivative only
                        // select a recovery candidate. A negative floor also
                        // needs a proof over every intermediate configuration.
                        next.lower[i] >= at.lower[i]
                            && self.plane_holds_floor(i, &at, &next, at.lower[i], distance)?
                    } else {
                        // Either endpoint bounds the full segment. At exact
                        // contact a separating plane can prove a translation
                        // whose length exceeds both endpoint clearances.
                        next.lower[i] >= 0.0
                            && (at.lower[i].max(next.lower[i]) >= distance
                                || self.plane_holds_floor(i, &at, &next, 0.0, distance)?)
                    };
                    if !valid {
                        accepted = false;
                        break;
                    }
                }
                if !accepted {
                    blocked = true;
                    uncertified = true;
                    retry_cap = if safe_fraction > 0.0 {
                        safe_fraction.min(0.5 * fraction)
                    } else {
                        0.5 * fraction
                    };
                    continue;
                }
                blocked = false;
                uncertified = false;
                retry_cap = 1.0;
                done = next_done;
                at = next;
            }
        } else if at.q != goal {
            let lower: Vec<_> = self
                .rows
                .iter()
                .enumerate()
                .map(|(i, r)| at.lower[i] - r.travel(&at.q, &goal))
                .collect();
            uncertified = lower.iter().any(|m| *m < 0.0);
            at = self.pose(&goal, lower)?;
            self.refresh(&mut at)?;
            for (i, m) in at.lower.iter().enumerate() {
                if *m < 0.0 && !violations.contains(&i) {
                    violations.push(i);
                }
            }
            iterations = 1;
        }
        let reached = at.q == clamped;
        let status = if reached && !box_limited {
            TrackStatus::OnTarget
        } else if at.q != start && !reached {
            TrackStatus::Lagging
        } else if blocked && outside {
            TrackStatus::Blocked
        } else {
            TrackStatus::AtEdge
        };
        let result = TransitionSample {
            variables: at.q.clone(),
            status,
            iterations,
            jumped: false,
            held_by_limits: keep && !reached,
            held_by_mechanism: box_limited,
            uncertified_sweep: uncertified,
            attempted_margins: violations.clone(),
            violated_margins: violations,
            start_outside_limits: outside,
            sampled_departure: false,
        };
        self.at = Some(at);
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
