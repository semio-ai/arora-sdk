//! Reachy Mini's head, a Stewart platform, read from its GLB: the geometry
//! checked against Pollen Robotics' own kinematics data, and IK, FK and the
//! drawn passive joints checked against each other.

mod common;

use arora_kinematics_module::stewart::{RodSpec, Stewart, StewartSpec};
use common::{asset, Lcg};
use nalgebra::{
    Isometry3, Matrix3, Matrix4, Point3, Rotation3, Translation3, UnitQuaternion, Vector3,
};
use serde_json::Value as Json;

/// The head as the rig file names it, every node by its `RobotData` id.
fn spec() -> StewartSpec {
    let head = common::rig_chain("ReachyMini.rig.json", "head");
    let node = |n: &Json| n["node"].as_str().unwrap().to_string();
    StewartSpec {
        root: node(&head["root"]),
        tip: node(&head["tip"]),
        rods: head["rods"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| RodSpec {
                ball: node(&r["ball"]),
                end: node(&r["end"]),
                anchor: node(&r["anchor"]),
            })
            .collect(),
        solver: common::solver(&head),
    }
}

fn reachy() -> Stewart {
    reachy_from("ReachyMini.glb")
}

fn reachy_from(file: &str) -> Stewart {
    Stewart::from_glb(&asset(file), &spec()).expect("the head builds")
}

/// A pose near `base`: within `t` metres and `r` radians of it.
fn near(rng: &mut Lcg, base: &Isometry3<f64>, t: f64, r: f64) -> Isometry3<f64> {
    let mut v = || 2.0 * rng.next() - 1.0;
    let d = Isometry3::from_parts(
        Translation3::new(t * v(), t * v(), t * v()),
        UnitQuaternion::from_scaled_axis(Vector3::new(r * v(), r * v(), r * v())),
    );
    base * d
}

#[test]
fn the_zero_pose_needs_every_motor_at_zero() {
    let h = reachy();
    let (motors, short) = h.ik(&h.zero);
    assert_eq!(short, 0.0);
    for (m, r) in motors.iter().zip(&h.rods) {
        assert!(m.abs() < 1e-4, "{} = {m}", r.motor.name);
    }
    for r in &h.rods {
        assert!(
            (r.length - 0.085).abs() < 1e-6,
            "{} rod {}",
            r.motor.name,
            r.length
        );
    }
}

#[test]
fn ik_then_fk_returns_the_pose() {
    let h = reachy();
    let mut rng = Lcg(7);
    for _ in 0..200 {
        let pose = near(&mut rng, &h.zero, 0.005, 0.15);
        let (motors, short) = h.ik(&pose);
        assert_eq!(short, 0.0, "{pose:?} is in reach");
        let back = h.fk(&motors);
        assert!(
            (back.translation.vector - pose.translation.vector).norm() < 1e-7,
            "{pose:?} came back as {back:?}"
        );
        assert!(back.rotation.angle_to(&pose.rotation) < 1e-6);
        let d = h.diagnose(&motors, &pose);
        assert!(d.rod_error < 1e-9 && d.position_error < 1e-7, "{d:?}");
    }
}

#[test]
fn the_default_motor_angles_assemble_a_pose() {
    let h = reachy();
    let pose = h.fk(&h.defaults());
    let (motors, _) = h.ik(&pose);
    for (a, b) in motors.iter().zip(h.defaults()) {
        assert!((a - b).abs() < 1e-6, "{motors:?} vs {:?}", h.defaults());
    }
    println!("rest: {pose:?}");
}

