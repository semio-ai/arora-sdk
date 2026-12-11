//! Runs a fixtures root's cases through an implementation and judges them
//! against their records and the pending list.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use anyhow::Result;
use serde_json::Value as Json;

use crate::compare::mismatches;
use crate::fixture::{robot_dirs, Case, Fixture};
use crate::pending::{self, Entry};

/// The most mismatches a failing case lists.
const SHOWN: usize = 5;

/// What a run found.
#[derive(Debug, Default)]
pub struct Report {
    /// The cases that match their records, by id.
    pub passed: Vec<String>,
    /// The cases that do not, and are pending: each id, with why it fails.
    pub pending: Vec<(String, String)>,
    /// What fails the run: a fixture that does not load, a case that fails
    /// and is not pending, a pending case that passes, and a pending entry
    /// that names no case.
    pub problems: Vec<String>,
}

impl Report {
    /// Whether the run holds: it found no problem.
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} passed, {} pending, {} problems",
            self.passed.len(),
            self.pending.len(),
            self.problems.len()
        )?;
        for problem in &self.problems {
            writeln!(f, "- {problem}")?;
        }
        Ok(())
    }
}

/// Runs every case of every robot under `root` through `implementation`, and
/// judges what it gives against the records and the pending list.
///
/// `implementation` runs a case on a robot: Arora, or another implementation
/// checked against the same records. It gives, for each of the case's steps
/// in order, the outputs after the step's last tick, by output key; or why the
/// case cannot be run. Only the outputs a step records are compared; others
/// are ignored, and a step that records none may give none. It is called once
/// per case, robot by robot in folder order and each robot's cases in file
/// order, and may keep what it needs between calls, such as a device it
/// drives.
///
/// It fails only when the root cannot be read: no `robots` folder, or a
/// `pending.json` that does not parse or check. A robot whose fixture does
/// not load is a problem in the report.
pub fn run(
    root: &Path,
    implementation: impl FnMut(&Fixture, &Case) -> Result<Vec<BTreeMap<String, Json>>>,
) -> Result<Report> {
    let pending = pending::load(root)?;
    let fixtures = robot_dirs(root)?
        .iter()
        .map(|dir| {
            let name = dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            (name, Fixture::load(dir))
        })
        .collect();
    Ok(judge(fixtures, &pending, implementation))
}

/// Runs and judges every case of `fixtures`, each robot under its folder's
/// name.
fn judge(
    fixtures: Vec<(String, Result<Fixture>)>,
    pending: &[Entry],
    mut implementation: impl FnMut(&Fixture, &Case) -> Result<Vec<BTreeMap<String, Json>>>,
) -> Report {
    let mut report = Report::default();
    let mut named = vec![false; pending.len()];
    for (name, fixture) in fixtures {
        let fixture = match fixture {
            Ok(fixture) => fixture,
            Err(error) => {
                report.problems.push(format!("{name}: {error:#}"));
                // Its entries name cases this run could not read.
                for (named, entry) in named.iter_mut().zip(pending) {
                    *named |= entry.covers(&name) || entry.cases.starts_with(&format!("{name}/"));
                }
                continue;
            }
        };
        for case in &fixture.cases {
            let id = fixture.case_id(case);
            let entry = pending.iter().position(|entry| entry.covers(&id));
            if let Some(i) = entry {
                named[i] = true;
            }
            let failure = match implementation(&fixture, case) {
                Ok(given) if given.len() != case.steps.len() => Some(format!(
                    "it gave {} steps, and the case has {}",
                    given.len(),
                    case.steps.len()
                )),
                Ok(given) => describe(
                    case.steps
                        .iter()
                        .zip(&given)
                        .flat_map(|(step, outputs)| {
                            let found =
                                mismatches(&step.outputs, outputs, &fixture.robot.tolerances);
                            let at = step.name.as_ref().map(|name| format!("at `{name}`, "));
                            found
                                .into_iter()
                                .map(move |line| format!("{}{line}", at.as_deref().unwrap_or("")))
                        })
                        .collect(),
                ),
                Err(error) => Some(format!("{error:#}")),
            };
            match (failure, entry) {
                (None, None) => report.passed.push(id),
                (None, Some(i)) => report.problems.push(format!(
                    "{id} passes, and `pending.json` lists it under `{}`: remove the entry, or narrow it to the cases that still fail",
                    pending[i].cases
                )),
                (Some(why), None) => report.problems.push(format!("{id} fails: {why}")),
                (Some(why), Some(_)) => report.pending.push((id, why)),
            }
        }
    }
    for (entry, _) in pending.iter().zip(named).filter(|(_, named)| !named) {
        report.problems.push(format!(
            "`pending.json` lists `{}`, which names no case",
            entry.cases
        ));
    }
    report
}

