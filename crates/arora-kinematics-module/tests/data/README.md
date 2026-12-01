# Numerical geometry fixtures

`reachy_mini_kinematics_data.json` is the Pollen Robotics Reachy Mini
kinematics data supplied by the levels runtime (Apache-2.0).

`pollen_geometry.gltf.json` is a mesh-free RobotData representation of those
motor frames, horn lengths, rod endpoints and platform anchors, at the neutral
head pose (z = 0.177 m). `pollen_spec.json` names its nodes. Each motor frame
includes the vendor-neutral angle (approximately +/-0.62654 rad), so its
RobotData joint is zero at neutral; joint limits subtract that angle from
the model's limits. The fixture has fixed rod endpoints and no passive joint
degrees of freedom. It exercises the numerical IK/FK and projection, and
cannot validate passive joint drawing or a real imported robot.

All fixture transforms are geometry data; the fixture declares no renderer,
mesh or physical hardware connection. See the crate's NOTICE for attribution.