#[test]
fn an_unreachable_pose_stops_at_the_edge_of_reach() {
    let h = reachy();
    let far = h.zero * Translation3::new(0.0, 0.0, 0.08);
    let (raw, short) = h.ik(&far);
    assert!(
        short > 0.01,
        "the request is out of reach: short by {short}"
    );
    assert!(raw.iter().all(|m| m.is_finite()));

    let s = h.solve(&far, &h.defaults());
    assert!(!s.reached);
    for (m, r) in s.joints.iter().zip(&h.rods) {
        assert!(
            *m >= r.motor.min - 1e-9 && *m <= r.motor.max + 1e-9,
            "{} = {m} past its limits",
            r.motor.name
        );
    }
    // The answer assembles, and is reported against the request.
    let at = h.fk(&s.joints);
    assert!(h.valid(&at).is_some());
    let d = h.diagnose(&s.joints, &far);
    assert!(d.position_error > 0.01 && d.limit_excess == 0.0, "{d:?}");
    // It is at least as near the request as where the straight way leaves
    // what is valid, and a step from it toward the request is not valid.
    let (edge, _, reached) = h.reach(&far, &h.fk(&h.defaults()));
    assert!(!reached);
    let gap = |p: &Isometry3<f64>| (p.translation.vector - far.translation.vector).norm();
    assert!(
        gap(&at) <= gap(&edge) + 1e-9,
        "{} vs {}",
        gap(&at),
        gap(&edge)
    );
    let beyond = Isometry3::from_parts(
        Translation3::from(
            at.translation.vector
                + (far.translation.vector - at.translation.vector).normalize() * 1e-4,
        ),
        at.rotation,
    );
    assert!(
        h.valid(&beyond).is_none(),
        "a step further on is still valid"
    );
    // The same question gets the same answer.
    assert_eq!(h.solve(&far, &h.defaults()).joints, s.joints);
}

#[test]
fn a_pose_past_a_motor_limit_stops_at_the_limit() {
    let h = reachy();
    let start = h.fk(&h.defaults());
    // A pose every rod reaches, but only with some motor past its limits.
    let mut rng = Lcg(19);
    let past = (0..20_000)
        .map(|_| near(&mut rng, &h.zero, 0.02, 0.6))
        .find(|p| {
            let (m, short) = h.ik(p);
            short == 0.0
                && m.iter()
                    .zip(&h.rods)
                    .any(|(m, r)| *m < r.motor.min || *m > r.motor.max)
        })
        .expect("such a pose exists");
    let s = h.solve(&past, &h.defaults());
    assert!(!s.reached);
    let (edge, _, _) = h.reach(&past, &start);
    let (raw, short) = h.ik(&edge);
    assert_eq!(
        short, 0.0,
        "the edge is on the limits' side, every rod reaching"
    );
    let at_limit = raw
        .iter()
        .zip(&h.rods)
        .any(|(m, r)| (m - r.motor.min).abs() < 1e-6 || (m - r.motor.max).abs() < 1e-6);
    assert!(at_limit, "some motor stops at its limit: {raw:?}");
}

#[test]
fn motors_that_assemble_nothing_settle_on_the_nearest_valid_pose() {
    let h = reachy();
    let broken = vec![1.3, 1.1, -0.8, 0.8, -1.1, -1.3];
    let pose = h.fk(&broken);
    assert!(h.valid(&pose).is_some(), "fk settles on a valid pose");
    // Angles that do assemble give the pose they assemble.
    let rest = h.fk(&h.defaults());
    let (back, _) = h.ik(&rest);
    for (a, b) in back.iter().zip(h.defaults()) {
        assert!((a - b).abs() < 1e-6);
    }
}

#[test]
fn the_drawn_joints_close_every_loop() {
    let h = reachy();
    let glb = asset("ReachyMini.glb");
    let mut rng = Lcg(3);
    for _ in 0..20 {
        let pose = near(&mut rng, &h.zero, 0.008, 0.2);
        let (motors, _) = h.ik(&pose);
        let drawn = h.drawn(&motors, &pose);
        let value = |name: &str| -> f64 {
            if let Some(i) = h.rods.iter().position(|r| r.motor.name == name) {
                motors[i]
            } else {
                drawn[h.drawn.iter().position(|d| d.name == name).unwrap()]
            }
        };
        let s = spec();
        let head_chain =
            arora_kinematics_module::chain::chain_from_glb(&glb, &s.root, &s.tip, s.solver)
                .unwrap();
        let q: Vec<f64> = head_chain.joints.iter().map(|d| value(&d.name)).collect();
        let head = arora_kinematics_module::kinematics::fk(&head_chain, &q);
        assert!(
            (head.translation.vector - pose.translation.vector).norm() < 1e-5,
            "the head is drawn off its pose"
        );
        for r in &s.rods {
            let end =
                arora_kinematics_module::chain::chain_from_glb(&glb, &s.root, &r.end, s.solver)
                    .unwrap();
            let q: Vec<f64> = end.joints.iter().map(|d| value(&d.name)).collect();
            let end = arora_kinematics_module::kinematics::fk(&end, &q)
                .translation
                .vector;
            let anchor =
                arora_kinematics_module::chain::chain_from_glb(&glb, &s.root, &r.anchor, s.solver)
                    .unwrap();
            let q: Vec<f64> = anchor.joints.iter().map(|d| value(&d.name)).collect();
            let anchor = arora_kinematics_module::kinematics::fk(&anchor, &q)
                .translation
                .vector;
            assert!(
                (end - anchor).norm() < 1e-4,
                "{}: the rod's end is {:.6} m from its anchor",
                r.ball,
                (end - anchor).norm()
            );
        }
    }
}