/// The mismatches as one line, or `None` when there are none.
fn describe(mismatches: Vec<String>) -> Option<String> {
    let more = mismatches.len().saturating_sub(SHOWN);
    let mut line = mismatches
        .into_iter()
        .take(SHOWN)
        .collect::<Vec<_>>()
        .join("; ");
    if more > 0 {
        line.push_str(&format!("; and {more} more"));
    }
    (!line.is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, bail};
    use serde_json::json;

    /// Gives `q = 1` for every case named `one`; `q = 0`, then `q = 1`, for
    /// a case named `ramp`; one step too few for a case named `short`; and
    /// refuses the others.
    fn fake(_: &Fixture, case: &Case) -> Result<Vec<BTreeMap<String, Json>>> {
        let q = |q: f64| BTreeMap::from([("q".to_string(), json!(q))]);
        match case.name.as_str() {
            "one" => Ok(vec![q(1.0)]),
            "ramp" => Ok(vec![BTreeMap::new(), q(0.0), q(1.0)]),
            "short" => Ok(vec![q(0.0)]),
            name => bail!("no case `{name}`"),
        }
    }

    fn fixture(id: &str, cases: &[(&str, f64)]) -> Fixture {
        Fixture {
            id: id.into(),
            robot: serde_json::from_value(json!({"format": 1, "name": id, "family": id})).unwrap(),
            model: json!({}),
            recorded_by: "hand".into(),
            cases: cases
                .iter()
                .map(|(name, q)| {
                    serde_json::from_value(json!({
                        "level": "rig", "name": name, "inputs": {}, "outputs": {"solve": {"q": q}}
                    }))
                    .unwrap()
                })
                .collect(),
        }
    }

    fn entry(cases: &str) -> Entry {
        Entry {
            cases: cases.into(),
            reason: "not yet".into(),
        }
    }

    #[test]
    fn a_case_passes_fails_or_is_pending() {
        let arm = fixture("arm", &[("one", 1.0), ("two", 2.0)]);
        let report = judge(vec![("arm".into(), Ok(arm.clone()))], &[], fake);
        assert_eq!(report.passed, ["arm/rig/one"]);
        assert_eq!(report.problems, ["arm/rig/two fails: no case `two`"]);

        let report = judge(vec![("arm".into(), Ok(arm))], &[entry("arm/rig/two")], fake);
        assert!(report.ok(), "{report}");
        assert_eq!(
            report.pending,
            [("arm/rig/two".to_string(), "no case `two`".to_string())]
        );
    }

    #[test]
    fn a_pending_case_that_passes_fails_the_run() {
        let arm = fixture("arm", &[("one", 1.0), ("two", 2.0)]);
        let report = judge(vec![("arm".into(), Ok(arm))], &[entry("arm/rig")], fake);
        assert_eq!(
            report.problems,
            ["arm/rig/one passes, and `pending.json` lists it under `arm/rig`: remove the entry, or narrow it to the cases that still fail"]
        );
    }

    #[test]
    fn a_mismatch_names_the_output() {
        let arm = fixture("arm", &[("one", 1.5)]);
        let report = judge(vec![("arm".into(), Ok(arm))], &[], fake);
        assert_eq!(
            report.problems,
            ["arm/rig/one fails: `q`: recorded 1.5, got 1"]
        );
    }

    #[test]
    fn every_pending_entry_names_a_case() {
        let arm = fixture("arm", &[("one", 1.0)]);
        let fixtures = vec![
            ("arm".into(), Ok(arm)),
            ("broken".into(), Err(anyhow!("robot.json is missing"))),
        ];
        let pending = [entry("broken/rig"), entry("gone"), entry("arm/limits")];
        let report = judge(fixtures, &pending, fake);
        assert_eq!(
            report.problems,
            [
                "broken: robot.json is missing",
                "`pending.json` lists `gone`, which names no case",
                "`pending.json` lists `arm/limits`, which names no case",
            ]
        );
    }

    #[test]
    fn a_case_of_steps_names_the_step_that_mismatches() {
        let ramp = |name: &str, last: f64| -> Case {
            serde_json::from_value(json!({
                "level": "rig", "name": name, "period": 0.01, "steps": [
                    {"inputs": {"x": 1}},
                    {"ticks": 3, "name": "rising", "outputs": {"solve": {"q": 0.0}}},
                    {"name": "top", "outputs": {"solve": {"q": last}}}
                ]
            }))
            .unwrap()
        };
        let mut arm = fixture("arm", &[]);
        arm.cases = vec![ramp("ramp", 1.0)];
        let report = judge(vec![("arm".into(), Ok(arm.clone()))], &[], fake);
        assert_eq!(report.passed, ["arm/rig/ramp"]);

        arm.cases = vec![ramp("ramp", 2.0), ramp("short", 1.0)];
        let report = judge(vec![("arm".into(), Ok(arm))], &[], fake);
        assert_eq!(
            report.problems,
            [
                "arm/rig/ramp fails: at `top`, `q`: recorded 2, got 1",
                "arm/rig/short fails: it gave 1 steps, and the case has 3",
            ]
        );
    }

    #[test]
    fn an_implementation_keeps_what_it_needs_between_cases() {
        let arm = fixture("arm", &[("one", 1.0), ("two", 2.0)]);
        let hand = fixture("hand", &[("one", 3.0)]);
        let mut ran = Vec::new();
        let report = judge(
            vec![("arm".into(), Ok(arm)), ("hand".into(), Ok(hand))],
            &[],
            |fixture: &Fixture, case: &Case| {
                ran.push(fixture.case_id(case));
                Ok(vec![BTreeMap::from([("q".to_string(), json!(ran.len()))])])
            },
        );
        assert!(report.ok(), "{report}");
        assert_eq!(ran, ["arm/rig/one", "arm/rig/two", "hand/rig/one"]);
    }

    #[test]
    fn a_long_failure_lists_the_first_mismatches() {
        let all: Vec<String> = (0..7).map(|i| format!("m{i}")).collect();
        assert_eq!(describe(all).unwrap(), "m0; m1; m2; m3; m4; and 2 more");
        assert_eq!(describe(Vec::new()), None);
    }
}