// ---- Pollen's model, read from its own data file ----

struct PollenRod {
    world_motor: Isometry3<f64>,
    branch: Vector3<f64>,
    solution: f64,
}

fn iso(m: &Json) -> Isometry3<f64> {
    let r = |i: usize, j: usize| m[i][j].as_f64().unwrap();
    let m4 = Matrix4::from_fn(r);
    let rot = Rotation3::from_matrix(&Matrix3::from_fn(|i, j| m4[(i, j)]));
    Isometry3::from_parts(
        Translation3::new(m4[(0, 3)], m4[(1, 3)], m4[(2, 3)]),
        UnitQuaternion::from_rotation_matrix(&rot),
    )
}

fn pollen() -> (f64, f64, Vec<PollenRod>) {
    let data: Json =
        serde_json::from_str(include_str!("data/reachy_mini_kinematics_data.json")).unwrap();
    let rods = data["motors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| PollenRod {
            world_motor: iso(&m["T_motor_world"]).inverse(),
            branch: Vector3::from_iterator(
                m["branch_position"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_f64().unwrap()),
            ),
            solution: if m["solution"].as_f64().unwrap() != 0.0 {
                1.0
            } else {
                -1.0
            },
        })
        .collect();
    (
        data["motor_arm_length"].as_f64().unwrap(),
        data["rod_length"].as_f64().unwrap(),
        rods,
    )
}

/// Pollen's per-rod closed form, as `reachy_mini_rust_kinematics` writes it.
fn pollen_ik(rs: f64, rp: f64, rods: &[PollenRod], world_platform: &Isometry3<f64>) -> Vec<f64> {
    rods.iter()
        .map(|b| {
            let p = b.world_motor.inverse() * world_platform * Point3::from(b.branch);
            let (px, py, pz) = (p.x, p.y, p.z);
            let x = px * px + 2.0 * px * rs + py * py + pz * pz - rp * rp + rs * rs;
            let y = 2.0 * py * rs
                + b.solution
                    * (-(px.powi(4)) - 2.0 * px * px * py * py - 2.0 * px * px * pz * pz
                        + 2.0 * px * px * rp * rp
                        + 2.0 * px * px * rs * rs
                        - py.powi(4)
                        - 2.0 * py * py * pz * pz
                        + 2.0 * py * py * rp * rp
                        + 2.0 * py * py * rs * rs
                        - pz.powi(4)
                        + 2.0 * pz * pz * rp * rp
                        - 2.0 * pz * pz * rs * rs
                        - rp.powi(4)
                        + 2.0 * rp * rp * rs * rs
                        - rs.powi(4))
                    .sqrt();
            let a = 2.0 * y.atan2(x);
            a - 2.0
                * std::f64::consts::PI
                * ((a + std::f64::consts::PI) / (2.0 * std::f64::consts::PI)).floor()
        })
        .collect()
}

/// The rigid transform taking points `from` onto `to`, and the largest miss.
fn fit(from: &[Vector3<f64>], to: &[Vector3<f64>]) -> (Isometry3<f64>, f64) {
    let n = from.len() as f64;
    let cf = from.iter().sum::<Vector3<f64>>() / n;
    let ct = to.iter().sum::<Vector3<f64>>() / n;
    let mut h = Matrix3::zeros();
    for (f, t) in from.iter().zip(to) {
        h += (f - cf) * (t - ct).transpose();
    }
    let svd = h.svd(true, true);
    let (u, vt) = (svd.u.unwrap(), svd.v_t.unwrap());
    let mut d = Matrix3::identity();
    d[(2, 2)] = (vt.transpose() * u.transpose()).determinant().signum();
    let r = vt.transpose() * d * u.transpose();
    let rot = UnitQuaternion::from_rotation_matrix(&Rotation3::from_matrix_unchecked(r));
    let fitted = Isometry3::from_parts(Translation3::from(ct - rot * cf), rot);
    let miss = from
        .iter()
        .zip(to)
        .map(|(f, t)| (fitted * Point3::from(*f) - Point3::from(*t)).norm())
        .fold(0.0, f64::max);
    (fitted, miss)
}

#[test]
fn the_geometry_read_from_the_glb_is_pollens() {
    let h = reachy();
    let (rs, rp, rods) = pollen();
    assert!((rp - h.rods[0].length).abs() < 1e-6);

    // Pollen's world onto the root, by where each horn's tip is at two angles.
    let mut theirs = Vec::new();
    let mut ours = Vec::new();
    for angle in [0.0, 0.6] {
        for (p, r) in rods.iter().zip(&h.rods) {
            theirs.push(
                (p.world_motor * Point3::new(rs * f64::cos(angle), rs * f64::sin(angle), 0.0))
                    .coords,
            );
            ours.push(r_ball(&h, r, angle));
        }
    }
    let (world, miss) = fit(&theirs, &ours);
    assert!(
        miss < 2e-4,
        "the horns' tips do not line up with Pollen's: {miss} m"
    );

    // Pollen's platform frame onto the head's, by the anchors.
    let theirs: Vec<_> = rods.iter().map(|p| p.branch).collect();
    let ours: Vec<_> = h.rods.iter().map(|r| r_anchor(&h, r)).collect();
    let (platform, miss) = fit(&theirs, &ours);
    assert!(
        miss < 2e-4,
        "the anchors do not line up with Pollen's: {miss} m"
    );

    // The same head poses give the same motor angles.
    let mut rng = Lcg(11);
    let mut worst = 0.0f64;
    for _ in 0..100 {
        let pose = near(&mut rng, &h.zero, 0.008, 0.2);
        let (motors, _) = h.ik(&pose);
        let world_platform = world.inverse() * pose * platform;
        let theirs = pollen_ik(rs, rp, &rods, &world_platform);
        for (a, b) in motors.iter().zip(&theirs) {
            worst = worst.max((a - b).abs());
        }
    }
    assert!(
        worst < 1e-5,
        "motor angles differ from Pollen's by up to {worst} rad"
    );
    println!("worst motor-angle difference from Pollen's: {worst:e} rad");
}

fn r_ball(h: &Stewart, r: &arora_kinematics_module::stewart::Rod, angle: f64) -> Vector3<f64> {
    let i = h.rods.iter().position(|x| std::ptr::eq(x, r)).unwrap();
    h.ball_of(i, angle)
}

fn r_anchor(h: &Stewart, r: &arora_kinematics_module::stewart::Rod) -> Vector3<f64> {
    let i = h.rods.iter().position(|x| std::ptr::eq(x, r)).unwrap();
    h.anchor_of(i)
}

#[test]
fn the_shared_copy_reads_the_same_mechanism() {
    let full = reachy();
    let shared = reachy_from("ReachyMini-share.glb");
    let mut rng = Lcg(5);
    for _ in 0..20 {
        let pose = near(&mut rng, &full.zero, 0.008, 0.2);
        let (a, _) = full.ik(&pose);
        let (b, _) = shared.ik(&pose);
        for (x, y) in a.iter().zip(&b) {
            assert!((x - y).abs() < 1e-9, "{a:?} vs {b:?}");
        }
    }
}

/// Where the straight way from the rest pose toward `far` leaves what is
/// valid: a pose on the edge.
fn edge_toward(h: &Stewart, far: Isometry3<f64>) -> Isometry3<f64> {
    h.reach(&far, &h.fk(&h.defaults())).0
}

/// Every pose on the way is valid: motors within limits, every rod at its
/// length from its anchor.
fn every_step_is_valid(
    h: &Stewart,
    request: &Isometry3<f64>,
    from: &Isometry3<f64>,
) -> Isometry3<f64> {
    let path = h.slide(request, from);
    for (pose, motors) in &path {
        assert!(h.valid(pose).is_some(), "a step on the way is not valid");
        for (m, r) in motors.iter().zip(&h.rods) {
            assert!(
                *m >= r.motor.min - 1e-9 && *m <= r.motor.max + 1e-9,
                "{} = {m}",
                r.motor.name
            );
        }
        let d = h.diagnose(motors, pose);
        assert!(
            d.rod_error < 1e-5,
            "a rod is {} m off its anchor",
            d.rod_error
        );
    }
    path.last().unwrap().0
}

#[test]
fn at_the_top_a_drag_up_and_sideways_moves_sideways() {
    let h = reachy();
    let rest = h.fk(&h.defaults());
    let top = edge_toward(&h, Translation3::new(0.0, 0.0, 0.08) * rest);
    let request = Translation3::new(0.01, 0.0, 0.01) * top;
    let got = every_step_is_valid(&h, &request, &top);
    let moved = got.translation.vector - top.translation.vector;
    assert!(
        moved.x > 0.005,
        "it slides sideways along the top: moved {moved:?}"
    );
    assert!(h.closest(&request, &top).2 == false);
    // The same start and request give the same answer.
    assert_eq!(h.closest(&request, &top).1, h.closest(&request, &top).1);
}

#[test]
fn at_the_side_a_drag_up_and_further_out_moves_up() {
    let h = reachy();
    let rest = h.fk(&h.defaults());
    let side = edge_toward(&h, Translation3::new(0.0, 0.08, 0.0) * rest);
    let request = Translation3::new(0.0, 0.003, 0.01) * side;
    let got = every_step_is_valid(&h, &request, &side);
    let moved = got.translation.vector - side.translation.vector;
    assert!(
        moved.z > 0.003,
        "it slides up along the side: moved {moved:?}"
    );
}

#[test]
fn at_a_tilt_limit_a_turn_with_yaw_still_yaws() {
    let h = reachy();
    let rest = h.fk(&h.defaults());
    let tilt = |a: f64| {
        Isometry3::from_parts(
            rest.translation,
            UnitQuaternion::from_scaled_axis(Vector3::new(0.0, a, 0.0)) * rest.rotation,
        )
    };
    let tilted = edge_toward(&h, tilt(1.5));
    let more = UnitQuaternion::from_scaled_axis(Vector3::new(0.0, 0.0, 0.3))
        * UnitQuaternion::from_scaled_axis(Vector3::new(0.0, 0.2, 0.0));
    let request = Isometry3::from_parts(tilted.translation, more * tilted.rotation);
    let got = every_step_is_valid(&h, &request, &tilted);
    let yawed = (got.rotation * tilted.rotation.inverse()).scaled_axis();
    assert!(yawed.z > 0.15, "it still yaws: turned by {yawed:?}");
}

#[test]
fn a_head_is_drawn_as_the_assembly_its_goal_asked_for() {
    // Motors that assemble more than one way: tilted far about each axis
    // around z, the answer of each solve, drawn from that solve's goal,
    // is that goal.
    let h = reachy();
    let rest = h.fk(&h.defaults());
    for k in 0..12 {
        let a = k as f64 * std::f64::consts::PI / 6.0;
        let axis = Vector3::new(a.cos(), a.sin(), 0.0);
        let far = Isometry3::from_parts(
            rest.translation,
            UnitQuaternion::from_scaled_axis(axis * 1.8) * rest.rotation,
        );
        let (pose, motors, _) = h.closest(&far, &rest);
        let drawn = h.fk_near(&motors, Some(&pose));
        assert!(
            (drawn.translation.vector - pose.translation.vector).norm() < 1e-6,
            "axis {k}: drawn off its goal"
        );
        assert!(
            drawn.rotation.angle_to(&pose.rotation) < 1e-5,
            "axis {k}: drawn turned off its goal"
        );
    }
}

/// A rig naming other than six rods is refused with an error that says so,
/// rather than a head the solver cannot pin.
#[test]
fn a_platform_on_other_than_six_rods_is_refused() {
    let mut five = spec();
    five.rods.pop();
    let e = Stewart::from_glb(&asset("ReachyMini.glb"), &five)
        .err()
        .expect("five rods are refused");
    assert!(e.to_string().contains("6 rods"), "{e}");
}
